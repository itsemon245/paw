mod memory_eval;
mod ops;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use paw_core::{DEFAULT_CONFIG_PATH, DEFAULT_ENV_PATH, IpcRequest, IpcResponse, expand_tilde};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(name = "paw", version, about = "CLI control surface for pawd")]
struct Cli {
    /// Path to `pawd` Unix socket (overrides `daemon.socket_path` from config).
    #[arg(long, env = "PAW_SOCKET")]
    socket: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Guided first-time setup creating ~/.config/paw/config.toml and 0600 pawd.env.
    Init {
        /// Custom config file path (defaults to ~/.config/paw/config.toml).
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Custom env file path (defaults to ~/.config/paw/pawd.env).
        #[arg(long)]
        env_file: Option<PathBuf>,
        /// Overwrite existing config/env files.
        #[arg(long)]
        force: bool,
        /// Accept defaults without interactive prompts.
        #[arg(long)]
        non_interactive: bool,
    },
    /// Start `pawd` in the background (or via `systemd --user` if enabled).
    Start {
        /// Optional explicit config file path.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// Stop a running `pawd` instance cleanly.
    Stop {
        /// Optional explicit config file path.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// Restart `pawd` cleanly.
    Restart {
        /// Optional explicit config file path.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// Run a single-command health diagnostic (config, brains, daemon IPC, gateway, storage).
    Doctor {
        /// Optional explicit config file path.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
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
        /// Workspace from `workspaces.toml` whose project notes the job may use.
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Search hybrid memory or trigger memory consolidation.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// Hybrid FTS5 + vector search over semantic and episodic memory.
    Search {
        query: String,
        #[arg(short, long, default_value_t = 10)]
        limit: usize,
    },
    /// Run a memory consolidation ("sleep pass") and sync Markdown projections.
    Consolidate,
    /// Score recall against a private file of real questions. Works without `pawd`.
    Eval {
        /// TOML file with `[[case]]` entries: `id`, `prompt`, `expect`, `forbid`, `workspace`, `confirmed`.
        cases: PathBuf,
        /// Memory folder to test. Defaults to the one in the configuration.
        #[arg(long)]
        memory_dir: Option<PathBuf>,
        /// Most facts recalled per case. Defaults to `recall_limit` in the configuration.
        #[arg(short, long)]
        limit: Option<usize>,
        /// Succeed if at least this many cases pass. Defaults to all of them.
        #[arg(long)]
        min_pass: Option<usize>,
        /// Optional explicit config file path.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let socket_override = cli.socket.as_deref();

    let request = match cli.command {
        Command::Init {
            config,
            env_file,
            force,
            non_interactive,
        } => {
            let config_path =
                config.unwrap_or_else(|| PathBuf::from(expand_tilde(DEFAULT_CONFIG_PATH)));
            let env_path =
                env_file.unwrap_or_else(|| PathBuf::from(expand_tilde(DEFAULT_ENV_PATH)));
            return ops::run_init(&ops::InitOptions {
                config_path,
                env_path,
                state_dir: None,
                force,
                non_interactive,
            });
        }
        Command::Start { config } => return ops::run_start(socket_override, config.as_deref()),
        Command::Stop { config } => return ops::run_stop(socket_override, config.as_deref()),
        Command::Restart { config } => return ops::run_restart(socket_override, config.as_deref()),
        Command::Doctor { config } => return ops::run_doctor(socket_override, config.as_deref()),
        Command::Status => IpcRequest::Status,
        Command::Jobs { limit } => IpcRequest::ListJobs { limit },
        Command::Logs { job_id } => IpcRequest::JobLogs { job_id },
        Command::Approve { id, destructive } => IpcRequest::Approve {
            id,
            destructive_override: destructive,
        },
        Command::Reject { id, reason } => IpcRequest::Reject { id, reason },
        Command::Cancel { job_id } => IpcRequest::CancelJob { job_id },
        Command::Run {
            prompt,
            profile,
            workspace,
        } => IpcRequest::RunPrompt {
            prompt,
            profile,
            workspace,
        },
        Command::Memory {
            action: MemoryAction::Search { query, limit },
        } => IpcRequest::MemorySearch { query, limit },
        Command::Memory {
            action: MemoryAction::Consolidate,
        } => IpcRequest::ConsolidateMemory,
        Command::Memory {
            action:
                MemoryAction::Eval {
                    cases,
                    memory_dir,
                    limit,
                    min_pass,
                    config,
                },
        } => {
            let (dir, limit) = match (memory_dir, limit) {
                (Some(dir), Some(limit)) => (dir, limit),
                (dir, limit) => {
                    let settings = ops::load_config_or_default(config.as_deref())?;
                    (
                        dir.unwrap_or_else(|| settings.memory_dir()),
                        limit.unwrap_or(settings.memory.recall_limit),
                    )
                }
            };
            return memory_eval::run(&cases, &dir, limit, min_pass);
        }
    };

    let socket_path = ops::resolve_effective_socket(socket_override, None);
    let response = send_ipc_request(&socket_path, &request)?;
    print_response(&response)?;
    Ok(())
}

pub(crate) fn send_ipc_request(
    socket_path: &std::path::Path,
    request: &IpcRequest,
) -> Result<IpcResponse> {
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
        IpcResponse::MemoryHits { hits } => {
            if hits.is_empty() {
                println!("no matching memory facts");
                return Ok(());
            }
            for hit in hits {
                println!(
                    "[{}:{}] ({:.4}) {}",
                    hit.scope, hit.key, hit.score, hit.content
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
    use paw_core::MemoryHitSummary;

    #[test]
    fn ipc_error_response_returns_err_for_nonzero_exit() {
        let err = print_response(&IpcResponse::Error {
            message: "daemon unhealthy".into(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("daemon unhealthy"));
    }

    #[test]
    fn parses_memory_subcommands_and_prints_memory_hits() {
        let search_cli = Cli::try_parse_from(["paw", "memory", "search", "rust", "--limit", "5"])
            .expect("parse search");
        assert!(matches!(
            search_cli.command,
            Command::Memory {
                action: MemoryAction::Search { ref query, limit: 5 }
            } if query == "rust"
        ));

        let cons_cli = Cli::try_parse_from(["paw", "memory", "consolidate"]).expect("parse cons");
        assert!(matches!(
            cons_cli.command,
            Command::Memory {
                action: MemoryAction::Consolidate
            }
        ));

        print_response(&IpcResponse::MemoryHits {
            hits: vec![MemoryHitSummary {
                scope: "interests".into(),
                key: "focus".into(),
                content: "Rust systems".into(),
                score: 0.032,
            }],
        })
        .expect("print hits");
    }
}
