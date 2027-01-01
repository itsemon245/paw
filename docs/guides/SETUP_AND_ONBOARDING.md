# Setup & Onboarding Guide

This guide covers installing `paw`, running the interactive `paw init` wizard, configuring channels, brains, and the Gateway API manually, and running `pawd` 24/7 under `systemd --user`.

---

## 1. Installation

`paw` ships three Linux binaries: `paw` (CLI), `pawd` (background daemon), and `paw-node` (remote capability node).

### Option A — Prebuilt Linux Binaries (Recommended)

Downloads the latest release for `x86_64` or `aarch64` Linux, verifies its `SHA256SUMS.txt` checksum, and installs into `~/.local/bin`:

```bash
curl -fsSL --proto '=https' --tlsv1.2 https://raw.githubusercontent.com/itsemon245/paw/main/install.sh | sh
```

Optional environment overrides supported by [`install.sh`](../../install.sh):
- `PAW_VERSION` — pin a release tag (e.g. `PAW_VERSION=v0.1.0-rc1`)
- `PAW_INSTALL_DIR` — override target directory (default: `~/.local/bin`)
- `PAW_REPO` — override GitHub `owner/repo` (default: `itsemon245/paw`)
- `PAW_BASE_URL` — override download base URL (mirrors / offline installs)

### Option B — Build from Source

Requires a current Rust toolchain (`edition = "2024"`):

```bash
git clone https://github.com/itsemon245/paw.git
cd paw
make install
```

`make install` compiles release binaries and installs `paw`, `pawd`, and `paw-node` into `~/.local/bin` (override with `PREFIX=/custom/bin make install`). Make sure `~/.local/bin` is on your `PATH`.

---

## 2. Guided Onboarding (`paw init`)

Run the first-time setup wizard:

```bash
paw init
```

Useful flags:
- `--config <path>` — write config to a custom path (default: `~/.config/paw/config.toml`)
- `--env-file <path>` — write secrets to a custom `0600` file (default: `~/.config/paw/pawd.env`)
- `--force` — overwrite existing config/env files
- `--non-interactive` — accept defaults without prompts (enables local Gateway API, skips Telegram and optional plugins)

What `paw init` does step-by-step:

1. **Detects installed brain CLIs** (`agy` and `claude`) on your `PATH`.
2. **Gateway API prompt:** Asks whether to enable the local HTTP + WebSocket Gateway API on `127.0.0.1:8787` (default: `Y`). Automatically generates a random 64-hex-character `PAW_GATEWAY_TOKEN` (and `PAW_NODE_TOKEN`) into `pawd.env`.
3. **Telegram Bot setup (optional):**
   - If you paste a bot token from `@BotFather`, `paw init` calls Telegram's `getMe` API to verify the bot and display its `@username`.
   - It then offers to **auto-detect your `owner_chat_id`**: send `/start` (or any message) to your bot in Telegram, press Enter, and `paw init` queries `getUpdates` for the latest private chat, shows your detected chat ID and `@username`, and asks you to confirm.
   - If auto-detection finds no recent message (or you decline), it falls back to manual numeric `owner_chat_id` entry.
   - Your bot token is scrubbed from any error output and stored only in `0600` `~/.config/paw/pawd.env` as `PAW_TELEGRAM_BOT_TOKEN`.
4. **Optional built-in plugins:** Asks whether to enable the `briefing` plugin and whether to register a git repository path in `[policy].allowed_repos` for `worktree-runner`.
5. **Validates & writes files:** Validates the generated TOML and secret references in memory before writing `~/.config/paw/config.toml` (`0600`), `~/.config/paw/pawd.env` (`0600`), and `~/.local/share/paw/memory/` (`0700`).

### Start and Verify

```bash
paw start      # starts pawd in the background (or via systemd --user if enabled)
paw doctor     # checks config, brains, daemon IPC socket, gateway, and storage
paw status     # prints node name, schema version, active surfaces, plugins, profiles
```

Manage the daemon anytime with `paw start`, `paw stop`, and `paw restart`.

