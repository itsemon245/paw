use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use paw_core::{ApprovalDecision, DaemonStatus, IpcRequest, IpcResponse, JobStatus, TrustLevel};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::dispatch::DaemonContext;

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

/// Serve a single newline-delimited JSON-RPC client connection.
pub async fn handle_client(stream: UnixStream, ctx: Arc<DaemonContext>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    while reader.read_line(&mut line).await? > 0 {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            line.clear();
            continue;
        }
        let response = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => dispatch_request(req, &ctx).await,
            Err(err) => IpcResponse::Error {
                message: format!("invalid IPC request JSON: {err}"),
            },
        };
        let encoded = serde_json::to_string(&response)?;
        write_half.write_all(encoded.as_bytes()).await?;
        write_half.write_all(b"\n").await?;
        write_half.flush().await?;
        line.clear();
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
        IpcRequest::CancelJob { job_id } => {
            let res = ctx.runtime.store.lock().await.update_job_status(
                job_id,
                JobStatus::Cancelled,
                Utc::now(),
            );
            match res {
                Ok(true) => IpcResponse::Ack {
                    message: format!("cancelled job `{job_id}`"),
                },
                Ok(false) => IpcResponse::Error {
                    message: format!("job `{job_id}` not found"),
                },
                Err(err) => IpcResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        IpcRequest::RunPrompt { prompt, profile } => match ctx
            .submit_and_spawn_job(&prompt, profile, TrustLevel::OwnerDirect)
            .await
        {
            Ok(job) => IpcResponse::JobSubmitted { job },
            Err(err) => IpcResponse::Error {
                message: err.to_string(),
            },
        },
    }
}

pub async fn run_ipc_loop(listener: UnixListener, ctx: Arc<DaemonContext>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let c = Arc::clone(&ctx);
                tokio::spawn(async move {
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
            },
        )
        .await;
        assert!(matches!(submitted, IpcResponse::JobSubmitted { .. }));

        let listed = send_recv(&mut client, &IpcRequest::ListJobs { limit: 10 }).await;
        assert!(matches!(listed, IpcResponse::Jobs { ref jobs } if jobs.len() == 1));

        server_handle.abort();
        let _ = fs::remove_file(&sock_path);
    }
}
