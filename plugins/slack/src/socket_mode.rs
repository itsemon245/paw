use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{Event, PluginError, Redactor, TrustLevel};
use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::SlackConfig;
use crate::triage::parse_events_api_message;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Parsed Slack Socket Mode envelope delivered over WebSocket.
#[derive(Debug, Clone, Deserialize)]
pub struct SocketModeEnvelope {
    #[serde(default)]
    pub envelope_id: Option<String>,
    #[serde(rename = "type")]
    pub envelope_type: String,
    #[serde(default)]
    pub payload: Value,
}

/// Action returned from reading one Socket Mode frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketModeStep {
    Event(Event),
    Control { kind: String },
    ReconnectRequested,
    Closed,
}

/// Pluggable Socket Mode connection seam for live `WebSocket` streams and deterministic test stubs.
#[async_trait]
pub trait SocketModeConnection: Send {
    async fn next_envelope(&mut self) -> Result<Option<SocketModeEnvelope>, PluginError>;
    async fn ack(&mut self, envelope_id: &str) -> Result<(), PluginError>;
}

/// Slack Socket Mode listener converting inbound envelopes into `TrustLevel::ExternalUntrusted` events.
pub struct SocketModeListener {
    conn: Box<dyn SocketModeConnection>,
}

impl SocketModeListener {
    pub fn from_connection(conn: Box<dyn SocketModeConnection>) -> Self {
        Self { conn }
    }

    /// Call Slack `apps.connections.open` with `app_token` and establish a WebSocket connection.
    pub async fn connect(config: &SlackConfig, redactor: &Redactor) -> Result<Self, PluginError> {
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let ws_url = open_socket_mode_url(config, timeout, redactor).await?;
        let conn = Rfc6455SocketConnection::connect(&ws_url, timeout).await?;
        info!("connected to Slack Socket Mode WebSocket");
        Ok(Self {
            conn: Box::new(conn),
        })
    }

