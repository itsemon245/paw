use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use paw_core::{
    BrainBackendConfig, DEFAULT_CONFIG_PATH, IpcRequest, IpcResponse, PawConfig, Redactor,
    expand_tilde, parse_env_file,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::send_ipc_request;

pub const DEFAULT_SOCKET_STR: &str = "~/.local/state/paw/pawd.sock";
const DAEMON_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const TELEGRAM_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

pub struct InitOptions {
    pub config_path: PathBuf,
    pub env_path: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub force: bool,
    pub non_interactive: bool,
}

struct InitChoices {
    enable_gateway: bool,
    telegram_token: Option<String>,
    telegram_chat_id: i64,
    enable_briefing: bool,
    allowed_repo: Option<String>,
}

/// Resolve the effective Unix socket path with strict precedence:
/// explicit `--socket`/`PAW_SOCKET` > `daemon.socket_path` from config > default socket path.
pub fn resolve_effective_socket(
    socket_override: Option<&str>,
    config_override: Option<&Path>,
) -> PathBuf {
    if let Some(raw) = socket_override {
        return PathBuf::from(expand_tilde(raw));
    }
    let (cfg_path, _) = resolve_config_and_env_paths(config_override);
    if let Some(path) = cfg_path
        && let Some(socket) = read_socket_path_from_config(&path)
    {
        return socket;
    }
    PathBuf::from(expand_tilde(DEFAULT_SOCKET_STR))
}

fn read_socket_path_from_config(path: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed: toml::Value = toml::from_str(&raw).ok()?;
    let socket = parsed
        .get("daemon")
        .and_then(|daemon| daemon.get("socket_path"))
        .and_then(toml::Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    Some(PathBuf::from(expand_tilde(socket)))
}

/// Interactive (or `--non-interactive`) first-time setup creating `~/.config/paw/config.toml`
/// and a `0600` `~/.config/paw/pawd.env` with auto-generated secure tokens.
pub fn run_init(opts: &InitOptions) -> Result<()> {
    ensure_not_symlink(&opts.config_path)?;
    ensure_not_symlink(&opts.env_path)?;

    if !opts.force && (opts.config_path.exists() || opts.env_path.exists()) {
        bail!(
            "config or env file already exists ({}, {}); pass --force to overwrite",
            opts.config_path.display(),
            opts.env_path.display()
        );
    }

    let agy_found = find_on_path("agy");
    let claude_found = find_on_path("claude");
    println!("Detected brain CLIs:");
    println!(
        "  agy:    {}",
        if agy_found {
            "found"
        } else {
            "not found on PATH"
        }
    );
    println!(
        "  claude: {}",
        if claude_found {
            "found"
        } else {
            "not found on PATH"
        }
    );

    let interactive = !opts.non_interactive && io::stdin().is_terminal();
    let choices = if interactive {
        prompt_init_choices()?
    } else {
        InitChoices {
            enable_gateway: true,
            telegram_token: None,
            telegram_chat_id: 0,
            enable_briefing: false,
            allowed_repo: None,
        }
    };

    let gateway_token = generate_secret_token();
    let node_token = generate_secret_token();
    let state_dir_str = opts.state_dir.as_ref().map_or_else(
        || "~/.local/share/paw".into(),
        |p| p.to_string_lossy().into_owned(),
    );

    let config_toml = render_config_toml(&choices, &opts.env_path, &state_dir_str)?;
    let env_text = render_env_file(&choices, &gateway_token, &node_token);

    // Validate in-memory before touching disk so broken files are never left behind.
    let parsed_env = parse_env_file(&env_text);
    let validated = PawConfig::parse_and_resolve(&config_toml, |var| parsed_env.get(var).cloned())
        .context("generated config failed validation")?;

    write_private_file(&opts.config_path, &config_toml)?;
    write_private_file(&opts.env_path, &env_text)?;

    let state_dir = PathBuf::from(expand_tilde(&validated.daemon.state_dir));
    create_private_dir(&state_dir.join("memory"))?;

    println!();
    println!("Initialized paw:");
    println!("  config: {}", opts.config_path.display());
    println!("  env:    {} (0600)", opts.env_path.display());
    println!("  state:  {}", state_dir.display());
    println!();
    println!("Next steps:");
    println!("  paw start     # launch pawd in the background");
    println!("  paw doctor    # verify config, daemon, gateway, and brains");
    println!("  paw status    # inspect running daemon status");
    Ok(())
}

fn prompt_init_choices() -> Result<InitChoices> {
    println!();
    println!("Press Enter to accept defaults (tokens are stored in 0600 pawd.env).");

    let enable_gateway = prompt_yes_no("Enable local Gateway API on 127.0.0.1:8787?", true)?;

    let tg_raw = prompt_line("Telegram Bot token (optional, Enter to skip): ")?;
    let (telegram_token, telegram_chat_id) = if tg_raw.is_empty() {
        (None, 0)
    } else {
        if tg_raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\''))
        {
            bail!("Telegram bot token cannot contain whitespace, quotes, or control characters");
        }
        let mut stdin = io::stdin().lock();
        let mut stdout = io::stdout();
        let chat_id =
            prompt_telegram_setup(&tg_raw, &HttpTelegramSetupApi, &mut stdin, &mut stdout)?;
        (Some(tg_raw), chat_id)
    };

    let enable_briefing = prompt_yes_no("Enable built-in briefing plugin?", false)?;
    let repo_raw = prompt_line("Allowed git repo path for worktree-runner (Enter to skip): ")?;
    let allowed_repo = if repo_raw.is_empty() {
        None
    } else {
        if repo_raw.chars().any(char::is_control) {
            bail!("repo path cannot contain control characters");
        }
        Some(repo_raw)
    };

    Ok(InitChoices {
        enable_gateway,
        telegram_token,
        telegram_chat_id,
        enable_briefing,
        allowed_repo,
    })
}

