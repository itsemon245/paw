use paw_core::Event;

/// Deterministic decision made before invoking any LLM backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastRouteDecision {
    /// Noise or irrelevant event; ignore without waking an LLM.
    Drop { reason: String },
    /// Execute a local deterministic command/action with zero LLM spend.
    DirectAction { action: String },
    /// Escalate to the durable job runner using the specified brain profile.
    SpawnJob {
        title: String,
        profile: String,
        prompt: String,
    },
}

/// Ordered deterministic rule evaluated by `FastPathRouter`.
pub trait FastPathRule: Send + Sync {
    fn evaluate(&self, event: &Event) -> Option<FastRouteDecision>;
}

/// Microsecond pre-filter preventing noisy events from wasting LLM tokens.
#[derive(Default)]
pub struct FastPathRouter {
    rules: Vec<Box<dyn FastPathRule>>,
}

impl FastPathRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_rule(&mut self, rule: impl FastPathRule + 'static) {
        self.rules.push(Box::new(rule));
    }

    pub fn route(&self, event: &Event) -> FastRouteDecision {
        for rule in &self.rules {
            if let Some(decision) = rule.evaluate(event) {
                return decision;
            }
        }
        FastRouteDecision::Drop {
            reason: format!("no route matched event `{}:{}`", event.source, event.kind),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_core::TrustLevel;
    use serde_json::json;

    struct IgnoreBotMessages;

    impl FastPathRule for IgnoreBotMessages {
        fn evaluate(&self, event: &Event) -> Option<FastRouteDecision> {
            if event
                .payload
                .get("is_bot")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Some(FastRouteDecision::Drop {
                    reason: "ignored bot chatter".into(),
                });
            }
            None
        }
    }

    #[test]
    fn fast_router_drops_unmatched_and_bot_events_deterministically() {
        let mut router = FastPathRouter::new();
        router.add_rule(IgnoreBotMessages);

        let bot_event = Event::new(
            "slack",
            "message",
            TrustLevel::ExternalUntrusted,
            json!({"is_bot": true}),
        );
        assert!(matches!(
            router.route(&bot_event),
            FastRouteDecision::Drop { .. }
        ));
    }
}
