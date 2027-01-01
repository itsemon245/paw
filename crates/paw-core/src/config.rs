use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ipc::expand_tilde;
use crate::types::RiskTier;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("missing environment variable `{var}` referenced by `{field}`")]
    MissingEnv { field: String, var: String },
    #[error("invalid configuration in `{field}`: {reason}")]
    Validation { field: String, reason: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PawConfig {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub channels: ChannelsConfig,
    #[serde(default)]
    pub brains: BrainsConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub nodes: NodesConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
}

/// Where memory files live and how many facts a job may receive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    /// Folder holding the Markdown memory files. Defaults to `<state_dir>/memory`.
    #[serde(default)]
    pub dir: Option<String>,
    /// Most facts added to one job's prompt. `0` turns recall off.
    #[serde(default = "default_recall_limit")]
    pub recall_limit: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            dir: None,
            recall_limit: default_recall_limit(),
        }
    }
}

fn default_recall_limit() -> usize {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_gateway_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub auth_token: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_gateway_bind_addr(),
            auth_token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodesConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_nodes_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub shared_token: String,
    /// Minimum risk tier enforced on all remote node tools unless overridden in `tool_overrides`.
    #[serde(default = "default_node_min_risk_tier")]
    pub default_min_risk_tier: RiskTier,
    /// Explicit per-tool risk-tier overrides for remote node tools.
    #[serde(default)]
    pub tool_overrides: BTreeMap<String, RiskTier>,
    /// Idle read timeout (seconds) before a silent remote node session is evicted.
    #[serde(default = "default_node_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

impl Default for NodesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_nodes_bind_addr(),
            shared_token: String::new(),
            default_min_risk_tier: default_node_min_risk_tier(),
            tool_overrides: BTreeMap::new(),
            idle_timeout_secs: default_node_idle_timeout_secs(),
        }
    }
}

fn default_gateway_bind_addr() -> String {
    "127.0.0.1:8787".into()
}

fn default_nodes_bind_addr() -> String {
    "127.0.0.1:8788".into()
}

fn default_node_min_risk_tier() -> RiskTier {
    RiskTier::Tier2ExternalEffect
}

fn default_node_idle_timeout_secs() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_node_name")]
    pub node_name: String,
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
    #[serde(default = "default_socket_path")]
    pub socket_path: String,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default)]
    pub log_format: LogFormat,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            node_name: default_node_name(),
            state_dir: default_state_dir(),
            socket_path: default_socket_path(),
            log_level: default_log_level(),
            log_format: LogFormat::Pretty,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Pretty,
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_daily_budget_usd")]
    pub daily_budget_usd: f64,
    #[serde(default = "default_max_job_steps")]
    pub max_job_steps: u32,
    #[serde(default = "default_protected_paths")]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub allowed_repos: Vec<String>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            daily_budget_usd: default_daily_budget_usd(),
            max_job_steps: default_max_job_steps(),
            protected_paths: default_protected_paths(),
            allowed_repos: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub telegram: Option<TelegramChannelConfig>,
    #[serde(default)]
    pub discord: Option<DiscordChannelConfig>,
    #[serde(default)]
    pub matrix: Option<MatrixChannelConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub owner_chat_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub owner_user_id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default = "default_discord_api_base")]
    pub api_base: String,
}

impl Default for DiscordChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token: String::new(),
            owner_user_id: String::new(),
            channel_id: String::new(),
            api_base: default_discord_api_base(),
        }
    }
}