fn prompt_line(prompt: &str) -> Result<String> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout();
    prompt_line_io(&mut stdin, &mut stdout, prompt)
}

fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout();
    prompt_yes_no_io(&mut stdin, &mut stdout, prompt, default_yes)
}

fn prompt_line_io<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> Result<String> {
    write!(writer, "{prompt}")?;
    writer.flush()?;
    let mut buf = String::new();
    reader.read_line(&mut buf)?;
    Ok(buf.trim().to_owned())
}

fn prompt_yes_no_io<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
    default_yes: bool,
) -> Result<bool> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let ans = prompt_line_io(reader, writer, &format!("{prompt} {hint}: "))?;
    if ans.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(
        ans.to_ascii_lowercase().as_str(),
        "y" | "yes" | "true"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TelegramBotInfo {
    username: Option<String>,
    first_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetectedPrivateChat {
    chat_id: i64,
    username: Option<String>,
    first_name: Option<String>,
}

trait TelegramSetupApi {
    fn get_me(&self, bot_token: &str) -> Result<TelegramBotInfo>;
    fn latest_private_chat(&self, bot_token: &str) -> Result<Option<DetectedPrivateChat>>;
}

#[derive(Debug, Deserialize)]
struct SetupTelegramApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SetupTelegramBot {
    username: Option<String>,
    first_name: String,
}

#[derive(Debug, Deserialize)]
struct SetupTelegramUpdate {
    update_id: i64,
    message: Option<SetupTelegramMessage>,
}

#[derive(Debug, Deserialize)]
struct SetupTelegramMessage {
    chat: SetupTelegramChat,
}

#[derive(Debug, Deserialize)]
struct SetupTelegramChat {
    id: i64,
    #[serde(rename = "type")]
    chat_type: String,
    username: Option<String>,
    first_name: Option<String>,
}

struct HttpTelegramSetupApi;

impl HttpTelegramSetupApi {
    fn call<T: for<'de> Deserialize<'de>>(
        bot_token: &str,
        method: &str,
        payload: Option<&serde_json::Value>,
    ) -> Result<T> {
        // Always scrub the bot token from transport errors so it never appears in terminal output.
        let redactor = Redactor::new(vec![bot_token.to_owned()]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed starting HTTP runtime for Telegram setup")?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(TELEGRAM_SETUP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| anyhow!("{}", redactor.redact(&e.to_string())))?;
            let url = format!("https://api.telegram.org/bot{bot_token}/{method}");
            let request = match payload {
                Some(body) => client.post(&url).json(body),
                None => client.get(&url),
            };
            let resp = request
                .send()
                .await
                .map_err(|e| anyhow!("{}", redactor.redact(&e.to_string())))?;
            let status = resp.status();
            let body = resp
                .text()
                .await
                .map_err(|e| anyhow!("{}", redactor.redact(&e.to_string())))?;
            parse_telegram_api_response(&body, status.is_success(), status.as_u16(), &redactor)
        })
    }
}

impl TelegramSetupApi for HttpTelegramSetupApi {
    fn get_me(&self, bot_token: &str) -> Result<TelegramBotInfo> {
        let bot: SetupTelegramBot = Self::call(bot_token, "getMe", None)?;
        Ok(TelegramBotInfo {
            username: bot.username,
            first_name: bot.first_name,
        })
    }

    fn latest_private_chat(&self, bot_token: &str) -> Result<Option<DetectedPrivateChat>> {
        let payload = serde_json::json!({
            "allowed_updates": ["message"],
            "limit": 100,
        });
        let updates: Vec<SetupTelegramUpdate> =
            Self::call(bot_token, "getUpdates", Some(&payload))?;
        Ok(extract_latest_private_chat(&updates))
    }
}

fn parse_telegram_api_response<T: for<'de> Deserialize<'de>>(
    body: &str,
    status_ok: bool,
    status_code: u16,
    redactor: &Redactor,
) -> Result<T> {
    let parsed: SetupTelegramApiResponse<T> = serde_json::from_str(body)
        .map_err(|_| anyhow!("Telegram API HTTP {status_code}: invalid JSON response"))?;
    if !parsed.ok || !status_ok {
        let desc = parsed
            .description
            .as_deref()
            .unwrap_or("Telegram API request failed");
        bail!("{}", redactor.redact(desc));
    }
    parsed
        .result
        .ok_or_else(|| anyhow!("Telegram API response missing result"))
}

fn extract_latest_private_chat(updates: &[SetupTelegramUpdate]) -> Option<DetectedPrivateChat> {
    updates
        .iter()
        .filter_map(|update| {
            let chat = &update.message.as_ref()?.chat;
            if chat.chat_type != "private" || chat.id == 0 {
                return None;
            }
            Some((
                update.update_id,
                DetectedPrivateChat {
                    chat_id: chat.id,
                    username: chat.username.clone(),
                    first_name: chat.first_name.clone(),
                },
            ))
        })
        .max_by_key(|(update_id, _)| *update_id)
        .map(|(_, chat)| chat)
}

fn format_chat_label(chat: &DetectedPrivateChat) -> String {
    match (&chat.username, &chat.first_name) {
        (Some(user), Some(name)) => format!("@{user} ({name})"),
        (Some(user), None) => format!("@{user}"),
        (None, Some(name)) => name.clone(),
        (None, None) => "private chat".into(),
    }
}

fn prompt_telegram_setup<R: BufRead, W: Write>(
    bot_token: &str,
    api: &dyn TelegramSetupApi,
    reader: &mut R,
    writer: &mut W,
) -> Result<i64> {
    let redactor = Redactor::new(vec![bot_token.to_owned()]);
    match api.get_me(bot_token) {
        Ok(bot) => {
            if let Some(username) = &bot.username {
                writeln!(
                    writer,
                    "Verified Telegram bot: @{username} ({})",
                    bot.first_name
                )?;
            } else {
                writeln!(writer, "Verified Telegram bot: {}", bot.first_name)?;
            }
            let auto_detect = prompt_yes_no_io(
                reader,
                writer,
                "Auto-detect your Telegram owner_chat_id?",
                true,
            )?;
            if auto_detect {
                if let Some(username) = &bot.username {
                    let _ = prompt_line_io(
                        reader,
                        writer,
                        &format!(
                            "Send /start (or any message) to @{username} in Telegram, then press Enter: "
                        ),
                    )?;
                } else {
                    let _ = prompt_line_io(
                        reader,
                        writer,
                        "Send /start (or any message) to your bot in Telegram, then press Enter: ",
                    )?;
                }
                match api.latest_private_chat(bot_token) {
                    Ok(Some(chat)) => {
                        let label = format_chat_label(&chat);
                        let confirmed = prompt_yes_no_io(
                            reader,
                            writer,
                            &format!(
                                "Detected chat ID {} ({label}). Use this as owner_chat_id?",
                                chat.chat_id
                            ),
                            true,
                        )?;
                        if confirmed {
                            return Ok(chat.chat_id);
                        }
                    }
                    Ok(None) => {
                        writeln!(
                            writer,
                            "No recent private message found via Telegram getUpdates; falling back to manual entry."
                        )?;
                    }
                    Err(err) => {
                        writeln!(
                            writer,
                            "Could not fetch Telegram updates ({}); falling back to manual entry.",
                            redactor.redact(&err.to_string())
                        )?;
                    }
                }
            }
        }
        Err(err) => {
            writeln!(
                writer,
                "Could not verify Telegram bot token ({}); falling back to manual chat ID entry.",
                redactor.redact(&err.to_string())
            )?;
        }
    }

    let id_raw = prompt_line_io(
        reader,
        writer,
        "Telegram verified owner chat ID (numeric): ",
    )?;
    let chat_id: i64 = id_raw
        .parse()
        .context("owner chat ID must be a non-zero integer")?;
    if chat_id == 0 {
        bail!("owner chat ID cannot be 0");
    }
    Ok(chat_id)
}

fn generate_secret_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn escape_toml_basic_string(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        bail!("configuration string contains disallowed control characters");
    }
    Ok(raw.replace('\\', "\\\\").replace('"', "\\\""))
}

