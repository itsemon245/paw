use paw_core::Event;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::SlackConfig;

/// Validated inbound Slack message extracted from an `ExternalUntrusted` Socket Mode event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackMessage {
    pub channel: String,
    pub user: String,
    pub text: String,
    pub ts: String,
    #[serde(default)]
    pub thread_ts: Option<String>,
    #[serde(default)]
    pub channel_type: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub subtype: Option<String>,
}

impl SlackMessage {
    /// Parse a `SlackMessage` from a `paw_core::Event` emitted by `SocketModeListener`.
    pub fn from_event(event: &Event) -> Option<Self> {
        if !event.source.starts_with("slack") {
            return None;
        }
        serde_json::from_value(event.payload.clone()).ok()
    }

    pub fn is_direct_message(&self) -> bool {
        self.channel_type.as_deref() == Some("im") || self.channel.starts_with('D')
    }

    pub fn mentions_user(&self, user_id: &str) -> bool {
        !user_id.is_empty() && self.text.contains(&format!("<@{user_id}>"))
    }

    pub fn deep_link(&self) -> String {
        let compact_ts = self.ts.replace('.', "");
        format!(
            "https://slack.com/archives/{}/p{}",
            self.channel, compact_ts
        )
    }
}

/// Result of deterministic zero-LLM pre-filtering on inbound Slack messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreFilterDecision {
    Drop { reason: String },
    Pass { reasons: Vec<String> },
}

/// Urgency bucket produced during Slack triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlackUrgency {
    Ignore,
    Digest,
    UrgentNotify,
    ActionableWork,
}

/// Structured triage outcome driving notifications or Tier 0/1 background investigations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageResult {
    pub urgency: SlackUrgency,
    pub summary: String,
    pub deep_link: String,
    pub matched_reasons: Vec<String>,
    pub investigation_prompt: Option<String>,
}

/// Apply cheap deterministic noise suppression before spending any LLM tokens.
pub fn pre_filter(message: &SlackMessage, config: &SlackConfig) -> PreFilterDecision {
    if message.is_bot {
        return PreFilterDecision::Drop {
            reason: "ignored bot message".into(),
        };
    }
    if let Some(subtype) = &message.subtype
        && !subtype.is_empty()
        && subtype != "thread_broadcast"
    {
        return PreFilterDecision::Drop {
            reason: format!("ignored non-chat subtype `{subtype}`"),
        };
    }
    if !config.owner_user_id.is_empty() && message.user == config.owner_user_id {
        return PreFilterDecision::Drop {
            reason: "ignored owner self-message".into(),
        };
    }
    if config
        .muted_channels
        .iter()
        .any(|muted| muted == &message.channel)
    {
        return PreFilterDecision::Drop {
            reason: format!("channel `{}` is muted", message.channel),
        };
    }

    let mut reasons = Vec::new();
    if message.is_direct_message() {
        reasons.push("direct_message".into());
    }
    if message.mentions_user(&config.owner_user_id) {
        reasons.push("owner_mention".into());
    }
    if config
        .watched_channels
        .iter()
        .any(|watched| watched == &message.channel)
    {
        reasons.push("watched_channel".into());
    }

    let lower = message.text.to_ascii_lowercase();
    for keyword in &config.watched_keywords {
        let needle = keyword.trim().to_ascii_lowercase();
        if !needle.is_empty() && lower.contains(&needle) {
            reasons.push(format!("keyword:{needle}"));
        }
    }

    if reasons.is_empty() {
        return PreFilterDecision::Drop {
            reason: "no mention, DM, watched channel, or keyword match".into(),
        };
    }

    PreFilterDecision::Pass { reasons }
}

/// Classify a pre-filtered Slack message into `Ignore`, `Digest`, `UrgentNotify`, or `ActionableWork`.
pub fn triage_message(message: &SlackMessage, config: &SlackConfig) -> TriageResult {
    let deep_link = message.deep_link();
    let PreFilterDecision::Pass { reasons } = pre_filter(message, config) else {
        return TriageResult {
            urgency: SlackUrgency::Ignore,
            summary: format!("Ignored message in {}", message.channel),
            deep_link,
            matched_reasons: Vec::new(),
            investigation_prompt: None,
        };
    };

    let lower = message.text.to_ascii_lowercase();
    let is_urgent = config.urgent_keywords.iter().any(|kw| {
        let needle = kw.trim().to_ascii_lowercase();
        !needle.is_empty() && lower.contains(&needle)
    });
    let is_actionable = config.actionable_keywords.iter().any(|kw| {
        let needle = kw.trim().to_ascii_lowercase();
        !needle.is_empty() && lower.contains(&needle)
    });

    let excerpt: String = message.text.chars().take(180).collect();
    if is_urgent {
        return TriageResult {
            urgency: SlackUrgency::UrgentNotify,
            summary: format!(
                "Urgent Slack message in {} from {}: {}",
                message.channel, message.user, excerpt
            ),
            deep_link,
            matched_reasons: reasons,
            investigation_prompt: Some(build_investigation_prompt(message, "urgent incident")),
        };
    }

    if is_actionable || message.mentions_user(&config.owner_user_id) || message.is_direct_message()
    {
        return TriageResult {
            urgency: SlackUrgency::ActionableWork,
            summary: format!(
                "Actionable Slack request in {} from {}: {}",
                message.channel, message.user, excerpt
            ),
            deep_link,
            matched_reasons: reasons,
            investigation_prompt: Some(build_investigation_prompt(message, "actionable request")),
        };
    }

    TriageResult {
        urgency: SlackUrgency::Digest,
        summary: format!(
            "Slack digest item in {} from {}: {}",
            message.channel, message.user, excerpt
        ),
        deep_link,
        matched_reasons: reasons,
        investigation_prompt: None,
    }
}

fn build_investigation_prompt(message: &SlackMessage, category: &str) -> String {
    let thread_note = message
        .thread_ts
        .as_deref()
        .map_or_else(String::new, |ts| format!(" (thread_ts={ts})"));
    format!(
        "Triage {category} from Slack channel `{}` user `{}`{thread_note}. \
         Use Tier 0/1 tools to inspect context and draft a concise reply with `slack.draft_reply`. \
         Never post externally without explicit owner approval.\n\nMessage:\n{}",
        message.channel, message.user, message.text
    )
}

/// Extract a `SlackMessage` from a raw Slack Events API `event` JSON object.
pub(crate) fn parse_events_api_message(payload: &Value) -> Option<SlackMessage> {
    let inner = payload.get("event")?;
    let event_type = inner.get("type").and_then(Value::as_str)?;
    if event_type != "message" && event_type != "app_mention" {
        return None;
    }

    let channel = inner.get("channel").and_then(Value::as_str)?.to_owned();
    let ts = inner.get("ts").and_then(Value::as_str)?.to_owned();
    let text = inner
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let subtype = inner
        .get("subtype")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let is_bot = inner.get("bot_id").is_some()
        || subtype.as_deref() == Some("bot_message")
        || inner
            .get("user")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
    let user = inner
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or("bot")
        .to_owned();

    Some(SlackMessage {
        channel,
        user,
        text,
        ts,
        thread_ts: inner
            .get("thread_ts")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        channel_type: inner
            .get("channel_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        team: payload
            .get("team_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        is_bot,
        subtype,
    })
}