    /// Receive the next Socket Mode envelope, immediately ACK it, and emit an untrusted `Event`.
    pub async fn next_step(&mut self) -> Result<SocketModeStep, PluginError> {
        let Some(envelope) = self.conn.next_envelope().await? else {
            return Ok(SocketModeStep::Closed);
        };

        // Slack Socket Mode requires acknowledging every envelope_id promptly to avoid retries.
        if let Some(id) = envelope.envelope_id.as_deref() {
            self.conn.ack(id).await?;
        }

        match envelope.envelope_type.as_str() {
            "disconnect" => {
                warn!("Slack Socket Mode requested disconnect/reconnect");
                Ok(SocketModeStep::ReconnectRequested)
            }
            "events_api" => {
                let Some(msg) = parse_events_api_message(&envelope.payload) else {
                    debug!("ignoring non-message Slack events_api payload");
                    return Ok(SocketModeStep::Control {
                        kind: "events_api_ignored".into(),
                    });
                };
                let dedupe_key = format!("slack:{}:{}", msg.channel, msg.ts);
                let kind = if envelope
                    .payload
                    .get("event")
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    == Some("app_mention")
                {
                    "slack.app_mention"
                } else {
                    "slack.message"
                };
                let payload = serde_json::to_value(&msg).map_err(|err| {
                    PluginError::Execution(format!("failed serializing SlackMessage: {err}"))
                })?;

                // Security invariant: every Slack Socket Mode event MUST be ExternalUntrusted.
                let mut event = Event::new(
                    "slack.socket_mode",
                    kind,
                    TrustLevel::ExternalUntrusted,
                    payload,
                );
                event.dedupe_key = Some(dedupe_key);
                Ok(SocketModeStep::Event(event))
            }
            other => Ok(SocketModeStep::Control {
                kind: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ConnectionsOpenResponse {
    ok: bool,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn open_socket_mode_url(
    config: &SlackConfig,
    timeout: Duration,
    redactor: &Redactor,
) -> Result<String, PluginError> {
    if config.app_token.trim().is_empty() {
        return Err(PluginError::Configuration(
            "slack app_token (`xapp-...`) is required for Socket Mode".into(),
        ));
    }
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|err| PluginError::Transport(format!("failed building HTTP client: {err}")))?;
    let endpoint = format!(
        "{}/apps.connections.open",
        config.api_base.trim_end_matches('/')
    );
    let resp = client
        .post(&endpoint)
        .bearer_auth(&config.app_token)
        .send()
        .await
        .map_err(|err| {
            PluginError::Transport(
                redactor.redact(&format!("Slack apps.connections.open failed: {err}")),
            )
        })?;
    let parsed: ConnectionsOpenResponse = resp.json().await.map_err(|err| {
        PluginError::Transport(
            redactor.redact(&format!("invalid apps.connections.open JSON: {err}")),
        )
    })?;
    if !parsed.ok {
        return Err(PluginError::Transport(format!(
            "Slack apps.connections.open rejected: {}",
            parsed.error.unwrap_or_else(|| "unknown_error".into())
        )));
    }
    parsed
        .url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| PluginError::Transport("Slack apps.connections.open returned no url".into()))
}

trait AsyncWsStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncWsStream for T {}

/// Minimal RFC 6455 WebSocket client supporting both `ws://` and `wss://` (via `tokio-rustls`).
pub struct Rfc6455SocketConnection {
    stream: BufReader<Box<dyn AsyncWsStream>>,
}

impl Rfc6455SocketConnection {
    pub async fn connect(ws_url: &str, timeout: Duration) -> Result<Self, PluginError> {
        let parsed = parse_ws_url(ws_url)?;
        let addr = format!("{}:{}", parsed.host, parsed.port);
        let tcp = tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| PluginError::Timeout {
                operation: "slack.socket_mode.connect".into(),
                timeout_secs: timeout.as_secs(),
            })?
            .map_err(|err| {
                PluginError::Transport(format!("WebSocket TCP connect to `{addr}` failed: {err}"))
            })?;

        let stream: Box<dyn AsyncWsStream> = if parsed.tls {
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(build_ring_crypto_provider());
            let tls_cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| PluginError::Transport(format!("TLS protocol setup failed: {err}")))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let server_name = ServerName::try_from(parsed.host.clone()).map_err(|err| {
                PluginError::Configuration(format!("invalid TLS host `{}`: {err}", parsed.host))
            })?;
            let tls_stream = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
                .await
                .map_err(|_| PluginError::Timeout {
                    operation: "slack.socket_mode.tls".into(),
                    timeout_secs: timeout.as_secs(),
                })?
                .map_err(|err| PluginError::Transport(format!("WebSocket TLS failed: {err}")))?;
            Box::new(tls_stream)
        } else {
            Box::new(tcp)
        };

        let mut conn = Self {
            stream: BufReader::new(stream),
        };
        tokio::time::timeout(timeout, conn.perform_handshake(&parsed))
            .await
            .map_err(|_| PluginError::Timeout {
                operation: "slack.socket_mode.handshake".into(),
                timeout_secs: timeout.as_secs(),
            })??;
        Ok(conn)
    }

    async fn perform_handshake(&mut self, url: &ParsedWsUrl) -> Result<(), PluginError> {
        let nonce = *Uuid::new_v4().as_bytes();
        let ws_key = base64_encode(&nonce);
        let expected_accept = compute_ws_accept(&ws_key);

        let host_header = if (url.tls && url.port == 443) || (!url.tls && url.port == 80) {
            url.host.clone()
        } else {
            format!("{}:{}", url.host, url.port)
        };

        let req = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            url.path_and_query
        );

        self.stream
            .get_mut()
            .write_all(req.as_bytes())
            .await
            .map_err(|err| PluginError::Transport(format!("WS handshake write failed: {err}")))?;
        self.stream
            .get_mut()
            .flush()
            .await
            .map_err(|err| PluginError::Transport(format!("WS handshake flush failed: {err}")))?;

        let mut status_line = String::new();
        self.stream
            .read_line(&mut status_line)
            .await
            .map_err(|err| PluginError::Transport(format!("WS handshake read failed: {err}")))?;
        if !status_line.contains(" 101 ") {
            return Err(PluginError::Transport(format!(
                "WebSocket upgrade rejected: {}",
                status_line.trim()
            )));
        }

        let mut accept_ok = false;
        loop {
            let mut header = String::new();
            let n = self.stream.read_line(&mut header).await.map_err(|err| {
                PluginError::Transport(format!("WS handshake header read failed: {err}"))
            })?;
            if n == 0 || header == "\r\n" || header == "\n" {
                break;
            }
            if let Some((name, val)) = header.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && val.trim() == expected_accept
            {
                accept_ok = true;
            }
        }

        if !accept_ok {
            return Err(PluginError::Transport(
                "WebSocket server returned invalid Sec-WebSocket-Accept header".into(),
            ));
        }
        Ok(())
    }

    async fn read_raw_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, PluginError> {
        let mut head = [0_u8; 2];
        let head_res =
            tokio::time::timeout(Duration::from_secs(120), self.stream.read_exact(&mut head)).await;
        match head_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Ok(Err(err)) => {
                return Err(PluginError::Transport(format!(
                    "WS frame header read failed: {err}"
                )));
            }
            Err(_) => {
                return Err(PluginError::Timeout {
                    operation: "slack.socket_mode.read_frame".into(),
                    timeout_secs: 120,
                });
            }
        }

        let fin = (head[0] & 0x80) != 0;
        let opcode = head[0] & 0x0f;
        let masked = (head[1] & 0x80) != 0;
        let len_byte = head[1] & 0x7f;

        let payload_len: usize = match len_byte {
            0..=125 => usize::from(len_byte),
            126 => {
                let mut ext = [0_u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| PluginError::Transport(format!("WS len16 read failed: {e}")))?;
                usize::from(u16::from_be_bytes(ext))
            }
            _ => {
                let mut ext = [0_u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| PluginError::Transport(format!("WS len64 read failed: {e}")))?;
                let raw_len = u64::from_be_bytes(ext);
                usize::try_from(raw_len)
                    .map_err(|_| PluginError::Transport("WS frame length overflows usize".into()))?
            }
        };

        if payload_len > MAX_WS_FRAME_BYTES {
            return Err(PluginError::Transport(format!(
                "WS frame exceeds max allowed size ({MAX_WS_FRAME_BYTES} bytes)"
            )));
        }

        let mask_key = if masked {
            let mut key = [0_u8; 4];
            self.stream
                .read_exact(&mut key)
                .await
                .map_err(|e| PluginError::Transport(format!("WS mask read failed: {e}")))?;
            Some(key)
        } else {
            None
        };

        let mut payload = vec![0_u8; payload_len];
        self.stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| PluginError::Transport(format!("WS payload read failed: {e}")))?;

