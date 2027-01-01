use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use paw_channels::{ChannelError, UiSurface};
use paw_core::{
    ApprovalDecision, ApprovalRequest, DaemonStatus, Job, MemoryHitSummary, Redactor, TrustLevel,
};
use ring::digest::{Context as DigestContext, SHA1_FOR_LEGACY_USE_ONLY};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::dispatch::DaemonContext;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Constant-time secret token comparison using `ring::hmac::verify` (hides both length and bytes).
pub fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"paw-token-verify-v1");
    let expected_tag = hmac::sign(&key, expected.as_bytes());
    hmac::verify(&key, provided.as_bytes(), expected_tag.as_ref()).is_ok()
}

/// `UiSurface` backed by a broadcast channel consumed by authenticated Gateway WebSocket clients
/// (dedicated Android companion app, Wayland HUD, or web dashboards).
pub struct GatewaySurface {
    tx: broadcast::Sender<String>,
    redactor: Redactor,
}

impl GatewaySurface {
    pub fn new(redactor: Redactor, capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        Self { tx, redactor }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    fn emit(&self, payload: &Value) {
        let encoded = self.redactor.redact(&payload.to_string());
        let _ = self.tx.send(encoded);
    }
}

#[async_trait]
impl UiSurface for GatewaySurface {
    fn name(&self) -> &'static str {
        "gateway"
    }

    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
        self.emit(&json!({
            "kind": "notification",
            "title": title,
            "body": body,
            "timestamp": Utc::now().to_rfc3339(),
        }));
        Ok(())
    }

    async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError> {
        self.emit(&json!({
            "kind": "job_card",
            "job": job,
            "detail": detail,
            "timestamp": Utc::now().to_rfc3339(),
        }));
        Ok(())
    }

    async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
        self.emit(&json!({
            "kind": "approval_card",
            "approval": req,
            "timestamp": Utc::now().to_rfc3339(),
        }));
        Ok(())
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    body: String,
}

impl HttpResponse {
    fn json(status: u16, reason: &'static str, payload: &Value) -> Self {
        Self {
            status,
            reason,
            body: payload.to_string(),
        }
    }

    fn error(status: u16, reason: &'static str, message: &str) -> Self {
        Self::json(status, reason, &json!({ "error": message }))
    }
}

enum HttpParseError {
    Io(std::io::Error),
    Response(HttpResponse),
}

/// Accept loop serving the authenticated HTTP + WebSocket Gateway API with bounded concurrency.
pub async fn run_gateway_loop(
    listener: TcpListener,
    ctx: Arc<DaemonContext>,
    surface: Arc<GatewaySurface>,
    auth_token: String,
) {
    let token = Arc::new(auth_token);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    warn!("gateway concurrency limit reached; dropping connection");
                    drop(stream);
                    continue;
                };
                let c = Arc::clone(&ctx);
                let s = Arc::clone(&surface);
                let t = Arc::clone(&token);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = handle_connection(stream, c, s, &t).await {
                        debug!(error = %err, "gateway client connection closed");
                    }
                });
            }
            Err(err) => {
                warn!(error = %err, "gateway accept error");
            }
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    ctx: Arc<DaemonContext>,
    surface: Arc<GatewaySurface>,
    expected_token: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let parsed = match tokio::time::timeout(IO_TIMEOUT, read_http_request(&mut reader)).await {
        Ok(Ok(Some(req))) => req,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(HttpParseError::Response(resp))) => {
            return write_http_response(reader.get_mut(), &resp, &ctx.redactor).await;
        }
        Ok(Err(HttpParseError::Io(err))) => return Err(err),
        Err(_) => {
            let resp = HttpResponse::error(408, "Request Timeout", "HTTP read timed out");
            return write_http_response(reader.get_mut(), &resp, &ctx.redactor).await;
        }
    };

    if parsed.method == "GET" && parsed.path == "/healthz" {
        let resp = HttpResponse::json(200, "OK", &json!({ "status": "ok" }));
        return write_http_response(reader.get_mut(), &resp, &ctx.redactor).await;
    }

    if !is_authorized(&parsed.headers, expected_token) {
        let resp = HttpResponse::error(401, "Unauthorized", "missing or invalid bearer token");
        return write_http_response(reader.get_mut(), &resp, &ctx.redactor).await;
    }

    if parsed.method == "GET" && parsed.path == "/v1/events/ws" {
        return upgrade_and_stream_ws(reader, &parsed.headers, surface, &ctx.redactor).await;
    }

    let resp = route_authenticated(&parsed, &ctx).await;
    write_http_response(reader.get_mut(), &resp, &ctx.redactor).await
}