fn default_discord_api_base() -> String {
    "https://discord.com/api/v10".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub homeserver_url: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub owner_user_id: String,
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrainsConfig {
    #[serde(default)]
    pub profiles: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub backends: BTreeMap<String, BrainBackendConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrainBackendConfig {
    CliAgy {
        command: String,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
    CliClaude {
        command: String,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
    OpenaiCompat {
        base_url: String,
        model: String,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginsConfig {
    #[serde(default)]
    pub enabled: Vec<String>,
    #[serde(default)]
    pub mcp: Vec<McpPluginConfig>,
    #[serde(default)]
    pub settings: BTreeMap<String, toml::Value>,
    #[serde(skip)]
    resolved_secrets: Vec<String>,
}

impl PluginsConfig {
    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled.iter().any(|entry| entry == name)
    }

    pub fn plugin_settings(&self, name: &str) -> Option<&toml::Value> {
        self.settings.get(name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpPluginConfig {
    pub name: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub socket_path: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_mcp_max_risk_tier")]
    pub max_risk_tier: RiskTier,
    #[serde(default)]
    pub tool_overrides: BTreeMap<String, RiskTier>,
}

/// Default user configuration file path (`~/.config/paw/config.toml`).
pub const DEFAULT_CONFIG_PATH: &str = "~/.config/paw/config.toml";
/// Default user secret environment file path (`~/.config/paw/pawd.env`).
pub const DEFAULT_ENV_PATH: &str = "~/.config/paw/pawd.env";

impl PawConfig {
    /// Folder holding the Markdown memory files, with `~/` expanded.
    pub fn memory_dir(&self) -> PathBuf {
        match &self.memory.dir {
            Some(dir) => PathBuf::from(expand_tilde(dir)),
            None => PathBuf::from(expand_tilde(&self.daemon.state_dir)).join("memory"),
        }
    }

    /// Load, interpolate `${ENV_VAR}` secrets, and validate a configuration file.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::load_from_path_with_env(path, None)
    }

    /// Load a configuration file while resolving `${ENV_VAR}` placeholders from the current
    /// process environment first, falling back to an optional `pawd.env` file.
    pub fn load_from_path_with_env(
        path: impl AsRef<Path>,
        env_file: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let file_env = match env_file {
            Some(env_path) => load_env_file(env_path)?,
            None => BTreeMap::new(),
        };
        Self::parse_and_resolve(&raw, |var| {
            std::env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| file_env.get(var).cloned())
        })
    }

    /// Parse TOML text and resolve secret env placeholders using a custom lookup function.
    pub fn parse_and_resolve<F>(raw: &str, env_lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg: Self = toml::from_str(raw)?;
        cfg.resolve_secrets(&env_lookup)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn resolve_secrets<F>(&mut self, env_lookup: &F) -> Result<(), ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(tg) = &mut self.channels.telegram
            && tg.enabled
        {
            tg.bot_token =
                resolve_env_value(&tg.bot_token, "channels.telegram.bot_token", env_lookup)?;
        }
        if let Some(dc) = &mut self.channels.discord
            && dc.enabled
        {
            dc.bot_token =
                resolve_env_value(&dc.bot_token, "channels.discord.bot_token", env_lookup)?;
        }
        if let Some(mx) = &mut self.channels.matrix
            && mx.enabled
        {
            mx.access_token =
                resolve_env_value(&mx.access_token, "channels.matrix.access_token", env_lookup)?;
        }

        for (name, backend) in &mut self.brains.backends {
            if let BrainBackendConfig::OpenaiCompat {
                api_key: Some(key), ..
            } = backend
            {
                let field = format!("brains.backends.{name}.api_key");
                *key = resolve_env_value(key, &field, env_lookup)?;
            }
        }

        self.plugins.resolved_secrets.clear();
        let enabled_plugins = self.plugins.enabled.clone();
        for (plugin_name, value) in &mut self.plugins.settings {
            if !enabled_plugins.iter().any(|name| name == plugin_name) {
                continue;
            }
            let prefix = format!("plugins.settings.{plugin_name}");
            resolve_toml_value_secrets(
                value,
                &prefix,
                false,
                env_lookup,
                &mut self.plugins.resolved_secrets,
            )?;
        }

        for mcp in &mut self.plugins.mcp {
            let mcp_name = mcp.name.clone();
            for (env_key, env_val) in &mut mcp.env {
                let field = format!("plugins.mcp.{mcp_name}.env.{env_key}");
                let was_placeholder = is_env_placeholder(env_val);
                let resolved = resolve_env_value(env_val, &field, env_lookup)?;
                if (was_placeholder || looks_like_secret_key(env_key)) && !resolved.is_empty() {
                    self.plugins.resolved_secrets.push(resolved.clone());
                }
                *env_val = resolved;
            }
        }

        if self.gateway.enabled {
            self.gateway.auth_token =
                resolve_env_value(&self.gateway.auth_token, "gateway.auth_token", env_lookup)?;
        }
        if self.nodes.enabled {
            self.nodes.shared_token =
                resolve_env_value(&self.nodes.shared_token, "nodes.shared_token", env_lookup)?;
        }

        Ok(())
    }

    /// Validate invariants across profiles, policy limits, enabled channels, and MCP plugins.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.daemon.node_name.trim().is_empty() {
            return Err(ConfigError::Validation {
                field: "daemon.node_name".into(),
                reason: "node_name cannot be empty".into(),
            });
        }
        if self.policy.daily_budget_usd < 0.0 || !self.policy.daily_budget_usd.is_finite() {
            return Err(ConfigError::Validation {
                field: "policy.daily_budget_usd".into(),
                reason: "must be a non-negative finite number".into(),
            });
        }
        if self.policy.max_job_steps == 0 {
            return Err(ConfigError::Validation {
                field: "policy.max_job_steps".into(),
                reason: "must be greater than zero".into(),
            });
        }

        self.validate_channels()?;

        for (profile, chain) in &self.brains.profiles {
            if chain.is_empty() {
                return Err(ConfigError::Validation {
                    field: format!("brains.profiles.{profile}"),
                    reason: "profile fallback list cannot be empty".into(),
                });
            }
            for backend_name in chain {
                if !self.brains.backends.contains_key(backend_name) {
                    return Err(ConfigError::Validation {
                        field: format!("brains.profiles.{profile}"),
                        reason: format!("references unknown backend `{backend_name}`"),
                    });
                }
            }
        }

        self.validate_mcp_plugins()?;
        self.validate_network_surfaces()?;
        Ok(())
    }

    fn validate_channels(&self) -> Result<(), ConfigError> {
        if let Some(tg) = &self.channels.telegram
            && tg.enabled
        {
            if tg.bot_token.trim().is_empty() {
                return Err(ConfigError::Validation {
                    field: "channels.telegram.bot_token".into(),
                    reason: "must be set when Telegram channel is enabled".into(),
                });
            }
            if tg.owner_chat_id == 0 {
                return Err(ConfigError::Validation {
                    field: "channels.telegram.owner_chat_id".into(),
                    reason: "must be a non-zero verified owner chat ID when enabled".into(),
                });
            }
        }

        if let Some(dc) = &self.channels.discord
            && dc.enabled
        {
            validate_non_empty_token(&dc.bot_token, "channels.discord.bot_token")?;
            validate_discord_snowflake(&dc.owner_user_id, "channels.discord.owner_user_id")?;
            validate_discord_snowflake(&dc.channel_id, "channels.discord.channel_id")?;
            validate_http_url(&dc.api_base, "channels.discord.api_base")?;
        }

        if let Some(mx) = &self.channels.matrix
            && mx.enabled
        {
            validate_http_url(&mx.homeserver_url, "channels.matrix.homeserver_url")?;
            validate_non_empty_token(&mx.access_token, "channels.matrix.access_token")?;
            validate_matrix_id(&mx.owner_user_id, '@', "channels.matrix.owner_user_id")?;
            validate_matrix_id(&mx.room_id, '!', "channels.matrix.room_id")?;
        }

        Ok(())
    }

    fn validate_network_surfaces(&self) -> Result<(), ConfigError> {
        if self.gateway.enabled {
            validate_socket_addr(&self.gateway.bind_addr, "gateway.bind_addr")?;
            validate_secret_token(&self.gateway.auth_token, "gateway.auth_token")?;
        }
        if self.nodes.enabled {
            validate_socket_addr(&self.nodes.bind_addr, "nodes.bind_addr")?;
            validate_secret_token(&self.nodes.shared_token, "nodes.shared_token")?;
            if self.nodes.idle_timeout_secs == 0 {
                return Err(ConfigError::Validation {
                    field: "nodes.idle_timeout_secs".into(),
                    reason: "must be greater than zero".into(),
                });
            }
        }
        if self.gateway.enabled
            && self.nodes.enabled
            && self.gateway.bind_addr.trim() == self.nodes.bind_addr.trim()
        {
            return Err(ConfigError::Validation {
                field: "nodes.bind_addr".into(),
                reason: "cannot match gateway.bind_addr when both listeners are enabled".into(),
            });
        }
        Ok(())
    }

    fn validate_mcp_plugins(&self) -> Result<(), ConfigError> {
        let mut seen_mcp = std::collections::BTreeSet::new();
        for mcp in &self.plugins.mcp {
            if mcp.name.trim().is_empty() {
                return Err(ConfigError::Validation {
                    field: "plugins.mcp.name".into(),
                    reason: "MCP plugin name cannot be empty".into(),
                });
            }
            if !seen_mcp.insert(mcp.name.clone()) {
                return Err(ConfigError::Validation {
                    field: format!("plugins.mcp.{}", mcp.name),
                    reason: "duplicate MCP plugin name".into(),
                });
            }
            if mcp.timeout_secs == 0 {
                return Err(ConfigError::Validation {
                    field: format!("plugins.mcp.{}.timeout_secs", mcp.name),
                    reason: "must be greater than zero".into(),
                });
            }
            match mcp.transport.as_str() {
                "stdio" => {
                    if mcp
                        .command
                        .as_deref()
                        .is_none_or(|cmd| cmd.trim().is_empty())
                    {
                        return Err(ConfigError::Validation {
                            field: format!("plugins.mcp.{}.command", mcp.name),
                            reason: "stdio transport requires a non-empty `command`".into(),
                        });
                    }
                }
                "unix" => {
                    if mcp
                        .socket_path
                        .as_deref()
                        .is_none_or(|path| path.trim().is_empty())
                    {
                        return Err(ConfigError::Validation {
                            field: format!("plugins.mcp.{}.socket_path", mcp.name),
                            reason: "unix transport requires a non-empty `socket_path`".into(),
                        });
                    }
                }
                other => {
                    return Err(ConfigError::Validation {
                        field: format!("plugins.mcp.{}.transport", mcp.name),
                        reason: format!(
                            "unsupported MCP transport `{other}` (expected `stdio` or `unix`)"
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Collect all active secret values so the logging/storage redactor scrubs them automatically.
    pub fn collect_secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if let Some(tg) = &self.channels.telegram
            && tg.enabled
            && !tg.bot_token.is_empty()
        {
            secrets.push(tg.bot_token.clone());
        }
        if let Some(dc) = &self.channels.discord
            && dc.enabled
            && !dc.bot_token.is_empty()
        {
            secrets.push(dc.bot_token.clone());
        }
        if let Some(mx) = &self.channels.matrix
            && mx.enabled
            && !mx.access_token.is_empty()
        {
            secrets.push(mx.access_token.clone());
        }
        for backend in self.brains.backends.values() {
            if let BrainBackendConfig::OpenaiCompat {
                api_key: Some(key), ..
            } = backend
                && !key.is_empty()
            {
                secrets.push(key.clone());
            }
        }
        for secret in &self.plugins.resolved_secrets {
            if !secret.is_empty() {
                secrets.push(secret.clone());
            }
        }
        if self.gateway.enabled && !self.gateway.auth_token.is_empty() {
            secrets.push(self.gateway.auth_token.clone());
        }
        if self.nodes.enabled && !self.nodes.shared_token.is_empty() {
            secrets.push(self.nodes.shared_token.clone());
        }
        secrets
    }
}

fn validate_non_empty_token(raw: &str, field: &str) -> Result<(), ConfigError> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must be non-empty without whitespace or control characters".into(),
        });
    }
    Ok(())
}

fn validate_discord_snowflake(raw: &str, field: &str) -> Result<(), ConfigError> {
    if raw.is_empty() || raw.len() > 22 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must be a numeric Discord snowflake ID (1-22 digits)".into(),
        });
    }
    Ok(())
}

fn validate_http_url(raw: &str, field: &str) -> Result<(), ConfigError> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '?' | '#'))
    {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must be a clean URL without whitespace, userinfo, query, or fragment".into(),
        });
    }
    let (is_http, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (false, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (true, r)
    } else {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must start with https:// (or loopback http://)".into(),
        });
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(ConfigError::Validation {
                field: field.into(),
                reason: "unterminated IPv6 host literal".into(),
            });
        };
        let port = if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else if tail.is_empty() {
            None
        } else {
            return Err(ConfigError::Validation {
                field: field.into(),
                reason: "invalid authority after IPv6 literal".into(),
            });
        };
        (ipv6, port)
    } else if let Some((h, p)) = authority.split_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must include a non-empty host".into(),
        });
    }
    if let Some(port_str) = port_opt
        && !port_str.parse::<u16>().is_ok_and(|p| p > 0)
    {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "invalid port in URL authority".into(),
        });
    }
    if is_http && !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "plaintext http:// is only allowed for loopback hosts; use https://".into(),
        });
    }
    Ok(())
}