        if let Some(key) = mask_key {
            for (idx, byte) in payload.iter_mut().enumerate() {
                *byte ^= key[idx % 4];
            }
        }
        Ok(Some((fin, opcode, payload)))
    }

    async fn read_text_frame(&mut self) -> Result<Option<String>, PluginError> {
        let mut assembled: Vec<u8> = Vec::new();
        let mut expecting_continuation = false;

        while let Some((fin, opcode, payload)) = self.read_raw_frame().await? {
            match opcode {
                0x1 => {
                    if expecting_continuation {
                        return Err(PluginError::Transport(
                            "unexpected new text frame before fragmented message completed".into(),
                        ));
                    }
                    if assembled.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        return Err(PluginError::Transport(format!(
                            "WS message exceeds max allowed size ({MAX_WS_FRAME_BYTES} bytes)"
                        )));
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let text = String::from_utf8(assembled).map_err(|e| {
                            PluginError::Transport(format!("WS text frame invalid UTF-8: {e}"))
                        })?;
                        return Ok(Some(text));
                    }
                    expecting_continuation = true;
                }
                0x0 => {
                    if !expecting_continuation {
                        return Err(PluginError::Transport(
                            "unexpected WebSocket continuation frame without initial frame".into(),
                        ));
                    }
                    if assembled.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        return Err(PluginError::Transport(format!(
                            "WS message exceeds max allowed size ({MAX_WS_FRAME_BYTES} bytes)"
                        )));
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let text = String::from_utf8(assembled).map_err(|e| {
                            PluginError::Transport(format!("WS text frame invalid UTF-8: {e}"))
                        })?;
                        return Ok(Some(text));
                    }
                }
                0x8 => return Ok(None),
                0x9 => {
                    // RFC 6455: control frames may interleave between fragments; reply with masked Pong.
                    self.write_masked_frame(0xA, &payload).await?;
                }
                0xA => {}
                other => {
                    debug!(opcode = other, "ignoring unsupported WebSocket opcode");
                }
            }
        }
        Ok(None)
    }

    async fn write_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), PluginError> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));

        let len = payload.len();
        if len < 126 {
            let len_u8 = u8::try_from(len).unwrap_or(0);
            frame.push(0x80 | len_u8);
        } else if let Ok(len_u16) = u16::try_from(len) {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(&len_u16.to_be_bytes());
        } else {
            let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
            frame.push(0x80 | 0x7f);
            frame.extend_from_slice(&len_u64.to_be_bytes());
        }

        let id_bytes = *Uuid::new_v4().as_bytes();
        let mask = [id_bytes[0], id_bytes[1], id_bytes[2], id_bytes[3]];
        frame.extend_from_slice(&mask);
        for (idx, &byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[idx % 4]);
        }

        self.stream
            .get_mut()
            .write_all(&frame)
            .await
            .map_err(|e| PluginError::Transport(format!("WS write failed: {e}")))?;
        self.stream
            .get_mut()
            .flush()
            .await
            .map_err(|e| PluginError::Transport(format!("WS flush failed: {e}")))
    }
}

