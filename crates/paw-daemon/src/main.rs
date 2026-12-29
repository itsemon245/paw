mod dispatch;
mod gateway;
mod ipc;
mod logging;
mod nodes;
mod systemd;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use clap::Parser;
use paw_channels::{ChannelHub, DiscordSurface, MatrixSurface, TelegramSurface};
use paw_core::{PawConfig, Redactor, expand_tilde};
use paw_runtime::Runtime;
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::dispatch::{
    ChannelHubProgressSink, DaemonContext, run_cron_loop, run_discord_poll_loop, run_event_loop,
    run_matrix_sync_loop, run_slack_listener_loop, run_telegram_poll_loop,
};
use crate::gateway::{GatewaySurface, run_gateway_loop};
use crate::nodes::{NodeRegistry, run_nodes_loop};
use crate::systemd::SdNotifier;

#[derive(Debug, Parser)]
#[command(
    name = "pawd",
    version,
    about = "paw 24/7 personal autonomous agent daemon"
)]
struct Cli {
    /// Path to TOML configuration file. Defaults to `~/.config/paw/config.toml` if present,
    /// otherwise uses built-in defaults.
    #[arg(short, long, env = "PAW_CONFIG")]
    config: Option<PathBuf>,

    /// Optional `KEY=VALUE` environment file for `${ENV_VAR}` secret expansion.
    /// Defaults to `pawd.env` alongside the config file if present.
    #[arg(long, env = "PAW_ENV_FILE")]
    env_file: Option<PathBuf>,

    /// Validate config, policy kernel, SQLite migrations, and runtime wiring, then exit cleanly.
    #[arg(long)]
    self_check: bool,
}

fn load_daemon_config(cli: &Cli) -> Result<PawConfig> {
    let resolved_config = if let Some(path) = &cli.config {
        Some(path.clone())
    } else {
        let default_path = PathBuf::from(expand_tilde(paw_core::DEFAULT_CONFIG_PATH));
        default_path.exists().then_some(default_path)
    };

    if let Some(path) = resolved_config {
        let env_path = if let Some(explicit) = &cli.env_file {
            if !explicit.exists() {
                anyhow::bail!("specified env file does not exist: {}", explicit.display());
            }
            Some(explicit.clone())
        } else {
            path.parent()
                .map(|dir| dir.join("pawd.env"))
                .filter(|p| p.exists())
        };
        Ok(PawConfig::load_from_path_with_env(
            &path,
            env_path.as_deref(),
        )?)
    } else {
        let cfg = PawConfig::default();
        cfg.validate()?;
        Ok(cfg)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = load_daemon_config(&cli)?;

    let redactor = Redactor::new(config.collect_secrets());
    logging::init(
        &config.daemon.log_level,
        config.daemon.log_format,
        redactor.clone(),
    )?;

    let state_dir = PathBuf::from(expand_tilde(&config.daemon.state_dir));

    if cli.self_check {
        return run_self_check(config, state_dir, redactor).await;
    }

    serve_daemon(config, state_dir, redactor).await
}

async fn run_self_check(config: PawConfig, state_dir: PathBuf, redactor: Redactor) -> Result<()> {
    let mut runtime = Runtime::new_in_memory(config, redactor.clone())?;
    let hub = Arc::new(ChannelHub::with_redactor(redactor.clone()));
    let _ = runtime
        .attach_plugins(
            state_dir,
            redactor,
            Arc::new(ChannelHubProgressSink::new(hub)),
        )
        .await?;
    let schema_version = runtime.store.lock().await.schema_version();
    info!(
        node = %runtime.config.daemon.node_name,
        schema_version,
        profiles = runtime.config.brains.profiles.len(),
        backends = runtime.config.brains.backends.len(),
        registered_plugins = runtime.plugins.list().len(),
        mcp_plugins = runtime.config.plugins.mcp.len(),
        "pawd initialized"
    );
    info!("self-check passed");
    Ok(())
}

struct ShutdownSignal {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
}

impl ShutdownSignal {
    fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => Some(s),
                Err(err) => {
                    warn!(error = %err, "failed installing SIGTERM handler; falling back to SIGINT");
                    None
                }
            };
            Self { sigterm }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn wait(self) {
        #[cfg(unix)]
        if let Some(mut sigterm) = self.sigterm {
            tokio::select! {
                res = tokio::signal::ctrl_c() => {
                    if let Err(err) = res {
                        warn!(error = %err, "SIGINT listener error");
                    }
                }
                _ = sigterm.recv() => {}
            }
            return;
        }
        if let Err(err) = tokio::signal::ctrl_c().await {
            warn!(error = %err, "SIGINT listener error");
        }
    }
}