fn render_config_toml(choices: &InitChoices, env_path: &Path, state_dir: &str) -> Result<String> {
    let escaped_state_dir = escape_toml_basic_string(state_dir)?;
    let allowed_repos = match &choices.allowed_repo {
        Some(repo) => format!("[\"{}\"]", escape_toml_basic_string(repo)?),
        None => "[]".into(),
    };
    let enabled_plugins = if choices.enable_briefing {
        "[\"briefing\"]"
    } else {
        "[]"
    };
    let tg_enabled = choices.telegram_token.is_some();
    let gw_enabled = choices.enable_gateway;

    Ok(format!(
        r#"# paw configuration (generated by `paw init`)
# Secrets live in `{env_display}` (0600) and are expanded via `${{VAR}}`.

[daemon]
node_name = "core"
state_dir = "{escaped_state_dir}"
socket_path = "{DEFAULT_SOCKET_STR}"
log_level = "info"
log_format = "pretty"

[policy]
daily_budget_usd = 10.0
max_job_steps = 40
protected_paths = [
    "crates/paw-policy",
    "crates/paw-harness",
    "deploy",
    ".agents",
    ".githooks",
    "~/.ssh",
]
allowed_repos = {allowed_repos}

[channels.telegram]
enabled = {tg_enabled}
bot_token = "${{PAW_TELEGRAM_BOT_TOKEN}}"
owner_chat_id = {chat_id}

[brains.profiles]
fast = ["agy", "claude"]
balanced = ["agy", "claude"]
reasoning = ["claude", "agy"]
coding = ["claude", "agy"]

[brains.backends.agy]
kind = "cli_agy"
command = "agy"
timeout_secs = 300

[brains.backends.claude]
kind = "cli_claude"
command = "claude"
timeout_secs = 600

[plugins]
enabled = {enabled_plugins}

[gateway]
enabled = {gw_enabled}
bind_addr = "127.0.0.1:8787"
auth_token = "${{PAW_GATEWAY_TOKEN}}"

[nodes]
enabled = false
bind_addr = "127.0.0.1:8788"
shared_token = "${{PAW_NODE_TOKEN}}"
"#,
        env_display = env_path.display(),
        chat_id = choices.telegram_chat_id
    ))
}

