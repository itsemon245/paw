use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use paw_channels::{ChannelHub, DiscordSurface, MatrixSurface, OwnerCommand, TelegramSurface};
use paw_core::{ApprovalDecision, Job, JobStatus, ProgressSink, Redactor, TrustLevel};
use paw_plugins::{BuiltinHandles, SlackEventAction};
use paw_runtime::{JobRunOutcome, ProposedToolCall, Runtime, StreamCallback};
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

// Rate-limit live streaming job card edits to respect Telegram editMessageText limits.
const STREAM_CARD_UPDATE_INTERVAL: Duration = Duration::from_millis(1200);
const MAX_STREAM_PREVIEW_CHARS: usize = 400;
const MAX_STREAM_BUFFER_BYTES: usize = 8192;

/// Shared daemon services coordinating runtime execution, multi-surface channels, and plugins.
pub struct DaemonContext {
    pub runtime: Arc<Runtime>,
    pub hub: Arc<ChannelHub>,
    pub builtins: Arc<BuiltinHandles>,
    pub nodes: Arc<crate::nodes::NodeRegistry>,
    pub redactor: Redactor,
}

/// Progress sink streaming live plugin updates to both structured logs and active `ChannelHub` surfaces.
pub struct ChannelHubProgressSink {
    hub: Arc<ChannelHub>,
    handle: tokio::runtime::Handle,
}

impl ChannelHubProgressSink {
    pub fn new(hub: Arc<ChannelHub>) -> Self {
        Self {
            hub,
            handle: tokio::runtime::Handle::current(),
        }
    }
}

impl ProgressSink for ChannelHubProgressSink {
    fn report(&self, message: &str) {
        info!(progress = %message, "plugin progress update");
        let hub = Arc::clone(&self.hub);
        let body = message.to_owned();
        self.handle.spawn(async move {
            hub.notify_all("Worktree Progress", &body).await;
        });
    }
}

impl DaemonContext {
    /// Dispatch any normalized `OwnerCommand` arriving from Telegram or another `UiSurface`.
    pub async fn handle_owner_command(self: &Arc<Self>, cmd: OwnerCommand) -> String {
        match cmd {
            OwnerCommand::Jobs => self.format_jobs_list(15).await,
            OwnerCommand::Status { job_id } => self.format_status(job_id).await,
            OwnerCommand::Logs { job_id } => self.format_job_logs(job_id).await,
            OwnerCommand::Cancel { job_id } => self.cancel_job(job_id).await,
            OwnerCommand::Steer { job_id, message } => self.steer_job(job_id, &message).await,
            OwnerCommand::Brief => self.run_briefing_now(TrustLevel::OwnerDirect).await,
            OwnerCommand::Approve { approval_id } => {
                match self
                    .record_and_resume_approval(approval_id, &ApprovalDecision::Approved, false)
                    .await
                {
                    Ok(msg) => msg,
                    Err(err) => format!("approval error: {err}"),
                }
            }
            OwnerCommand::Reject {
                approval_id,
                reason,
            } => {
                match self
                    .record_and_resume_approval(
                        approval_id,
                        &ApprovalDecision::Rejected { reason },
                        false,
                    )
                    .await
                {
                    Ok(msg) => msg,
                    Err(err) => format!("rejection error: {err}"),
                }
            }
            OwnerCommand::Prompt { text } => {
                self.hub.broadcast_typing().await;
                match self
                    .submit_and_spawn_job(&text, None, TrustLevel::OwnerDirect, None)
                    .await
                {
                    Ok(_) => String::new(),
                    Err(err) => format!("failed queuing prompt: {err}"),
                }
            }
        }
    }

    /// Create a durable job, broadcast its initial card, and spawn policy-gated background execution.
    pub async fn submit_and_spawn_job(
        self: &Arc<Self>,
        prompt: &str,
        profile: Option<String>,
        trust: TrustLevel,
        workspace: Option<String>,
    ) -> anyhow::Result<Job> {
        // Redact before truncating so secrets spanning the 72-char boundary cannot leak partially.
        let redacted_prompt = self.redactor.redact(prompt);
        let title: String = redacted_prompt.chars().take(72).collect();
        let job = Job {
            workspace,
            ..Job::new(title, trust)
        };
        self.runtime.store.lock().await.create_job(&job)?;

        let selected_profile = profile.unwrap_or_else(|| "balanced".into());
        self.hub
            .broadcast_job_card(&job, &format!("queued on profile {selected_profile}"))
            .await;

        info!(
            job_id = %job.id,
            trust = trust.as_str(),
            profile = %selected_profile,
            "queued and dispatched background job"
        );

        let ctx = Arc::clone(self);
        let job_id = job.id;
        let prompt_owned = prompt.to_owned();
        tokio::spawn(async move {
            ctx.drive_job(job_id, &selected_profile, &prompt_owned)
                .await;
        });

        Ok(job)
    }

    async fn build_job_runner(&self) -> paw_runtime::JobRunner {
        let mut runner = self.runtime.job_runner();
        runner.register_tools(self.nodes.remote_tools().await);
        runner
    }

    async fn drive_job(&self, job_id: Uuid, profile: &str, prompt: &str) {
        let runner = self.build_job_runner().await;
        let preview_job = match self.runtime.store.lock().await.get_job(job_id) {
            Ok(Some(mut job)) => {
                job.status = JobStatus::Running;
                Some(job)
            }
            Ok(None) => None,
            Err(err) => {
                warn!(job_id = %job_id, error = %err, "failed loading job for streaming preview");
                None
            }
        };

        let (on_chunk, forwarder) = match preview_job {
            Some(job) => {
                let (cb, handle) =
                    build_stream_preview_sink(Arc::clone(&self.hub), self.redactor.clone(), job);
                (Some(cb), Some(handle))
            }
            None => (None, None),
        };

        let run_result = runner
            .run_job_with_stream(job_id, profile, prompt, Utc::now(), on_chunk)
            .await;

        if let Some(handle) = forwarder
            && let Err(err) = handle.await
        {
            warn!(job_id = %job_id, error = %err, "streaming preview forwarder task failed");
        }

        match run_result {
            Ok(outcome) => self.broadcast_outcome(outcome).await,
            Err(err) => {
                warn!(job_id = %job_id, error = %err, "background job failed");
                let maybe_job = self
                    .transition_and_load_job(job_id, JobStatus::Failed, Utc::now())
                    .await;
                if let Some(job) = maybe_job {
                    let detail = self.redactor.redact(&format!("error: {err}"));
                    self.hub.broadcast_job_card(&job, &detail).await;
                }
            }
        }
    }