fn is_authorized(headers: &HashMap<String, String>, expected_token: &str) -> bool {
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let Some((scheme, provided)) = auth.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_token_eq(provided.trim(), expected_token)
}

#[derive(Debug, Deserialize)]
struct CreateJobBody {
    prompt: String,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SteerBody {
    message: String,
}

#[derive(Debug, Deserialize)]
struct ApproveBody {
    #[serde(default)]
    destructive_override: bool,
}

#[derive(Debug, Deserialize)]
struct RejectBody {
    #[serde(default)]
    reason: Option<String>,
}

async fn route_authenticated(req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let segments: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["v1", "status"]) => handle_status(ctx).await,
        ("GET", ["v1", "nodes"]) => {
            let nodes = ctx.nodes.list_nodes().await;
            HttpResponse::json(200, "OK", &json!({ "nodes": nodes }))
        }
        ("GET", ["v1", "jobs"]) => handle_list_jobs(req, ctx).await,
        ("POST", ["v1", "jobs"]) => handle_create_job(req, ctx).await,
        ("GET", ["v1", "jobs", id_raw]) => handle_get_job(id_raw, ctx).await,
        ("POST", ["v1", "jobs", id_raw, "cancel"]) => handle_cancel_job(id_raw, ctx).await,
        ("POST", ["v1", "jobs", id_raw, "steer"]) => handle_steer_job(id_raw, req, ctx).await,
        ("GET", ["v1", "approvals"]) => handle_list_approvals(ctx).await,
        ("POST", ["v1", "approvals", id_raw, "approve"]) => handle_approve(id_raw, req, ctx).await,
        ("POST", ["v1", "approvals", id_raw, "reject"]) => handle_reject(id_raw, req, ctx).await,
        ("GET", ["v1", "memory", "search"]) => handle_memory_search(req, ctx).await,
        _ => HttpResponse::error(404, "Not Found", "unknown gateway endpoint"),
    }
}

async fn handle_status(ctx: &Arc<DaemonContext>) -> HttpResponse {
    let schema_version = ctx.runtime.store.lock().await.schema_version();
    let plugins = ctx
        .runtime
        .plugins
        .list()
        .iter()
        .map(|p| p.name.clone())
        .collect();
    let status = DaemonStatus {
        node_name: ctx.runtime.config.daemon.node_name.clone(),
        schema_version,
        active_surfaces: ctx.hub.active_surface_names(),
        registered_plugins: plugins,
        configured_profiles: ctx.runtime.brain.profile_names(),
    };
    HttpResponse::json(200, "OK", &json!(status))
}

