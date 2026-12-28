use std::io;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

/// Lightweight `sd_notify(3)` client communicating over `$NOTIFY_SOCKET` without native FFI.
#[derive(Debug, Clone)]
pub struct SdNotifier {
    socket: Option<String>,
}

impl SdNotifier {
    /// Discover systemd notification socket from the process environment.
    ///
    /// Per `sd_notify(3)`, valid values begin with `/` (filesystem socket) or `@` (abstract socket).
    pub fn from_env() -> Self {
        let socket = std::env::var("NOTIFY_SOCKET")
            .ok()
            .filter(|v| is_valid_notify_socket(v));
        Self { socket }
    }

    #[cfg(test)]
    pub fn with_socket(path: String) -> Self {
        Self {
            socket: is_valid_notify_socket(&path).then_some(path),
        }
    }

    /// Notify systemd that `pawd` finished startup and is ready to serve requests.
    pub fn notify_ready(&self, status: &str) {
        let sanitized = status.replace(['\r', '\n'], " ");
        self.send(&format!("READY=1\nSTATUS={sanitized}"));
    }

    /// Send a periodic watchdog keepalive heartbeat (`WATCHDOG=1`).
    pub fn notify_watchdog(&self) {
        self.send("WATCHDOG=1");
    }

    /// Notify systemd that `pawd` has begun graceful shutdown.
    pub fn notify_stopping(&self) {
        self.send("STOPPING=1");
    }

    /// Spawn a background `WATCHDOG=1` heartbeat task when both `$NOTIFY_SOCKET` and `$WATCHDOG_USEC` are set.
    pub fn spawn_watchdog(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.socket.as_ref()?;
        let interval_dur = watchdog_interval_from_env()?;
        let wd_notifier = self.clone();
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                wd_notifier.notify_watchdog();
            }
        }))
    }

    fn send(&self, payload: &str) {
        let Some(target) = &self.socket else {
            return;
        };
        if let Err(err) = send_datagram(target, payload.as_bytes()) {
            warn!(error = %err, "failed sending sd_notify payload");
        } else {
            debug!(bytes = payload.len(), "sent sd_notify payload");
        }
    }
}

fn is_valid_notify_socket(raw: &str) -> bool {
    raw.len() > 1 && (raw.starts_with('/') || raw.starts_with('@'))
}

fn send_datagram(target: &str, bytes: &[u8]) -> io::Result<()> {
    let sock = UnixDatagram::unbound()?;
    sock.set_nonblocking(true)?;
    if let Some(abstract_name) = target.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = SocketAddr::from_abstract_name(abstract_name.as_bytes())?;
            sock.send_to_addr(bytes, &addr)?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = abstract_name;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "abstract unix sockets require Linux",
            ));
        }
    }
    let addr = SocketAddr::from_pathname(Path::new(target))?;
    sock.send_to_addr(bytes, &addr)?;
    Ok(())
}

/// Compute the watchdog ping interval from `$WATCHDOG_USEC` (and optional `$WATCHDOG_PID`).
///
/// Follows `sd_watchdog_enabled(3)` by pinging at half the configured watchdog period.
pub fn watchdog_interval_from_env() -> Option<Duration> {
    let usec_raw = std::env::var("WATCHDOG_USEC").ok()?;
    let pid_raw = std::env::var("WATCHDOG_PID").ok();
    parse_watchdog_interval(&usec_raw, pid_raw.as_deref(), std::process::id())
}

fn parse_watchdog_interval(
    usec_raw: &str,
    pid_raw: Option<&str>,
    current_pid: u32,
) -> Option<Duration> {
    if let Some(pid_str) = pid_raw.map(str::trim).filter(|s| !s.is_empty()) {
        let target_pid: u32 = pid_str.parse().ok()?;
        if target_pid != current_pid {
            return None;
        }
    }
    let usec: u64 = usec_raw.trim().parse().ok()?;
    if usec == 0 {
        return None;
    }
    let half_usec = (usec / 2).max(1);
    Some(Duration::from_micros(half_usec))
}

