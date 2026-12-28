#!/usr/bin/env bash
# Safe atomic rollout script for pawd:
#   build -> --self-check -> atomic symlink swap -> restart -> healthcheck -> auto-rollback
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
CONFIG_PATH="${PAW_CONFIG:-$HOME/.config/paw/config.toml}"
ENV_FILE="${PAW_ENV_FILE:-}"
INSTALL_DIR="${PAW_INSTALL_DIR:-$HOME/.local/bin}"
SOCKET_PATH="${PAW_SOCKET:-$HOME/.local/state/paw/pawd.sock}"
HEALTH_TIMEOUT="${PAW_HEALTH_TIMEOUT:-15}"
PREBUILT_DAEMON=""
PREBUILT_CLI=""
RESTART_CMD=""
HEALTH_CMD=""

usage() {
    cat <<'EOF'
Usage: deploy/rollout.sh [options]

Options:
  --repo <dir>          Repository root (default: parent of deploy/)
  --config <path>       Config file for --self-check (default: ~/.config/paw/config.toml)
  --env-file <path>     Optional KEY=VALUE env file loaded for --self-check (default: <config_dir>/env if present)
  --install-dir <dir>   Directory holding pawd/paw symlinks (default: ~/.local/bin)
  --socket <path>       Daemon Unix socket for default healthcheck
  --binary <path>       Use prebuilt pawd binary instead of running cargo build --release
  --cli-binary <path>   Optional prebuilt paw CLI binary to install alongside pawd
  --timeout <secs>      Wall-clock seconds to wait for post-restart healthcheck (default: 15)
  --restart-cmd <cmd>   Override restart command (default: systemctl --user restart pawd.service)
  --health-cmd <cmd>    Override healthcheck command (default: paw --socket <sock> status)
  -h, --help            Show this help message
EOF
}

require_value() {
    if [[ "$1" -lt 2 ]]; then
        echo "error: option '$2' requires a value" >&2
        usage >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --repo)
            require_value "$#" "$1"
            REPO_DIR="$2"
            shift 2
            ;;
        --config)
            require_value "$#" "$1"
            CONFIG_PATH="$2"
            shift 2
            ;;
        --env-file)
            require_value "$#" "$1"
            ENV_FILE="$2"
            shift 2
            ;;
        --install-dir)
            require_value "$#" "$1"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --socket)
            require_value "$#" "$1"
            SOCKET_PATH="$2"
            shift 2
            ;;
        --binary)
            require_value "$#" "$1"
            PREBUILT_DAEMON="$2"
            shift 2
            ;;
        --cli-binary)
            require_value "$#" "$1"
            PREBUILT_CLI="$2"
            shift 2
            ;;
        --timeout)
            require_value "$#" "$1"
            HEALTH_TIMEOUT="$2"
            shift 2
            ;;
        --restart-cmd)
            require_value "$#" "$1"
            RESTART_CMD="$2"
            shift 2
            ;;
        --health-cmd)
            require_value "$#" "$1"
            HEALTH_CMD="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ ! "$HEALTH_TIMEOUT" =~ ^[0-9]+$ ]] || [[ "$HEALTH_TIMEOUT" -lt 1 ]]; then
    echo "error: --timeout must be a positive integer, got '$HEALTH_TIMEOUT'" >&2
    exit 2
fi

if [[ ! -f "$CONFIG_PATH" ]]; then
    echo "error: config file not found at $CONFIG_PATH" >&2
    exit 1
fi

if [[ -z "$ENV_FILE" ]]; then
    DEFAULT_ENV="$(dirname "$CONFIG_PATH")/env"
    if [[ -f "$DEFAULT_ENV" ]]; then
        ENV_FILE="$DEFAULT_ENV"
    fi
elif [[ ! -f "$ENV_FILE" ]]; then
    echo "error: env file not found at $ENV_FILE" >&2
    exit 1
fi

mkdir -p -- "$INSTALL_DIR"
INSTALL_DIR="$(cd -- "$INSTALL_DIR" && pwd)"

# Serialize concurrent rollouts so symlink swaps and artifact pruning cannot race.
LOCK_FILE="$INSTALL_DIR/.pawd-rollout.lock"
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
    echo "error: another pawd rollout is already in progress ($LOCK_FILE)" >&2
    exit 1
fi

TMP_LINKS=()
STAGED_DAEMON=""
STAGED_CLI=""
PREV_BACKUP=""
COMMITTED=0

