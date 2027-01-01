use std::path::PathBuf;
use std::sync::Arc;

use paw_core::{ConflictResolver, Event, PawConfig, ProgressSink, Redactor, SeenItemStore};
use tracing::warn;

use crate::{PluginHostError, PluginRegistry};

/// Runtime dependencies injected into enabled built-in reference plugins.
pub struct BuiltinPluginContext {
    pub state_dir: PathBuf,
    pub redactor: Redactor,
    pub seen_store: Arc<dyn SeenItemStore>,
    pub conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    pub progress_sink: Arc<dyn ProgressSink>,
}

/// Actionable decision produced when triaging an inbound Slack event through `plugins/slack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlackEventAction {
    Ignore,
    Digest {
        summary: String,
    },
    UrgentNotify {
        summary: String,
        deep_link: String,
        investigation_prompt: Option<String>,
    },
    ActionableWork {
        summary: String,
        deep_link: String,
        investigation_prompt: String,
    },
}

/// Optional live handles to whichever built-in reference plugins were compiled in and enabled.
#[derive(Default)]
pub struct BuiltinHandles {
    #[cfg(feature = "plugin-briefing")]
    briefing_enabled: bool,
    #[cfg(feature = "plugin-slack")]
    slack: Option<Arc<paw_plugin_slack::SlackPlugin>>,
}

impl BuiltinHandles {
    pub fn has_briefing(&self) -> bool {
        #[cfg(feature = "plugin-briefing")]
        {
            self.briefing_enabled
        }
        #[cfg(not(feature = "plugin-briefing"))]
        {
            false
        }
    }

    pub fn has_slack_socket_mode(&self) -> bool {
        #[cfg(feature = "plugin-slack")]
        {
            self.slack
                .as_ref()
                .is_some_and(|plugin| !plugin.config().app_token.trim().is_empty())
        }
        #[cfg(not(feature = "plugin-slack"))]
        {
            false
        }
    }

    /// Workspace configured for jobs that Slack messages start.
    pub fn slack_workspace(&self) -> Option<String> {
        #[cfg(feature = "plugin-slack")]
        {
            self.slack
                .as_ref()
                .and_then(|plugin| plugin.config().workspace.clone())
        }
        #[cfg(not(feature = "plugin-slack"))]
        {
            None
        }
    }

    /// Deterministically pre-filter and triage an inbound Slack event if the `slack` plugin is enabled.
    pub fn triage_slack_event(&self, event: &Event) -> SlackEventAction {
        #[cfg(feature = "plugin-slack")]
        {
            if let Some(plugin) = &self.slack
                && let Some(msg) = paw_plugin_slack::SlackMessage::from_event(event)
            {
                let res = paw_plugin_slack::triage_message(&msg, plugin.config());
                return match res.urgency {
                    paw_plugin_slack::SlackUrgency::Ignore => SlackEventAction::Ignore,
                    paw_plugin_slack::SlackUrgency::Digest => SlackEventAction::Digest {
                        summary: res.summary,
                    },
                    paw_plugin_slack::SlackUrgency::UrgentNotify => {
                        SlackEventAction::UrgentNotify {
                            summary: res.summary,
                            deep_link: res.deep_link,
                            investigation_prompt: res.investigation_prompt,
                        }
                    }
                    paw_plugin_slack::SlackUrgency::ActionableWork => {
                        let investigation_prompt = res
                            .investigation_prompt
                            .unwrap_or_else(|| res.summary.clone());
                        SlackEventAction::ActionableWork {
                            summary: res.summary,
                            deep_link: res.deep_link,
                            investigation_prompt,
                        }
                    }
                };
            }
        }
        #[cfg(not(feature = "plugin-slack"))]
        let _ = event;
        SlackEventAction::Ignore
    }

