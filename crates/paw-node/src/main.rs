use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use paw_node::{NodeClient, NodeClientConfig};
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "paw-node",
    version,
    about = "Remote capability node daemon connecting desktop/edge tools to pawd"
)]
struct Cli {
    /// Address of `pawd` remote node RPC listener (e.g. Tailscale/WireGuard IP:8788).
    #[arg(long, env = "PAW_CORE_ADDR", default_value = "127.0.0.1:8788")]
    core_addr: String,

    /// Unique node name advertised to `pawd` (e.g. `desktop`).
    #[arg(long, env = "PAW_NODE_NAME", default_value = "desktop")]
    node_name: String,

    /// Shared authentication token configured under `[nodes].shared_token` in `pawd`.
    #[arg(long, env = "PAW_NODE_TOKEN")]
    token: String,

    /// Validate node arguments and exit cleanly without connecting.
    #[arg(long)]
    self_check: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let client = NodeClient::new(NodeClientConfig {
        core_addr: cli.core_addr.clone(),
        node_name: cli.node_name.clone(),
        auth_token: cli.token,
        capabilities: vec!["remote-tools".into()],
        heartbeat_interval: Duration::from_secs(15),
    })?;

    if cli.self_check {
        info!(node = %cli.node_name, core = %cli.core_addr, "paw-node self-check passed");
        return Ok(());
    }

    let mut backoff_secs = 2_u64;
    loop {
        let (_tx, rx) = mpsc::channel(32);
        match client.run_session(rx).await {
            Ok(()) => {
                backoff_secs = 2;
                info!(node = %cli.node_name, "reconnecting to pawd after clean disconnect");
            }
            Err(err) => {
                warn!(
                    node = %cli.node_name,
                    error = %err,
                    backoff_secs,
                    "paw-node session error; backing off"
                );
            }
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {
                backoff_secs = (backoff_secs * 2).min(60);
            }
            _ = tokio::signal::ctrl_c() => {
                info!(node = %cli.node_name, "stopping paw-node");
                return Ok(());
            }
        }
    }
}