#[async_trait]
impl SocketModeConnection for Rfc6455SocketConnection {
    async fn next_envelope(&mut self) -> Result<Option<SocketModeEnvelope>, PluginError> {
        let Some(text) = self.read_text_frame().await? else {
            return Ok(None);
        };
        let env: SocketModeEnvelope = serde_json::from_str(&text).map_err(|e| {
            PluginError::Transport(format!("invalid Socket Mode envelope JSON: {e}"))
        })?;
        Ok(Some(env))
    }

    async fn ack(&mut self, envelope_id: &str) -> Result<(), PluginError> {
        let body = json!({ "envelope_id": envelope_id }).to_string();
        self.write_masked_frame(0x1, body.as_bytes()).await
    }
}

struct ParsedWsUrl {
    tls: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_ws_url(raw: &str) -> Result<ParsedWsUrl, PluginError> {
    let (tls, rest, default_port) = if let Some(after) = raw.strip_prefix("wss://") {
        (true, after, 443_u16)
    } else if let Some(after) = raw.strip_prefix("ws://") {
        (false, after, 80_u16)
    } else {
        return Err(PluginError::Configuration(
            "WebSocket URL must start with ws:// or wss://".into(),
        ));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_owned()),
        None => (rest, "/".to_owned()),
    };

    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') => {
            let parsed_port: u16 = p.parse().map_err(|_| {
                PluginError::Configuration(format!("invalid port `{p}` in WebSocket URL"))
            })?;
            (h.to_owned(), parsed_port)
        }
        _ => (authority.to_owned(), default_port),
    };

    if host.is_empty() {
        return Err(PluginError::Configuration(
            "WebSocket URL missing host".into(),
        ));
    }

    Ok(ParsedWsUrl {
        tls,
        host,
        port,
        path_and_query,
    })
}