cleanup_on_exit() {
    for tmp in "${TMP_LINKS[@]}"; do
        rm -f -- "$tmp"
    done
    if [[ "$COMMITTED" -ne 1 ]]; then
        [[ -n "$STAGED_DAEMON" ]] && rm -f -- "$STAGED_DAEMON"
        [[ -n "$STAGED_CLI" ]] && rm -f -- "$STAGED_CLI"
        [[ -n "$PREV_BACKUP" ]] && rm -f -- "$PREV_BACKUP"
    fi
}
trap cleanup_on_exit EXIT

if [[ -z "$PREBUILT_DAEMON" ]]; then
    echo "[rollout] building release binaries in $REPO_DIR"
    cargo build --manifest-path "$REPO_DIR/Cargo.toml" --release --bin pawd --bin paw
    TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
    CANDIDATE_DAEMON="$TARGET_DIR/release/pawd"
    if [[ -z "$PREBUILT_CLI" && -x "$TARGET_DIR/release/paw" ]]; then
        PREBUILT_CLI="$TARGET_DIR/release/paw"
    fi
else
    CANDIDATE_DAEMON="$PREBUILT_DAEMON"
fi

if [[ ! -x "$CANDIDATE_DAEMON" ]]; then
    echo "error: candidate pawd binary is missing or not executable: $CANDIDATE_DAEMON" >&2
    exit 1
fi

# Resolve default healthcheck CLI before touching live symlinks so missing CLI fails fast.
HEALTH_CLI_BIN=""
if [[ -z "$HEALTH_CMD" ]]; then
    if [[ -n "$PREBUILT_CLI" && -x "$PREBUILT_CLI" ]]; then
        HEALTH_CLI_BIN="$PREBUILT_CLI"
    elif [[ -x "$INSTALL_DIR/paw" ]]; then
        HEALTH_CLI_BIN="$INSTALL_DIR/paw"
    elif command -v paw >/dev/null 2>&1; then
        HEALTH_CLI_BIN="$(command -v paw)"
    else
        echo "error: no executable 'paw' CLI found for healthcheck (pass --cli-binary or --health-cmd)" >&2
        exit 1
    fi
fi

STAMP="$(date -u +%Y%m%dT%H%M%SZ)-$$"
STAGED_DAEMON="$INSTALL_DIR/pawd.new.$STAMP"
cp -- "$CANDIDATE_DAEMON" "$STAGED_DAEMON"
chmod 0755 -- "$STAGED_DAEMON"

