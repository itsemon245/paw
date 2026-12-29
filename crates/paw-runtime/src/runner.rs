use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use paw_core::{
    ApprovalGrant, ApprovalRequest, AuditRecord, Job, JobStatus, JobStep, Tool, ToolSpec,
};
use paw_llm::{
    BrainError, BrainRequest, BrainResponse, BrainRouter, ChatMessage, ProposedToolCall,
    StreamCallback,
};
use paw_policy::{AuthorizationContext, BudgetSnapshot, PolicyDecision, PolicyEngine};
use paw_store::{Store, StoreError};
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::{info, warn};
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum JobRunnerError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("brain error: {0}")]
    Brain(#[from] BrainError),
    #[error("tool `{tool}` failed: {detail}")]
    ToolFailed { tool: String, detail: String },
    #[error("job `{0}` not found")]
    JobNotFound(Uuid),
    #[error("approval `{0}` has no persisted pending tool call")]
    MissingPendingCall(Uuid),
    #[error("failed encoding or decoding pending tool call for `{approval_id}`: {detail}")]
    InvalidPendingCall { approval_id: Uuid, detail: String },
}

const ASSISTANT_REPLY_STEP: &str = "assistant.reply";

/// Outcome of driving a durable job through the policy-gated tool loop.
#[derive(Debug, Clone)]
pub enum JobRunOutcome {
    Completed {
        job: Job,
        final_text: String,
    },
    WaitingApproval {
        job: Job,
        request: ApprovalRequest,
        pending_call: ProposedToolCall,
    },
    Denied {
        job: Job,
        reason: String,
    },
}

/// Durable, policy-gated job executor coordinating `Store`, `PolicyEngine`, `BrainRouter`, and tools.
pub struct JobRunner {
    store: Arc<Mutex<Store>>,
    policy: Arc<PolicyEngine>,
    brain: Arc<BrainRouter>,
    tools: BTreeMap<String, Arc<dyn Tool>>,
    max_loop_turns: usize,
}

impl JobRunner {
    pub fn new(
        store: Arc<Mutex<Store>>,
        policy: Arc<PolicyEngine>,
        brain: Arc<BrainRouter>,
    ) -> Self {
        Self {
            store,
            policy,
            brain,
            tools: BTreeMap::new(),
            max_loop_turns: 8,
        }
    }

    pub fn register_tool(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.tools.insert(name, tool);
    }