---

## 3. Standalone Manual Setup

You can enable or reconfigure any surface or brain later by editing `~/.config/paw/config.toml` and `~/.config/paw/pawd.env`, then running `paw restart` (or `pawd --config ~/.config/paw/config.toml --self-check` first to validate).

> **Secret expansion rule:** Any `${ENV_VAR}` placeholder in `config.toml` is resolved from the process environment first, then from `~/.config/paw/pawd.env` (automatically loaded alongside `config.toml`, or pass `--env-file <path>`). Disabled sections (`enabled = false`) are skipped during secret resolution.

### 3.1 Telegram Bot

1. Message `@BotFather` in Telegram, run `/newbot`, and copy the bot token.
2. Add the token to `~/.config/paw/pawd.env`:
   ```bash
   PAW_TELEGRAM_BOT_TOKEN=123456789:AA...
   ```
3. Find your numeric private `owner_chat_id` (send `/start` to your bot, then inspect `https://api.telegram.org/bot<TOKEN>/getUpdates` or use `@userinfobot`).
4. Enable Telegram in `~/.config/paw/config.toml`:
   ```toml
   [channels.telegram]
   enabled = true
   bot_token = "${PAW_TELEGRAM_BOT_TOKEN}"
   owner_chat_id = 123456789
   ```

Only messages and inline button callbacks from `owner_chat_id` are accepted as `OwnerDirect` commands.

### 3.2 Discord Bot

1. Create an application and Bot in the Discord Developer Portal, enable **Message Content Intent**, and invite the bot to a private server/channel.
2. Copy your numeric Discord User ID (`owner_user_id`) and target Channel ID (`channel_id`) using Developer Mode.
3. Add the bot token to `~/.config/paw/pawd.env`:
   ```bash
   PAW_DISCORD_BOT_TOKEN=...
   ```
4. Enable Discord in `~/.config/paw/config.toml`:
   ```toml
   [channels.discord]
   enabled = true
   bot_token = "${PAW_DISCORD_BOT_TOKEN}"
   owner_user_id = "123456789012345678"
   channel_id = "987654321098765432"
   # api_base = "https://discord.com/api/v10" # optional override
   ```

### 3.3 Matrix

1. Create a bot account on your Matrix homeserver and obtain an access token, your owner MXID (`@you:example.org`), and a private room ID (`!roomid:example.org`).
2. Add the access token to `~/.config/paw/pawd.env`:
   ```bash
   PAW_MATRIX_ACCESS_TOKEN=syt_...
   ```
3. Enable Matrix in `~/.config/paw/config.toml`:
   ```toml
   [channels.matrix]
   enabled = true
   homeserver_url = "https://matrix.example.org"
   access_token = "${PAW_MATRIX_ACCESS_TOKEN}"
   owner_user_id = "@you:example.org"
   room_id = "!abcdef:example.org"
   ```

Note: `homeserver_url` must use `https://` (plaintext `http://` is only permitted for loopback `127.0.0.1`, `localhost`, or `::1`).

### 3.4 Gateway API (`127.0.0.1:8787`)

The Gateway API provides an authenticated HTTP + WebSocket surface for native clients (such as a future Android companion app, Wayland HUD, or scripts over Tailscale/WireGuard).

1. Ensure `PAW_GATEWAY_TOKEN` (at least 16 characters) is set in `~/.config/paw/pawd.env`:
   ```bash
   PAW_GATEWAY_TOKEN=<random-64-char-token>
   ```
2. Enable `[gateway]` in `~/.config/paw/config.toml`:
   ```toml
   [gateway]
   enabled = true
   bind_addr = "127.0.0.1:8787"
   auth_token = "${PAW_GATEWAY_TOKEN}"
   ```

Available endpoints (all `/v1/*` routes require `Authorization: Bearer <PAW_GATEWAY_TOKEN>`):

