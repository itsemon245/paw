mod ipc;
mod logging;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use clap::Parser;
use paw_channels::{ChannelHub, TelegramSurface};
use paw_core::{PawConfig, Redactor, expand_tilde};
use paw_runtime::Runtime;
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "pawd",
    version,
    about = "paw 24/7 personal autonomous agent daemon"
)]
struct Cli {
    /// Path to TOML configuration file. Uses built-in defaults if omitted.
    #[arg(short, long, env = "PAW_CONFIG")]
    config: Option<PathBuf>,

    /// Validate config, policy kernel, SQLite migrations, and runtime wiring, then exit cleanly.
    #[arg(long)]
    self_check: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let config = if let Some(path) = &cli.config {
        PawConfig::load_from_path(path)?
    } else {
        let cfg = PawConfig::default();
        cfg.validate()?;
        cfg
    };

    let redactor = Redactor::new(config.collect_secrets());
    logging::init(
        &config.daemon.log_level,
        config.daemon.log_format,
        redactor.clone(),
    )?;

    if cli.self_check {
        let runtime = Runtime::new_in_memory(config, redactor)?;
        let schema_version = runtime.store.lock().await.schema_version();
        info!(
            node = %runtime.config.daemon.node_name,
            schema_version,
            profiles = runtime.config.brains.profiles.len(),
            backends = runtime.config.brains.backends.len(),
            mcp_plugins = runtime.config.plugins.mcp.len(),
            "pawd initialized"
        );
        info!("self-check passed");
        return Ok(());
    }

    let state_dir = PathBuf::from(expand_tilde(&config.daemon.state_dir));
    let db_path = state_dir.join("paw.sqlite3");
    let socket_path = PathBuf::from(expand_tilde(&config.daemon.socket_path));

    let runtime = Arc::new(Runtime::open(config, &db_path, redactor.clone())?);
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

    let mut hub = ChannelHub::new();
    if let Some(tg_cfg) = &runtime.config.channels.telegram
        && tg_cfg.enabled
    {
        hub.register(Arc::new(TelegramSurface::new(
            &tg_cfg.bot_token,
            tg_cfg.owner_chat_id,
            redactor,
        )));
    }
    let hub = Arc::new(hub);

    let listener = ipc::bind_socket(&socket_path)?;
    let schema_version = runtime.store.lock().await.schema_version();
    info!(
        node = %runtime.config.daemon.node_name,
        schema_version,
        socket = %socket_path.display(),
        surfaces = ?hub.active_surface_names(),
        "pawd listening"
    );

    tokio::select! {
        () = ipc::run_ipc_loop(listener, Arc::clone(&runtime), Arc::clone(&hub)) => {}
        sig = tokio::signal::ctrl_c() => {
            if let Err(err) = sig {
                warn!(error = %err, "signal listener error");
            }
            info!("shutdown signal received; stopping pawd");
        }
    }

    if socket_path.exists()
        && let Err(err) = std::fs::remove_file(&socket_path)
    {
        warn!(error = %err, "failed removing unix socket on shutdown");
    }

    Ok(())
}
