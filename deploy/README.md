# Deployment & 24/7 Operations (`deploy/`)

`pawd` runs identically on a main Linux PC (`systemd --user`), a homelab server, or a dedicated 24/7 VPS.

## 1. Initial Setup (`systemd --user`)

Prepare config, state, and a `0600` secrets file (matching the env var names in [`config.example.toml`](../config.example.toml)):

```bash
mkdir -p ~/.config/paw ~/.config/systemd/user ~/.local/bin ~/.local/state/paw ~/.local/share/paw
cp config.example.toml ~/.config/paw/config.toml
install -m 0600 /dev/null ~/.config/paw/env
```

Put your secrets (never committed) into `~/.config/paw/env`:

```bash
PAW_TELEGRAM_BOT_TOKEN=...
PAW_SLACK_APP_TOKEN=...
PAW_SLACK_BOT_TOKEN=...
```

Build and install the initial `pawd` + `paw` binaries before enabling the service:

```bash
cargo build --release --bin pawd --bin paw
install -m 0755 target/release/pawd ~/.local/bin/pawd
install -m 0755 target/release/paw ~/.local/bin/paw
```

Install and enable the hardened user unit:

```bash
cp deploy/pawd.service ~/.config/systemd/user/pawd.service
systemctl --user daemon-reload
systemctl --user enable --now pawd.service
loginctl enable-linger "$USER"
```

## 2. Safe Atomic Rollout & Auto-Rollback

`deploy/rollout.sh` serializes concurrent runs via `flock`, builds release binaries, loads `~/.config/paw/env` (or `--env-file`) to run `--self-check` before touching the running daemon, atomically swaps `~/.local/bin/pawd` via POSIX `rename`, restarts the service, polls healthchecks with a wall-clock deadline, and automatically rolls back to the previous binary if `paw status` fails within 15 seconds:

```bash
./deploy/rollout.sh --config ~/.config/paw/config.toml
```

Check logs and status:

```bash
journalctl --user -u pawd.service -f
~/.local/bin/paw status
```

## 3. Seven-Day Trial Checklist

Run this as part of [stage 2.4](../docs/IMMEDIATE_GOAL.md#stages), on real work.

- Verify `systemctl --user status pawd.service` stays `active (running)` with watchdog heartbeats enabled (`WatchdogSec=30`).
- Confirm scheduled briefings fire on cron without duplicate items.
- Confirm Slack Socket Mode reconnects cleanly across transient network drops.
- Confirm Tier 2 actions pause for Telegram/CLI approval and never execute without an explicit owner grant.
- Confirm `deploy/rollout.sh` cleanly upgrades and auto-rolls back when given a failing healthcheck.