    /// Record an `OwnerDirect` approval/rejection and immediately resume or cancel the bound job.
    pub async fn record_and_resume_approval(
        &self,
        approval_id: Uuid,
        decision: &ApprovalDecision,
        destructive_override: bool,
    ) -> anyhow::Result<String> {
        let now = Utc::now();
        let grant = self.runtime.store.lock().await.decide_approval(
            approval_id,
            decision,
            TrustLevel::OwnerDirect,
            destructive_override,
            now,
        )?;

        let decision_label = match decision {
            ApprovalDecision::Approved => "Approved".to_owned(),
            ApprovalDecision::Rejected { reason } => reason
                .as_deref()
                .map_or_else(|| "Rejected".to_owned(), |r| format!("Rejected ({r})")),
        };
        self.hub
            .broadcast_approval_resolved(grant.id, &decision_label)
            .await;

        match decision {
            ApprovalDecision::Approved => {
                info!(
                    approval_id = %grant.id,
                    job_id = %grant.job_id,
                    tool = %grant.tool_name,
                    "owner approved tool call; resuming job"
                );
                let runner = self.build_job_runner().await;
                match runner.resume_approval(grant.id, Utc::now()).await {
                    Ok(outcome) => {
                        let summary = summarize_outcome(&outcome);
                        self.broadcast_outcome(outcome).await;
                        Ok(format!(
                            "approved {} for {}: {summary}",
                            grant.id, grant.tool_name
                        ))
                    }
                    Err(paw_runtime::JobRunnerError::MissingPendingCall(_)) => Ok(format!(
                        "approved {} for tool {}",
                        grant.id, grant.tool_name
                    )),
                    Err(err) => {
                        warn!(
                            approval_id = %grant.id,
                            job_id = %grant.job_id,
                            error = %err,
                            "approved tool execution failed"
                        );
                        if let Some(job) = self
                            .transition_and_load_job(grant.job_id, JobStatus::Failed, Utc::now())
                            .await
                        {
                            let detail = self.redactor.redact(&format!("tool error: {err}"));
                            self.hub.broadcast_job_card(&job, &detail).await;
                        }
                        Err(anyhow::anyhow!("{err}"))
                    }
                }
            }
            ApprovalDecision::Rejected { reason } => {
                if let Some(job) = self
                    .transition_and_load_job(grant.job_id, JobStatus::Cancelled, now)
                    .await
                {
                    let detail = reason.as_deref().map_or_else(
                        || format!("rejected approval {}", grant.id),
                        |r| format!("rejected approval {}: {r}", grant.id),
                    );
                    self.hub.broadcast_job_card(&job, &detail).await;
                }
                info!(
                    approval_id = %grant.id,
                    job_id = %grant.job_id,
                    tool = %grant.tool_name,
                    "owner rejected tool call; cancelled job"
                );
                Ok(format!(
                    "rejected {} for tool {}",
                    grant.id, grant.tool_name
                ))
            }
        }
    }

    async fn transition_and_load_job(
        &self,
        job_id: Uuid,
        status: JobStatus,
        now: chrono::DateTime<Utc>,
    ) -> Option<Job> {
        let store = self.runtime.store.lock().await;
        if let Err(err) = store.update_job_status(job_id, status, now) {
            warn!(job_id = %job_id, status = status.as_str(), error = %err, "failed updating job status");
        }
        match store.get_job(job_id) {
            Ok(job) => job,
            Err(err) => {
                warn!(job_id = %job_id, error = %err, "failed loading job after status transition");
                None
            }
        }
    }

    async fn broadcast_outcome(&self, outcome: JobRunOutcome) {
        match outcome {
            JobRunOutcome::Completed { job, final_text } => {
                let full_reply = self.redactor.redact(&final_text);
                let card_summary = if full_reply.trim().is_empty() {
                    "completed".to_owned()
                } else {
                    truncate_summary(&full_reply, 120)
                };
                self.hub.broadcast_job_card(&job, &card_summary).await;
                if !full_reply.trim().is_empty() {
                    self.hub.notify_all("", &full_reply).await;
                }
            }
            JobRunOutcome::WaitingApproval { job, request, .. } => {
                self.hub
                    .broadcast_job_card(
                        &job,
                        &format!("awaiting approval {} for {}", request.id, request.tool_name),
                    )
                    .await;
                self.hub.broadcast_approval_card(&request).await;
            }
            JobRunOutcome::Denied { job, reason } => {
                let detail = self.redactor.redact(&format!("denied: {reason}"));
                self.hub.broadcast_job_card(&job, &detail).await;
            }
        }
    }