    pub fn register_tools(&mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) {
        for tool in tools {
            self.register_tool(tool);
        }
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|h| h.spec()).collect()
    }

    /// Execute a single registered tool directly through `PolicyEngine::authorize`, budget checks,
    /// and `audit_log` (used for deterministic local workflows such as `/brief` and cron triggers).
    pub async fn run_direct_tool(
        &self,
        job: &mut Job,
        call: &ProposedToolCall,
        now: DateTime<Utc>,
    ) -> Result<JobRunOutcome, JobRunnerError> {
        match self
            .execute_policy_gated_call(job, call, None, 0.0, now)
            .await?
        {
            CallStepResult::Executed(output) => Ok(JobRunOutcome::Completed {
                job: job.clone(),
                final_text: output,
            }),
            CallStepResult::PausedForApproval(request) => Ok(JobRunOutcome::WaitingApproval {
                job: job.clone(),
                request,
                pending_call: call.clone(),
            }),
            CallStepResult::Denied(reason) => Ok(JobRunOutcome::Denied {
                job: job.clone(),
                reason,
            }),
        }
    }

    /// Execute a newly created or queued job until completion, approval pause, or denial.
    pub async fn run_job(
        &self,
        job_id: Uuid,
        profile: &str,
        initial_prompt: &str,
        now: DateTime<Utc>,
    ) -> Result<JobRunOutcome, JobRunnerError> {
        self.run_job_with_stream(job_id, profile, initial_prompt, now, None)
            .await
    }

    /// Execute a job while optionally forwarding incremental brain output chunks to `on_chunk`.
    pub async fn run_job_with_stream(
        &self,
        job_id: Uuid,
        profile: &str,
        initial_prompt: &str,
        now: DateTime<Utc>,
        on_chunk: Option<StreamCallback>,
    ) -> Result<JobRunOutcome, JobRunnerError> {
        let (mut job, steering_notes) = {
            let store = self.store.lock().await;
            let loaded = store
                .get_job(job_id)?
                .ok_or(JobRunnerError::JobNotFound(job_id))?;
            let notes = store.list_job_steering(job_id)?;
            store.update_job_status(job_id, JobStatus::Running, now)?;
            (
                Job {
                    status: JobStatus::Running,
                    updated_at: now,
                    ..loaded
                },
                notes,
            )
        };

        let mut messages = vec![ChatMessage::user(initial_prompt)];
        for note in steering_notes {
            messages.push(ChatMessage::user(format!("[owner steering]\n{note}")));
        }
        let tool_specs = self.tool_specs();

        for _ in 0..self.max_loop_turns {
            if self.is_job_cancelled(&mut job).await? {
                return Ok(JobRunOutcome::Denied {
                    job,
                    reason: "job was cancelled".into(),
                });
            }

            let response = self
                .brain
                .complete_streaming(
                    &BrainRequest {
                        profile: profile.to_owned(),
                        system_prompt: None,
                        messages: messages.clone(),
                        tools: tool_specs.clone(),
                        working_dir: None,
                        timeout_override: None,
                    },
                    on_chunk.clone(),
                )
                .await?;

            if response.tool_calls.is_empty() {
                if !self
                    .finalize_job_with_reply(&mut job, profile, &response, now)
                    .await?
                {
                    return Ok(JobRunOutcome::Denied {
                        job,
                        reason: "job was cancelled".into(),
                    });
                }
                info!(job_id = %job.id, backend = %response.backend_used, "job completed");
                return Ok(JobRunOutcome::Completed {
                    job,
                    final_text: response.text,
                });
            }

            for call in response.tool_calls {
                if self.is_job_cancelled(&mut job).await? {
                    return Ok(JobRunOutcome::Denied {
                        job,
                        reason: "job was cancelled".into(),
                    });
                }
                match self
                    .execute_policy_gated_call(&mut job, &call, None, response.cost_usd, now)
                    .await?
                {
                    CallStepResult::Executed(output) => {
                        messages.push(ChatMessage::tool_result(call.id, output));
                    }
                    CallStepResult::PausedForApproval(req) => {
                        return Ok(JobRunOutcome::WaitingApproval {
                            job,
                            request: req,
                            pending_call: call,
                        });
                    }
                    CallStepResult::Denied(reason) => {
                        return Ok(JobRunOutcome::Denied { job, reason });
                    }
                }
            }
        }

        if !self
            .finalize_job_status(&mut job, JobStatus::Failed, now)
            .await?
        {
            return Ok(JobRunOutcome::Denied {
                job,
                reason: "job was cancelled".into(),
            });
        }
        Ok(JobRunOutcome::Denied {
            job,
            reason: "job exceeded maximum reasoning loop turns".into(),
        })
    }

    async fn is_job_cancelled(&self, job: &mut Job) -> Result<bool, JobRunnerError> {
        let store = self.store.lock().await;
        if store
            .get_job(job.id)?
            .is_some_and(|current| current.status == JobStatus::Cancelled)
        {
            job.status = JobStatus::Cancelled;
            return Ok(true);
        }
        Ok(false)
    }

    /// Persist a non-empty final assistant reply (redacted by `Store`) and mark `job` `Completed`,
    /// unless it was concurrently marked `Cancelled`.
    async fn finalize_job_with_reply(
        &self,
        job: &mut Job,
        profile: &str,
        response: &BrainResponse,
        now: DateTime<Utc>,
    ) -> Result<bool, JobRunnerError> {
        let mut store = self.store.lock().await;
        if store
            .get_job(job.id)?
            .is_some_and(|current| current.status == JobStatus::Cancelled)
        {
            job.status = JobStatus::Cancelled;
            return Ok(false);
        }
        if !response.text.trim().is_empty() {
            let next_step = job.step_count.saturating_add(1);
            let args_json = serde_json::json!({
                "backend": response.backend_used,
                "profile": profile,
            })
            .to_string();
            let step = JobStep {
                id: Uuid::new_v4(),
                job_id: job.id,
                step_index: next_step,
                tool_name: ASSISTANT_REPLY_STEP.into(),
                args_json,
                output_summary: response.text.clone(),
                cost_usd: response.cost_usd,
                latency_ms: response.latency_ms,
                created_at: now,
            };
            store.append_job_step(&step)?;
            job.step_count = next_step;
        }
        store.update_job_status(job.id, JobStatus::Completed, now)?;
        job.status = JobStatus::Completed;
        job.updated_at = now;
        Ok(true)
    }

    /// Transition `job` to `target` unless it was concurrently marked `Cancelled`.
    async fn finalize_job_status(
        &self,
        job: &mut Job,
        target: JobStatus,
        now: DateTime<Utc>,
    ) -> Result<bool, JobRunnerError> {
        let store = self.store.lock().await;
        if store
            .get_job(job.id)?
            .is_some_and(|current| current.status == JobStatus::Cancelled)
        {
            job.status = JobStatus::Cancelled;
            return Ok(false);
        }
        store.update_job_status(job.id, target, now)?;
        job.status = target;
        Ok(true)
    }

    /// Load a persisted pending tool call for `approval_id` and resume execution through `PolicyEngine`.
    pub async fn resume_approval(
        &self,
        approval_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<JobRunOutcome, JobRunnerError> {
        let (job_id, call_json) = {
            let store = self.store.lock().await;
            let grant = store
                .get_approval(approval_id)?
                .ok_or(StoreError::ApprovalNotFound(approval_id))?;
            let raw_call = store
                .get_approval_call_json(approval_id)?
                .ok_or(JobRunnerError::MissingPendingCall(approval_id))?;
            (grant.job_id, raw_call)
        };

        let call: ProposedToolCall =
            serde_json::from_str(&call_json).map_err(|err| JobRunnerError::InvalidPendingCall {
                approval_id,
                detail: err.to_string(),
            })?;
        self.execute_approved_call(job_id, approval_id, &call, now)
            .await
    }

    /// Resume a `WaitingApproval` job after the owner approved `approval_id`, verifying the
    /// grant via `PolicyEngine`, consuming it atomically, and executing the exact approved call.
    pub async fn execute_approved_call(
        &self,
        job_id: Uuid,
        approval_id: Uuid,
        call: &ProposedToolCall,
        now: DateTime<Utc>,
    ) -> Result<JobRunOutcome, JobRunnerError> {
        let (mut job, grant) = {
            let store = self.store.lock().await;
            let loaded_job = store
                .get_job(job_id)?
                .ok_or(JobRunnerError::JobNotFound(job_id))?;
            let loaded_grant = store
                .get_approval(approval_id)?
                .ok_or(StoreError::ApprovalNotFound(approval_id))?;
            (loaded_job, loaded_grant)
        };

        if job.status == JobStatus::Cancelled {
            return Ok(JobRunOutcome::Denied {
                job,
                reason: "job was cancelled".into(),
            });
        }

        match self
            .execute_policy_gated_call(&mut job, call, Some(&grant), 0.0, now)
            .await?
        {
            CallStepResult::Executed(output) => {
                if !self
                    .finalize_job_status(&mut job, JobStatus::Completed, now)
                    .await?
                {
                    return Ok(JobRunOutcome::Denied {
                        job,
                        reason: "job was cancelled".into(),
                    });
                }
                Ok(JobRunOutcome::Completed {
                    job,
                    final_text: output,
                })
            }
            CallStepResult::PausedForApproval(req) => Ok(JobRunOutcome::WaitingApproval {
                job,
                request: req,
                pending_call: call.clone(),
            }),
            CallStepResult::Denied(reason) => Ok(JobRunOutcome::Denied { job, reason }),
        }
    }

    async fn execute_policy_gated_call(
        &self,
        job: &mut Job,
        call: &ProposedToolCall,
        grant: Option<&ApprovalGrant>,
        cost_usd: f64,
        now: DateTime<Utc>,
    ) -> Result<CallStepResult, JobRunnerError> {
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(JobRunnerError::ToolFailed {
                tool: call.name.clone(),
                detail: "tool not registered".into(),
            });
        };
        let spec = tool.spec();

        let daily_spend_usd = {
            let store = self.store.lock().await;
            store.spend_since(now - Duration::hours(24))?
        };
        let decision = self.policy.authorize(&AuthorizationContext {
            job,
            tool: &spec,
            args: &call.arguments,
            target_paths: &call.target_paths,
            budget: BudgetSnapshot {
                job_steps_taken: job.step_count,
                daily_spend_usd,
            },
            approval: grant,
            now,
        });

        match decision {
            PolicyDecision::Allow => {
                self.record_audit(Some(job.id), &spec, "allow", "authorized by policy", now)
                    .await?;
                let output = self
                    .invoke_and_record_step(job, tool.as_ref(), call, cost_usd, now)
                    .await?;
                Ok(CallStepResult::Executed(output))
            }
            PolicyDecision::AllowWithApproval { approval_id } => {
                {
                    let mut store = self.store.lock().await;
                    store.consume_approval(approval_id, now)?;
                    store.update_job_status(job.id, JobStatus::Running, now)?;
                }
                job.status = JobStatus::Running;
                self.record_audit(
                    Some(job.id),
                    &spec,
                    "allow_with_approval",
                    &format!("consumed owner approval {approval_id}"),
                    now,
                )
                .await?;
                let output = self
                    .invoke_and_record_step(job, tool.as_ref(), call, cost_usd, now)
                    .await?;
                Ok(CallStepResult::Executed(output))
            }
            PolicyDecision::RequireApproval(req) => {
                let call_json = serde_json::to_string(call).map_err(|err| {
                    JobRunnerError::InvalidPendingCall {
                        approval_id: req.id,
                        detail: err.to_string(),
                    }
                })?;
                {
                    let store = self.store.lock().await;
                    store.create_approval_with_call(&req, &call_json, now)?;
                    store.update_job_status(job.id, JobStatus::WaitingApproval, now)?;
                }
                job.status = JobStatus::WaitingApproval;
                self.record_audit(Some(job.id), &spec, "require_approval", &req.summary, now)
                    .await?;
                info!(job_id = %job.id, approval_id = %req.id, tool = %spec.name, "job paused awaiting owner approval");
                Ok(CallStepResult::PausedForApproval(req))
            }
            PolicyDecision::Deny { code, reason } => {
                {
                    let store = self.store.lock().await;
                    store.update_job_status(job.id, JobStatus::Failed, now)?;
                }
                job.status = JobStatus::Failed;
                self.record_audit(
                    Some(job.id),
                    &spec,
                    "deny",
                    &format!("{code:?}: {reason}"),
                    now,
                )
                .await?;
                warn!(job_id = %job.id, tool = %spec.name, code = ?code, "policy denied tool execution");
                Ok(CallStepResult::Denied(reason))
            }
        }
    }

    async fn invoke_and_record_step(
        &self,
        job: &mut Job,
        tool: &dyn Tool,
        call: &ProposedToolCall,
        cost_usd: f64,
        now: DateTime<Utc>,
    ) -> Result<String, JobRunnerError> {
        let started = Instant::now();
        let output = match tool.execute(call.arguments.clone()).await {
            Ok(out) => out,
            Err(err) => {
                let store = self.store.lock().await;
                if let Err(db_err) = store.update_job_status(job.id, JobStatus::Failed, now) {
                    warn!(job_id = %job.id, error = %db_err, "failed transitioning job to Failed after tool error");
                }
                job.status = JobStatus::Failed;
                return Err(JobRunnerError::ToolFailed {
                    tool: call.name.clone(),
                    detail: err.to_string(),
                });
            }
        };
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let next_step = job.step_count.saturating_add(1);
        let step = JobStep {
            id: Uuid::new_v4(),
            job_id: job.id,
            step_index: next_step,
            tool_name: call.name.clone(),
            args_json: serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into()),
            output_summary: output.clone(),
            cost_usd,
            latency_ms,
            created_at: now,
        };
        {
            let mut store = self.store.lock().await;
            store.append_job_step(&step)?;
        }
        job.step_count = next_step;
        Ok(output)
    }

    async fn record_audit(
        &self,
        job_id: Option<Uuid>,
        spec: &ToolSpec,
        decision: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let store = self.store.lock().await;
        store.record_audit(&AuditRecord {
            id: Uuid::new_v4(),
            job_id,
            tool_name: spec.name.clone(),
            risk_tier: spec.risk_tier,
            decision: decision.to_owned(),
            reason: reason.to_owned(),
            created_at: now,
        })
    }
}

