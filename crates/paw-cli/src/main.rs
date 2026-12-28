use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use paw_core::{IpcRequest, IpcResponse, expand_tilde};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(name = "paw", version, about = "CLI control surface for pawd")]
struct Cli {
    /// Path to `pawd` Unix socket.
    #[arg(
        long,
        env = "PAW_SOCKET",
        default_value = "~/.local/state/paw/pawd.sock"
    )]
    socket: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show daemon status and connected surfaces/plugins.
    Status,
    /// List active and recent background jobs.
    Jobs {
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
    /// Show step logs for a specific job.
    Logs { job_id: Uuid },
    /// Approve a pending Tier 2 (or Tier 3 with --destructive) action by approval ID.
    Approve {
        id: Uuid,
        #[arg(long)]
        destructive: bool,
    },
    /// Reject a pending approval by ID.
    Reject {
        id: Uuid,
        #[arg(short, long)]
        reason: Option<String>,
    },
    /// Cancel a running or queued job.
    Cancel { job_id: Uuid },
    /// Queue a new owner prompt job on `pawd`.
    Run {
        prompt: String,
        #[arg(short, long)]
        profile: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let request = match cli.command {
        Command::Status => IpcRequest::Status,
        Command::Jobs { limit } => IpcRequest::ListJobs { limit },
        Command::Logs { job_id } => IpcRequest::JobLogs { job_id },
        Command::Approve { id, destructive } => IpcRequest::Approve {
            id,
            destructive_override: destructive,
        },
        Command::Reject { id, reason } => IpcRequest::Reject { id, reason },
        Command::Cancel { job_id } => IpcRequest::CancelJob { job_id },
        Command::Run { prompt, profile } => IpcRequest::RunPrompt { prompt, profile },
    };

    let socket_path = PathBuf::from(expand_tilde(&cli.socket));
    let response = send_ipc_request(&socket_path, &request)?;
    print_response(&response)?;
    Ok(())
}

fn send_ipc_request(socket_path: &PathBuf, request: &IpcRequest) -> Result<IpcResponse> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "failed to connect to pawd at {} (is pawd running?)",
            socket_path.display()
        )
    })?;
    let io_timeout = Some(std::time::Duration::from_secs(15));
    stream.set_read_timeout(io_timeout)?;
    stream.set_write_timeout(io_timeout)?;
    let payload = serde_json::to_string(request)?;
    writeln!(stream, "{payload}")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let response: IpcResponse =
        serde_json::from_str(line.trim()).context("invalid JSON response from pawd")?;
    Ok(response)
}

fn print_response(response: &IpcResponse) -> Result<()> {
    match response {
        IpcResponse::Status(s) => {
            println!("node: {}", s.node_name);
            println!("schema_version: {}", s.schema_version);
            println!("surfaces: {:?}", s.active_surfaces);
            println!("plugins: {:?}", s.registered_plugins);
            println!("profiles: {:?}", s.configured_profiles);
        }
        IpcResponse::Jobs { jobs } => {
            if jobs.is_empty() {
                println!("no jobs recorded");
                return Ok(());
            }
            for job in jobs {
                println!(
                    "{}  {:16}  steps={:<3}  {}",
                    job.id,
                    job.status.as_str(),
                    job.step_count,
                    job.title
                );
            }
        }
        IpcResponse::JobLogs { job, steps } => {
            println!("job {} ({}) — {}", job.id, job.status.as_str(), job.title);
            for step in steps {
                println!(
                    "  #{:<2} [{}] {}ms ${:.4}  {}",
                    step.step_index,
                    step.tool_name,
                    step.latency_ms,
                    step.cost_usd,
                    step.output_summary
                );
            }
        }
        IpcResponse::Ack { message } => println!("{message}"),
        IpcResponse::JobSubmitted { job } => {
            println!("queued job {} ({})", job.id, job.title);
        }
        IpcResponse::Error { message } => anyhow::bail!("{message}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_error_response_returns_err_for_nonzero_exit() {
        let err = print_response(&IpcResponse::Error {
            message: "daemon unhealthy".into(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("daemon unhealthy"));
    }
}