    async fn format_jobs_list(&self, limit: usize) -> String {
        match self.runtime.store.lock().await.list_jobs(limit) {
            Ok(jobs) if jobs.is_empty() => "No jobs recorded.".into(),
            Ok(jobs) => jobs
                .into_iter()
                .map(|j| {
                    format!(
                        "{} [{}] steps={} {}",
                        j.id,
                        j.status.as_str(),
                        j.step_count,
                        j.title
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Err(err) => format!("failed listing jobs: {err}"),
        }
    }

    async fn format_status(&self, job_id: Option<Uuid>) -> String {
        if let Some(id) = job_id {
            return match self.runtime.store.lock().await.get_job(id) {
                Ok(Some(job)) => format!(
                    "Job {}\nTitle: {}\nStatus: {}\nTrust: {}\nSteps: {}",
                    job.id,
                    job.title,
                    job.status.as_str(),
                    job.trust.as_str(),
                    job.step_count
                ),
                Ok(None) => format!("Job {id} not found."),
                Err(err) => format!("failed loading job {id}: {err}"),
            };
        }
        let schema_version = self.runtime.store.lock().await.schema_version();
        let plugins: Vec<String> = self
            .runtime
            .plugins
            .list()
            .iter()
            .map(|p| p.name.clone())
            .collect();
        format!(
            "Node: {}\nSchema: v{schema_version}\nSurfaces: {}\nPlugins: {}\nProfiles: {}",
            self.runtime.config.daemon.node_name,
            format_comma_list(&self.hub.active_surface_names()),
            format_comma_list(&plugins),
            format_comma_list(&self.runtime.brain.profile_names()),
        )
    }

    async fn format_job_logs(&self, job_id: Uuid) -> String {
        let store = self.runtime.store.lock().await;
        let job = match store.get_job(job_id) {
            Ok(Some(j)) => j,
            Ok(None) => return format!("Job {job_id} not found."),
            Err(err) => return format!("failed reading job {job_id}: {err}"),
        };
        let steps = match store.list_job_steps(job_id) {
            Ok(s) => s,
            Err(err) => return format!("failed reading steps for {job_id}: {err}"),
        };
        drop(store);

        if steps.is_empty() {
            return format!(
                "Job {} ({}) — no steps recorded yet.",
                job.id,
                job.status.as_str()
            );
        }
        let mut lines = vec![format!(
            "Job {} ({}) — {}",
            job.id,
            job.status.as_str(),
            job.title
        )];
        for step in steps {
            lines.push(format!(
                "#{} [{}] {}ms ${:.4} {}",
                step.step_index,
                step.tool_name,
                step.latency_ms,
                step.cost_usd,
                step.output_summary
            ));
        }
        lines.join("\n")
    }

    /// Cancel a job in SQLite and broadcast the cancellation card to all active `ChannelHub` surfaces.
    pub async fn cancel_job_by_id(&self, job_id: Uuid) -> anyhow::Result<bool> {
        let now = Utc::now();
        let maybe_job = {
            let store = self.runtime.store.lock().await;
            if !store.update_job_status(job_id, JobStatus::Cancelled, now)? {
                return Ok(false);
            }
            match store.get_job(job_id) {
                Ok(job) => job,
                Err(err) => {
                    warn!(job_id = %job_id, error = %err, "failed reloading cancelled job");
                    None
                }
            }
        };
        if let Some(job) = maybe_job {
            self.hub
                .broadcast_job_card(&job, "cancelled by owner")
                .await;
        }
        Ok(true)
    }

    async fn cancel_job(&self, job_id: Uuid) -> String {
        match self.cancel_job_by_id(job_id).await {
            Ok(true) => format!("Cancelled job {job_id}."),
            Ok(false) => format!("Job {job_id} not found."),
            Err(err) => format!("failed cancelling job {job_id}: {err}"),
        }
    }

    async fn steer_job(&self, job_id: Uuid, message: &str) -> String {
        let store = self.runtime.store.lock().await;
        match store.get_job(job_id) {
            Ok(Some(_)) => match store.add_job_steering(job_id, message, Utc::now()) {
                Ok(_) => format!("Recorded steering note for job {job_id}."),
                Err(err) => format!("failed recording steering note: {err}"),
            },
            Ok(None) => format!("Job {job_id} not found."),
            Err(err) => format!("failed loading job {job_id}: {err}"),
        }
    }

    /// Execute personalized briefing tools (`briefing.fetch_digest` + `briefing.mark_seen`) strictly
    /// through `JobRunner` / `PolicyEngine::authorize` so budgets and `audit_log` are always enforced.
    pub async fn run_briefing_now(&self, trust: TrustLevel) -> String {
        if self
            .runtime
            .plugins
            .get_tool("briefing.fetch_digest")
            .is_none()
        {
            return "Briefing plugin is not enabled in plugins.enabled.".into();
        }
        let now = Utc::now();
        let mut job = Job::new("personalized briefing", trust);
        if let Err(err) = self.runtime.store.lock().await.create_job(&job) {
            return format!("failed creating briefing job: {err}");
        }

        let runner = self.runtime.job_runner();
        let fetch_call = ProposedToolCall {
            id: "brief-fetch".into(),
            name: "briefing.fetch_digest".into(),
            arguments: json!({}),
            target_paths: Vec::new(),
        };
        let digest_json = match runner.run_direct_tool(&mut job, &fetch_call, now).await {
            Ok(JobRunOutcome::Completed { final_text, .. }) => final_text,
            Ok(JobRunOutcome::Denied { reason, .. }) => {
                return format!("briefing denied: {reason}");
            }
            Ok(JobRunOutcome::WaitingApproval { request, .. }) => {
                return format!("briefing awaiting approval {}", request.id);
            }
            Err(err) => return format!("briefing failed: {err}"),
        };

        let parsed: Value = match serde_json::from_str(&digest_json) {
            Ok(val) => val,
            Err(err) => return format!("invalid briefing digest payload: {err}"),
        };
        let markdown = parsed
            .get("markdown")
            .and_then(Value::as_str)
            .unwrap_or("No new matching briefing items.")
            .to_owned();

        let seen_inputs: Vec<Value> = parsed
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let item = entry.get("item")?;
                let ns = item.get("namespace")?.as_str()?;
                let key = item.get("item_key")?.as_str()?;
                Some(json!({ "namespace": ns, "item_key": key }))
            })
            .collect();

        if !seen_inputs.is_empty()
            && self
                .runtime
                .plugins
                .get_tool("briefing.mark_seen")
                .is_some()
        {
            let mark_call = ProposedToolCall {
                id: "brief-mark-seen".into(),
                name: "briefing.mark_seen".into(),
                arguments: json!({ "items": seen_inputs }),
                target_paths: Vec::new(),
            };
            if let Err(err) = runner
                .run_direct_tool(&mut job, &mark_call, Utc::now())
                .await
            {
                warn!(job_id = %job.id, error = %err, "briefing.mark_seen failed");
            }
        }

        if let Err(err) = self.runtime.store.lock().await.update_job_status(
            job.id,
            JobStatus::Completed,
            Utc::now(),
        ) {
            warn!(job_id = %job.id, error = %err, "failed marking briefing job completed");
        }
        markdown
    }

    /// Run a memory consolidation ("sleep pass") against the configured memory folder.
    pub async fn consolidate_memory(
        &self,
        lookback_hours: i64,
    ) -> anyhow::Result<paw_runtime::ConsolidationReport> {
        Ok(paw_runtime::run_memory_consolidation(
            &self.runtime.store,
            &self.runtime.config.memory_dir(),
            lookback_hours,
            Utc::now(),
        )
        .await?)
    }
}

struct StreamPreviewState {
    accumulated: String,
    last_emit: Option<Instant>,
    last_sent_preview: Option<String>,
}

impl StreamPreviewState {
    fn push_chunk(&mut self, chunk: &str, now: Instant, redactor: &Redactor) -> Option<String> {
        if self.accumulated.len() < MAX_STREAM_BUFFER_BYTES {
            let remaining = MAX_STREAM_BUFFER_BYTES.saturating_sub(self.accumulated.len());
            if chunk.len() <= remaining {
                self.accumulated.push_str(chunk);
            } else {
                let mut end = remaining;
                while end > 0 && !chunk.is_char_boundary(end) {
                    end -= 1;
                }
                self.accumulated.push_str(&chunk[..end]);
            }
        }
        let due = self
            .last_emit
            .is_none_or(|prev| now.duration_since(prev) >= STREAM_CARD_UPDATE_INTERVAL);
        if !due {
            return None;
        }
        let trimmed = self.accumulated.trim();
        if trimmed.is_empty() {
            return None;
        }
        let redacted = redactor.redact(trimmed);
        let preview = truncate_summary(&redacted, MAX_STREAM_PREVIEW_CHARS);
        if self.last_sent_preview.as_deref() == Some(preview.as_str()) {
            return None;
        }
        Some(preview)
    }