fn render_env_file(choices: &InitChoices, gateway_token: &str, node_token: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("# paw secrets (0600 — never commit this file)\n");
    let _ = writeln!(out, "PAW_GATEWAY_TOKEN={gateway_token}");
    let _ = writeln!(out, "PAW_NODE_TOKEN={node_token}");
    if let Some(tg_token) = &choices.telegram_token {
        let _ = writeln!(out, "PAW_TELEGRAM_BOT_TOKEN={tg_token}");
    }
    out
}

/// Start `pawd` in the background (delegating to `systemd --user` when `pawd.service` is enabled).
pub fn run_start(socket_override: Option<&str>, config_override: Option<&Path>) -> Result<()> {
    let socket_path = resolve_effective_socket(socket_override, config_override);
    if config_override.is_none() && is_default_socket(&socket_path) && systemd_service_enabled() {
        run_systemctl("start")?;
        println!("Started pawd via systemd user service (pawd.service).");
        return Ok(());
    }

    if send_ipc_request(&socket_path, &IpcRequest::Status).is_ok() {
        println!("pawd is already running at {}.", socket_path.display());
        return Ok(());
    }

    let pawd_bin = resolve_pawd_binary();
    let log_path = socket_path.with_file_name("pawd.log");
    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_private_dir(parent)?;
    }
    ensure_not_symlink(&log_path)?;
    let mut open_opts = OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let log_file = open_opts
        .open(&log_path)
        .with_context(|| format!("failed opening daemon log {}", log_path.display()))?;
    #[cfg(unix)]
    log_file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = build_daemon_command(
        &pawd_bin,
        config_override,
        Stdio::from(log_file),
        Stdio::from(log_err),
    );

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed spawning `{}` (run `make install` or ensure `pawd` is on PATH)",
            pawd_bin.display()
        )
    })?;

    let deadline = Instant::now() + DAEMON_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!(
                "pawd exited early with status {status}; check log at {}",
                log_path.display()
            );
        }
        if send_ipc_request(&socket_path, &IpcRequest::Status).is_ok() {
            println!(
                "pawd started (pid {}, socket {}, log {}).",
                child.id(),
                socket_path.display(),
                log_path.display()
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    bail!(
        "pawd did not become ready within {}s; check log at {}",
        DAEMON_WAIT_TIMEOUT.as_secs(),
        log_path.display()
    );
}

/// Stop a running `pawd` instance cleanly via `systemd --user` or verified `SIGTERM`.
pub fn run_stop(socket_override: Option<&str>, config_override: Option<&Path>) -> Result<()> {
    let socket_path = resolve_effective_socket(socket_override, config_override);
    if config_override.is_none() && is_default_socket(&socket_path) && systemd_service_enabled() {
        run_systemctl("stop")?;
        println!("Stopped pawd via systemd user service (pawd.service).");
        return Ok(());
    }

    let pid_path = socket_path.with_file_name("pawd.pid");
    if !pid_path.exists() {
        if send_ipc_request(&socket_path, &IpcRequest::Status).is_err() {
            println!("pawd is not running.");
            return Ok(());
        }
        bail!(
            "pawd socket responds at {}, but {} is missing",
            socket_path.display(),
            pid_path.display()
        );
    }
    ensure_not_symlink(&pid_path)?;
    let raw_pid = fs::read_to_string(&pid_path)?;
    let pid: u32 = raw_pid
        .trim()
        .parse()
        .with_context(|| format!("invalid PID in {}", pid_path.display()))?;

    if !pid_looks_like_owned_pawd(pid) {
        fs::remove_file(&pid_path)
            .with_context(|| format!("failed removing stale pid file {}", pid_path.display()))?;
        println!("Cleaned up stale pid file (pid {pid} is not our pawd).");
        return Ok(());
    }

    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .context("failed invoking `kill -TERM`")?;
    if !status.success() {
        bail!("failed sending SIGTERM to pawd (pid {pid})");
    }

    let deadline = Instant::now() + DAEMON_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if !pid_looks_like_owned_pawd(pid) {
            println!("Stopped pawd (pid {pid}).");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    bail!(
        "pawd (pid {pid}) did not exit within {}s",
        DAEMON_WAIT_TIMEOUT.as_secs()
    );
}

/// Restart `pawd` cleanly.
pub fn run_restart(socket_override: Option<&str>, config_override: Option<&Path>) -> Result<()> {
    let socket_path = resolve_effective_socket(socket_override, config_override);
    if config_override.is_none() && is_default_socket(&socket_path) && systemd_service_enabled() {
        run_systemctl("restart")?;
        println!("Restarted pawd via systemd user service (pawd.service).");
        return Ok(());
    }
    run_stop(socket_override, config_override)?;
    run_start(socket_override, config_override)
}

/// Run a single-command end-to-end health diagnostic covering config, env permissions,
/// brains, daemon IPC, Gateway API, and state storage.
pub fn run_doctor(socket_override: Option<&str>, config_override: Option<&Path>) -> Result<()> {
    let mut failures = 0_usize;

    let (cfg_path, env_path) = resolve_config_and_env_paths(config_override);
    let loaded_cfg = check_config_and_env(cfg_path.as_deref(), env_path.as_deref(), &mut failures);

    if let Some(cfg) = &loaded_cfg {
        check_brains(cfg);
        check_state_dir(cfg);
    }

    let socket_path = resolve_effective_socket(socket_override, config_override);
    check_daemon_ipc(&socket_path, &mut failures);

    if let Some(cfg) = &loaded_cfg
        && cfg.gateway.enabled
    {
        check_gateway(cfg, &mut failures);
    }

    println!();
    if failures == 0 {
        println!("Doctor summary: all required checks passed.");
        Ok(())
    } else {
        bail!("doctor found {failures} failing check(s)");
    }
}

/// Load the given or default configuration, or built-in defaults when none was ever created.
pub fn load_config_or_default(config_override: Option<&Path>) -> Result<PawConfig> {
    let (config_path, env_path) = resolve_config_and_env_paths(config_override);
    let Some(config_path) = config_path else {
        return Ok(PawConfig::default());
    };
    PawConfig::load_from_path_with_env(&config_path, env_path.as_deref())
        .with_context(|| format!("failed to load {}", config_path.display()))
}

fn resolve_config_and_env_paths(
    config_override: Option<&Path>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let cfg_path = if let Some(p) = config_override {
        Some(p.to_path_buf())
    } else {
        let default_cfg = PathBuf::from(expand_tilde(DEFAULT_CONFIG_PATH));
        default_cfg.exists().then_some(default_cfg)
    };
    // Match `pawd`'s exact env-file resolution: sibling `pawd.env` alongside the config file.
    let env_path = cfg_path
        .as_ref()
        .and_then(|p| p.parent().map(|dir| dir.join("pawd.env")))
        .filter(|p| p.exists());
    (cfg_path, env_path)
}

fn check_config_and_env(
    cfg_path: Option<&Path>,
    env_path: Option<&Path>,
    failures: &mut usize,
) -> Option<PawConfig> {
    if let Some(env_p) = env_path
        && let Ok(meta) = fs::symlink_metadata(env_p)
    {
        if meta.file_type().is_symlink() {
            println!(
                "[FAIL] env file {} is a symlink (refused for security)",
                env_p.display()
            );
            *failures += 1;
        } else {
            #[cfg(unix)]
            {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    println!(
                        "[WARN] env file {} has mode {:04o}; run `chmod 600 {}`",
                        env_p.display(),
                        mode,
                        env_p.display()
                    );
                } else {
                    println!(
                        "[PASS] env file {} permissions ({:04o})",
                        env_p.display(),
                        mode
                    );
                }
            }
        }
    }

    if let Some(path) = cfg_path {
        match PawConfig::load_from_path_with_env(path, env_path) {
            Ok(cfg) => {
                println!("[PASS] config loaded & validated ({})", path.display());
                Some(cfg)
            }
            Err(err) => {
                println!("[FAIL] config invalid ({}): {err}", path.display());
                *failures += 1;
                None
            }
        }
    } else {
        println!("[WARN] no config at ~/.config/paw/config.toml (run `paw init` to create one)");
        Some(PawConfig::default())
    }
}

fn check_brains(cfg: &PawConfig) {
    let mut ready = Vec::new();
    for (name, backend) in &cfg.brains.backends {
        match backend {
            BrainBackendConfig::CliAgy { command, .. }
            | BrainBackendConfig::CliClaude { command, .. } => {
                if find_on_path(command) {
                    ready.push(format!("{name} ({command})"));
                }
            }
            BrainBackendConfig::OpenaiCompat { base_url, .. } => {
                ready.push(format!("{name} ({base_url})"));
            }
        }
    }
    if ready.is_empty() {
        println!("[WARN] no configured brain CLI (`agy`/`claude`) found on PATH yet");
    } else {
        println!("[PASS] brains available: {}", ready.join(", "));
    }
}

fn check_state_dir(cfg: &PawConfig) {
    let state_dir = PathBuf::from(expand_tilde(&cfg.daemon.state_dir));
    let db_path = state_dir.join("paw.sqlite3");
    if db_path.exists() {
        println!("[PASS] state database present ({})", db_path.display());
    } else {
        println!(
            "[WARN] state database not created yet ({}; created on first `paw start`)",
            db_path.display()
        );
    }
}

fn check_daemon_ipc(socket_path: &Path, failures: &mut usize) {
    match send_ipc_request(socket_path, &IpcRequest::Status) {
        Ok(IpcResponse::Status(s)) => {
            println!(
                "[PASS] pawd running (node={}, schema=v{}, surfaces={:?}, plugins={:?})",
                s.node_name, s.schema_version, s.active_surfaces, s.registered_plugins
            );
        }
        Ok(IpcResponse::Error { message }) => {
            println!("[FAIL] pawd returned IPC error: {message}");
            *failures += 1;
        }
        Ok(_) => {
            println!("[WARN] unexpected IPC status response");
        }
        Err(err) => {
            println!(
                "[FAIL] pawd IPC check failed at {} ({err}); run `paw start`",
                socket_path.display()
            );
            *failures += 1;
        }
    }
}

fn check_gateway(cfg: &PawConfig, failures: &mut usize) {
    match probe_gateway_status(&cfg.gateway.bind_addr, &cfg.gateway.auth_token) {
        Ok(()) => println!(
            "[PASS] gateway API authenticated OK ({})",
            cfg.gateway.bind_addr
        ),
        Err(err) => {
            println!(
                "[FAIL] gateway API check failed ({}): {err}",
                cfg.gateway.bind_addr
            );
            *failures += 1;
        }
    }
}

fn probe_gateway_status(bind_addr: &str, token: &str) -> Result<()> {
    let addr: SocketAddr = bind_addr
        .parse()
        .with_context(|| format!("invalid gateway bind_addr `{bind_addr}`"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let timeout = Some(Duration::from_secs(3));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let req = format!(
        "GET /v1/status HTTP/1.1\r\nHost: {bind_addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut resp_head = String::new();
    let mut reader = BufReader::new(stream.take(4096));
    reader.read_line(&mut resp_head)?;
    if !resp_head.contains(" 200 ") {
        bail!("unexpected HTTP status `{}`", resp_head.trim());
    }
    Ok(())
}

fn find_on_path(program: &str) -> bool {
    let path_candidate = Path::new(program);
    if path_candidate.is_absolute() {
        return path_candidate.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(program).is_file())
}

fn build_daemon_command(
    pawd_bin: &Path,
    config_override: Option<&Path>,
    stdout: Stdio,
    stderr: Stdio,
) -> Command {
    let mut cmd = Command::new(pawd_bin);
    if let Some(cfg) = config_override {
        cmd.arg("--config").arg(cfg);
    }
    cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    // Put pawd in its own process group so exiting the invoking shell does not terminate it.
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

fn resolve_pawd_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("pawd");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("pawd")
}

fn is_default_socket(socket_path: &Path) -> bool {
    socket_path == Path::new(&expand_tilde(DEFAULT_SOCKET_STR))
}

fn systemd_service_enabled() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-enabled", "pawd.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_systemctl(action: &str) -> Result<()> {
    let status = Command::new("systemctl")
        .args(["--user", action, "pawd.service"])
        .status()
        .with_context(|| format!("failed running `systemctl --user {action} pawd.service`"))?;
    if !status.success() {
        bail!("`systemctl --user {action} pawd.service` exited with {status}");
    }
    Ok(())
}

fn pid_looks_like_owned_pawd(pid: u32) -> bool {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let comm_ok = fs::read_to_string(proc_dir.join("comm")).is_ok_and(|s| s.trim() == "pawd");
    if !comm_ok {
        return false;
    }
    #[cfg(unix)]
    {
        let self_uid = fs::metadata("/proc/self").ok().map(|m| m.uid());
        let target_uid = fs::metadata(&proc_dir).ok().map(|m| m.uid());
        if let (Some(mine), Some(theirs)) = (self_uid, target_uid)
            && mine != theirs
        {
            return false;
        }
    }
    true
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("refusing to operate on symlink `{}`", path.display());
    }
    Ok(())
}

/// Create `dir` (and missing ancestors) with mode `0700` without modifying permissions of
/// pre-existing directories (such as `/tmp`).
fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)?;
    Ok(())
}

/// Atomically write a `0600` private file via a sibling `create_new` temp file + rename
/// (eliminating both the umask permission window and symlink TOCTOU).
fn write_private_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_private_dir(parent)?;
    }
    ensure_not_symlink(path)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_path = parent.join(format!(".paw-init-{}.tmp", Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn non_interactive_init_writes_valid_0600_config_and_env_in_isolated_temp_dir() {
        let tmp = std::env::temp_dir().join(format!("paw-init-test-{}", Uuid::new_v4()));
        let cfg_path = tmp.join("config.toml");
        let env_path = tmp.join("pawd.env");
        let state_dir = tmp.join("state");

        let opts = InitOptions {
            config_path: cfg_path.clone(),
            env_path: env_path.clone(),
            state_dir: Some(state_dir.clone()),
            force: false,
            non_interactive: true,
        };
        run_init(&opts).expect("init succeeds");

        let loaded = PawConfig::load_from_path_with_env(&cfg_path, Some(&env_path))
            .expect("generated config validates");
        assert!(loaded.gateway.enabled);
        assert!(loaded.gateway.auth_token.len() >= 32);
        assert!(state_dir.join("memory").is_dir());

        #[cfg(unix)]
        {
            let mode = fs::metadata(&env_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let cfg_mode = fs::metadata(&cfg_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(cfg_mode, 0o600);
        }

        // Second run without --force must fail cleanly.
        assert!(run_init(&opts).is_err());

        // With --force it succeeds cleanly.
        let force_opts = InitOptions {
            force: true,
            ..opts
        };
        run_init(&force_opts).expect("force init succeeds");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_effective_socket_prefers_explicit_flag_then_custom_config_then_default() {
        let tmp = std::env::temp_dir().join(format!("paw-sock-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).expect("mkdir");
        let cfg_path = tmp.join("config.toml");
        let custom_sock = tmp.join("custom.sock");
        fs::write(
            &cfg_path,
            format!("[daemon]\nsocket_path = \"{}\"\n", custom_sock.display()),
        )
        .expect("write cfg");

        assert_eq!(resolve_effective_socket(None, Some(&cfg_path)), custom_sock);
        assert_eq!(
            resolve_effective_socket(Some("/tmp/override.sock"), Some(&cfg_path)),
            PathBuf::from("/tmp/override.sock")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_effective_socket_reads_custom_socket_when_unrelated_secret_env_vars_are_unset() {
        let tmp = std::env::temp_dir().join(format!("paw-sock-unset-env-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).expect("mkdir");
        let cfg_path = tmp.join("config.toml");
        let custom_sock = tmp.join("isolated-pawd.sock");
        fs::write(
            &cfg_path,
            format!(
                r#"[daemon]
socket_path = "{}"

[gateway]
enabled = true
bind_addr = "127.0.0.1:8787"
auth_token = "${{PAW_GATEWAY_TOKEN}}"

[channels.telegram]
enabled = true
bot_token = "${{PAW_TELEGRAM_BOT_TOKEN}}"
owner_chat_id = 123456
"#,
                custom_sock.display()
            ),
        )
        .expect("write cfg");

        assert_eq!(resolve_effective_socket(None, Some(&cfg_path)), custom_sock);

        let _ = fs::remove_dir_all(&tmp);
    }

    struct FakeTelegramSetupApi {
        me: std::result::Result<TelegramBotInfo, String>,
        latest_chat: std::result::Result<Option<DetectedPrivateChat>, String>,
    }

    impl TelegramSetupApi for FakeTelegramSetupApi {
        fn get_me(&self, _bot_token: &str) -> Result<TelegramBotInfo> {
            self.me.clone().map_err(|e| anyhow!("{e}"))
        }

        fn latest_private_chat(&self, _bot_token: &str) -> Result<Option<DetectedPrivateChat>> {
            self.latest_chat.clone().map_err(|e| anyhow!("{e}"))
        }
    }

    #[test]
    fn extract_latest_private_chat_picks_most_recent_private_and_ignores_groups() {
        let payload = r#"[
            {"update_id": 10, "message": {"chat": {"id": 111, "type": "private", "username": "old_user", "first_name": "Old"}}},
            {"update_id": 25, "message": {"chat": {"id": -100999, "type": "supergroup", "title": "Team"}}},
            {"update_id": 30, "message": {"chat": {"id": 222, "type": "private", "username": "alice", "first_name": "Alice"}}},
            {"update_id": 40, "message": {"chat": {"id": -555, "type": "group"}}},
            {"update_id": 50}
        ]"#;
        let updates: Vec<SetupTelegramUpdate> = serde_json::from_str(payload).expect("parse");
        let detected = extract_latest_private_chat(&updates).expect("private chat");
        assert_eq!(detected.chat_id, 222);
        assert_eq!(detected.username.as_deref(), Some("alice"));
        assert_eq!(detected.first_name.as_deref(), Some("Alice"));

        let group_only =
            r#"[{"update_id": 1, "message": {"chat": {"id": -1001, "type": "group"}}}]"#;
        let group_updates: Vec<SetupTelegramUpdate> =
            serde_json::from_str(group_only).expect("parse");
        assert!(extract_latest_private_chat(&group_updates).is_none());
    }

    #[test]
    fn telegram_setup_auto_detects_and_confirms_owner_chat_id_without_leaking_token() {
        let secret_token = "123456:SECRET_TEST_TOKEN_DO_NOT_PRINT";
        let api = FakeTelegramSetupApi {
            me: Ok(TelegramBotInfo {
                username: Some("paw_test_bot".into()),
                first_name: "Paw Test".into(),
            }),
            latest_chat: Ok(Some(DetectedPrivateChat {
                chat_id: 424_242,
                username: Some("alice".into()),
                first_name: Some("Alice".into()),
            })),
        };
        let mut input = io::Cursor::new(b"\n\n\n".as_slice());
        let mut output = Vec::new();

        let chat_id = prompt_telegram_setup(secret_token, &api, &mut input, &mut output)
            .expect("auto-detect succeeds");
        assert_eq!(chat_id, 424_242);

        let transcript = String::from_utf8(output).expect("utf8");
        assert!(transcript.contains("@paw_test_bot"));
        assert!(transcript.contains("424242"));
        assert!(transcript.contains("@alice"));
        assert!(
            !transcript.contains(secret_token),
            "bot token must never be printed"
        );
    }

    #[test]
    fn telegram_setup_falls_back_to_manual_entry_on_offline_skip_or_empty_updates() {
        let secret_token = "999999:SUPER_SECRET_BOT_TOKEN";

        // 1. Offline / getMe error (even if error text mentions the raw token, it must be redacted).
        let offline_api = FakeTelegramSetupApi {
            me: Err(format!(
                "error sending request for url https://api.telegram.org/bot{secret_token}/getMe"
            )),
            latest_chat: Ok(None),
        };
        let mut input = io::Cursor::new(b"777888\n".as_slice());
        let mut output = Vec::new();
        let chat_id = prompt_telegram_setup(secret_token, &offline_api, &mut input, &mut output)
            .expect("manual fallback after offline getMe");
        assert_eq!(chat_id, 777_888);
        let transcript = String::from_utf8(output).expect("utf8");
        assert!(!transcript.contains(secret_token));
        assert!(transcript.contains("[REDACTED]"));

        // 2. User skips auto-detection.
        let ok_api = FakeTelegramSetupApi {
            me: Ok(TelegramBotInfo {
                username: Some("paw_bot".into()),
                first_name: "Paw".into(),
            }),
            latest_chat: Ok(None),
        };
        let mut input = io::Cursor::new(b"n\n555444\n".as_slice());
        let mut output = Vec::new();
        let chat_id = prompt_telegram_setup(secret_token, &ok_api, &mut input, &mut output)
            .expect("manual fallback when auto-detect declined");
        assert_eq!(chat_id, 555_444);

        // 3. Auto-detection finds no private updates.
        let mut input = io::Cursor::new(b"y\n\n333222\n".as_slice());
        let mut output = Vec::new();
        let chat_id = prompt_telegram_setup(secret_token, &ok_api, &mut input, &mut output)
            .expect("manual fallback when no updates found");
        assert_eq!(chat_id, 333_222);

        // 4. Rejects 0 on manual fallback.
        let mut input = io::Cursor::new(b"n\n0\n".as_slice());
        let mut output = Vec::new();
        assert!(prompt_telegram_setup(secret_token, &ok_api, &mut input, &mut output).is_err());
    }

    #[test]
    fn gateway_probe_verifies_bearer_auth_and_http_200() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0_u8; 1024];
            let n = stream.read(&mut buf).expect("read");
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.contains("Authorization: Bearer secret-gw-token-1234") {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
            } else {
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n{}"
            };
            stream.write_all(resp.as_bytes()).expect("write");
        });

        probe_gateway_status(&addr, "secret-gw-token-1234").expect("200 ok");
        handle.join().expect("join");
    }

    #[cfg(target_os = "linux")]
    fn parse_pid_and_pgrp(stat_line: &str) -> (u32, u32) {
        let pid: u32 = stat_line
            .split_once(' ')
            .expect("pid delimiter in /proc stat")
            .0
            .parse()
            .expect("numeric pid");
        let after_comm = stat_line
            .rsplit_once(')')
            .expect("comm terminator in /proc stat")
            .1;
        let pgrp: u32 = after_comm
            .split_whitespace()
            .nth(2)
            .expect("pgrp field in /proc stat")
            .parse()
            .expect("numeric pgrp");
        (pid, pgrp)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn daemon_command_detaches_child_into_its_own_process_group() {
        let parent_stat = fs::read_to_string("/proc/self/stat").expect("read parent stat");
        let (_, parent_pgrp) = parse_pid_and_pgrp(&parent_stat);

        let mut cmd =
            build_daemon_command(Path::new("/bin/sh"), None, Stdio::piped(), Stdio::null());
        cmd.args(["-c", "read -r s < /proc/self/stat && printf '%s\\n' \"$s\""]);
        let child = cmd.spawn().expect("spawn detached probe");
        let expected_pid = child.id();
        let output = child.wait_with_output().expect("wait for probe");
        assert!(
            output.status.success(),
            "probe exited with {}",
            output.status
        );

        let stdout = String::from_utf8(output.stdout).expect("utf8 stat");
        let (child_pid, child_pgrp) = parse_pid_and_pgrp(stdout.trim());
        assert_eq!(child_pid, expected_pid);
        assert_eq!(child_pgrp, expected_pid);
        assert_ne!(child_pgrp, parent_pgrp);
    }
}
