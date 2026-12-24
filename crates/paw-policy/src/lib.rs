//! Protected security kernel for `paw`.
//!
//! Enforces deterministic risk-tier authorization, untrusted-input taint propagation,
//! protected-path guards, budget caps, and bound single-use approval tokens in compiled code.

mod paths;

use chrono::{DateTime, Duration, Utc};
use paw_core::{
    ApprovalGrant, ApprovalRequest, ApprovalStatus, Job, PolicyConfig, RiskTier, ToolSpec,
    TrustLevel, canonical_args_hash,
};
use serde_json::Value;
use uuid::Uuid;

use crate::paths::{PathGuardMatch, inspect_target_paths};

const DEFAULT_APPROVAL_TTL_MINS: i64 = 15;

/// Deterministic denial codes for auditability and regression testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialCode {
    JobStepLimitExceeded,
    DailyBudgetExceeded,
    ProtectedSecretAccess,
    DestructiveActionBlocked,
    ApprovalNotApproved,
    ApprovalAlreadyConsumed,
    ApprovalExpired,
    ApprovalJobMismatch,
    ApprovalToolMismatch,
    ApprovalArgsMismatch,
    ApprovalUntrustedIssuer,
    ApprovalMissingDestructiveOverride,
}

/// Outcome of evaluating a proposed tool call against the policy kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    AllowWithApproval { approval_id: Uuid },
    RequireApproval(ApprovalRequest),
    Deny { code: DenialCode, reason: String },
}

/// Point-in-time resource consumption snapshot checked before every tool execution.
#[derive(Debug, Clone, Copy, Default)]
pub struct BudgetSnapshot {
    pub job_steps_taken: u32,
    pub daily_spend_usd: f64,
}

/// Full input context required to authorize one tool invocation.
#[derive(Debug, Clone)]
pub struct AuthorizationContext<'a> {
    pub job: &'a Job,
    pub tool: &'a ToolSpec,
    pub args: &'a Value,
    pub target_paths: &'a [String],
    pub budget: BudgetSnapshot,
    pub approval: Option<&'a ApprovalGrant>,
    pub now: DateTime<Utc>,
}

/// Deterministic policy kernel configured from `PolicyConfig`.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    config: PolicyConfig,
    approval_ttl: Duration,
}

impl Default for PolicyEngine {
    fn default() -> Self {
        Self::new(PolicyConfig::default())
    }
}

impl PolicyEngine {
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            config,
            approval_ttl: Duration::minutes(DEFAULT_APPROVAL_TTL_MINS),
        }
    }

    /// Evaluate whether `ctx.tool` may execute for `ctx.job` at time `ctx.now`.
    pub fn authorize(&self, ctx: &AuthorizationContext<'_>) -> PolicyDecision {
        if ctx.budget.job_steps_taken >= self.config.max_job_steps {
            return PolicyDecision::Deny {
                code: DenialCode::JobStepLimitExceeded,
                reason: format!(
                    "job reached max step limit ({}/{})",
                    ctx.budget.job_steps_taken, self.config.max_job_steps
                ),
            };
        }

        if ctx.budget.daily_spend_usd >= self.config.daily_budget_usd {
            return PolicyDecision::Deny {
                code: DenialCode::DailyBudgetExceeded,
                reason: format!(
                    "daily spend budget reached (${:.2} / ${:.2})",
                    ctx.budget.daily_spend_usd, self.config.daily_budget_usd
                ),
            };
        }

        let mut effective_tier = ctx.tool.risk_tier;
        if let Some(guard_hit) =
            inspect_target_paths(ctx.target_paths, &self.config.protected_paths)
        {
            match guard_hit {
                PathGuardMatch::SecretFile(path) => {
                    return PolicyDecision::Deny {
                        code: DenialCode::ProtectedSecretAccess,
                        reason: format!(
                            "access to protected secret path `{path}` is denied by policy"
                        ),
                    };
                }
                PathGuardMatch::ProtectedKernelPath(path) => {
                    if effective_tier > RiskTier::Tier0ReadOnly {
                        effective_tier = RiskTier::Tier3Destructive;
                    } else if ctx.job.tainted_by_external {
                        return PolicyDecision::Deny {
                            code: DenialCode::ProtectedSecretAccess,
                            reason: format!("tainted job cannot inspect protected path `{path}`"),
                        };
                    }
                }
            }
        }

        let args_hash = canonical_args_hash(ctx.args);

        match effective_tier {
            RiskTier::Tier0ReadOnly | RiskTier::Tier1IsolatedWrite => PolicyDecision::Allow,
            RiskTier::Tier2ExternalEffect => {
                if let Some(grant) = ctx.approval {
                    verify_approval_grant(grant, ctx, &args_hash, false)
                } else {
                    PolicyDecision::RequireApproval(self.build_approval_request(
                        ctx,
                        effective_tier,
                        args_hash,
                    ))
                }
            }
            RiskTier::Tier3Destructive => {
                if let Some(grant) = ctx.approval {
                    verify_approval_grant(grant, ctx, &args_hash, true)
                } else {
                    PolicyDecision::Deny {
                        code: DenialCode::DestructiveActionBlocked,
                        reason: format!(
                            "tool `{}` is destructive (Tier 3) and denied by default without explicit owner override",
                            ctx.tool.name
                        ),
                    }
                }
            }
        }
    }

    fn build_approval_request(
        &self,
        ctx: &AuthorizationContext<'_>,
        effective_tier: RiskTier,
        args_hash: String,
    ) -> ApprovalRequest {
        let taint_note = if ctx.job.tainted_by_external {
            " [tainted by untrusted external input]"
        } else {
            ""
        };
        ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: ctx.job.id,
            tool_name: ctx.tool.name.clone(),
            args_hash,
            summary: format!("Execute `{}`{taint_note}", ctx.tool.name),
            risk_tier: effective_tier,
            expires_at: ctx.now + self.approval_ttl,
        }
    }
}

