//! Protected security kernel for `paw`.
//!
//! Enforces deterministic risk-tier authorization, untrusted-input taint propagation,
//! and approval gating in compiled code (never solely in LLM prompts).

use paw_core::{Job, RiskTier, ToolSpec};

/// Outcome of evaluating a proposed tool call against the policy kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    RequireApproval { reason: String },
    Deny { reason: String },
}

/// Deterministic policy evaluator. Expanded in Milestone 1.1 with approval tokens,
/// protected-path guards, and budget enforcement.
#[derive(Debug, Default)]
pub struct PolicyEngine;

impl PolicyEngine {
    pub fn new() -> Self {
        Self
    }

    pub fn authorize(&self, job: &Job, tool: &ToolSpec) -> PolicyDecision {
        match tool.risk_tier {
            RiskTier::Tier0ReadOnly | RiskTier::Tier1IsolatedWrite => PolicyDecision::Allow,
            RiskTier::Tier2ExternalEffect => {
                let reason = if job.tainted_by_external {
                    format!(
                        "tool `{}` requires owner approval (job tainted by untrusted external input)",
                        tool.name
                    )
                } else {
                    format!("tool `{}` has external side effects", tool.name)
                };
                PolicyDecision::RequireApproval { reason }
            }
            RiskTier::Tier3Destructive => PolicyDecision::Deny {
                reason: format!("tool `{}` is destructive and denied by default", tool.name),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_core::TrustLevel;

    fn sample_tool(name: &str, risk_tier: RiskTier) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "test".into(),
            input_schema: serde_json::json!({}),
            risk_tier,
            supports_dry_run: false,
            required_node: None,
        }
    }

    #[test]
    fn tainted_job_cannot_auto_execute_tier2_tool() {
        let engine = PolicyEngine::new();
        let job = Job::new("slack triage", TrustLevel::ExternalUntrusted);
        let tool = sample_tool("slack.post_message", RiskTier::Tier2ExternalEffect);

        let decision = engine.authorize(&job, &tool);
        assert!(matches!(decision, PolicyDecision::RequireApproval { .. }));
    }

    #[test]
    fn tier3_tool_is_denied_by_default() {
        let engine = PolicyEngine::new();
        let job = Job::new("direct owner request", TrustLevel::OwnerDirect);
        let tool = sample_tool("git.force_push", RiskTier::Tier3Destructive);

        let decision = engine.authorize(&job, &tool);
        assert!(matches!(decision, PolicyDecision::Deny { .. }));
    }
}