fn validate_matrix_id(raw: &str, sigil: char, field: &str) -> Result<(), ConfigError> {
    let valid = raw.starts_with(sigil)
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace())
        && raw[sigil.len_utf8()..]
            .split_once(':')
            .is_some_and(|(local, server)| !local.is_empty() && !server.is_empty());
    if !valid {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: format!("must be a valid Matrix identifier starting with `{sigil}`"),
        });
    }
    Ok(())
}

fn validate_socket_addr(raw: &str, field: &str) -> Result<(), ConfigError> {
    if raw.trim().parse::<std::net::SocketAddr>().is_err() {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: format!("`{raw}` is not a valid IP:port socket address"),
        });
    }
    Ok(())
}

fn validate_secret_token(raw: &str, field: &str) -> Result<(), ConfigError> {
    if raw.len() < 16 {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must be at least 16 characters when enabled".into(),
        });
    }
    if raw.trim() != raw || raw.chars().any(char::is_control) {
        return Err(ConfigError::Validation {
            field: field.into(),
            reason: "must not contain leading/trailing whitespace or control characters".into(),
        });
    }
    Ok(())
}

fn is_env_placeholder(raw: &str) -> bool {
    raw.starts_with("${") && raw.ends_with('}')
}

fn looks_like_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("api_key")
        || lower.ends_with("_key")
        || lower.contains("auth")
        || lower.contains("cookie")
        || lower.contains("credential")
        || lower.contains("bearer")
}