fn verify_approval_grant(
    grant: &ApprovalGrant,
    ctx: &AuthorizationContext<'_>,
    expected_args_hash: &str,
    requires_destructive_override: bool,
) -> PolicyDecision {
    if grant.consumed_at.is_some() || grant.status == ApprovalStatus::Consumed {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalAlreadyConsumed,
            reason: format!("approval `{}` has already been consumed", grant.id),
        };
    }

    if grant.status != ApprovalStatus::Approved {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalNotApproved,
            reason: format!(
                "approval `{}` is not approved ({:?})",
                grant.id, grant.status
            ),
        };
    }

    if ctx.now > grant.expires_at {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalExpired,
            reason: format!("approval `{}` expired at {}", grant.id, grant.expires_at),
        };
    }

    if grant.issued_by != Some(TrustLevel::OwnerDirect) {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalUntrustedIssuer,
            reason: format!(
                "approval `{}` was not issued directly by the verified owner",
                grant.id
            ),
        };
    }

    if grant.job_id != ctx.job.id {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalJobMismatch,
            reason: format!(
                "approval `{}` is bound to job {}, not {}",
                grant.id, grant.job_id, ctx.job.id
            ),
        };
    }

    if grant.tool_name != ctx.tool.name {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalToolMismatch,
            reason: format!(
                "approval `{}` is bound to tool `{}`, not `{}`",
                grant.id, grant.tool_name, ctx.tool.name
            ),
        };
    }

    if grant.args_hash != expected_args_hash {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalArgsMismatch,
            reason: format!(
                "approval `{}` argument hash mismatch: arguments changed after owner approval",
                grant.id
            ),
        };
    }

    if requires_destructive_override && !grant.explicit_destructive_override {
        return PolicyDecision::Deny {
            code: DenialCode::ApprovalMissingDestructiveOverride,
            reason: format!(
                "approval `{}` lacks explicit Tier 3 destructive override",
                grant.id
            ),
        };
    }

    PolicyDecision::AllowWithApproval {
        approval_id: grant.id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tool(name: &str, risk_tier: RiskTier) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "test".into(),
            input_schema: json!({}),
            risk_tier,
            supports_dry_run: false,
            required_node: None,
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .expect("valid rfc3339")
            .with_timezone(&Utc)
    }

    fn valid_grant(
        job: &Job,
        tool: &ToolSpec,
        args: &Value,
        now: DateTime<Utc>,
        destructive_override: bool,
    ) -> ApprovalGrant {
        ApprovalGrant {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: tool.name.clone(),
            args_hash: canonical_args_hash(args),
            summary: "approved".into(),
            risk_tier: tool.risk_tier,
            status: ApprovalStatus::Approved,
            issued_by: Some(TrustLevel::OwnerDirect),
            explicit_destructive_override: destructive_override,
            created_at: now - Duration::minutes(1),
            expires_at: now + Duration::minutes(10),
            decided_at: Some(now),
            consumed_at: None,
            rejection_reason: None,
        }
    }

    #[test]
    fn tier0_and_tier1_allowed_without_approval() {
        let engine = PolicyEngine::default();
        let job = Job::new("briefing", TrustLevel::SystemInternal);
        let now = fixed_now();

        for tier in [RiskTier::Tier0ReadOnly, RiskTier::Tier1IsolatedWrite] {
            let tool = sample_tool("briefing.fetch", tier);
            let ctx = AuthorizationContext {
                job: &job,
                tool: &tool,
                args: &json!({}),
                target_paths: &[],
                budget: BudgetSnapshot::default(),
                approval: None,
                now,
            };
            assert_eq!(engine.authorize(&ctx), PolicyDecision::Allow);
        }
    }

    #[test]
    fn tainted_job_requires_owner_approval_for_tier2_tool() {
        let engine = PolicyEngine::default();
        let job = Job::new("slack triage", TrustLevel::ExternalUntrusted);
        let tool = sample_tool("slack.post_message", RiskTier::Tier2ExternalEffect);
        let args = json!({"channel": "#eng", "text": "hello"});
        let ctx = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: None,
            now: fixed_now(),
        };

        match engine.authorize(&ctx) {
            PolicyDecision::RequireApproval(req) => {
                assert_eq!(req.job_id, job.id);
                assert_eq!(req.tool_name, "slack.post_message");
                assert_eq!(req.args_hash, canonical_args_hash(&args));
                assert!(req.summary.contains("tainted"));
            }
            other => panic!("expected RequireApproval, got {other:?}"),
        }
    }

    #[test]
    fn valid_bound_approval_allows_tier2_even_with_reordered_json_keys() {
        let engine = PolicyEngine::default();
        let job = Job::new("slack reply", TrustLevel::ExternalUntrusted);
        let tool = sample_tool("slack.post_message", RiskTier::Tier2ExternalEffect);
        let now = fixed_now();
        let approved_args = json!({"channel": "#eng", "text": "shipped"});
        let grant = valid_grant(&job, &tool, &approved_args, now, false);

        let reordered_args = json!({"text": "shipped", "channel": "#eng"});
        let ctx = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &reordered_args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&grant),
            now,
        };
        assert_eq!(
            engine.authorize(&ctx),
            PolicyDecision::AllowWithApproval {
                approval_id: grant.id
            }
        );
    }

    #[test]
    fn altered_args_reject_previously_approved_token() {
        let engine = PolicyEngine::default();
        let job = Job::new("staging push", TrustLevel::OwnerDirect);
        let tool = sample_tool("git.push", RiskTier::Tier2ExternalEffect);
        let now = fixed_now();
        let grant = valid_grant(&job, &tool, &json!({"branch": "staging"}), now, false);

        let tampered_args = json!({"branch": "main"});
        let ctx = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &tampered_args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&grant),
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx),
            PolicyDecision::Deny {
                code: DenialCode::ApprovalArgsMismatch,
                ..
            }
        ));
    }

    #[test]
    fn consumed_expired_and_untrusted_approvals_are_denied() {
        let engine = PolicyEngine::default();
        let job = Job::new("push", TrustLevel::OwnerDirect);
        let tool = sample_tool("git.push", RiskTier::Tier2ExternalEffect);
        let args = json!({"branch": "staging"});
        let now = fixed_now();

        let mut consumed = valid_grant(&job, &tool, &args, now, false);
        consumed.consumed_at = Some(now - Duration::seconds(5));
        consumed.status = ApprovalStatus::Consumed;
        let ctx_consumed = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&consumed),
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_consumed),
            PolicyDecision::Deny {
                code: DenialCode::ApprovalAlreadyConsumed,
                ..
            }
        ));

        let mut expired = valid_grant(&job, &tool, &args, now, false);
        expired.expires_at = now - Duration::seconds(1);
        let ctx_expired = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&expired),
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_expired),
            PolicyDecision::Deny {
                code: DenialCode::ApprovalExpired,
                ..
            }
        ));

        let mut forged = valid_grant(&job, &tool, &args, now, false);
        forged.issued_by = Some(TrustLevel::ExternalUntrusted);
        let ctx_forged = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&forged),
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_forged),
            PolicyDecision::Deny {
                code: DenialCode::ApprovalUntrustedIssuer,
                ..
            }
        ));
    }

    #[test]
    fn path_traversal_into_protected_policy_kernel_elevates_write_to_tier3_deny() {
        let engine = PolicyEngine::default();
        let job = Job::new("self-improvement", TrustLevel::OwnerDirect);
        let tool = sample_tool("fs.write_worktree", RiskTier::Tier1IsolatedWrite);
        let target_paths = vec!["crates/paw-core/../paw-policy/src/lib.rs".to_owned()];

        let ctx = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &json!({}),
            target_paths: &target_paths,
            budget: BudgetSnapshot::default(),
            approval: None,
            now: fixed_now(),
        };
        assert!(matches!(
            engine.authorize(&ctx),
            PolicyDecision::Deny {
                code: DenialCode::DestructiveActionBlocked,
                ..
            }
        ));
    }

    #[test]
    fn secret_files_are_denied_even_for_tier0_reads_but_env_example_is_allowed() {
        let engine = PolicyEngine::default();
        let job = Job::new("inspect repo", TrustLevel::OwnerDirect);
        let tool = sample_tool("fs.read", RiskTier::Tier0ReadOnly);

        for secret in [
            ".env",
            "app/.env.production",
            "~/.ssh/id_ed25519",
            "keys/prod.pem",
            "config.local.toml",
            "secrets/telegram.token",
        ] {
            let paths = vec![secret.to_owned()];
            let ctx = AuthorizationContext {
                job: &job,
                tool: &tool,
                args: &json!({}),
                target_paths: &paths,
                budget: BudgetSnapshot::default(),
                approval: None,
                now: fixed_now(),
            };
            assert!(
                matches!(
                    engine.authorize(&ctx),
                    PolicyDecision::Deny {
                        code: DenialCode::ProtectedSecretAccess,
                        ..
                    }
                ),
                "expected secret path `{secret}` to be denied"
            );
        }

        let example_paths = vec![".env.example".to_owned(), "config.example.toml".to_owned()];
        let ctx_ok = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &json!({}),
            target_paths: &example_paths,
            budget: BudgetSnapshot::default(),
            approval: None,
            now: fixed_now(),
        };
        assert_eq!(engine.authorize(&ctx_ok), PolicyDecision::Allow);
    }

    #[test]
    fn tier3_requires_explicit_destructive_override_flag() {
        let engine = PolicyEngine::default();
        let job = Job::new("force push", TrustLevel::OwnerDirect);
        let tool = sample_tool("git.force_push", RiskTier::Tier3Destructive);
        let args = json!({"branch": "staging"});
        let now = fixed_now();

        let plain_grant = valid_grant(&job, &tool, &args, now, false);
        let ctx_missing_flag = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&plain_grant),
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_missing_flag),
            PolicyDecision::Deny {
                code: DenialCode::ApprovalMissingDestructiveOverride,
                ..
            }
        ));

        let override_grant = valid_grant(&job, &tool, &args, now, true);
        let ctx_ok = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &args,
            target_paths: &[],
            budget: BudgetSnapshot::default(),
            approval: Some(&override_grant),
            now,
        };
        assert_eq!(
            engine.authorize(&ctx_ok),
            PolicyDecision::AllowWithApproval {
                approval_id: override_grant.id
            }
        );
    }

    #[test]
    fn budgets_block_execution_when_step_or_spend_limit_reached() {
        let engine = PolicyEngine::new(PolicyConfig {
            daily_budget_usd: 5.0,
            max_job_steps: 3,
            ..PolicyConfig::default()
        });
        let job = Job::new("looping job", TrustLevel::OwnerDirect);
        let tool = sample_tool("briefing.fetch", RiskTier::Tier0ReadOnly);
        let now = fixed_now();

        let ctx_steps = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &json!({}),
            target_paths: &[],
            budget: BudgetSnapshot {
                job_steps_taken: 3,
                daily_spend_usd: 0.5,
            },
            approval: None,
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_steps),
            PolicyDecision::Deny {
                code: DenialCode::JobStepLimitExceeded,
                ..
            }
        ));

        let ctx_spend = AuthorizationContext {
            job: &job,
            tool: &tool,
            args: &json!({}),
            target_paths: &[],
            budget: BudgetSnapshot {
                job_steps_taken: 1,
                daily_spend_usd: 5.0,
            },
            approval: None,
            now,
        };
        assert!(matches!(
            engine.authorize(&ctx_spend),
            PolicyDecision::Deny {
                code: DenialCode::DailyBudgetExceeded,
                ..
            }
        ));
    }
}