    /// Connect the Slack Socket Mode listener loop and forward every emitted `ExternalUntrusted` event.
    pub async fn run_slack_socket_loop<F, Fut>(&self, mut on_event: F)
    where
        F: FnMut(Event) -> Fut + Send,
        Fut: std::future::Future<Output = ()> + Send,
    {
        #[cfg(feature = "plugin-slack")]
        {
            let Some(plugin) = &self.slack else {
                return;
            };
            if plugin.config().app_token.trim().is_empty() {
                return;
            }
            loop {
                match plugin.connect_socket_mode().await {
                    Ok(mut listener) => loop {
                        match listener.next_step().await {
                            Ok(paw_plugin_slack::SocketModeStep::Event(ev)) => on_event(ev).await,
                            Ok(paw_plugin_slack::SocketModeStep::Control { .. }) => {}
                            Ok(
                                paw_plugin_slack::SocketModeStep::ReconnectRequested
                                | paw_plugin_slack::SocketModeStep::Closed,
                            ) => break,
                            Err(err) => {
                                warn!(error = %err, "Slack Socket Mode stream error; reconnecting");
                                break;
                            }
                        }
                    },
                    Err(err) => {
                        warn!(error = %err, "Slack Socket Mode connect failed; retrying");
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }
        #[cfg(not(feature = "plugin-slack"))]
        {
            let _ = &mut on_event;
            std::future::ready(()).await;
        }
    }
}

/// Register every built-in reference plugin listed in `config.plugins.enabled` whose feature is compiled in.
/// Core builds compiled with `--no-default-features` register zero built-in plugins cleanly.
pub fn register_enabled_builtins(
    registry: &mut PluginRegistry,
    config: &PawConfig,
    ctx: &BuiltinPluginContext,
) -> Result<BuiltinHandles, PluginHostError> {
    #[cfg(not(any(
        feature = "plugin-briefing",
        feature = "plugin-slack",
        feature = "plugin-worktree-runner"
    )))]
    let _ = (registry, ctx);

    let handles = BuiltinHandles::default();
    #[cfg(any(feature = "plugin-briefing", feature = "plugin-slack"))]
    let mut handles = handles;

    for name in &config.plugins.enabled {
        match name.as_str() {
            "briefing" => {
                #[cfg(feature = "plugin-briefing")]
                {
                    let cfg = paw_plugin_briefing::BriefingConfig::from_toml_value(
                        config.plugins.plugin_settings("briefing"),
                    )?;
                    let plugin = paw_plugin_briefing::BriefingPlugin::new(
                        cfg,
                        ctx.state_dir.clone(),
                        Arc::clone(&ctx.seen_store),
                    )?;
                    registry.register_native(&plugin)?;
                    handles.briefing_enabled = true;
                }
                #[cfg(not(feature = "plugin-briefing"))]
                warn!(
                    plugin = "briefing",
                    "plugin enabled in config but not compiled into this binary"
                );
            }
            "slack" => {
                #[cfg(feature = "plugin-slack")]
                {
                    let cfg = paw_plugin_slack::SlackConfig::from_toml_value(
                        config.plugins.plugin_settings("slack"),
                    )?;
                    let plugin = Arc::new(paw_plugin_slack::SlackPlugin::new(
                        cfg,
                        ctx.redactor.clone(),
                    )?);
                    registry.register_native(plugin.as_ref())?;
                    handles.slack = Some(plugin);
                }
                #[cfg(not(feature = "plugin-slack"))]
                warn!(
                    plugin = "slack",
                    "plugin enabled in config but not compiled into this binary"
                );
            }
            "worktree-runner" => {
                #[cfg(feature = "plugin-worktree-runner")]
                {
                    let cfg = paw_plugin_worktree_runner::WorktreeRunnerConfig::from_toml_value(
                        config.plugins.plugin_settings("worktree-runner"),
                        &config.policy.allowed_repos,
                        &config.policy.protected_paths,
                    )?;
                    let mut plugin = paw_plugin_worktree_runner::WorktreeRunnerPlugin::new(
                        cfg,
                        ctx.state_dir.clone(),
                        ctx.redactor.clone(),
                    )
                    .with_progress_sink(Arc::clone(&ctx.progress_sink));
                    if let Some(resolver) = &ctx.conflict_resolver {
                        plugin = plugin.with_conflict_resolver(Arc::clone(resolver));
                    }
                    registry.register_native(&plugin)?;
                }
                #[cfg(not(feature = "plugin-worktree-runner"))]
                warn!(
                    plugin = "worktree-runner",
                    "plugin enabled in config but not compiled into this binary"
                );
            }
            other => {
                warn!(plugin = %other, "unknown native plugin name in plugins.enabled");
            }
        }
    }

    Ok(handles)
}