struct ChannelSurfaces {
    hub: Arc<ChannelHub>,
    telegram: Option<Arc<TelegramSurface>>,
    discord: Option<Arc<DiscordSurface>>,
    matrix: Option<Arc<MatrixSurface>>,
    gateway: Option<Arc<GatewaySurface>>,
}

fn build_channel_hub(config: &PawConfig, redactor: &Redactor) -> ChannelSurfaces {
    let mut hub = ChannelHub::with_redactor(redactor.clone());
    let telegram = if let Some(tg_cfg) = &config.channels.telegram
        && tg_cfg.enabled
    {
        let tg = Arc::new(TelegramSurface::new(
            &tg_cfg.bot_token,
            tg_cfg.owner_chat_id,
            redactor.clone(),
        ));
        hub.register(Arc::clone(&tg) as Arc<dyn paw_channels::UiSurface>);
        Some(tg)
    } else {
        None
    };
    let discord = if let Some(dc_cfg) = &config.channels.discord
        && dc_cfg.enabled
    {
        let dc = Arc::new(DiscordSurface::new(
            &dc_cfg.bot_token,
            &dc_cfg.owner_user_id,
            &dc_cfg.channel_id,
            &dc_cfg.api_base,
            redactor.clone(),
        ));
        hub.register(Arc::clone(&dc) as Arc<dyn paw_channels::UiSurface>);
        Some(dc)
    } else {
        None
    };
    let matrix = if let Some(mx_cfg) = &config.channels.matrix
        && mx_cfg.enabled
    {
        let mx = Arc::new(MatrixSurface::new(
            &mx_cfg.homeserver_url,
            &mx_cfg.access_token,
            &mx_cfg.owner_user_id,
            &mx_cfg.room_id,
            redactor.clone(),
        ));
        hub.register(Arc::clone(&mx) as Arc<dyn paw_channels::UiSurface>);
        Some(mx)
    } else {
        None
    };
    let gateway = if config.gateway.enabled {
        let gw = Arc::new(GatewaySurface::new(redactor.clone(), 128));
        hub.register(Arc::clone(&gw) as Arc<dyn paw_channels::UiSurface>);
        Some(gw)
    } else {
        None
    };
    ChannelSurfaces {
        hub: Arc::new(hub),
        telegram,
        discord,
        matrix,
        gateway,
    }
}

async fn spawn_background_tasks(
    ctx: &Arc<DaemonContext>,
    surfaces: ChannelSurfaces,
    gateway_cfg: paw_core::GatewayConfig,
    nodes_cfg: paw_core::NodesConfig,
) -> Result<Vec<tokio::task::JoinHandle<()>>> {
    let gw_listener = if gateway_cfg.enabled {
        let listener = TcpListener::bind(&gateway_cfg.bind_addr).await?;
        info!(bind_addr = %gateway_cfg.bind_addr, "gateway API listening");
        Some(listener)
    } else {
        None
    };
    let nodes_listener = if nodes_cfg.enabled {
        let listener = TcpListener::bind(&nodes_cfg.bind_addr).await?;
        info!(bind_addr = %nodes_cfg.bind_addr, "remote node RPC listening");
        Some(listener)
    } else {
        None
    };

    let mut bg_tasks = vec![
        tokio::spawn(run_event_loop(Arc::clone(ctx))),
        tokio::spawn(run_cron_loop(Arc::clone(ctx))),
        tokio::spawn(run_slack_listener_loop(Arc::clone(ctx))),
    ];
    if let Some(tg) = surfaces.telegram {
        let tg_ctx = Arc::clone(ctx);
        bg_tasks.push(tokio::spawn(async move {
            if let Err(err) = tg.register_commands().await {
                warn!(error = %err, "failed registering Telegram slash commands");
            }
            run_telegram_poll_loop(tg, tg_ctx).await;
        }));
    }
    if let Some(dc) = surfaces.discord {
        bg_tasks.push(tokio::spawn(run_discord_poll_loop(dc, Arc::clone(ctx))));
    }
    if let Some(mx) = surfaces.matrix {
        bg_tasks.push(tokio::spawn(run_matrix_sync_loop(mx, Arc::clone(ctx))));
    }
    if let (Some(listener), Some(gw_surface)) = (gw_listener, surfaces.gateway) {
        bg_tasks.push(tokio::spawn(run_gateway_loop(
            listener,
            Arc::clone(ctx),
            gw_surface,
            gateway_cfg.auth_token,
        )));
    }
    if let Some(listener) = nodes_listener {
        bg_tasks.push(tokio::spawn(run_nodes_loop(
            listener,
            Arc::clone(ctx),
            nodes_cfg,
        )));
    }
    Ok(bg_tasks)
}