/// Capped exponential backoff used by network polling and reconnect loops.
#[derive(Debug, Clone)]
pub struct Backoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl Backoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        let initial = initial.max(Duration::from_millis(100));
        let max = max.max(initial);
        Self {
            initial,
            max,
            current: initial,
        }
    }

    /// Return the next wait duration and double the internal state up to `max`.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        let doubled = self.current.saturating_mul(2);
        self.current = doubled.min(self.max);
        delay
    }

    /// Reset backoff to its initial delay after a successful cycle.
    pub fn reset(&mut self) {
        self.current = self.initial;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use uuid::Uuid;

    #[test]
    fn sd_notifier_sends_ready_watchdog_and_stopping_datagrams_and_rejects_relative() {
        assert!(
            SdNotifier::with_socket("relative.sock".into())
                .socket
                .is_none()
        );

        let dir = std::env::temp_dir().join(format!("paw-sd-notify-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let sock_path = dir.join("notify.sock");
        let receiver = UnixDatagram::bind(&sock_path).expect("bind dgram");
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let notifier = SdNotifier::with_socket(sock_path.to_string_lossy().into_owned());
        notifier.notify_ready("pawd\nlistening");
        notifier.notify_watchdog();
        notifier.notify_stopping();

        let mut buf = [0_u8; 256];
        let n1 = receiver.recv(&mut buf).expect("recv ready");
        assert_eq!(
            std::str::from_utf8(&buf[..n1]).expect("utf8"),
            "READY=1\nSTATUS=pawd listening"
        );
        let n2 = receiver.recv(&mut buf).expect("recv watchdog");
        assert_eq!(std::str::from_utf8(&buf[..n2]).expect("utf8"), "WATCHDOG=1");
        let n3 = receiver.recv(&mut buf).expect("recv stopping");
        assert_eq!(std::str::from_utf8(&buf[..n3]).expect("utf8"), "STOPPING=1");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchdog_interval_respects_pid_empty_pid_and_subsecond_periods() {
        assert_eq!(
            parse_watchdog_interval("30000000", Some("42"), 42),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            parse_watchdog_interval("30000000", Some(""), 42),
            Some(Duration::from_secs(15))
        );
        assert_eq!(parse_watchdog_interval("30000000", Some("99"), 42), None);
        assert_eq!(
            parse_watchdog_interval("500000", None, 42),
            Some(Duration::from_millis(250))
        );
        assert_eq!(parse_watchdog_interval("0", None, 42), None);
    }

    #[test]
    fn backoff_doubles_to_cap_and_resets_cleanly() {
        let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(10));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(8));
        assert_eq!(backoff.next_delay(), Duration::from_secs(10));
        assert_eq!(backoff.next_delay(), Duration::from_secs(10));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
    }

    fn write_exec(path: &Path, body: &str) {
        fs::write(path, body).expect("write script");
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod");
    }

    fn rollout_script_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("repo root")
            .join("deploy/rollout.sh")
    }

    fn run_rollout(
        cwd: Option<&Path>,
        config_file: &Path,
        install_dir: &str,
        binary: &Path,
        restart_cmd: &str,
        health_cmd: &str,
    ) -> std::process::Output {
        let mut cmd = Command::new(rollout_script_path());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.args([
            "--config",
            config_file.to_str().expect("cfg"),
            "--install-dir",
            install_dir,
            "--binary",
            binary.to_str().expect("bin"),
            "--restart-cmd",
            restart_cmd,
            "--health-cmd",
            health_cmd,
            "--timeout",
            "1",
        ])
        .output()
        .expect("run rollout.sh")
    }

    #[test]
    fn rollout_script_swaps_atomically_blocks_bad_self_check_and_preserves_prev_on_rollback() {
        assert!(
            rollout_script_path().exists(),
            "deploy/rollout.sh must exist"
        );

        let tmp = std::env::temp_dir().join(format!("paw-rollout-test-{}", Uuid::new_v4()));
        let install_dir = tmp.join("bin");
        let staging_dir = tmp.join("candidates");
        fs::create_dir_all(&install_dir).expect("mkdir bin");
        fs::create_dir_all(&staging_dir).expect("mkdir candidates");

        let config_file = tmp.join("config.toml");
        fs::write(&config_file, "[daemon]\nnode_name = \"test\"\n").expect("write config");
        let env_file = tmp.join("env");
        fs::write(&env_file, "PAW_TEST_SECRET=present_ok\n").expect("write env");
        let restart_log = tmp.join("restarts.log");
        let restart_cmd = format!("echo restart >> {}", restart_log.display());
        let install_str = install_dir.to_str().expect("dir");

        let v1_bin = staging_dir.join("pawd-v1");
        let v2_good = staging_dir.join("pawd-v2-good");
        let v3_bad_self_check = staging_dir.join("pawd-v3-bad-check");
        let v4_bad_health = staging_dir.join("pawd-v4-bad-health");

        write_exec(&v1_bin, "#!/usr/bin/env bash\necho v1\n");
        write_exec(
            &v2_good,
            "#!/usr/bin/env bash\nif [[ \"${1:-}\" == \"--config\" ]]; then [[ \"${PAW_TEST_SECRET:-}\" == \"present_ok\" ]] || exit 1; fi\necho v2\n",
        );
        write_exec(&v3_bad_self_check, "#!/usr/bin/env bash\nexit 1\n");
        write_exec(&v4_bad_health, "#!/usr/bin/env bash\necho v4\n");
        fs::copy(&v1_bin, install_dir.join("pawd")).expect("copy v1");

        // 1) Bad --self-check fails WITHOUT touching live pawd or invoking restart.
        let out_bad_check = run_rollout(
            None,
            &config_file,
            install_str,
            &v3_bad_self_check,
            &restart_cmd,
            "true",
        );
        assert!(!out_bad_check.status.success());
        assert!(!install_dir.join("pawd").is_symlink());
        assert!(!restart_log.exists());

        // 2) Happy path with relative --install-dir loads env file, swaps pawd -> v2, records pawd.prev -> v1.
        let out_good = run_rollout(
            Some(&tmp),
            &config_file,
            "./bin",
            &v2_good,
            &restart_cmd,
            "true",
        );
        assert!(
            out_good.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_good.stderr)
        );
        let live_v2 = fs::canonicalize(install_dir.join("pawd")).expect("canon v2");
        let prev_v1 = fs::canonicalize(install_dir.join("pawd.prev")).expect("canon v1");
        let v2_out = Command::new(&live_v2).output().expect("exec v2");
        assert_eq!(String::from_utf8_lossy(&v2_out.stdout).trim(), "v2");

        // 3) Failed healthcheck rolls back pawd -> v2, restarts twice total, and preserves pawd.prev -> v1.
        let out_rollback = run_rollout(
            None,
            &config_file,
            install_str,
            &v4_bad_health,
            &restart_cmd,
            "false",
        );
        assert!(!out_rollback.status.success());
        assert_eq!(
            fs::canonicalize(install_dir.join("pawd")).expect("canon rollback"),
            live_v2
        );
        assert_eq!(
            fs::canonicalize(install_dir.join("pawd.prev")).expect("prev preserved"),
            prev_v1
        );
        let restarts = fs::read_to_string(&restart_log).expect("restarts");
        assert_eq!(restarts.lines().count(), 3);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rollout_script_fresh_install_rollback_leaves_no_dangling_symlink() {
        let tmp = std::env::temp_dir().join(format!("paw-rollout-fresh-{}", Uuid::new_v4()));
        let install_dir = tmp.join("bin");
        fs::create_dir_all(&install_dir).expect("mkdir bin");
        let config_file = tmp.join("config.toml");
        fs::write(&config_file, "[daemon]\nnode_name = \"test\"\n").expect("write config");
        let candidate = tmp.join("pawd-init");
        write_exec(&candidate, "#!/usr/bin/env bash\nexit 0\n");

        let out = run_rollout(
            None,
            &config_file,
            install_dir.to_str().expect("dir"),
            &candidate,
            "true",
            "false",
        );
        assert!(!out.status.success());
        assert!(
            fs::symlink_metadata(install_dir.join("pawd")).is_err(),
            "fresh-install rollback must remove dangling pawd symlink"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    fn build_fake_release_mirror(tmp: &Path, version: &str) -> (PathBuf, PathBuf, String) {
        let mirror = tmp.join("mirror");
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64-unknown-linux-gnu",
            "aarch64" => "aarch64-unknown-linux-gnu",
            other => panic!("unexpected test arch: {other}"),
        };
        let stage_name = format!("paw-{version}-{arch}");
        let stage = tmp.join(&stage_name);
        fs::create_dir_all(&stage).expect("mkdir stage");
        fs::create_dir_all(&mirror).expect("mkdir mirror");
        for bin in ["paw", "pawd", "paw-node"] {
            write_exec(&stage.join(bin), &format!("#!/bin/sh\necho {bin}-ok\n"));
        }

        let archive_name = format!("{stage_name}.tar.gz");
        let archive_path = mirror.join(&archive_name);
        let tar_ok = Command::new("tar")
            .args(["-C", tmp.to_str().expect("tmp"), "-czf"])
            .arg(&archive_path)
            .arg(&stage_name)
            .status()
            .expect("tar");
        assert!(tar_ok.success());

        let sum_out = Command::new("sha256sum")
            .arg(&archive_path)
            .output()
            .expect("sha256sum");
        assert!(sum_out.status.success());
        let hash = String::from_utf8_lossy(&sum_out.stdout)
            .split_whitespace()
            .next()
            .expect("hash")
            .to_owned();
        let sums_path = mirror.join("SHA256SUMS.txt");
        fs::write(&sums_path, format!("{hash}  {archive_name}\n")).expect("write sums");
        (mirror, sums_path, archive_name)
    }

    #[test]
    fn install_script_verifies_sha256_installs_atomically_and_rejects_tampering() {
        let tmp = std::env::temp_dir().join(format!("paw-install-test-{}", Uuid::new_v4()));
        let dest = tmp.join("bin");
        let version = "v0.1.0-rc1";
        let (mirror, sums_path, archive_name) = build_fake_release_mirror(&tmp, version);

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
        let base_url = format!("file://{}", mirror.display());

        let ok = Command::new("sh")
            .arg(&script)
            .env("PAW_VERSION", version)
            .env("PAW_INSTALL_DIR", &dest)
            .env("PAW_BASE_URL", &base_url)
            .output()
            .expect("run install.sh");
        assert!(
            ok.status.success(),
            "install.sh failed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        for bin in ["paw", "pawd", "paw-node"] {
            assert!(dest.join(bin).is_file(), "missing installed {bin}");
        }
        let ran = Command::new(dest.join("paw")).output().expect("exec paw");
        assert!(ran.status.success());
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "paw-ok");

        // Re-running over existing binaries succeeds cleanly with zero leftover `.tmp.*` files.
        let overwrite = Command::new("sh")
            .arg(&script)
            .env("PAW_VERSION", version)
            .env("PAW_INSTALL_DIR", &dest)
            .env("PAW_BASE_URL", &base_url)
            .output()
            .expect("rerun install.sh");
        assert!(overwrite.status.success());
        for entry in fs::read_dir(&dest).expect("readdir dest") {
            let name = entry.expect("entry").file_name();
            assert!(
                !name.to_string_lossy().contains(".tmp."),
                "leftover temp file in dest: {}",
                name.to_string_lossy()
            );
        }

        // Tampered checksum must fail loudly with SHA-256 mismatch.
        fs::write(
            &sums_path,
            format!(
                "0000000000000000000000000000000000000000000000000000000000000000  {archive_name}\n"
            ),
        )
        .expect("tamper sums");
        let bad_dest = tmp.join("bad-bin");
        let bad = Command::new("sh")
            .arg(&script)
            .env("PAW_VERSION", version)
            .env("PAW_INSTALL_DIR", &bad_dest)
            .env("PAW_BASE_URL", &base_url)
            .output()
            .expect("run tampered install.sh");
        assert!(!bad.status.success());
        assert!(String::from_utf8_lossy(&bad.stderr).contains("SHA-256 mismatch"));
        assert!(!bad_dest.join("paw").exists());

        // Path-traversal / malformed versions and repos must be rejected explicitly.
        for bad_version in ["../evil", "v", "v..", "v1..2"] {
            let out = Command::new("sh")
                .arg(&script)
                .env("PAW_VERSION", bad_version)
                .env("PAW_INSTALL_DIR", &bad_dest)
                .env("PAW_BASE_URL", &base_url)
                .output()
                .expect("run bad version");
            assert!(!out.status.success(), "expected failure for {bad_version}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("PAW_VERSION"));
        }

        let bad_repo = Command::new("sh")
            .arg(&script)
            .env("PAW_REPO", "owner/repo?x=1")
            .env("PAW_VERSION", version)
            .env("PAW_INSTALL_DIR", &bad_dest)
            .env("PAW_BASE_URL", &base_url)
            .output()
            .expect("run bad repo");
        assert!(!bad_repo.status.success());
        assert!(String::from_utf8_lossy(&bad_repo.stderr).contains("PAW_REPO"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