fn resolve_toml_value_secrets<F>(
    value: &mut toml::Value,
    field: &str,
    secret_key: bool,
    env_lookup: &F,
    collected: &mut Vec<String>,
) -> Result<(), ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match value {
        toml::Value::String(raw) => {
            let was_placeholder = is_env_placeholder(raw);
            let resolved = resolve_env_value(raw, field, env_lookup)?;
            if (was_placeholder || secret_key) && !resolved.is_empty() {
                collected.push(resolved.clone());
            }
            *raw = resolved;
        }
        toml::Value::Array(items) => {
            for (idx, item) in items.iter_mut().enumerate() {
                let child_field = format!("{field}[{idx}]");
                resolve_toml_value_secrets(item, &child_field, secret_key, env_lookup, collected)?;
            }
        }
        toml::Value::Table(table) => {
            for (key, entry) in table.iter_mut() {
                let child_field = format!("{field}.{key}");
                let is_secret = secret_key || looks_like_secret_key(key);
                resolve_toml_value_secrets(entry, &child_field, is_secret, env_lookup, collected)?;
            }
        }
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_) => {}
    }
    Ok(())
}

/// Resolve a `${VAR}` placeholder if present; literal strings pass through unchanged.
pub fn resolve_env_value<F>(raw: &str, field: &str, env_lookup: &F) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(var) = raw.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let var = var.trim();
        if var.is_empty() {
            return Err(ConfigError::Validation {
                field: field.to_owned(),
                reason: "empty environment variable placeholder".into(),
            });
        }
        return env_lookup(var)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| ConfigError::MissingEnv {
                field: field.to_owned(),
                var: var.to_owned(),
            });
    }
    Ok(raw.to_owned())
}