/// RFC 6455 Sec-WebSocket-Accept = base64(SHA-1(key || GUID)).
pub(crate) fn compute_ws_accept(ws_key: &str) -> String {
    let mut input = Vec::with_capacity(ws_key.len() + WS_GUID.len());
    input.extend_from_slice(ws_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
    base64_encode(digest.as_ref())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, usize::from);
        let b2 = chunk.get(2).copied().map_or(0, usize::from);
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(char::from(TABLE[(n >> 18) & 0x3f]));
        out.push(char::from(TABLE[(n >> 12) & 0x3f]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[(n >> 6) & 0x3f]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[n & 0x3f]));
        } else {
            out.push('=');
        }
    }
    out
}

// Explicit ring-backed CryptoProvider avoids calling rustls 0.23.49's deprecated `ring::default_provider()`
// without introducing lint suppressions or extra crates outside the workspace lockfile.
#[derive(Debug)]
struct RingSystemCrypto;

impl rustls::crypto::SecureRandom for RingSystemCrypto {
    fn fill(&self, buf: &mut [u8]) -> Result<(), rustls::crypto::GetRandomFailed> {
        use ring::rand::SecureRandom as _;
        ring::rand::SystemRandom::new()
            .fill(buf)
            .map_err(|_| rustls::crypto::GetRandomFailed)
    }
}

impl rustls::crypto::KeyProvider for RingSystemCrypto {
    fn load_private_key(
        &self,
        key_der: rustls_pki_types::PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn rustls::sign::SigningKey>, rustls::Error> {
        rustls::crypto::ring::sign::any_supported_type(&key_der)
    }
}

static RING_SIG_ALGS: rustls::crypto::WebPkiSupportedAlgorithms =
    rustls::crypto::WebPkiSupportedAlgorithms {
        all: &[
            webpki::ring::ECDSA_P256_SHA256,
            webpki::ring::ECDSA_P256_SHA384,
            webpki::ring::ECDSA_P384_SHA256,
            webpki::ring::ECDSA_P384_SHA384,
            webpki::ring::ED25519,
            webpki::ring::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
            webpki::ring::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
            webpki::ring::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
            webpki::ring::RSA_PKCS1_2048_8192_SHA256,
            webpki::ring::RSA_PKCS1_2048_8192_SHA384,
            webpki::ring::RSA_PKCS1_2048_8192_SHA512,
        ],
        mapping: &[
            (
                rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
                &[
                    webpki::ring::ECDSA_P384_SHA384,
                    webpki::ring::ECDSA_P256_SHA384,
                ],
            ),
            (
                rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                &[
                    webpki::ring::ECDSA_P256_SHA256,
                    webpki::ring::ECDSA_P384_SHA256,
                ],
            ),
            (rustls::SignatureScheme::ED25519, &[webpki::ring::ED25519]),
            (
                rustls::SignatureScheme::RSA_PSS_SHA512,
                &[webpki::ring::RSA_PSS_2048_8192_SHA512_LEGACY_KEY],
            ),
            (
                rustls::SignatureScheme::RSA_PSS_SHA384,
                &[webpki::ring::RSA_PSS_2048_8192_SHA384_LEGACY_KEY],
            ),
            (
                rustls::SignatureScheme::RSA_PSS_SHA256,
                &[webpki::ring::RSA_PSS_2048_8192_SHA256_LEGACY_KEY],
            ),
            (
                rustls::SignatureScheme::RSA_PKCS1_SHA512,
                &[webpki::ring::RSA_PKCS1_2048_8192_SHA512],
            ),
            (
                rustls::SignatureScheme::RSA_PKCS1_SHA384,
                &[webpki::ring::RSA_PKCS1_2048_8192_SHA384],
            ),
            (
                rustls::SignatureScheme::RSA_PKCS1_SHA256,
                &[webpki::ring::RSA_PKCS1_2048_8192_SHA256],
            ),
        ],
    };

fn build_ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::CryptoProvider {
        cipher_suites: rustls::crypto::ring::DEFAULT_CIPHER_SUITES.to_vec(),
        kx_groups: rustls::crypto::ring::DEFAULT_KX_GROUPS.to_vec(),
        signature_verification_algorithms: RING_SIG_ALGS,
        secure_random: &RingSystemCrypto,
        key_provider: &RingSystemCrypto,
    }
}