| Method & Path | Description |
| :--- | :--- |
| `GET /healthz` | Unauthenticated liveness probe (`{"status":"ok"}`). |
| `GET /v1/status` | Daemon status JSON (node, schema, surfaces, plugins, profiles). |
| `GET /v1/nodes` | Connected remote `paw-node` instances. |
| `GET /v1/jobs?limit=20` | List recent jobs (max 100). |
| `POST /v1/jobs` | Queue a new owner job (`{"prompt": "...", "profile": "balanced", "workspace": "company"}`). |
| `GET /v1/jobs/<uuid>` | Fetch job details and step log. |
| `POST /v1/jobs/<uuid>/cancel` | Cancel a job. |
| `POST /v1/jobs/<uuid>/steer` | Steer a job (`{"message": "..."}`). |
| `GET /v1/approvals` | List pending approvals. |
| `POST /v1/approvals/<uuid>/approve` | Approve (`{"destructive_override": false}`). |
| `POST /v1/approvals/<uuid>/reject` | Reject (`{"reason": "..."}`). |
| `GET /v1/memory/search?q=...&limit=10` | Search facts and job history. |
| `GET /v1/events/ws` | Authenticated WebSocket stream of live notifications, job cards, and approval cards. |

### 3.5 Brains & Fallback Profiles (`agy`, `claude`, `openai_compat`)

Workflows request a logical profile (`fast`, `balanced`, `reasoning`, `coding`), and `paw` tries each backend in order, falling back automatically if a backend fails or hits rate limits.

```toml
[brains.profiles]
fast = ["local_fast", "agy", "claude"]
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

[brains.backends.local_fast]
kind = "openai_compat"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen2.5-14b-instruct"
api_key = "${PAW_LOCAL_API_KEY}" # optional for unauthenticated local servers
timeout_secs = 60
```

Supported `kind` values:
- `cli_agy` — Antigravity CLI (`agy`)
- `cli_claude` — Claude Code CLI (`claude`)
- `openai_compat` — Any OpenAI-compatible `/chat/completions` HTTP endpoint (OpenAI, OpenRouter, Gemini OpenAI-compat, `llama.cpp`, `vLLM`, Ollama)

---

## 4. Running 24/7 with `systemd --user` & Safe Rollouts

For always-on operation on your Linux desktop, homelab, or VPS, install the hardened unit from [`deploy/pawd.service`](../../deploy/pawd.service):

```bash
mkdir -p ~/.config/systemd/user ~/.local/state/paw ~/.local/share/paw
cp deploy/pawd.service ~/.config/systemd/user/pawd.service
systemctl --user daemon-reload
systemctl --user enable --now pawd.service
loginctl enable-linger "$USER"
```

The unit automatically loads both `~/.config/paw/env` and `~/.config/paw/pawd.env` (if present), uses `Type=notify` with `WatchdogSec=30`, sets `UMask=0077`, and applies user-compatible hardening (`NoNewPrivileges=true`, `LockPersonality=true`, `RestrictRealtime=true`, `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`).

### Atomic Upgrades & Auto-Rollback (`deploy/rollout.sh`)

When upgrading `pawd` from a source checkout, use [`deploy/rollout.sh`](../../deploy/rollout.sh) instead of overwriting the live binary in place:

```bash
./deploy/rollout.sh --config ~/.config/paw/config.toml --env-file ~/.config/paw/pawd.env
```

What `deploy/rollout.sh` does:
1. Acquires an `flock` lock so concurrent rollouts cannot race.
2. Builds release `pawd` and `paw` binaries (or uses `--binary <path>`).
3. Runs `pawd.new --config ... --self-check` with your env file before touching the running daemon.
4. Atomically swaps `~/.local/bin/pawd` via POSIX symlink rename (`mv -Tf`).
5. Restarts `pawd.service` and polls `paw status` for up to 15 seconds (`--timeout`).
6. Automatically rolls back to `~/.local/bin/pawd.prev` and restarts if the healthcheck fails.

Check service logs anytime with:

```bash
journalctl --user -u pawd.service -f
```

See [`deploy/README.md`](../../deploy/README.md) for the full 7-day trial checklist.