fn default_node_name() -> String {
    "core".into()
}
fn default_state_dir() -> String {
    "~/.local/share/paw".into()
}
fn default_socket_path() -> String {
    "~/.local/state/paw/pawd.sock".into()
}
fn default_log_level() -> String {
    "info".into()
}
fn default_daily_budget_usd() -> f64 {
    10.0
}
fn default_max_job_steps() -> u32 {
    40
}
fn default_protected_paths() -> Vec<String> {
    vec![
        "crates/paw-policy".into(),
        "crates/paw-harness".into(),
        "deploy".into(),
        ".agents".into(),
        ".githooks".into(),
        "~/.ssh".into(),
    ]
}
fn default_timeout_secs() -> u64 {
    300
}
fn default_mcp_transport() -> String {
    "stdio".into()
}
fn default_mcp_timeout_secs() -> u64 {
    30
}
fn default_mcp_max_risk_tier() -> RiskTier {
    RiskTier::Tier2ExternalEffect
}

/// Parse a `KEY=VALUE` environment file (ignoring comments/blank lines, supporting optional
/// `export` prefixes and matching single/double quotes).
pub fn parse_env_file(raw: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map_or(trimmed, str::trim);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let valid_key = key
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_key {
            continue;
        }
        let val = value.trim();
        let unquoted = if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        vars.insert(key.to_owned(), unquoted.to_owned());
    }
    vars
}