    fn record_emitted(&mut self, now: Instant, preview: String) {
        self.last_emit = Some(now);
        self.last_sent_preview = Some(preview);
    }
}

fn build_stream_preview_sink(
    hub: Arc<ChannelHub>,
    redactor: Redactor,
    job: Job,
) -> (StreamCallback, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
    let forwarder = tokio::spawn(async move {
        while let Some(preview) = rx.recv().await {
            hub.broadcast_job_card(&job, &preview).await;
        }
    });

    let state = std::sync::Mutex::new(StreamPreviewState {
        accumulated: String::new(),
        last_emit: None,
        last_sent_preview: None,
    });

    let callback: StreamCallback = Arc::new(move |chunk: &str| {
        let Ok(mut guard) = state.lock() else {
            return;
        };
        let now = Instant::now();
        if let Some(preview) = guard.push_chunk(chunk, now, &redactor)
            && tx.try_send(preview.clone()).is_ok()
        {
            guard.record_emitted(now, preview);
        }
    });

    (callback, forwarder)
}

fn format_comma_list(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn summarize_outcome(outcome: &JobRunOutcome) -> String {
    match outcome {
        JobRunOutcome::Completed { final_text, .. } => truncate_summary(final_text, 120),
        JobRunOutcome::WaitingApproval { request, .. } => {
            format!("waiting for approval {}", request.id)
        }
        JobRunOutcome::Denied { reason, .. } => format!("denied ({reason})"),
    }
}

/// Long-polling loop fetching owner messages and inline button callbacks from Telegram.
pub async fn run_telegram_poll_loop(telegram: Arc<TelegramSurface>, ctx: Arc<DaemonContext>) {
    let mut offset: Option<i64> = None;
    let mut backoff = crate::systemd::Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
    loop {
        match telegram.poll_updates(offset, 25).await {
            Ok(updates) => {
                backoff.reset();
                for update in updates {
                    offset = Some(update.update_id.saturating_add(1));
                    let Some((cmd, callback_id)) = telegram.extract_owner_action(&update) else {
                        continue;
                    };
                    // Acknowledge inline button taps promptly so slow Tier 2 tools do not hit Telegram's ~10s TTL.
                    if let Some(cb_id) = callback_id
                        && let Err(err) = telegram
                            .answer_callback_query(&cb_id, Some("Processing..."))
                            .await
                    {
                        warn!(error = %err, "failed answering Telegram callback query");
                    }
                    let reply = ctx.handle_owner_command(cmd).await;
                    if !reply.is_empty() {
                        ctx.hub.notify_all("paw", &reply).await;
                    }
                }
            }
            Err(err) => {
                let wait = backoff.next_delay();
                warn!(
                    error = %err,
                    backoff_secs = wait.as_secs(),
                    "Telegram getUpdates polling error; backing off"
                );
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Execute one Discord poll step, advancing `cursor` only on valid snowflake IDs.
async fn poll_discord_once(
    discord: &DiscordSurface,
    ctx: &Arc<DaemonContext>,
    cursor: &mut Option<String>,
) -> Result<(), paw_channels::ChannelError> {
    let messages = discord.poll_messages(cursor.as_deref()).await?;
    for msg in messages {
        if paw_channels::discord::is_valid_snowflake(&msg.id) {
            *cursor = Some(msg.id.clone());
        } else {
            warn!("ignoring Discord message with malformed snowflake id");
            continue;
        }
        if discord.was_sent_by_self(&msg.id).await {
            continue;
        }
        let Some(cmd) = discord.extract_owner_command(&msg) else {
            continue;
        };
        let reply = ctx.handle_owner_command(cmd).await;
        if !reply.is_empty() {
            ctx.hub.notify_all("paw", &reply).await;
        }
    }
    Ok(())
}

/// Polling loop fetching verified owner commands from Discord without replaying startup history.
pub async fn run_discord_poll_loop(discord: Arc<DiscordSurface>, ctx: Arc<DaemonContext>) {
    let mut backoff = crate::systemd::Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
    let mut cursor = loop {
        match discord.seed_cursor().await {
            Ok(seeded) => {
                backoff.reset();
                break seeded;
            }
            Err(err) => {
                let wait = backoff.next_delay();
                warn!(
                    error = %err,
                    backoff_secs = wait.as_secs(),
                    "Discord cursor seed error; backing off"
                );
                tokio::time::sleep(wait).await;
            }
        }
    };

    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match poll_discord_once(&discord, &ctx, &mut cursor).await {
            Ok(()) => backoff.reset(),
            Err(err) => {
                let wait = backoff.next_delay();
                warn!(
                    error = %err,
                    backoff_secs = wait.as_secs(),
                    "Discord polling error; backing off"
                );
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Execute one Matrix `/sync` step, advancing `since` and dispatching verified owner commands.
async fn sync_matrix_once(
    matrix: &MatrixSurface,
    ctx: &Arc<DaemonContext>,
    since: &mut String,
    timeout_ms: u64,
) -> Result<(), paw_channels::ChannelError> {
    let batch = matrix.sync(since, timeout_ms).await?;
    *since = batch.next_batch;
    for event in batch.events {
        if matrix.was_sent_by_self(&event.event_id).await {
            continue;
        }
        let Some(cmd) = matrix.extract_owner_command(matrix.room_id(), &event) else {
            continue;
        };
        let reply = ctx.handle_owner_command(cmd).await;
        if !reply.is_empty() {
            ctx.hub.notify_all("paw", &reply).await;
        }
    }
    Ok(())
}

/// Long-polling Matrix `/sync` loop fetching verified owner commands without startup replay.
pub async fn run_matrix_sync_loop(matrix: Arc<MatrixSurface>, ctx: Arc<DaemonContext>) {
    let mut backoff = crate::systemd::Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
    let mut since = loop {
        match matrix.sync_initial_token().await {
            Ok(token) => {
                backoff.reset();
                break token;
            }
            Err(err) => {
                let wait = backoff.next_delay();
                warn!(
                    error = %err,
                    backoff_secs = wait.as_secs(),
                    "Matrix initial sync error; backing off"
                );
                tokio::time::sleep(wait).await;
            }
        }
    };

    loop {
        match sync_matrix_once(&matrix, &ctx, &mut since, 25_000).await {
            Ok(()) => backoff.reset(),
            Err(err) => {
                let wait = backoff.next_delay();
                warn!(
                    error = %err,
                    backoff_secs = wait.as_secs(),
                    "Matrix sync error; backing off"
                );
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Background cron ticker evaluating registered plugin schedules every 30 seconds.
pub async fn run_cron_loop(ctx: Arc<DaemonContext>) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    loop {
        interval.tick().await;
        let due = ctx.runtime.cron.lock().await.due_events(Utc::now());
        for event in due {
            if let Err(err) = ctx.runtime.bus.publish(event).await {
                warn!(error = %err, "failed publishing cron event");
            }
        }
    }
}

/// Event bus consumer routing cron briefings, nightly memory consolidation, and Slack events.
pub async fn run_event_loop(ctx: Arc<DaemonContext>) {
    let mut rx = ctx.runtime.bus.subscribe();
    loop {
        match rx.recv().await {
            Ok(event) => {
                if event.kind == paw_runtime::MEMORY_CONSOLIDATE_EVENT
                    || event.kind == "briefing.run"
                {
                    let c = Arc::clone(&ctx);
                    tokio::spawn(async move {
                        handle_bus_event(&c, &event).await;
                    });
                } else {
                    handle_bus_event(&ctx, &event).await;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(skipped, "daemon event loop lagged behind event bus");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_bus_event(ctx: &Arc<DaemonContext>, event: &paw_core::Event) {
    if event.kind == "briefing.run" {
        if event.trust == TrustLevel::ExternalUntrusted {
            warn!(
                source = %event.source,
                "ignoring untrusted briefing.run event"
            );
            return;
        }
        let digest = ctx.run_briefing_now(TrustLevel::SystemInternal).await;
        ctx.hub.notify_all("Briefing", &digest).await;
        return;
    }

    if event.kind == paw_runtime::MEMORY_CONSOLIDATE_EVENT {
        if event.trust == TrustLevel::ExternalUntrusted {
            warn!(
                source = %event.source,
                "ignoring untrusted memory.consolidate event"
            );
            return;
        }
        let lookback = event
            .payload
            .get("lookback_hours")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(24);
        match ctx.consolidate_memory(lookback).await {
            Ok(report) => {
                info!(
                    day = %report.day,
                    jobs = report.jobs_consolidated,
                    facts = report.facts_extracted,
                    "completed nightly memory consolidation"
                );
            }
            Err(err) => {
                warn!(error = %err, "nightly memory consolidation failed");
            }
        }
        return;
    }

    if event.source.starts_with("slack") {
        match ctx.builtins.triage_slack_event(event) {
            SlackEventAction::Ignore => {}
            SlackEventAction::Digest { summary } => {
                info!(summary = %summary, "recorded Slack digest item");
            }
            SlackEventAction::UrgentNotify {
                summary,
                deep_link,
                investigation_prompt,
            } => {
                ctx.hub
                    .notify_all("Urgent Slack Alert", &format!("{summary}\n{deep_link}"))
                    .await;
                if let Some(prompt) = investigation_prompt {
                    // Defense in depth: Slack-originated jobs are unconditionally ExternalUntrusted.
                    if let Err(err) = ctx
                        .submit_and_spawn_job(
                            &prompt,
                            Some("fast".into()),
                            TrustLevel::ExternalUntrusted,
                            ctx.builtins.slack_workspace(),
                        )
                        .await
                    {
                        warn!(error = %err, "failed spawning urgent Slack triage job");
                    }
                }
            }
            SlackEventAction::ActionableWork {
                summary,
                deep_link,
                investigation_prompt,
            } => {
                ctx.hub
                    .notify_all("Slack Triage", &format!("{summary}\n{deep_link}"))
                    .await;
                if let Err(err) = ctx
                    .submit_and_spawn_job(
                        &investigation_prompt,
                        Some("balanced".into()),
                        TrustLevel::ExternalUntrusted,
                        ctx.builtins.slack_workspace(),
                    )
                    .await
                {
                    warn!(error = %err, "failed spawning actionable Slack triage job");
                }
            }
        }
    }
}

/// Spawn Slack Socket Mode listener when configured, publishing `ExternalUntrusted` events onto the bus.
pub async fn run_slack_listener_loop(ctx: Arc<DaemonContext>) {
    if !ctx.builtins.has_slack_socket_mode() {
        return;
    }
    let bus = ctx.runtime.bus.clone();
    ctx.builtins
        .run_slack_socket_loop(move |event| {
            let bus_inner = bus.clone();
            async move {
                if let Err(err) = bus_inner.publish(event).await {
                    warn!(error = %err, "failed publishing Slack Socket Mode event");
                }
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use paw_channels::{ChannelError, UiSurface};
    use paw_core::{ApprovalRequest, PawConfig, PluginError, RiskTier, Tool, ToolSpec};
    use paw_llm::{BrainBackend, BrainError, BrainRequest, BrainResponse, UsageStats};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    struct RecordingSurface {
        events: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl UiSurface for RecordingSurface {
        fn name(&self) -> &'static str {
            "recording"
        }

        async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
            self.events
                .lock()
                .await
                .push(format!("notify:{title}:{body}"));
            Ok(())
        }

        async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError> {
            self.events.lock().await.push(format!(
                "job:{}:{}:{detail}",
                job.id,
                job.status.as_str()
            ));
            Ok(())
        }

        async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
            self.events
                .lock()
                .await
                .push(format!("approval:{}:{}", req.id, req.tool_name));
            Ok(())
        }

        async fn resolve_approval_card(
            &self,
            approval_id: Uuid,
            decision_label: &str,
        ) -> Result<(), ChannelError> {
            self.events
                .lock()
                .await
                .push(format!("resolved:{approval_id}:{decision_label}"));
            Ok(())
        }

        async fn send_typing(&self) -> Result<(), ChannelError> {
            self.events.lock().await.push("typing".into());
            Ok(())
        }
    }

    struct Tier2StubBrain {
        call: ProposedToolCall,
    }

    #[async_trait]
    impl BrainBackend for Tier2StubBrain {
        fn name(&self) -> &'static str {
            "stub"
        }

        async fn complete(&self, _req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            Ok(BrainResponse {
                backend_used: "stub".into(),
                text: String::new(),
                tool_calls: vec![self.call.clone()],
                usage: UsageStats::default(),
                cost_usd: 0.0,
                latency_ms: 1,
            })
        }
    }

    struct Tier2CountTool {
        runs: Arc<AtomicUsize>,
        should_fail: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Tool for Tier2CountTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slack.post_message".into(),
                description: "post".into(),
                input_schema: json!({}),
                risk_tier: RiskTier::Tier2ExternalEffect,
                supports_dry_run: false,
                required_node: None,
            }
        }

        async fn execute(&self, _args: Value) -> Result<String, PluginError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.should_fail.load(Ordering::SeqCst) {
                return Err(PluginError::Execution("remote Slack 500".into()));
            }
            Ok("sent".into())
        }
    }

    struct SingleToolPlugin {
        name: &'static str,
        tool: Arc<dyn Tool>,
    }

    impl paw_core::NativePlugin for SingleToolPlugin {
        fn descriptor(&self) -> paw_core::PluginDescriptor {
            paw_core::PluginDescriptor {
                name: self.name.into(),
                version: "0.1.0".into(),
                description: "test".into(),
                tools: vec![self.tool.spec()],
            }
        }

        fn tools(&self) -> Vec<Arc<dyn Tool>> {
            vec![Arc::clone(&self.tool)]
        }
    }

    fn build_tier2_context(
        runs: Arc<AtomicUsize>,
        should_fail: Arc<AtomicBool>,
    ) -> (Arc<DaemonContext>, Arc<Mutex<Vec<String>>>) {
        let mut runtime =
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let tool: Arc<dyn Tool> = Arc::new(Tier2CountTool { runs, should_fail });
        runtime
            .plugins
            .register_native(&SingleToolPlugin {
                name: "test_slack",
                tool,
            })
            .expect("register");

        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "stub".into(),
            Arc::new(Tier2StubBrain {
                call: ProposedToolCall {
                    id: "tc1".into(),
                    name: "slack.post_message".into(),
                    arguments: json!({"channel": "C1", "text": "hello"}),
                    target_paths: Vec::new(),
                },
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["stub".into()]);
        runtime.brain = Arc::new(paw_llm::BrainRouter::from_parts(profiles, backends));

        let events = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::new();
        hub.register(Arc::new(RecordingSurface {
            events: Arc::clone(&events),
        }));

        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(runtime),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });
        (ctx, events)
    }

    async fn create_and_drive_tainted_job(ctx: &DaemonContext, title: &str) -> (Uuid, Uuid) {
        let job = Job::new(title, TrustLevel::ExternalUntrusted);
        ctx.runtime
            .store
            .lock()
            .await
            .create_job(&job)
            .expect("create job");
        ctx.drive_job(job.id, "balanced", "reply to C1").await;
        let pending = ctx
            .runtime
            .store
            .lock()
            .await
            .list_pending_approvals()
            .expect("pending");
        assert_eq!(pending.len(), 1);
        (job.id, pending[0].id)
    }

    #[tokio::test]
    async fn owner_commands_drive_steering_approval_replay_rejection_and_tool_failure() {
        let runs = Arc::new(AtomicUsize::new(0));
        let should_fail = Arc::new(AtomicBool::new(false));
        let (ctx, events) = build_tier2_context(Arc::clone(&runs), Arc::clone(&should_fail));

        // 1) Approve happy path + replay idempotency.
        let job1 = Job::new("tainted slack task", TrustLevel::ExternalUntrusted);
        ctx.runtime
            .store
            .lock()
            .await
            .create_job(&job1)
            .expect("create job1");
        let steer_reply = ctx
            .handle_owner_command(OwnerCommand::Steer {
                job_id: job1.id,
                message: "keep reply short".into(),
            })
            .await;
        assert!(steer_reply.contains("Recorded steering note"));

        ctx.drive_job(job1.id, "balanced", "reply to C1").await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let approval1 = ctx
            .runtime
            .store
            .lock()
            .await
            .list_pending_approvals()
            .expect("pending")[0]
            .id;

        let approve_reply = ctx
            .handle_owner_command(OwnerCommand::Approve {
                approval_id: approval1,
            })
            .await;
        assert!(approve_reply.contains("approved"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Replaying the same approval must fail and NEVER execute the tool a second time.
        let replay_reply = ctx
            .handle_owner_command(OwnerCommand::Approve {
                approval_id: approval1,
            })
            .await;
        assert!(replay_reply.contains("approval error"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // 2) Rejection path: blocked tool must NEVER execute and job becomes Cancelled.
        let (job2_id, approval2) = create_and_drive_tainted_job(&ctx, "rejected slack task").await;
        let reject_reply = ctx
            .handle_owner_command(OwnerCommand::Reject {
                approval_id: approval2,
                reason: Some("not now".into()),
            })
            .await;
        assert!(reject_reply.contains("rejected"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let job2_after = ctx
            .runtime
            .store
            .lock()
            .await
            .get_job(job2_id)
            .expect("get job2")
            .expect("exists");
        assert_eq!(job2_after.status, JobStatus::Cancelled);

        // 3) Tool failure during resume_approval transitions job to Failed and broadcasts failure card.
        should_fail.store(true, Ordering::SeqCst);
        let (job3_id, approval3) = create_and_drive_tainted_job(&ctx, "failing slack task").await;
        let fail_reply = ctx
            .handle_owner_command(OwnerCommand::Approve {
                approval_id: approval3,
            })
            .await;
        assert!(fail_reply.contains("approval error"));
        let job3_after = ctx
            .runtime
            .store
            .lock()
            .await
            .get_job(job3_id)
            .expect("get job3")
            .expect("exists");
        assert_eq!(job3_after.status, JobStatus::Failed);
        assert!(
            events
                .lock()
                .await
                .iter()
                .any(|e| e.contains(&format!("job:{job3_id}:failed")))
        );
        assert!(
            events
                .lock()
                .await
                .iter()
                .any(|e| e == &format!("resolved:{approval1}:Approved"))
        );
        assert!(
            events
                .lock()
                .await
                .iter()
                .any(|e| e == &format!("resolved:{approval2}:Rejected (not now)"))
        );
    }

    struct FakeBriefTool {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for FakeBriefTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "briefing.fetch_digest".into(),
                description: "fetch".into(),
                input_schema: json!({}),
                risk_tier: RiskTier::Tier0ReadOnly,
                supports_dry_run: true,
                required_node: None,
            }
        }

        async fn execute(&self, _args: Value) -> Result<String, PluginError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"markdown": "ok", "items": []}).to_string())
        }
    }

    #[tokio::test]
    async fn brief_command_enforces_policy_budget_and_never_bypasses_policy_engine() {
        let mut cfg = PawConfig::default();
        cfg.policy.daily_budget_usd = 0.0;
        let mut rt = Runtime::new_in_memory(cfg, Redactor::default()).expect("rt");

        let runs = Arc::new(AtomicUsize::new(0));
        rt.plugins
            .register_native(&SingleToolPlugin {
                name: "briefing",
                tool: Arc::new(FakeBriefTool {
                    runs: Arc::clone(&runs),
                }),
            })
            .expect("register");

        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(rt),
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        // With daily_budget_usd = 0.0, PolicyEngine must deny briefing.fetch_digest without executing it.
        let reply = ctx.handle_owner_command(OwnerCommand::Brief).await;
        assert!(reply.contains("briefing denied"));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn attach_plugins_registers_zero_by_default_and_all_three_when_enabled() {
        let state_dir = std::env::temp_dir().join(format!("paw-attach-test-{}", Uuid::new_v4()));
        let hub = Arc::new(ChannelHub::new());
        let sink = Arc::new(ChannelHubProgressSink::new(Arc::clone(&hub)));

        let mut empty_rt =
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let empty_handles = empty_rt
            .attach_plugins(state_dir.clone(), Redactor::default(), sink.clone())
            .await
            .expect("attach zero plugins");
        assert_eq!(empty_rt.plugins.list().len(), 0);
        assert!(!empty_handles.has_briefing());
        assert!(!empty_handles.has_slack_socket_mode());

        #[cfg(feature = "builtin-plugins")]
        {
            let cfg_toml = r#"
[plugins]
enabled = ["briefing", "slack", "worktree-runner"]

[plugins.settings.slack]
owner_user_id = "U_OWNER"
watched_channels = ["C_ENG"]
workspace = "company"
"#;
            let cfg = PawConfig::parse_and_resolve(cfg_toml, |_| None).expect("parse cfg");
            let mut rt = Runtime::new_in_memory(cfg, Redactor::default()).expect("rt");
            let handles = rt
                .attach_plugins(state_dir.clone(), Redactor::default(), sink)
                .await
                .expect("attach 3 plugins");
            let names: Vec<&str> = rt.plugins.list().iter().map(|d| d.name.as_str()).collect();
            assert_eq!(names, vec!["briefing", "slack", "worktree-runner"]);
            assert!(handles.has_briefing());
            assert!(rt.plugins.get_tool("briefing.fetch_digest").is_some());
            assert!(rt.plugins.get_tool("slack.post_message").is_some());
            assert!(rt.plugins.get_tool("worktree.push_branch").is_some());

            // Verify Slack ExternalUntrusted event triage spawns a tainted job on urgent alert.
            let events_log = Arc::new(Mutex::new(Vec::new()));
            let mut test_hub = ChannelHub::new();
            test_hub.register(Arc::new(RecordingSurface {
                events: Arc::clone(&events_log),
            }));
            let ctx = Arc::new(DaemonContext {
                runtime: Arc::new(rt),
                hub: Arc::new(test_hub),
                builtins: Arc::new(handles),
                nodes: Arc::new(crate::nodes::NodeRegistry::new()),
                redactor: Redactor::default(),
            });

            let slack_ev = paw_core::Event::new(
                "slack.socket_mode",
                "slack.message",
                TrustLevel::ExternalUntrusted,
                json!({
                    "channel": "C_ENG",
                    "user": "U_DEV",
                    "text": "URGENT prod outage in billing",
                    "ts": "1700000123.000100",
                    "is_bot": false
                }),
            );
            handle_bus_event(&ctx, &slack_ev).await;

            let jobs = ctx.runtime.store.lock().await.list_jobs(10).expect("jobs");
            assert_eq!(jobs.len(), 1);
            assert!(jobs[0].tainted_by_external);
            assert_eq!(jobs[0].trust, TrustLevel::ExternalUntrusted);
            assert_eq!(jobs[0].workspace.as_deref(), Some("company"));
            assert!(
                events_log
                    .lock()
                    .await
                    .iter()
                    .any(|entry| entry.contains("Urgent Slack Alert"))
            );
        }

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn memory_consolidate_event_rejects_external_untrusted_and_runs_for_system_internal() {
        let tmp = std::env::temp_dir().join(format!("paw-bus-cons-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let mut cfg = PawConfig::default();
        cfg.daemon.state_dir = tmp.to_string_lossy().into_owned();
        let rt = Runtime::new_in_memory(cfg, Redactor::default()).expect("rt");
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(rt),
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        let untrusted = paw_core::Event::new(
            "slack.socket_mode",
            paw_runtime::MEMORY_CONSOLIDATE_EVENT,
            TrustLevel::ExternalUntrusted,
            json!({ "lookback_hours": 24 }),
        );
        handle_bus_event(&ctx, &untrusted).await;
        let facts_before = ctx
            .runtime
            .store
            .lock()
            .await
            .list_memory_facts(Some("episodic"))
            .expect("list before");
        assert_eq!(facts_before.len(), 0);

        let internal = paw_core::Event::new(
            "cron.memory",
            paw_runtime::MEMORY_CONSOLIDATE_EVENT,
            TrustLevel::SystemInternal,
            json!({ "lookback_hours": 24 }),
        );
        handle_bus_event(&ctx, &internal).await;
        let facts_after = ctx
            .runtime
            .store
            .lock()
            .await
            .list_memory_facts(Some("episodic"))
            .expect("list after");
        assert_eq!(facts_after.len(), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    async fn spawn_stub_channel_http(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            for body in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn discord_and_matrix_poll_steps_seed_filter_and_dispatch_owner_commands() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::new();
        hub.register(Arc::new(RecordingSurface {
            events: Arc::clone(&recorded),
        }));
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(
                Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt"),
            ),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        let (dc_base, dc_srv) = spawn_stub_channel_http(vec![
            r#"[{"id":"100","channel_id":"999","author":{"id":"111","bot":false},"content":"/brief"}]"#.into(),
            json!([
                {"id": "102", "channel_id": "999", "author": {"id": "111", "bot": false}, "content": "/jobs"},
                {"id": "bad-id", "channel_id": "999", "author": {"id": "111", "bot": false}, "content": "/brief"},
                {"id": "101", "channel_id": "999", "author": {"id": "222", "bot": false}, "content": "/jobs"}
            ])
            .to_string(),
        ])
        .await;
        let dc = DiscordSurface::new("tok", "111", "999", dc_base, Redactor::default());
        let mut cursor = dc.seed_cursor().await.expect("seed");
        assert_eq!(cursor.as_deref(), Some("100"));
        assert!(recorded.lock().await.is_empty());
        poll_discord_once(&dc, &ctx, &mut cursor)
            .await
            .expect("poll");
        assert_eq!(cursor.as_deref(), Some("102"));
        assert_eq!(recorded.lock().await.len(), 1);
        assert!(recorded.lock().await[0].contains("No jobs recorded."));

        let (mx_base, mx_srv) = spawn_stub_channel_http(vec![
            r#"{"next_batch":"s1"}"#.into(),
            json!({
                "next_batch": "s2",
                "rooms": { "join": { "!paw:ex": { "timeline": { "events": [
                    {"event_id": "$e1", "type": "m.room.message", "sender": "@owner:ex", "content": {"msgtype": "m.notice", "body": "/jobs"}},
                    {"event_id": "$e2", "type": "m.room.message", "sender": "@stranger:ex", "content": {"msgtype": "m.text", "body": "/jobs"}},
                    {"event_id": "$e3", "type": "m.room.message", "sender": "@owner:ex", "content": {"msgtype": "m.text", "body": "/jobs"}}
                ]}}}}
            })
            .to_string(),
        ])
        .await;
        let mx = MatrixSurface::new(
            mx_base,
            "syt_tok",
            "@owner:ex",
            "!paw:ex",
            Redactor::default(),
        );
        let mut since = mx.sync_initial_token().await.expect("init sync");
        assert_eq!(since, "s1");
        sync_matrix_once(&mx, &ctx, &mut since, 100)
            .await
            .expect("sync once");
        assert_eq!(since, "s2");
        assert_eq!(recorded.lock().await.len(), 2);
        assert!(recorded.lock().await[1].contains("No jobs recorded."));

        // Untrusted `briefing.run` bus events (e.g. from a compromised remote node) must be ignored.
        let untrusted_brief = paw_core::Event::new(
            "node.desktop.spoof",
            "briefing.run",
            TrustLevel::ExternalUntrusted,
            json!({}),
        );
        handle_bus_event(&ctx, &untrusted_brief).await;
        assert_eq!(recorded.lock().await.len(), 2);

        dc_srv.abort();
        mx_srv.abort();
    }

    struct LongTextStubBrain {
        reply: String,
    }

    #[async_trait]
    impl BrainBackend for LongTextStubBrain {
        fn name(&self) -> &'static str {
            "long_stub"
        }

        async fn complete(&self, _req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            Ok(BrainResponse {
                backend_used: "long_stub".into(),
                text: self.reply.clone(),
                tool_calls: Vec::new(),
                usage: UsageStats::default(),
                cost_usd: 0.0,
                latency_ms: 1,
            })
        }
    }

    struct NamedSurface(&'static str);

    #[async_trait]
    impl UiSurface for NamedSurface {
        fn name(&self) -> &'static str {
            self.0
        }

        async fn send_notification(&self, _title: &str, _body: &str) -> Result<(), ChannelError> {
            Ok(())
        }

        async fn upsert_job_card(&self, _job: &Job, _detail: &str) -> Result<(), ChannelError> {
            Ok(())
        }

        async fn send_approval_card(&self, _req: &ApprovalRequest) -> Result<(), ChannelError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn completed_job_delivers_full_reply_and_prompt_omits_duplicate_queued_reply() {
        let mut runtime =
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let long_reply = format!(
            "Summary section: {} -- END_MARKER_260_CHARS",
            "detailed analysis ".repeat(14)
        );
        assert!(long_reply.len() > 250);

        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "long_stub".into(),
            Arc::new(LongTextStubBrain {
                reply: long_reply.clone(),
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["long_stub".into()]);
        runtime.brain = Arc::new(paw_llm::BrainRouter::from_parts(profiles, backends));

        let events = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::new();
        hub.register(Arc::new(RecordingSurface {
            events: Arc::clone(&events),
        }));
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(runtime),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        let prompt_reply = ctx
            .handle_owner_command(OwnerCommand::Prompt {
                text: "explain architecture".into(),
            })
            .await;
        assert!(
            prompt_reply.is_empty(),
            "prompt command should not emit duplicate queued text: {prompt_reply}"
        );

        let job = Job::new("long reply job", TrustLevel::OwnerDirect);
        ctx.runtime
            .store
            .lock()
            .await
            .create_job(&job)
            .expect("create job");
        ctx.drive_job(job.id, "balanced", "give full answer").await;

        let captured = events.lock().await;
        let full_notification = captured
            .iter()
            .find(|e| e.starts_with("notify::"))
            .expect("expected full reply notification");
        assert!(
            full_notification.contains("END_MARKER_260_CHARS"),
            "full reply was truncated: {full_notification}"
        );
        assert!(full_notification.contains(&long_reply));
    }

    #[tokio::test]
    async fn status_formats_lists_cleanly_without_rust_debug_syntax() {
        let mut runtime =
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let empty_ctx = Arc::new(DaemonContext {
            runtime: Arc::new(
                Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt"),
            ),
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });
        let empty_status = empty_ctx
            .handle_owner_command(OwnerCommand::Status { job_id: None })
            .await;
        assert!(empty_status.contains("Surfaces: none"));
        assert!(empty_status.contains("Plugins: none"));
        assert!(!empty_status.contains('['));
        assert!(!empty_status.contains('"'));

        let tool: Arc<dyn Tool> = Arc::new(FakeBriefTool {
            runs: Arc::new(AtomicUsize::new(0)),
        });
        runtime
            .plugins
            .register_native(&SingleToolPlugin {
                name: "briefing",
                tool,
            })
            .expect("register");
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["stub".into()]);
        profiles.insert("fast".into(), vec!["stub".into()]);
        runtime.brain = Arc::new(paw_llm::BrainRouter::from_parts(profiles, BTreeMap::new()));

        let mut hub = ChannelHub::new();
        hub.register(Arc::new(NamedSurface("telegram")));
        hub.register(Arc::new(NamedSurface("gateway")));
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(runtime),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        let status = ctx
            .handle_owner_command(OwnerCommand::Status { job_id: None })
            .await;
        assert!(status.contains("Surfaces: telegram, gateway"), "{status}");
        assert!(status.contains("Plugins: briefing"), "{status}");
        assert!(status.contains("Profiles: balanced, fast"), "{status}");
        assert!(!status.contains('['), "{status}");
        assert!(!status.contains('"'), "{status}");
    }

    #[tokio::test]
    async fn prompt_dispatch_broadcasts_typing_indicator() {
        let mut runtime =
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "stub".into(),
            Arc::new(LongTextStubBrain {
                reply: "hello back".into(),
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["stub".into()]);
        runtime.brain = Arc::new(paw_llm::BrainRouter::from_parts(profiles, backends));

        let events = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::new();
        hub.register(Arc::new(RecordingSurface {
            events: Arc::clone(&events),
        }));
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(runtime),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });

        let reply = ctx
            .handle_owner_command(OwnerCommand::Prompt {
                text: "check system".into(),
            })
            .await;
        assert_eq!(reply, "");

        let captured = events.lock().await;
        assert!(
            captured.iter().any(|e| e == "typing"),
            "expected typing indicator event on prompt dispatch, got {captured:?}"
        );
    }

    struct StreamingDaemonStubBrain {
        chunks: Vec<String>,
    }

    #[async_trait]
    impl BrainBackend for StreamingDaemonStubBrain {
        fn name(&self) -> &'static str {
            "stream_stub"
        }

        async fn complete(&self, _req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            self.complete_streaming(_req, None).await
        }

        async fn complete_streaming(
            &self,
            _req: &BrainRequest,
            on_chunk: Option<paw_llm::StreamCallback>,
        ) -> Result<BrainResponse, BrainError> {
            if let Some(cb) = &on_chunk {
                for chunk in &self.chunks {
                    cb(chunk);
                }
            }
            Ok(BrainResponse {
                backend_used: "stream_stub".into(),
                text: self.chunks.concat(),
                tool_calls: Vec::new(),
                usage: UsageStats::default(),
                cost_usd: 0.0,
                latency_ms: 2,
            })
        }
    }

    #[tokio::test]
    async fn drive_job_streams_redacted_preview_chunks_to_job_card() {
        let secret = "super-secret-stream-token";
        let redactor = Redactor::new([secret.to_owned()]);
        let mut runtime =
            Runtime::new_in_memory(PawConfig::default(), redactor.clone()).expect("rt");
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "stream_stub".into(),
            Arc::new(StreamingDaemonStubBrain {
                chunks: vec![
                    format!("Analyzing token={secret} now...\n"),
                    "Second line within throttle window.\n".into(),
                ],
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["stream_stub".into()]);
        runtime.brain = Arc::new(paw_llm::BrainRouter::from_parts(profiles, backends));

        let events = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::with_redactor(redactor.clone());
        hub.register(Arc::new(RecordingSurface {
            events: Arc::clone(&events),
        }));
        let ctx = Arc::new(DaemonContext {
            runtime: Arc::new(runtime),
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor,
        });

        let job = Job::new("streaming preview test", TrustLevel::OwnerDirect);
        ctx.runtime
            .store
            .lock()
            .await
            .create_job(&job)
            .expect("create job");
        ctx.drive_job(job.id, "balanced", "analyze").await;

        let captured = events.lock().await;
        let running_cards: Vec<&String> = captured
            .iter()
            .filter(|e| e.starts_with(&format!("job:{}:running:", job.id)))
            .collect();
        assert_eq!(
            running_cards.len(),
            1,
            "expected throttled running card update, got {captured:?}"
        );
        assert!(running_cards[0].contains("Analyzing token=[REDACTED] now..."));
        assert!(!running_cards[0].contains(secret));

        let running_pos = captured
            .iter()
            .position(|e| e.starts_with(&format!("job:{}:running:", job.id)))
            .expect("running card");
        let completed_pos = captured
            .iter()
            .position(|e| e.starts_with(&format!("job:{}:completed:", job.id)))
            .expect("completed card");
        assert!(
            running_pos < completed_pos,
            "streaming preview card must arrive before final completed card: {captured:?}"
        );
    }

    #[test]
    fn stream_preview_state_skips_unchanged_truncated_preview_after_interval() {
        let mut state = StreamPreviewState {
            accumulated: String::new(),
            last_emit: None,
            last_sent_preview: None,
        };
        let redactor = Redactor::default();
        let t0 = Instant::now();
        let long_chunk = "a".repeat(MAX_STREAM_PREVIEW_CHARS + 50);

        let first = state
            .push_chunk(&long_chunk, t0, &redactor)
            .expect("initial long chunk should emit preview");
        state.record_emitted(t0, first);

        let t1 = t0 + STREAM_CARD_UPDATE_INTERVAL + Duration::from_secs(1);
        let second = state.push_chunk("more trailing output", t1, &redactor);
        assert!(
            second.is_none(),
            "unchanged truncated preview must not re-emit and trigger Telegram edit-unchanged spam"
        );
    }
}
