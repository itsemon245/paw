use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use paw_channels::ChannelHub;
use paw_core::{
    ApprovalDecision, DaemonStatus, IpcRequest, IpcResponse, Job, JobStatus, TrustLevel,
};
use paw_runtime::Runtime;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{info, warn};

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
pub async fn handle_client(
    stream: UnixStream,
    runtime: Arc<Runtime>,
    hub: Arc<ChannelHub>,
) -> Result<()> {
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
            Ok(req) => dispatch_request(req, &runtime, &hub).await,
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

async fn dispatch_request(request: IpcRequest, runtime: &Runtime, hub: &ChannelHub) -> IpcResponse {
    match request {
        IpcRequest::Status => {
            let schema_version = runtime.store.lock().await.schema_version();
            let plugins = runtime
                .plugins
                .list()
                .iter()
                .map(|p| p.name.clone())
                .collect();
            IpcResponse::Status(DaemonStatus {
                node_name: runtime.config.daemon.node_name.clone(),
                schema_version,
                active_surfaces: hub.active_surface_names(),
                registered_plugins: plugins,
                configured_profiles: runtime.brain.profile_names(),
            })
        }
        IpcRequest::ListJobs { limit } => {
            let result = runtime.store.lock().await.list_jobs(limit);
            match result {
                Ok(jobs) => IpcResponse::Jobs { jobs },
                Err(err) => IpcResponse::Error {
                    message: err.to_string(),
                },
            }
        }
        IpcRequest::JobLogs { job_id } => {
            let store = runtime.store.lock().await;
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
        } => {
            handle_approval_decision(
                runtime,
                id,
                &ApprovalDecision::Approved,
                destructive_override,
                "approved",
            )
            .await
        }
        IpcRequest::Reject { id, reason } => {
            handle_approval_decision(
                runtime,
                id,
                &ApprovalDecision::Rejected { reason },
                false,
                "rejected",
            )
            .await
        }
        IpcRequest::CancelJob { job_id } => {
            let res = runtime.store.lock().await.update_job_status(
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
        IpcRequest::RunPrompt { prompt, profile } => {
            handle_run_prompt(runtime, hub, &prompt, profile).await
        }
    }
}

async fn handle_run_prompt(
    runtime: &Runtime,
    hub: &ChannelHub,
    prompt: &str,
    profile: Option<String>,
) -> IpcResponse {
    let title = prompt.chars().take(72).collect::<String>();
    let job = Job::new(title, TrustLevel::OwnerDirect);
    if let Err(err) = runtime.store.lock().await.create_job(&job) {
        return IpcResponse::Error {
            message: err.to_string(),
        };
    }
    let selected_profile = profile.unwrap_or_else(|| "balanced".into());
    hub.broadcast_job_card(&job, &format!("queued on profile `{selected_profile}`"))
        .await;
    info!(job_id = %job.id, profile = %selected_profile, "queued owner prompt job via IPC");
    IpcResponse::JobSubmitted { job }
}

async fn handle_approval_decision(
    runtime: &Runtime,
    id: uuid::Uuid,
    decision: &ApprovalDecision,
    destructive_override: bool,
    verb: &str,
) -> IpcResponse {
    let res = runtime.store.lock().await.decide_approval(
        id,
        decision,
        TrustLevel::OwnerDirect,
        destructive_override,
        Utc::now(),
    );
    match res {
        Ok(grant) => {
            info!(
                approval_id = %grant.id,
                job_id = %grant.job_id,
                decision = verb,
                "owner recorded approval decision via IPC"
            );
            IpcResponse::Ack {
                message: format!("{verb} `{}` for tool `{}`", grant.id, grant.tool_name),
            }
        }
        Err(err) => IpcResponse::Error {
            message: err.to_string(),
        },
    }
}

pub async fn run_ipc_loop(listener: UnixListener, runtime: Arc<Runtime>, hub: Arc<ChannelHub>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let rt = Arc::clone(&runtime);
                let h = Arc::clone(&hub);
                tokio::spawn(async move {
                    if let Err(err) = handle_client(stream, rt, h).await {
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
    use paw_core::{PawConfig, Redactor};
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
        let hub = Arc::new(ChannelHub::new());
        let server_handle = tokio::spawn(run_ipc_loop(listener, runtime, hub));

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