async fn serve_daemon(config: PawConfig, state_dir: PathBuf, redactor: Redactor) -> Result<()> {
    let db_path = state_dir.join("paw.sqlite3");
    let socket_path = PathBuf::from(expand_tilde(&config.daemon.socket_path));
    let surfaces = build_channel_hub(&config, &redactor);
    let hub = Arc::clone(&surfaces.hub);

    let gateway_cfg = config.gateway.clone();
    let nodes_cfg = config.nodes.clone();

    let mut runtime = Runtime::open(config, &db_path, redactor.clone())?;
    let builtins = Arc::new(
        runtime
            .attach_plugins(
                state_dir,
                redactor.clone(),
                Arc::new(ChannelHubProgressSink::new(Arc::clone(&hub))),
            )
            .await?,
    );
    let runtime = Arc::new(runtime);

    let recovered = runtime
        .store
        .lock()
        .await
        .recover_interrupted_jobs(Utc::now())?;
    if !recovered.is_empty() {
        warn!(
            count = recovered.len(),
            "recovered interrupted running jobs into paused state"
        );
    }

    let ctx = Arc::new(DaemonContext {
        runtime: Arc::clone(&runtime),
        hub: Arc::clone(&hub),
        builtins: Arc::clone(&builtins),
        nodes: Arc::new(NodeRegistry::new()),
        redactor,
    });

    let listener = ipc::bind_socket(&socket_path)?;
    let pid_path = socket_path.with_file_name("pawd.pid");
    if let Err(err) = write_pid_file(&pid_path) {
        warn!(error = %err, pid_file = %pid_path.display(), "failed writing pawd pid file");
    }
    let shutdown = ShutdownSignal::install();
    let bg_tasks = spawn_background_tasks(&ctx, surfaces, gateway_cfg, nodes_cfg).await?;

    let schema_version = runtime.store.lock().await.schema_version();
    let plugin_names: Vec<&str> = runtime
        .plugins
        .list()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    info!(
        node = %runtime.config.daemon.node_name,
        schema_version,
        socket = %socket_path.display(),
        surfaces = ?hub.active_surface_names(),
        plugins = ?plugin_names,
        "pawd listening"
    );

    let notifier = SdNotifier::from_env();
    let watchdog_task = notifier.spawn_watchdog();
    notifier.notify_ready("pawd listening");

    tokio::select! {
        () = ipc::run_ipc_loop(listener, Arc::clone(&ctx)) => {}
        () = shutdown.wait() => {
            info!("shutdown signal received; stopping pawd");
        }
    }

    notifier.notify_stopping();
    if let Some(handle) = watchdog_task {
        handle.abort();
    }
    for handle in bg_tasks {
        handle.abort();
    }

    if socket_path.exists()
        && let Err(err) = std::fs::remove_file(&socket_path)
    {
        warn!(error = %err, "failed removing unix socket on shutdown");
    }
    if pid_path.exists()
        && let Err(err) = std::fs::remove_file(&pid_path)
    {
        warn!(error = %err, "failed removing pid file on shutdown");
    }

    Ok(())
}

fn write_pid_file(pid_path: &std::path::Path) -> Result<()> {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    if let Ok(meta) = std::fs::symlink_metadata(pid_path)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!("refusing to write pid file through symlink");
    }
    let parent = pid_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let tmp_path = parent.join(format!(".pawd.pid.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = writeln!(file, "{}", std::process::id()).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp_path, pid_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_pid_file_creates_0600_atomically_and_rejects_symlinks() {
        let tmp = std::env::temp_dir().join(format!("pawd-pid-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let pid_path = tmp.join("pawd.pid");
        write_pid_file(&pid_path).expect("write pid");

        let raw = std::fs::read_to_string(&pid_path).expect("read pid");
        assert_eq!(raw.trim(), std::process::id().to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pid_path)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            let link = tmp.join("link.pid");
            std::os::unix::fs::symlink(&pid_path, &link).expect("symlink");
            assert!(write_pid_file(&link).is_err());
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