run_self_check() {
    if [[ -n "$ENV_FILE" ]]; then
        (
            while IFS= read -r line || [[ -n "$line" ]]; do
                [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
                line="${line#export }"
                if [[ "$line" =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; then
                    key="${line%%=*}"
                    val="${line#*=}"
                    if [[ "$val" =~ ^\"(.*)\"$ ]]; then
                        val="${BASH_REMATCH[1]}"
                    elif [[ "$val" =~ ^\'(.*)\'$ ]]; then
                        val="${BASH_REMATCH[1]}"
                    fi
                    export "$key=$val"
                fi
            done < "$ENV_FILE"
            exec "$STAGED_DAEMON" --config "$CONFIG_PATH" --self-check
        )
    else
        "$STAGED_DAEMON" --config "$CONFIG_PATH" --self-check
    fi
}

echo "[rollout] running --self-check on staged binary"
if ! run_self_check; then
    echo "[rollout] self-check failed; removing staged binary without touching live pawd" >&2
    exit 1
fi

LIVE_LINK="$INSTALL_DIR/pawd"
PREV_LINK="$INSTALL_DIR/pawd.prev"
HAS_PREV=0
PREV_TARGET=""

atomic_swap_link() {
    local target="$1"
    local link_path="$2"
    local tmp_link="${link_path}.tmp.$$.$RANDOM"
    TMP_LINKS+=("$tmp_link")
    ln -sfn -- "$target" "$tmp_link"
    mv -Tf -- "$tmp_link" "$link_path"
}

if [[ -L "$LIVE_LINK" ]]; then
    PREV_TARGET="$(readlink -f -- "$LIVE_LINK" 2>/dev/null || true)"
    if [[ -n "$PREV_TARGET" && -e "$PREV_TARGET" ]]; then
        HAS_PREV=1
    fi
elif [[ -f "$LIVE_LINK" ]]; then
    PREV_BACKUP="$INSTALL_DIR/pawd.prev.initial.$STAMP"
    cp -- "$LIVE_LINK" "$PREV_BACKUP"
    chmod 0755 -- "$PREV_BACKUP"
    PREV_TARGET="$PREV_BACKUP"
    HAS_PREV=1
fi

run_restart() {
    if [[ -n "$RESTART_CMD" ]]; then
        bash -c "$RESTART_CMD"
    else
        systemctl --user restart pawd.service
    fi
}

run_healthcheck_once() {
    local remaining="$1"
    local probe_limit=5
    if [[ "$remaining" -lt "$probe_limit" ]]; then
        probe_limit="$remaining"
    fi
    if [[ -n "$HEALTH_CMD" ]]; then
        if command -v timeout >/dev/null 2>&1; then
            timeout "$probe_limit" bash -c "$HEALTH_CMD" >/dev/null 2>&1
        else
            bash -c "$HEALTH_CMD" >/dev/null 2>&1
        fi
    else
        if command -v timeout >/dev/null 2>&1; then
            timeout "$probe_limit" "$HEALTH_CLI_BIN" --socket "$SOCKET_PATH" status >/dev/null 2>&1
        else
            "$HEALTH_CLI_BIN" --socket "$SOCKET_PATH" status >/dev/null 2>&1
        fi
    fi
}

rollback() {
    echo "[rollout] healthcheck failed; initiating automatic rollback" >&2
    if [[ "$HAS_PREV" -eq 1 && -n "$PREV_TARGET" && -e "$PREV_TARGET" ]]; then
        atomic_swap_link "$PREV_TARGET" "$LIVE_LINK"
        if [[ -n "$PREV_BACKUP" && "$PREV_TARGET" == "$PREV_BACKUP" ]]; then
            # Preserve the initial backup binary since LIVE_LINK now points to it.
            PREV_BACKUP=""
        fi
        if ! run_restart; then
            echo "[rollout] warning: restart during rollback returned non-zero" >&2
        fi
        echo "[rollout] rolled back $LIVE_LINK -> $PREV_TARGET" >&2
    else
        rm -f -- "$LIVE_LINK"
        echo "[rollout] removed failed initial symlink $LIVE_LINK (no previous binary recorded)" >&2
    fi
    exit 1
}

echo "[rollout] atomically swapping $LIVE_LINK -> $STAGED_DAEMON"
atomic_swap_link "$STAGED_DAEMON" "$LIVE_LINK"

if ! run_restart; then
    rollback
fi

echo "[rollout] waiting up to ${HEALTH_TIMEOUT}s for pawd healthcheck"
HEALTHY=0
SECONDS=0
while true; do
    REMAINING=$((HEALTH_TIMEOUT - SECONDS))
    if [[ "$REMAINING" -lt 1 ]]; then
        REMAINING=1
    fi
    if run_healthcheck_once "$REMAINING"; then
        HEALTHY=1
        break
    fi
    if [[ "$SECONDS" -ge "$HEALTH_TIMEOUT" ]]; then
        break
    fi
    sleep 1
done

if [[ "$HEALTHY" -ne 1 ]]; then
    rollback
fi

# Commit rollback metadata only after the new binary is verified healthy.
if [[ "$HAS_PREV" -eq 1 && -n "$PREV_TARGET" && -e "$PREV_TARGET" ]]; then
    atomic_swap_link "$PREV_TARGET" "$PREV_LINK"
fi

if [[ -n "$PREBUILT_CLI" && -x "$PREBUILT_CLI" ]]; then
    STAGED_CLI="$INSTALL_DIR/paw.new.$STAMP"
    cp -- "$PREBUILT_CLI" "$STAGED_CLI"
    chmod 0755 -- "$STAGED_CLI"
    atomic_swap_link "$STAGED_CLI" "$INSTALL_DIR/paw"
fi

COMMITTED=1

# Retain only the currently active binaries and immediate rollback target.
ACTIVE_REAL="$(readlink -f -- "$LIVE_LINK" 2>/dev/null || true)"
PREV_REAL="$(readlink -f -- "$PREV_LINK" 2>/dev/null || true)"
ACTIVE_CLI_REAL="$(readlink -f -- "$INSTALL_DIR/paw" 2>/dev/null || true)"

for old in "$INSTALL_DIR"/pawd.new.* "$INSTALL_DIR"/pawd.prev.initial.*; do
    [[ -e "$old" ]] || continue
    old_real="$(readlink -f -- "$old" 2>/dev/null || true)"
    if [[ -n "$old_real" && "$old_real" != "$ACTIVE_REAL" && "$old_real" != "$PREV_REAL" ]]; then
        rm -f -- "$old"
    fi
done

for old_cli in "$INSTALL_DIR"/paw.new.*; do
    [[ -e "$old_cli" ]] || continue
    old_cli_real="$(readlink -f -- "$old_cli" 2>/dev/null || true)"
    if [[ -n "$old_cli_real" && "$old_cli_real" != "$ACTIVE_CLI_REAL" ]]; then
        rm -f -- "$old_cli"
    fi
done

echo "[rollout] rollout succeeded: $LIVE_LINK -> $ACTIVE_REAL"