/// Load a `pawd.env` file safely (returns an empty map if absent; rejects symlinks).
pub fn load_env_file(path: &Path) -> Result<BTreeMap<String, String>, ConfigError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ConfigError::Validation {
                    field: "env_file".into(),
                    reason: format!("refusing to read symlinked env file `{}`", path.display()),
                });
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(parse_env_file(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_telegram_does_not_require_env_var() {
        let toml = r#"
[channels.telegram]
enabled = false
bot_token = "${PAW_TELEGRAM_BOT_TOKEN}"
owner_chat_id = 0
"#;
        let cfg = PawConfig::parse_and_resolve(toml, |_| None).expect("should parse");
        assert_eq!(cfg.collect_secrets(), Vec::<String>::new());
    }

    #[test]
    fn enabled_telegram_resolves_env_secret_and_registers_it() {
        let toml = r#"
[channels.telegram]
enabled = true
bot_token = "${PAW_TELEGRAM_BOT_TOKEN}"
owner_chat_id = 123456789
"#;
        let cfg = PawConfig::parse_and_resolve(toml, |k| {
            (k == "PAW_TELEGRAM_BOT_TOKEN").then(|| "987654:ABC-secret-token-xyz".into())
        })
        .expect("should resolve");
        assert_eq!(cfg.collect_secrets(), vec!["987654:ABC-secret-token-xyz"]);
    }

    #[test]
    fn enabled_telegram_fails_when_env_var_missing() {
        let toml = r#"
[channels.telegram]
enabled = true
bot_token = "${PAW_TELEGRAM_BOT_TOKEN}"
owner_chat_id = 123456789
"#;
        let err = PawConfig::parse_and_resolve(toml, |_| None).unwrap_err();
        assert!(
            matches!(err, ConfigError::MissingEnv { ref var, .. } if var == "PAW_TELEGRAM_BOT_TOKEN")
        );
    }

    #[test]
    fn profile_referencing_unknown_backend_fails_validation() {
        let toml = r#"
[brains.profiles]
fast = ["does_not_exist"]
"#;
        let err = PawConfig::parse_and_resolve(toml, |_| None).unwrap_err();
        assert!(matches!(err, ConfigError::Validation { .. }));
    }

    #[test]
    fn disabled_plugin_settings_skip_env_resolution_while_enabled_registers_secrets() {
        let disabled_toml = r#"
[plugins]
enabled = []

[plugins.settings.slack]
app_token = "${PAW_SLACK_APP_TOKEN}"
bot_token = "${PAW_SLACK_BOT_TOKEN}"
owner_user_id = "U12345"
"#;
        let disabled = PawConfig::parse_and_resolve(disabled_toml, |_| None).expect("disabled ok");
        assert_eq!(disabled.collect_secrets(), Vec::<String>::new());

        let enabled_toml = r#"
[plugins]
enabled = ["slack"]

[plugins.settings.slack]
app_token = "${PAW_SLACK_APP_TOKEN}"
bot_token = "xoxb-literal-secret-value"
owner_user_id = "U12345"
"#;
        let enabled = PawConfig::parse_and_resolve(enabled_toml, |k| {
            (k == "PAW_SLACK_APP_TOKEN").then(|| "xapp-resolved-secret-value".into())
        })
        .expect("enabled ok");
        let secrets = enabled.collect_secrets();
        assert!(secrets.contains(&"xapp-resolved-secret-value".to_owned()));
        assert!(secrets.contains(&"xoxb-literal-secret-value".to_owned()));
        assert!(!secrets.contains(&"U12345".to_owned()));
    }

    #[test]
    fn mcp_config_validates_transport_targets_and_resolves_env_secrets() {
        let bad_unix = r#"
[[plugins.mcp]]
name = "local_sock"
transport = "unix"
"#;
        assert!(matches!(
            PawConfig::parse_and_resolve(bad_unix, |_| None).unwrap_err(),
            ConfigError::Validation { .. }
        ));

        let valid_mcp = r#"
[[plugins.mcp]]
name = "github"
command = "github-mcp-server"
transport = "stdio"
timeout_secs = 15
max_risk_tier = "tier2_external"
[plugins.mcp.env]
GITHUB_TOKEN = "${PAW_GH_TOKEN}"
[plugins.mcp.tool_overrides]
"github.delete_branch" = "tier3_destructive"
"#;
        let cfg = PawConfig::parse_and_resolve(valid_mcp, |k| {
            (k == "PAW_GH_TOKEN").then(|| "ghp_super_secret_token_12345".into())
        })
        .expect("valid mcp");
        assert_eq!(cfg.plugins.mcp.len(), 1);
        assert_eq!(cfg.collect_secrets(), vec!["ghp_super_secret_token_12345"]);
    }

    #[test]
    fn gateway_and_nodes_config_validate_addrs_tokens_and_collect_secrets() {
        let valid = r#"
[gateway]
enabled = true
bind_addr = "127.0.0.1:8787"
auth_token = "${PAW_GW_TOKEN}"

[nodes]
enabled = true
bind_addr = "127.0.0.1:8788"
shared_token = "${PAW_NODE_TOKEN}"
"#;
        let cfg = PawConfig::parse_and_resolve(valid, |k| match k {
            "PAW_GW_TOKEN" => Some("gateway-secret-token-123456".into()),
            "PAW_NODE_TOKEN" => Some("node-shared-token-123456".into()),
            _ => None,
        })
        .expect("valid gateway+nodes");
        assert_eq!(
            cfg.nodes.default_min_risk_tier,
            RiskTier::Tier2ExternalEffect
        );
        let secrets = cfg.collect_secrets();
        assert!(secrets.contains(&"gateway-secret-token-123456".to_owned()));
        assert!(secrets.contains(&"node-shared-token-123456".to_owned()));

        for bad in [
            "[gateway]\nenabled = true\nbind_addr = \"not-an-addr\"\nauth_token = \"0123456789abcdef\"\n",
            "[gateway]\nenabled = true\nbind_addr = \"127.0.0.1:8787\"\nauth_token = \"short\"\n",
            "[gateway]\nenabled = true\nbind_addr = \"127.0.0.1:8787\"\nauth_token = \" 0123456789abcdef \"\n",
            "[gateway]\nenabled = true\nbind_addr = \"127.0.0.1:8787\"\nauth_token = \"0123456789abcdef\"\n[nodes]\nenabled = true\nbind_addr = \"127.0.0.1:8787\"\nshared_token = \"fedcba9876543210\"\n",
        ] {
            assert!(
                matches!(
                    PawConfig::parse_and_resolve(bad, |_| None).unwrap_err(),
                    ConfigError::Validation { .. }
                ),
                "expected validation failure for:\n{bad}"
            );
        }
    }

    #[test]
    fn discord_and_matrix_channel_configs_validate_and_collect_secrets() {
        let valid = r#"
[channels.discord]
enabled = true
bot_token = "${PAW_DISCORD_TOKEN}"
owner_user_id = "123456789012345678"
channel_id = "987654321098765432"

[channels.matrix]
enabled = true
homeserver_url = "https://matrix.example.org"
access_token = "${PAW_MATRIX_TOKEN}"
owner_user_id = "@owner:example.org"
room_id = "!pawroom:example.org"
"#;
        let cfg = PawConfig::parse_and_resolve(valid, |k| match k {
            "PAW_DISCORD_TOKEN" => Some("discord-bot-secret-token-xyz".into()),
            "PAW_MATRIX_TOKEN" => Some("syt_matrix_access_secret_xyz".into()),
            _ => None,
        })
        .expect("valid discord + matrix");
        let secrets = cfg.collect_secrets();
        assert!(secrets.contains(&"discord-bot-secret-token-xyz".to_owned()));
        assert!(secrets.contains(&"syt_matrix_access_secret_xyz".to_owned()));

        for bad in [
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"not-a-snowflake\"\nchannel_id = \"12345\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok en\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"ftp://discord.com\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"https://user:pass@discord.com/api\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"https://discord.com/api?x=1\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"https://discord.com/api#frag\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"https://:8080\"\n",
            "[channels.discord]\nenabled = true\nbot_token = \"tok\"\nowner_user_id = \"12345\"\nchannel_id = \"12345\"\napi_base = \"http://remote.example.org/api\"\n",
            "[channels.matrix]\nenabled = true\nhomeserver_url = \"https://m.example\"\naccess_token = \"tok\"\nowner_user_id = \"owner:example\"\nroom_id = \"!r:example\"\n",
            "[channels.matrix]\nenabled = true\nhomeserver_url = \"https://m.example\"\naccess_token = \"tok\"\nowner_user_id = \"@owner:example\"\nroom_id = \"#alias:example\"\n",
            "[channels.matrix]\nenabled = true\nhomeserver_url = \"http://matrix.example.org\"\naccess_token = \"tok\"\nowner_user_id = \"@owner:example\"\nroom_id = \"!r:example\"\n",
        ] {
            assert!(
                matches!(
                    PawConfig::parse_and_resolve(bad, |_| None).unwrap_err(),
                    ConfigError::Validation { .. }
                ),
                "expected validation failure for:\n{bad}"
            );
        }

        // Loopback http:// is permitted for local testing/proxies.
        let loopback = r#"
[channels.discord]
enabled = true
bot_token = "tok"
owner_user_id = "12345"
channel_id = "67890"
api_base = "http://127.0.0.1:8080/api/v10"
"#;
        assert!(PawConfig::parse_and_resolve(loopback, |_| None).is_ok());
    }

    #[test]
    fn env_file_parses_quotes_comments_and_resolves_config_without_mutating_process_env() {
        let parsed = parse_env_file(
            "# comment\n\nPAW_GATEWAY_TOKEN=\"0123456789abcdef\"\nexport PAW_NODE_TOKEN='fedcba9876543210'\nPLAIN=value\n",
        );
        assert_eq!(
            parsed.get("PAW_GATEWAY_TOKEN").map(String::as_str),
            Some("0123456789abcdef")
        );
        assert_eq!(
            parsed.get("PAW_NODE_TOKEN").map(String::as_str),
            Some("fedcba9876543210")
        );
        assert_eq!(parsed.get("PLAIN").map(String::as_str), Some("value"));

        let tmp = std::env::temp_dir().join(format!("paw-env-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).expect("mkdir");
        let cfg_path = tmp.join("config.toml");
        let env_path = tmp.join("pawd.env");
        fs::write(
            &cfg_path,
            "[gateway]\nenabled = true\nbind_addr = \"127.0.0.1:8787\"\nauth_token = \"${PAW_TEST_GW_TOK}\"\n",
        )
        .expect("write cfg");
        fs::write(&env_path, "PAW_TEST_GW_TOK=super-secret-env-token-1234\n").expect("write env");

        let cfg = PawConfig::load_from_path_with_env(&cfg_path, Some(&env_path)).expect("load");
        assert_eq!(cfg.gateway.auth_token, "super-secret-env-token-1234");
        assert!(
            cfg.collect_secrets()
                .contains(&"super-secret-env-token-1234".to_owned())
        );

        // Missing env file returns empty map cleanly; invalid keys are ignored.
        assert!(
            load_env_file(&tmp.join("missing.env"))
                .expect("missing")
                .is_empty()
        );
        let tab_parsed = parse_env_file("export\tGOOD_KEY=ok\n1BAD=nope\n");
        assert_eq!(tab_parsed.get("GOOD_KEY").map(String::as_str), Some("ok"));
        assert!(!tab_parsed.contains_key("1BAD"));

        // Symlinked env files are rejected.
        #[cfg(unix)]
        {
            let link_path = tmp.join("link.env");
            std::os::unix::fs::symlink(&env_path, &link_path).expect("symlink");
            assert!(matches!(
                load_env_file(&link_path).unwrap_err(),
                ConfigError::Validation { .. }
            ));
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}
