mod logging;

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use paw_core::{PawConfig, Redactor};
use paw_runtime::Runtime;
use tracing::info;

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

    /// Validate config, policy kernel, and runtime wiring, then exit cleanly.
    #[arg(long)]
    self_check: bool,
}

fn main() -> Result<()> {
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

    let runtime = Runtime::new_in_memory(config, redactor)?;
    info!(
        node = %runtime.config.daemon.node_name,
        schema_version = runtime.store.schema_version(),
        profiles = runtime.config.brains.profiles.len(),
        backends = runtime.config.brains.backends.len(),
        mcp_plugins = runtime.config.plugins.mcp.len(),
        "pawd initialized"
    );

    if cli.self_check {
        info!("self-check passed");
        return Ok(());
    }

    info!("pawd event loop not yet enabled (Milestone 1.2); run with --self-check to verify setup");
    Ok(())
}