async fn handle_list_jobs(req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let limit = req
        .query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .min(100);
    match ctx.runtime.store.lock().await.list_jobs(limit) {
        Ok(jobs) => HttpResponse::json(200, "OK", &json!({ "jobs": jobs })),
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_create_job(req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let Ok(body) = serde_json::from_slice::<CreateJobBody>(&req.body) else {
        return HttpResponse::error(
            400,
            "Bad Request",
            "expected JSON `{prompt, profile?, workspace?}`",
        );
    };
    if body.prompt.trim().is_empty() {
        return HttpResponse::error(400, "Bad Request", "prompt cannot be empty");
    }
    match ctx
        .submit_and_spawn_job(
            &body.prompt,
            body.profile,
            TrustLevel::OwnerDirect,
            body.workspace,
        )
        .await
    {
        Ok(job) => HttpResponse::json(201, "Created", &json!({ "job": job })),
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_get_job(id_raw: &str, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let Ok(job_id) = Uuid::parse_str(id_raw) else {
        return HttpResponse::error(400, "Bad Request", "invalid job UUID");
    };
    let store = ctx.runtime.store.lock().await;
    match store.get_job(job_id) {
        Ok(Some(job)) => match store.list_job_steps(job_id) {
            Ok(steps) => HttpResponse::json(200, "OK", &json!({ "job": job, "steps": steps })),
            Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
        },
        Ok(None) => HttpResponse::error(404, "Not Found", "job not found"),
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_cancel_job(id_raw: &str, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let Ok(job_id) = Uuid::parse_str(id_raw) else {
        return HttpResponse::error(400, "Bad Request", "invalid job UUID");
    };
    match ctx.cancel_job_by_id(job_id).await {
        Ok(true) => HttpResponse::json(200, "OK", &json!({ "cancelled": job_id })),
        Ok(false) => HttpResponse::error(404, "Not Found", "job not found"),
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_steer_job(
    id_raw: &str,
    req: &HttpRequest,
    ctx: &Arc<DaemonContext>,
) -> HttpResponse {
    let Ok(job_id) = Uuid::parse_str(id_raw) else {
        return HttpResponse::error(400, "Bad Request", "invalid job UUID");
    };
    let Ok(body) = serde_json::from_slice::<SteerBody>(&req.body) else {
        return HttpResponse::error(400, "Bad Request", "expected JSON `{message}`");
    };
    if body.message.trim().is_empty() {
        return HttpResponse::error(400, "Bad Request", "steering message cannot be empty");
    }
    match ctx
        .runtime
        .store
        .lock()
        .await
        .add_job_steering(job_id, &body.message, Utc::now())
    {
        Ok(id) => HttpResponse::json(200, "OK", &json!({ "steering_id": id })),
        Err(err) => HttpResponse::error(400, "Bad Request", &err.to_string()),
    }
}

async fn handle_list_approvals(ctx: &Arc<DaemonContext>) -> HttpResponse {
    match ctx.runtime.store.lock().await.list_pending_approvals() {
        Ok(approvals) => HttpResponse::json(200, "OK", &json!({ "approvals": approvals })),
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn handle_approve(id_raw: &str, req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let Ok(id) = Uuid::parse_str(id_raw) else {
        return HttpResponse::error(400, "Bad Request", "invalid approval UUID");
    };
    let body = if req.body.is_empty() {
        ApproveBody {
            destructive_override: false,
        }
    } else if let Ok(parsed) = serde_json::from_slice::<ApproveBody>(&req.body) {
        parsed
    } else {
        return HttpResponse::error(400, "Bad Request", "invalid JSON body");
    };
    match ctx
        .record_and_resume_approval(id, &ApprovalDecision::Approved, body.destructive_override)
        .await
    {
        Ok(message) => HttpResponse::json(200, "OK", &json!({ "message": message })),
        Err(err) => HttpResponse::error(400, "Bad Request", &err.to_string()),
    }
}

async fn handle_reject(id_raw: &str, req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let Ok(id) = Uuid::parse_str(id_raw) else {
        return HttpResponse::error(400, "Bad Request", "invalid approval UUID");
    };
    let body = if req.body.is_empty() {
        RejectBody { reason: None }
    } else if let Ok(parsed) = serde_json::from_slice::<RejectBody>(&req.body) {
        parsed
    } else {
        return HttpResponse::error(400, "Bad Request", "invalid JSON body");
    };
    match ctx
        .record_and_resume_approval(
            id,
            &ApprovalDecision::Rejected {
                reason: body.reason,
            },
            false,
        )
        .await
    {
        Ok(message) => HttpResponse::json(200, "OK", &json!({ "message": message })),
        Err(err) => HttpResponse::error(400, "Bad Request", &err.to_string()),
    }
}

async fn handle_memory_search(req: &HttpRequest, ctx: &Arc<DaemonContext>) -> HttpResponse {
    let query = req.query.get("q").map_or("", String::as_str);
    let limit = req
        .query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(10)
        .min(100);
    match ctx
        .runtime
        .store
        .lock()
        .await
        .search_memory_hybrid(query, None, limit)
    {
        Ok(hits) => {
            let summaries: Vec<MemoryHitSummary> = hits
                .into_iter()
                .map(|h| MemoryHitSummary {
                    scope: h.fact.scope,
                    key: h.fact.key,
                    content: h.fact.content,
                    score: h.rrf_score,
                })
                .collect();
            HttpResponse::json(200, "OK", &json!({ "hits": summaries }))
        }
        Err(err) => HttpResponse::error(500, "Internal Server Error", &err.to_string()),
    }
}

async fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
) -> Result<Option<String>, HttpParseError> {
    let mut buf = Vec::new();
    let limit = (max_bytes + 1) as u64;
    let n = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(HttpParseError::Io)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(HttpParseError::Response(HttpResponse::error(
            431,
            "Request Header Fields Too Large",
            "HTTP headers exceed 16 KiB limit",
        )));
    }
    let line = String::from_utf8(buf).map_err(|_| {
        HttpParseError::Response(HttpResponse::error(
            400,
            "Bad Request",
            "HTTP headers must be valid UTF-8",
        ))
    })?;
    Ok(Some(line))
}

async fn read_http_request(
    reader: &mut BufReader<TcpStream>,
) -> Result<Option<HttpRequest>, HttpParseError> {
    let mut remaining = MAX_HEADER_BYTES;
    let Some(request_line) = read_bounded_line(reader, remaining).await? else {
        return Ok(None);
    };
    remaining = remaining.saturating_sub(request_line.len());

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return Err(HttpParseError::Response(HttpResponse::error(
            400,
            "Bad Request",
            "malformed HTTP/1.x request line",
        )));
    }
    let method = parts[0].to_owned();
    let (path, query) = split_target(parts[1]);

    let mut headers = HashMap::new();
    let mut content_length: Option<usize> = None;
    loop {
        let Some(line) = read_bounded_line(reader, remaining).await? else {
            break;
        };
        remaining = remaining.saturating_sub(line.len());
        if line == "\r\n" || line == "\n" {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(HttpParseError::Response(HttpResponse::error(
                400,
                "Bad Request",
                "malformed HTTP header line",
            )));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_owned();
        if key == "transfer-encoding" {
            return Err(HttpParseError::Response(HttpResponse::error(
                501,
                "Not Implemented",
                "Transfer-Encoding is not supported",
            )));
        }
        if key == "content-length" {
            if content_length.is_some() {
                return Err(HttpParseError::Response(HttpResponse::error(
                    400,
                    "Bad Request",
                    "duplicate Content-Length header",
                )));
            }
            let parsed_len = val.parse::<usize>().map_err(|_| {
                HttpParseError::Response(HttpResponse::error(
                    400,
                    "Bad Request",
                    "invalid Content-Length header",
                ))
            })?;
            content_length = Some(parsed_len);
        }
        headers.insert(key, val);
    }

    let body_len = content_length.unwrap_or(0);
    if body_len > MAX_BODY_BYTES {
        return Err(HttpParseError::Response(HttpResponse::error(
            413,
            "Payload Too Large",
            "HTTP body exceeds 256 KiB limit",
        )));
    }
    let mut body = vec![0_u8; body_len];
    if body_len > 0 {
        reader
            .read_exact(&mut body)
            .await
            .map_err(HttpParseError::Io)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let mut query = HashMap::new();
    let Some((path, qs)) = target.split_once('?') else {
        return (target.to_owned(), query);
    };
    for pair in qs.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    (path.to_owned(), query)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2])) {
                    out.push((hi << 4) | lo);
                    idx += 3;
                } else {
                    out.push(b'%');
                    idx += 1;
                }
            }
            b => {
                out.push(b);
                idx += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    resp: &HttpResponse,
    redactor: &Redactor,
) -> std::io::Result<()> {
    let scrubbed_body = redactor.redact(&resp.body);
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        resp.reason,
        scrubbed_body.len()
    );
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(header.as_bytes()).await?;
        stream.write_all(scrubbed_body.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP write timeout"))?
}

fn validate_ws_upgrade_headers(headers: &HashMap<String, String>) -> Result<&str, &'static str> {
    let upgrade_ok = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let conn_ok = headers.get("connection").is_some_and(|v| {
        v.split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
    });
    let version_ok = headers
        .get("sec-websocket-version")
        .is_some_and(|v| v.trim() == "13");
    if !upgrade_ok || !conn_ok || !version_ok {
        return Err("missing required WebSocket upgrade headers");
    }
    headers
        .get("sec-websocket-key")
        .map(String::as_str)
        .filter(|k| !k.trim().is_empty())
        .ok_or("missing Sec-WebSocket-Key header")
}

async fn upgrade_and_stream_ws(
    mut reader: BufReader<TcpStream>,
    headers: &HashMap<String, String>,
    surface: Arc<GatewaySurface>,
    redactor: &Redactor,
) -> std::io::Result<()> {
    let ws_key = match validate_ws_upgrade_headers(headers) {
        Ok(k) => k,
        Err(msg) => {
            let resp = HttpResponse::error(400, "Bad Request", msg);
            return write_http_response(reader.get_mut(), &resp, redactor).await;
        }
    };
    let accept = compute_ws_accept(ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    tokio::time::timeout(IO_TIMEOUT, async {
        reader.get_mut().write_all(handshake.as_bytes()).await?;
        reader.get_mut().flush().await
    })
    .await
    .map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "WS handshake write timeout")
    })??;

    // Split stream into dedicated reader and writer tasks so select! is 100% cancel-safe.
    let stream = reader.into_inner();
    let (read_half, mut write_half) = stream.into_split();
    let mut ws_reader = BufReader::new(read_half);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<WsClientControl>(16);

    let reader_task = tokio::spawn(async move {
        loop {
            match read_ws_client_control(&mut ws_reader).await {
                Ok(WsClientControl::Close) | Err(_) => {
                    let _ = ctrl_tx.send(WsClientControl::Close).await;
                    break;
                }
                Ok(ctrl) => {
                    if ctrl_tx.send(ctrl).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut rx = surface.subscribe();
    let mut ping_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_PING_INTERVAL,
        WS_PING_INTERVAL,
    );
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut awaiting_pong = false;

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(text) => {
                        if write_ws_server_frame(&mut write_half, 0x81, text.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping_interval.tick() => {
                if awaiting_pong {
                    break;
                }
                if write_ws_server_frame(&mut write_half, 0x89, b"paw").await.is_err() {
                    break;
                }
                awaiting_pong = true;
            }
            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    Some(WsClientControl::Ping(payload)) => {
                        if write_ws_server_frame(&mut write_half, 0x8a, &payload).await.is_err() {
                            break;
                        }
                    }
                    Some(WsClientControl::Pong) => {
                        awaiting_pong = false;
                    }
                    Some(WsClientControl::Ignore) => {}
                    Some(WsClientControl::Close) | None => {
                        let _ = write_ws_server_frame(&mut write_half, 0x88, &[]).await;
                        break;
                    }
                }
            }
        }
    }

    reader_task.abort();
    Ok(())
}

enum WsClientControl {
    Close,
    Ping(Vec<u8>),
    Pong,
    Ignore,
}

async fn read_ws_client_control<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<WsClientControl> {
    let mut head = [0_u8; 2];
    if reader.read_exact(&mut head).await.is_err() {
        return Ok(WsClientControl::Close);
    }
    let fin = (head[0] & 0x80) != 0;
    let rsv = head[0] & 0x70;
    let opcode = head[0] & 0x0f;
    let masked = (head[1] & 0x80) != 0;

    // RFC 6455: client frames MUST be masked and RSV bits must be 0 without negotiated extensions.
    if !masked || rsv != 0 {
        return Ok(WsClientControl::Close);
    }
    let is_control = opcode >= 0x8;
    let mut len = usize::from(head[1] & 0x7f);
    if is_control && (!fin || len >= 126) {
        return Ok(WsClientControl::Close);
    }
    if len == 126 {
        let mut ext = [0_u8; 2];
        reader.read_exact(&mut ext).await?;
        len = usize::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        return Ok(WsClientControl::Close);
    }
    if len > MAX_BODY_BYTES {
        return Ok(WsClientControl::Close);
    }
    let mut mask = [0_u8; 4];
    reader.read_exact(&mut mask).await?;
    let mut payload = vec![0_u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    match opcode {
        0x8 => Ok(WsClientControl::Close),
        0x9 => Ok(WsClientControl::Ping(payload)),
        0xa => Ok(WsClientControl::Pong),
        _ => Ok(WsClientControl::Ignore),
    }
}

async fn write_ws_server_frame<W: AsyncWriteExt + Unpin>(
    stream: &mut W,
    first_byte: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(first_byte);
    if payload.len() < 126 {
        header.push(u8::try_from(payload.len()).unwrap_or(0));
    } else if let Ok(len16) = u16::try_from(payload.len()) {
        header.push(126);
        header.extend_from_slice(&len16.to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(&header).await?;
        stream.write_all(payload).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "WS frame write timeout"))?
}

fn compute_ws_accept(client_key: &str) -> String {
    let mut ctx = DigestContext::new(&SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(client_key.trim().as_bytes());
    ctx.update(WS_GUID.as_bytes());
    let digest = ctx.finish();
    base64_encode(digest.as_ref())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut idx = 0;
    while idx < input.len() {
        let b0 = input[idx];
        let b1 = input.get(idx + 1).copied().unwrap_or(0);
        let b2 = input.get(idx + 2).copied().unwrap_or(0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if idx + 1 < input.len() {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if idx + 2 < input.len() {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        idx += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_channels::ChannelHub;
    use paw_core::{MemoryFact, PawConfig, RiskTier};
    use paw_plugins::BuiltinHandles;
    use paw_runtime::Runtime;

    use crate::nodes::NodeRegistry;

    async fn raw_http_call(addr: std::net::SocketAddr, raw_req: &str) -> (u16, Value) {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(raw_req.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8(raw).expect("utf8");
        let (head, body_str) = text.split_once("\r\n\r\n").expect("split http");
        let status: u16 = head
            .lines()
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("code")
            .parse()
            .expect("u16");
        let json_body: Value = serde_json::from_str(body_str).expect("json body");
        (status, json_body)
    }

    async fn http_call(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, Value) {
        let payload = body.unwrap_or("");
        let auth_hdr = token.map_or_default(|t| format!("Authorization: Bearer {t}\r\n"));
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth_hdr}Content-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        raw_http_call(addr, &req).await
    }

    async fn open_ws_reader(addr: std::net::SocketAddr, token: &str) -> BufReader<TcpStream> {
        let mut ws = TcpStream::connect(addr).await.expect("ws connect");
        let upgrade = format!(
            "GET /v1/events/ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        ws.write_all(upgrade.as_bytes()).await.expect("write ws");
        let mut ws_reader = BufReader::new(ws);
        let mut resp_head = String::new();
        loop {
            let mut line = String::new();
            ws_reader.read_line(&mut line).await.expect("read ws head");
            resp_head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(resp_head.starts_with("HTTP/1.1 101"));
        ws_reader
    }

    async fn read_ws_frame(ws_reader: &mut BufReader<TcpStream>) -> (u8, Vec<u8>) {
        let mut head = [0_u8; 2];
        ws_reader.read_exact(&mut head).await.expect("frame head");
        let mut len = usize::from(head[1] & 0x7f);
        if len == 126 {
            let mut ext = [0_u8; 2];
            ws_reader.read_exact(&mut ext).await.expect("ext");
            len = usize::from(u16::from_be_bytes(ext));
        }
        let mut frame = vec![0_u8; len];
        if len > 0 {
            ws_reader.read_exact(&mut frame).await.expect("frame body");
        }
        (head[0], frame)
    }

    fn build_masked_ws_frame(first_byte: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        let mut out = vec![first_byte, 0x80 | u8::try_from(payload.len()).expect("len")];
        out.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            out.push(*b ^ mask[i % 4]);
        }
        out
    }

    async fn spawn_test_gateway(
        token: &str,
    ) -> (
        std::net::SocketAddr,
        Arc<DaemonContext>,
        tokio::task::JoinHandle<()>,
    ) {
        let redactor = Redactor::new([token.to_owned()]);
        let gw_surface = Arc::new(GatewaySurface::new(redactor.clone(), 32));
        let mut hub = ChannelHub::with_redactor(redactor.clone());
        hub.register(Arc::clone(&gw_surface) as Arc<dyn UiSurface>);

        let runtime =
            Arc::new(Runtime::new_in_memory(PawConfig::default(), redactor.clone()).expect("rt"));
        {
            let mut s = runtime.store.lock().await;
            s.upsert_memory_with_embedding(
                &MemoryFact {
                    id: Uuid::new_v4(),
                    scope: "profile".into(),
                    key: "os".into(),
                    content: "Arch Linux with Hyprland".into(),
                    source: None,
                    verified_on: None,
                    source_job_id: None,
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                },
                None,
            )
            .expect("seed memory");
        }
        let ctx = Arc::new(DaemonContext {
            runtime,
            hub: Arc::new(hub),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes: Arc::new(NodeRegistry::new()),
            redactor,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(run_gateway_loop(
            listener,
            Arc::clone(&ctx),
            gw_surface,
            token.into(),
        ));
        (addr, ctx, server)
    }

    #[tokio::test]
    async fn gateway_enforces_auth_serves_rest_redacts_2xx_and_streams_ws() {
        let token = "super-secret-gateway-token-1234";
        let (addr, ctx, server) = spawn_test_gateway(token).await;

        let (code, body) = http_call(addr, "GET", "/healthz", None, None).await;
        assert_eq!(code, 200);
        assert_eq!(body["status"], "ok");

        let (code, _) = http_call(addr, "GET", "/v1/status", None, None).await;
        assert_eq!(code, 401);
        let (code, _) = http_call(addr, "GET", "/v1/status", Some("wrong-token"), None).await;
        assert_eq!(code, 401);

        let (code, status) = http_call(addr, "GET", "/v1/status", Some(token), None).await;
        assert_eq!(code, 200);
        assert_eq!(status["node_name"], "core");

        let (code, nodes) = http_call(addr, "GET", "/v1/nodes", Some(token), None).await;
        assert_eq!(code, 200);
        assert_eq!(nodes["nodes"].as_array().expect("arr").len(), 0);

        // 2xx job creation response must redact secrets echoed in prompt/title.
        let (code, created) = http_call(
            addr,
            "POST",
            "/v1/jobs",
            Some(token),
            Some(r#"{"prompt":"check build with super-secret-gateway-token-1234"}"#),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!created.to_string().contains(token));
        let job_id = created["job"]["id"].as_str().expect("job id");

        let (code, fetched) = http_call(
            addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(fetched["job"]["id"], job_id);

        let (code, _) = http_call(
            addr,
            "POST",
            &format!("/v1/jobs/{job_id}/steer"),
            Some(token),
            Some(r#"{"message":"focus on unit tests"}"#),
        )
        .await;
        assert_eq!(code, 200);

        let (code, _) = http_call(
            addr,
            "POST",
            &format!("/v1/jobs/{job_id}/cancel"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(code, 200);

        let (code, mem) = http_call(
            addr,
            "GET",
            "/v1/memory/search?q=Hyprland+Linux",
            Some(token),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(mem["hits"][0]["key"], "os");

        // Authenticated WebSocket streams redacted broadcasts and replies to masked Ping with Pong.
        let mut ws_reader = open_ws_reader(addr, token).await;
        ctx.hub
            .notify_all(
                "Build Ready",
                "Staging passed with token super-secret-gateway-token-1234",
            )
            .await;

        let (op, frame) = read_ws_frame(&mut ws_reader).await;
        assert_eq!(op, 0x81);
        let text = String::from_utf8(frame).expect("utf8");
        assert!(text.contains("Build Ready"));
        assert!(!text.contains(token));
        assert!(text.contains("[REDACTED]"));

        let ping = build_masked_ws_frame(0x89, b"hi");
        ws_reader
            .get_mut()
            .write_all(&ping)
            .await
            .expect("write ping");
        let (pong_op, pong_body) = read_ws_frame(&mut ws_reader).await;
        assert_eq!(pong_op, 0x8a);
        assert_eq!(pong_body, b"hi");

        server.abort();
    }

    #[tokio::test]
    async fn gateway_handles_approvals_malformed_http_oversized_limits_and_unmasked_ws() {
        let token = "super-secret-gateway-token-5678";
        let (addr, ctx, server) = spawn_test_gateway(token).await;

        // Seed two pending approvals to verify /v1/approvals list, approve, replay refusal, and reject.
        let job = Job::new("staging push", TrustLevel::ExternalUntrusted);
        let ap1 = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "worktree.push_branch".into(),
            args_hash: "abc".into(),
            summary: "push".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now() + chrono::Duration::minutes(15),
        };
        let ap2 = ApprovalRequest {
            id: Uuid::new_v4(),
            ..ap1.clone()
        };
        {
            let store = ctx.runtime.store.lock().await;
            store.create_job(&job).expect("job");
            store.create_approval(&ap1, Utc::now()).expect("ap1");
            store.create_approval(&ap2, Utc::now()).expect("ap2");
        }

        let (code, list) = http_call(addr, "GET", "/v1/approvals", Some(token), None).await;
        assert_eq!(code, 200);
        assert_eq!(list["approvals"].as_array().expect("arr").len(), 2);

        let (code, _) = http_call(
            addr,
            "POST",
            &format!("/v1/approvals/{}/approve", ap1.id),
            Some(token),
            Some(r#"{"destructive_override":false}"#),
        )
        .await;
        assert_eq!(code, 200);

        // Single-use replay must be rejected.
        let (code, _) = http_call(
            addr,
            "POST",
            &format!("/v1/approvals/{}/approve", ap1.id),
            Some(token),
            None,
        )
        .await;
        assert_eq!(code, 400);

        let (code, _) = http_call(
            addr,
            "POST",
            &format!("/v1/approvals/{}/reject", ap2.id),
            Some(token),
            Some(r#"{"reason":"nope"}"#),
        )
        .await;
        assert_eq!(code, 200);

        // Malformed HTTP & DoS guard checks: bad Content-Length, Transfer-Encoding, 413 body, 431 header.
        let (code, _) = raw_http_call(
            addr,
            "GET /v1/status HTTP/1.1\r\nContent-Length: nope\r\n\r\n",
        )
        .await;
        assert_eq!(code, 400);

        let (code, _) = raw_http_call(
            addr,
            "POST /v1/jobs HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await;
        assert_eq!(code, 501);

        let (code, _) = raw_http_call(
            addr,
            "POST /v1/jobs HTTP/1.1\r\nContent-Length: 9999999\r\n\r\n",
        )
        .await;
        assert_eq!(code, 413);

        let huge_hdr = format!(
            "GET /healthz HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES + 64)
        );
        let (code, _) = raw_http_call(addr, &huge_hdr).await;
        assert_eq!(code, 431);

        // Missing WS upgrade headers returns 400.
        let (code, _) = http_call(addr, "GET", "/v1/events/ws", Some(token), None).await;
        assert_eq!(code, 400);

        // Unmasked client WS frame forces immediate RFC 6455 close frame (0x88).
        let mut ws_reader = open_ws_reader(addr, token).await;
        ws_reader
            .get_mut()
            .write_all(&[0x89, 0x02, b'x', b'y'])
            .await
            .expect("write unmasked");
        let (close_op, _) = read_ws_frame(&mut ws_reader).await;
        assert_eq!(close_op, 0x88);

        server.abort();
    }
}
