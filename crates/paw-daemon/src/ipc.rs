use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use paw_core::{ApprovalDecision, DaemonStatus, IpcRequest, IpcResponse, TrustLevel};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::dispatch::DaemonContext;

const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_IPC_CLIENTS: usize = 32;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Bind an owner-only (`0600`) Unix domain socket for local `paw` CLI control.
pub fn bind_socket(socket_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        fs::remove_file(socket_path)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serve a single newline-delimited JSON-RPC client connection with bounded line size and timeouts.
pub async fn handle_client(stream: UnixStream, ctx: Arc<DaemonContext>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut raw = Vec::new();

    loop {
        raw.clear();
        let read_res = tokio::time::timeout(
            IPC_IO_TIMEOUT,
            (&mut reader)
                .take((MAX_IPC_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut raw),
        )
        .await;
        let bytes = match read_res {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => anyhow::bail!("IPC client read timed out"),
        };
        if bytes > MAX_IPC_LINE_BYTES {
            let err_resp = IpcResponse::Error {
                message: format!("IPC request exceeded {MAX_IPC_LINE_BYTES}-byte limit"),
            };
            let encoded = serde_json::to_string(&err_resp)?;
            let _ = tokio::time::timeout(IPC_IO_TIMEOUT, async {
                write_half.write_all(encoded.as_bytes()).await?;
                write_half.write_all(b"\n").await?;
                write_half.flush().await
            })
            .await;
            anyhow::bail!("IPC client exceeded maximum request line size");
        }
        let line = String::from_utf8_lossy(&raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => dispatch_request(req, &ctx).await,
            Err(err) => IpcResponse::Error {
                message: format!("invalid IPC request JSON: {err}"),
            },
        };
        let encoded = serde_json::to_string(&response)?;
        tokio::time::timeout(IPC_IO_TIMEOUT, async {
            write_half.write_all(encoded.as_bytes()).await?;
            write_half.write_all(b"\n").await?;
            write_half.flush().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("IPC client write timed out"))??;
    }
    Ok(())
}

async fn dispatch_request(request: IpcRequest, ctx: &Arc<DaemonContext>) -> IpcResponse {
    match request {
        IpcRequest::Status => {
            let schema_version = ctx.runtime.store.lock().await.schema_version();
            let plugins = ctx
                .runtime
                .plugins
                .list()
                .iter()
                .map(|p| p.name.clone())
                .collect();
            IpcResponse::Status(DaemonStatus {
                node_name: ctx.runtime.config.daemon.node_name.clone(),
                schema_version,
                active_surfaces: ctx.hub.active_surface_names(),
                registered_plugins: plugins,
                configured_profiles: ctx.runtime.brain.profile_names(),
            })
        }
        IpcRequest::ListJobs { limit } => {
            let result = ctx.runtime.store.lock().await.list_jobs(limit);
            match result {
                Ok(jobs) => IpcResponse::Jobs { jobs },
                Err(err) => IpcResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        IpcRequest::JobLogs { job_id } => {
            let store = ctx.runtime.store.lock().await;
            match store.get_job(job_id) {
                Ok(Some(job)) => match store.list_job_steps(job_id) {
                    Ok(steps) => IpcResponse::JobLogs { job, steps },
                    Err(err) => IpcResponse::Error {
                        message: err.to_string(),
                    },
                },
                Ok(None) => IpcResponse::Error {
                    message: format!("job `{job_id}` not found"),
                },
                Err(err) => IpcResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        IpcRequest::Approve {
            id,
            destructive_override,
        } => match ctx
            .record_and_resume_approval(id, &ApprovalDecision::Approved, destructive_override)
            .await
        {
            Ok(message) => IpcResponse::Ack { message },
            Err(err) => IpcResponse::Error {
                message: err.to_string(),
            },
        },
        IpcRequest::Reject { id, reason } => match ctx
            .record_and_resume_approval(id, &ApprovalDecision::Rejected { reason }, false)
            .await
        {
            Ok(message) => IpcResponse::Ack { message },
            Err(err) => IpcResponse::Error {
                message: err.to_string(),
            },
        },
        IpcRequest::CancelJob { job_id } => match ctx.cancel_job_by_id(job_id).await {
            Ok(true) => IpcResponse::Ack {
                message: format!("cancelled job `{job_id}`"),
            },
            Ok(false) => IpcResponse::Error {
                message: format!("job `{job_id}` not found"),
            },
            Err(err) => IpcResponse::Error {
                message: err.to_string(),
            },
        },
        IpcRequest::RunPrompt {
            prompt,
            profile,
            workspace,
        } => match ctx
            .submit_and_spawn_job(&prompt, profile, TrustLevel::OwnerDirect, workspace)
            .await
        {
            Ok(job) => IpcResponse::JobSubmitted { job },
            Err(err) => IpcResponse::Error {
                message: err.to_string(),
            },
        },
        IpcRequest::MemorySearch { query, limit } => handle_memory_search(&query, limit, ctx).await,
        IpcRequest::ConsolidateMemory => handle_consolidate_memory(ctx).await,
    }
}

async fn handle_memory_search(query: &str, limit: usize, ctx: &Arc<DaemonContext>) -> IpcResponse {
    let res = ctx
        .runtime
        .store
        .lock()
        .await
        .search_memory_hybrid(query, None, limit.min(100));
    match res {
        Ok(hits) => IpcResponse::MemoryHits {
            hits: hits
                .into_iter()
                .map(|h| paw_core::MemoryHitSummary {
                    scope: h.fact.scope,
                    key: h.fact.key,
                    content: h.fact.content,
                    score: h.rrf_score,
                })
                .collect(),
        },
        Err(err) => IpcResponse::Error {
            message: err.to_string(),
        },
    }
}

async fn handle_consolidate_memory(ctx: &Arc<DaemonContext>) -> IpcResponse {
    match ctx.consolidate_memory(24).await {
        Ok(report) => IpcResponse::Ack {
            message: format!(
                "consolidated {} jobs, {} facts for {}",
                report.jobs_consolidated, report.facts_extracted, report.day
            ),
        },
        Err(err) => IpcResponse::Error {
            message: err.to_string(),
        },
    }
}

pub async fn run_ipc_loop(listener: UnixListener, ctx: Arc<DaemonContext>) {
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CLIENTS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    warn!("IPC concurrency limit reached; dropping client connection");
                    continue;
                };
                let c = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = handle_client(stream, c).await {
                        warn!(error = %err, "IPC client session ended with error");
                    }
                });
            }
            Err(err) => {
                warn!(error = %err, "IPC accept error");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_channels::ChannelHub;
    use paw_core::{PawConfig, Redactor};
    use paw_plugins::BuiltinHandles;
    use paw_runtime::Runtime;
    use uuid::Uuid;

    async fn send_recv(stream: &mut UnixStream, req: &IpcRequest) -> IpcResponse {
        let line = format!("{}\n", serde_json::to_string(req).expect("serialize"));
        stream.write_all(line.as_bytes()).await.expect("write");
        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.expect("read");
        serde_json::from_str::<IpcResponse>(resp_line.trim()).expect("parse resp")
    }

    #[tokio::test]
    async fn unix_socket_ipc_handles_status_run_and_list_jobs() {
        let sock_path = std::env::temp_dir().join(format!("paw-ipc-{}.sock", Uuid::new_v4()));
        let listener = bind_socket(&sock_path).expect("bind socket");

        let mode = fs::metadata(&sock_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let runtime = Arc::new(
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt"),
        );
        let ctx = Arc::new(DaemonContext {
            runtime,
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });
        let server_handle = tokio::spawn(run_ipc_loop(listener, ctx));

        let mut client = UnixStream::connect(&sock_path).await.expect("connect");

        let status = send_recv(&mut client, &IpcRequest::Status).await;
        assert!(matches!(status, IpcResponse::Status(s) if s.node_name == "core"));

        let submitted = send_recv(
            &mut client,
            &IpcRequest::RunPrompt {
                prompt: "check staging".into(),
                profile: None,
                workspace: Some("company".into()),
            },
        )
        .await;
        assert!(matches!(submitted, IpcResponse::JobSubmitted { .. }));

        let listed = send_recv(&mut client, &IpcRequest::ListJobs { limit: 10 }).await;
        assert!(matches!(listed, IpcResponse::Jobs { ref jobs }
            if jobs.len() == 1 && jobs[0].workspace.as_deref() == Some("company")));

        server_handle.abort();
        let _ = fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn unix_socket_ipc_handles_memory_consolidate_and_hybrid_search() {
        let tmp = std::env::temp_dir().join(format!("paw-ipc-mem-{}", Uuid::new_v4()));
        let mem_dir = tmp.join("memory");
        fs::create_dir_all(&mem_dir).expect("mkdir memory");
        fs::write(
            mem_dir.join("profile.md"),
            "# Profile\n\n- **language**: Rust systems programming\n",
        )
        .expect("write profile");

        let sock_path = tmp.join("pawd.sock");
        let listener = bind_socket(&sock_path).expect("bind socket");

        let mut cfg = PawConfig::default();
        cfg.daemon.state_dir = tmp.to_string_lossy().into_owned();
        let runtime = Arc::new(Runtime::new_in_memory(cfg, Redactor::default()).expect("rt"));
        let ctx = Arc::new(DaemonContext {
            runtime,
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });
        let server_handle = tokio::spawn(run_ipc_loop(listener, ctx));
        let mut client = UnixStream::connect(&sock_path).await.expect("connect");

        let cons = send_recv(&mut client, &IpcRequest::ConsolidateMemory).await;
        assert!(
            matches!(cons, IpcResponse::Ack { ref message } if message.contains("consolidated"))
        );

        let hits = send_recv(
            &mut client,
            &IpcRequest::MemorySearch {
                query: "Rust systems".into(),
                limit: usize::MAX,
            },
        )
        .await;
        assert!(
            matches!(hits, IpcResponse::MemoryHits { ref hits } if hits.iter().any(|h| h.key == "language"))
        );

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn run_prompt_redacts_secret_token_in_job_submitted_response() {
        let sock_path =
            std::env::temp_dir().join(format!("paw-ipc-redact-{}.sock", Uuid::new_v4()));
        let listener = bind_socket(&sock_path).expect("bind socket");

        let runtime = Arc::new(
            Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt"),
        );
        let ctx = Arc::new(DaemonContext {
            runtime,
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(crate::nodes::NodeRegistry::new()),
            redactor: Redactor::default(),
        });
        let server_handle = tokio::spawn(run_ipc_loop(listener, ctx));
        let mut client = UnixStream::connect(&sock_path).await.expect("connect");

        let secret = "sk-ant-api03-supersecret1234567890abcdef";
        let submitted = send_recv(
            &mut client,
            &IpcRequest::RunPrompt {
                prompt: format!("deploy using {secret} to staging"),
                profile: None,
                workspace: None,
            },
        )
        .await;
        match submitted {
            IpcResponse::JobSubmitted { job } => {
                assert!(job.title.contains("[REDACTED]"), "title was: {}", job.title);
                assert!(!job.title.contains(secret));
                assert!(!job.title.contains("supersecret"));
            }
            other => panic!("expected JobSubmitted, got {other:?}"),
        }

        server_handle.abort();
        let _ = fs::remove_file(&sock_path);
    }
}