enum CallStepResult {
    Executed(String),
    PausedForApproval(ApprovalRequest),
    Denied(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use paw_core::{ApprovalDecision, PluginError, Redactor, RiskTier, TrustLevel};
    use paw_llm::{BrainBackend, UsageStats};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SequenceBrain {
        calls: AtomicUsize,
        first_call: ProposedToolCall,
    }

    #[async_trait]
    impl BrainBackend for SequenceBrain {
        fn name(&self) -> &'static str {
            "stub"
        }

        async fn complete(&self, _req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(BrainResponse {
                    backend_used: "stub".into(),
                    text: String::new(),
                    tool_calls: vec![self.first_call.clone()],
                    usage: UsageStats::default(),
                    cost_usd: 0.01,
                    latency_ms: 5,
                })
            } else {
                Ok(BrainResponse {
                    backend_used: "stub".into(),
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    usage: UsageStats::default(),
                    cost_usd: 0.0,
                    latency_ms: 3,
                })
            }
        }
    }

    struct CountingTool {
        spec: ToolSpec,
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        async fn execute(&self, _args: Value) -> Result<String, PluginError> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok("posted".into())
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .expect("dt")
            .with_timezone(&Utc)
    }

    #[tokio::test]
    async fn tainted_tier2_tool_pauses_without_executing_then_runs_once_after_owner_approval() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("store"),
        ));
        let policy = Arc::new(PolicyEngine::default());
        let executions = Arc::new(AtomicUsize::new(0));
        let proposed = ProposedToolCall {
            id: "c1".into(),
            name: "slack.post_message".into(),
            arguments: json!({"channel": "#eng", "text": "staging is green"}),
            target_paths: Vec::new(),
        };

        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "stub".into(),
            Arc::new(SequenceBrain {
                calls: AtomicUsize::new(0),
                first_call: proposed.clone(),
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("fast".into(), vec!["stub".into()]);
        let brain = Arc::new(BrainRouter::from_parts(profiles, backends));

        let mut runner = JobRunner::new(Arc::clone(&store), policy, brain);
        runner.register_tool(Arc::new(CountingTool {
            spec: ToolSpec {
                name: "slack.post_message".into(),
                description: "post to slack".into(),
                input_schema: json!({}),
                risk_tier: RiskTier::Tier2ExternalEffect,
                supports_dry_run: false,
                required_node: None,
            },
            executions: Arc::clone(&executions),
        }));

        let now = fixed_now();
        let job = Job::new("slack reply", TrustLevel::ExternalUntrusted);
        store.lock().await.create_job(&job).expect("create job");

        let outcome = runner
            .run_job(job.id, "fast", "reply to #eng", now)
            .await
            .expect("run job");

        let (approval_id, pending_call) = match outcome {
            JobRunOutcome::WaitingApproval {
                job: paused_job,
                request,
                pending_call,
            } => {
                assert_eq!(paused_job.status, JobStatus::WaitingApproval);
                (request.id, pending_call)
            }
            other => panic!("expected WaitingApproval, got {other:?}"),
        };
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        store
            .lock()
            .await
            .decide_approval(
                approval_id,
                &ApprovalDecision::Approved,
                TrustLevel::OwnerDirect,
                false,
                now + Duration::seconds(10),
            )
            .expect("owner approves");

        let resumed = runner
            .execute_approved_call(
                job.id,
                approval_id,
                &pending_call,
                now + Duration::seconds(15),
            )
            .await
            .expect("resume");
        assert!(matches!(resumed, JobRunOutcome::Completed { .. }));
        assert_eq!(executions.load(Ordering::SeqCst), 1);

        // Replaying the same consumed approval must fail and never execute the tool a second time.
        let replay = runner
            .execute_approved_call(
                job.id,
                approval_id,
                &pending_call,
                now + Duration::seconds(20),
            )
            .await
            .expect("replay evaluated");
        assert!(matches!(replay, JobRunOutcome::Denied { .. }));
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_job_does_not_execute_approved_call_or_overwrite_status() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("store"),
        ));
        let policy = Arc::new(PolicyEngine::default());
        let proposed = ProposedToolCall {
            id: "c1".into(),
            name: "slack.post_message".into(),
            arguments: json!({"channel": "#eng", "text": "hello"}),
            target_paths: Vec::new(),
        };
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "stub".into(),
            Arc::new(SequenceBrain {
                calls: AtomicUsize::new(0),
                first_call: proposed,
            }),
        );
        let mut profiles = BTreeMap::new();
        profiles.insert("fast".into(), vec!["stub".into()]);
        let brain = Arc::new(BrainRouter::from_parts(profiles, backends));

        let executions = Arc::new(AtomicUsize::new(0));
        let mut runner = JobRunner::new(Arc::clone(&store), policy, brain);
        runner.register_tool(Arc::new(CountingTool {
            spec: ToolSpec {
                name: "slack.post_message".into(),
                description: "post to slack".into(),
                input_schema: json!({}),
                risk_tier: RiskTier::Tier2ExternalEffect,
                supports_dry_run: false,
                required_node: None,
            },
            executions: Arc::clone(&executions),
        }));

        let now = fixed_now();
        let job = Job::new("cancel me", TrustLevel::ExternalUntrusted);
        store.lock().await.create_job(&job).expect("create job");
        let outcome = runner
            .run_job(job.id, "fast", "post", now)
            .await
            .expect("run");
        let (approval_id, pending_call) = match outcome {
            JobRunOutcome::WaitingApproval {
                request,
                pending_call,
                ..
            } => (request.id, pending_call),
            other => panic!("expected WaitingApproval, got {other:?}"),
        };

        store
            .lock()
            .await
            .decide_approval(
                approval_id,
                &ApprovalDecision::Approved,
                TrustLevel::OwnerDirect,
                false,
                now + Duration::seconds(5),
            )
            .expect("approve");
        store
            .lock()
            .await
            .update_job_status(job.id, JobStatus::Cancelled, now + Duration::seconds(6))
            .expect("cancel");

        let resumed = runner
            .execute_approved_call(
                job.id,
                approval_id,
                &pending_call,
                now + Duration::seconds(7),
            )
            .await
            .expect("resumed");
        assert!(matches!(
            resumed,
            JobRunOutcome::Denied { ref job, .. } if job.status == JobStatus::Cancelled
        ));
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        let reloaded = store
            .lock()
            .await
            .get_job(job.id)
            .expect("get")
            .expect("exists");
        assert_eq!(reloaded.status, JobStatus::Cancelled);
    }

    struct StaticReplyBrain {
        text: String,
        cost_usd: f64,
        latency_ms: u64,
        cancel_on_call: Option<(Arc<Mutex<Store>>, Uuid, DateTime<Utc>)>,
    }

    #[async_trait]
    impl BrainBackend for StaticReplyBrain {
        fn name(&self) -> &'static str {
            "stub"
        }

        async fn complete(&self, _req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            if let Some((store, job_id, now)) = &self.cancel_on_call {
                store
                    .lock()
                    .await
                    .update_job_status(*job_id, JobStatus::Cancelled, *now)
                    .expect("cancel during brain call");
            }
            Ok(BrainResponse {
                backend_used: "stub".into(),
                text: self.text.clone(),
                tool_calls: Vec::new(),
                usage: UsageStats::default(),
                cost_usd: self.cost_usd,
                latency_ms: self.latency_ms,
            })
        }
    }

    fn build_single_brain_router(backend: Arc<dyn BrainBackend>) -> Arc<BrainRouter> {
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert("stub".into(), backend);
        let mut profiles = BTreeMap::new();
        profiles.insert("fast".into(), vec!["stub".into()]);
        Arc::new(BrainRouter::from_parts(profiles, backends))
    }

    #[tokio::test]
    async fn text_only_job_persists_redacted_final_reply_and_spend() {
        let registered_secret = "paw-super-secret-value-99";
        let provider_token = "sk-ant-api03-1234567890abcdef";
        let redactor = Redactor::new([registered_secret.to_owned()]);
        let store = Arc::new(Mutex::new(Store::open_in_memory(redactor).expect("store")));
        let policy = Arc::new(PolicyEngine::default());
        let brain = build_single_brain_router(Arc::new(StaticReplyBrain {
            text: format!("Hello owner; key={registered_secret} tok={provider_token}"),
            cost_usd: 0.0042,
            latency_ms: 17,
            cancel_on_call: None,
        }));
        let runner = JobRunner::new(Arc::clone(&store), policy, brain);

        let now = fixed_now();
        let job = Job::new("say hello", TrustLevel::OwnerDirect);
        store.lock().await.create_job(&job).expect("create job");

        let outcome = runner
            .run_job(job.id, "fast", "say hello", now)
            .await
            .expect("run job");
        assert!(matches!(
            outcome,
            JobRunOutcome::Completed { ref job, .. }
                if job.status == JobStatus::Completed && job.step_count == 1
        ));

        let guard = store.lock().await;
        let reloaded = guard.get_job(job.id).expect("get job").expect("exists");
        assert_eq!(reloaded.status, JobStatus::Completed);
        assert_eq!(reloaded.step_count, 1);

        let steps = guard.list_job_steps(job.id).expect("list steps");
        assert_eq!(steps.len(), 1);
        let step = &steps[0];
        assert_eq!(step.step_index, 1);
        assert_eq!(step.tool_name, ASSISTANT_REPLY_STEP);
        assert_eq!(step.latency_ms, 17);
        assert!((step.cost_usd - 0.0042).abs() < 1e-9);
        assert_eq!(
            step.output_summary,
            "Hello owner; key=[REDACTED] tok=[REDACTED]"
        );
        assert!(!step.output_summary.contains(registered_secret));
        assert!(!step.output_summary.contains(provider_token));
        let args: Value = serde_json::from_str(&step.args_json).expect("args json");
        assert_eq!(args["backend"], "stub");
        assert_eq!(args["profile"], "fast");

        let spend = guard
            .spend_since(now - Duration::hours(1))
            .expect("spend since");
        assert!((spend - 0.0042).abs() < 1e-9);
    }

    #[tokio::test]
    async fn text_only_job_with_blank_reply_does_not_record_empty_step() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("store"),
        ));
        let policy = Arc::new(PolicyEngine::default());
        let brain = build_single_brain_router(Arc::new(StaticReplyBrain {
            text: "   \n\t ".into(),
            cost_usd: 0.0,
            latency_ms: 5,
            cancel_on_call: None,
        }));
        let runner = JobRunner::new(Arc::clone(&store), policy, brain);

        let now = fixed_now();
        let job = Job::new("blank reply", TrustLevel::OwnerDirect);
        store.lock().await.create_job(&job).expect("create job");

        let outcome = runner
            .run_job(job.id, "fast", "hello", now)
            .await
            .expect("run job");
        assert!(matches!(
            outcome,
            JobRunOutcome::Completed { ref job, .. }
                if job.status == JobStatus::Completed && job.step_count == 0
        ));

        let guard = store.lock().await;
        assert_eq!(
            guard.list_job_steps(job.id).expect("list steps"),
            Vec::<JobStep>::new()
        );
    }

    #[tokio::test]
    async fn cancelled_text_only_job_does_not_persist_reply_or_overwrite_status() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("store"),
        ));
        let policy = Arc::new(PolicyEngine::default());
        let now = fixed_now();
        let job = Job::new("cancel text job", TrustLevel::OwnerDirect);
        store.lock().await.create_job(&job).expect("create job");

        let brain = build_single_brain_router(Arc::new(StaticReplyBrain {
            text: "should not be persisted".into(),
            cost_usd: 0.01,
            latency_ms: 9,
            cancel_on_call: Some((Arc::clone(&store), job.id, now + Duration::seconds(1))),
        }));
        let runner = JobRunner::new(Arc::clone(&store), policy, brain);

        let outcome = runner
            .run_job(job.id, "fast", "hello", now)
            .await
            .expect("run job");
        assert!(matches!(
            outcome,
            JobRunOutcome::Denied { ref job, .. } if job.status == JobStatus::Cancelled
        ));

        let guard = store.lock().await;
        let reloaded = guard.get_job(job.id).expect("get job").expect("exists");
        assert_eq!(reloaded.status, JobStatus::Cancelled);
        assert_eq!(reloaded.step_count, 0);
        assert_eq!(
            guard.list_job_steps(job.id).expect("list steps"),
            Vec::<JobStep>::new()
        );
    }

    struct StreamingStubBrain {
        chunks: Vec<String>,
    }

    #[async_trait]
    impl BrainBackend for StreamingStubBrain {
        fn name(&self) -> &'static str {
            "streaming_stub"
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
                backend_used: "streaming_stub".into(),
                text: self.chunks.concat(),
                tool_calls: Vec::new(),
                usage: UsageStats::default(),
                cost_usd: 0.0,
                latency_ms: 4,
            })
        }
    }

    #[tokio::test]
    async fn run_job_with_stream_forwards_chunks_from_brain_backend() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("store"),
        ));
        let policy = Arc::new(PolicyEngine::default());
        let brain = build_single_brain_router(Arc::new(StreamingStubBrain {
            chunks: vec!["Alpha ".into(), "Beta".into()],
        }));
        let runner = JobRunner::new(Arc::clone(&store), policy, brain);

        let now = fixed_now();
        let job = Job::new("stream test", TrustLevel::OwnerDirect);
        store.lock().await.create_job(&job).expect("create job");

        let received = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let received_clone = Arc::clone(&received);
        let cb: paw_llm::StreamCallback = Arc::new(move |chunk: &str| {
            received_clone.lock().expect("lock").push(chunk.to_owned());
        });

        let outcome = runner
            .run_job_with_stream(job.id, "fast", "say alpha beta", now, Some(cb))
            .await
            .expect("run_job_with_stream");

        assert!(matches!(
            outcome,
            JobRunOutcome::Completed { ref final_text, .. } if final_text == "Alpha Beta"
        ));
        assert_eq!(
            *received.lock().expect("lock"),
            vec!["Alpha ".to_owned(), "Beta".to_owned()]
        );
    }
}
