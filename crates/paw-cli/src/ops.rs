use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use paw_core::{
    BrainBackendConfig, DEFAULT_CONFIG_PATH, IpcRequest, IpcResponse, PawConfig, expand_tilde,
    parse_env_file,
};
use uuid::Uuid;

use crate::send_ipc_request;

pub const DEFAULT_SOCKET_STR: &str = "~/.local/state/paw/pawd.sock";
const DAEMON_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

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
    let (cfg_path, env_path) = resolve_config_and_env_paths(config_override);
    if let Some(path) = cfg_path
        && let Ok(cfg) = PawConfig::load_from_path_with_env(&path, env_path.as_deref())
    {
        return PathBuf::from(expand_tilde(&cfg.daemon.socket_path));
    }
    PathBuf::from(expand_tilde(DEFAULT_SOCKET_STR))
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
        let id_raw = prompt_line("Telegram verified owner chat ID (numeric): ")?;
        let chat_id: i64 = id_raw
            .parse()
            .context("owner chat ID must be a non-zero integer")?;
        if chat_id == 0 {
            bail!("owner chat ID cannot be 0");
        }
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
    print!("{prompt}");
    io::stdout().flush()?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf.trim().to_owned())
}

fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let ans = prompt_line(&format!("{prompt} {hint}: "))?;
    if ans.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(
        ans.to_ascii_lowercase().as_str(),
        "y" | "yes" | "true"
    ))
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

    let mut cmd = Command::new(&pawd_bin);
    if let Some(cfg) = config_override {
        cmd.arg("--config").arg(cfg);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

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
}
