#!/bin/sh
# One-line installer for prebuilt `paw`, `pawd`, and `paw-node` Linux binaries.
# Usage:
#   curl -fsSL --proto '=https' --tlsv1.2 https://raw.githubusercontent.com/itsemon245/paw/main/install.sh | sh
# Optional env vars:
#   PAW_VERSION      Release tag to install (e.g. v0.1.0-rc1). Defaults to latest release.
#   PAW_INSTALL_DIR  Destination directory (default: ~/.local/bin).
#   PAW_REPO         GitHub owner/repo (default: itsemon245/paw).
#   PAW_BASE_URL     Override download base URL (for offline mirrors or testing).

set -eu

REPO="${PAW_REPO:-itsemon245/paw}"
INSTALL_DIR="${PAW_INSTALL_DIR:-${HOME}/.local/bin}"
VERSION="${PAW_VERSION:-}"
BASE_URL="${PAW_BASE_URL:-}"
TMP_DIR=""
TMP_DEST=""

die() {
    printf 'error: %s\n' "$1" >&2
    exit 1
}

cleanup() {
    if [ -n "$TMP_DEST" ] && [ -e "$TMP_DEST" ]; then
        rm -f "$TMP_DEST"
    fi
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

detect_target() {
    os="$(uname -s)"
    [ "$os" = "Linux" ] || die "paw currently supports Linux only (detected: $os)"

    arch="$(uname -m)"
    case "$arch" in
        x86_64 | amd64) printf '%s' "x86_64-unknown-linux-gnu" ;;
        aarch64 | arm64) printf '%s' "aarch64-unknown-linux-gnu" ;;
        *) die "unsupported Linux architecture: $arch" ;;
    esac
}

validate_version() {
    case "$1" in
        "" | *[!A-Za-z0-9._-]* | *..*) die "invalid PAW_VERSION: $1" ;;
        v[0-9]*) ;;
        *) die "PAW_VERSION must match v<digit>... (got: $1)" ;;
    esac
}

validate_repo() {
    case "$1" in
        "" | */*/* | *[!A-Za-z0-9._/-]* | *..*) die "invalid PAW_REPO: $1" ;;
        */*) ;;
        *) die "PAW_REPO must match owner/repo (got: $1)" ;;
    esac
    owner="${1%%/*}"
    name="${1#*/}"
    case "$owner" in
        "" | "." | "..") die "invalid PAW_REPO owner: $1" ;;
    esac
    case "$name" in
        "" | "." | "..") die "invalid PAW_REPO name: $1" ;;
    esac
}

validate_install_dir() {
    case "$1" in
        "" | -*) die "invalid PAW_INSTALL_DIR: $1" ;;
    esac
}

fetch_file() {
    url="$1"
    dest="$2"
    if [ -n "$BASE_URL" ]; then
        case "$url" in
            https://*)
                curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 "$url" -o "$dest"
                ;;
            *)
                curl -fsSL "$url" -o "$dest"
                ;;
        esac
    else
        curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 "$url" -o "$dest"
    fi
}

resolve_latest_version() {
    api_base="https://api.github.com/repos/${REPO}"
    # Prefer the latest stable release; fall back to the newest pre-release (e.g. v0.1.0-rc1).
    tag="$(curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
        -H 'Accept: application/vnd.github+json' \
        "${api_base}/releases/latest" 2>/dev/null \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 || true)"
    if [ -z "$tag" ]; then
        tag="$(curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
            -H 'Accept: application/vnd.github+json' \
            "${api_base}/releases?per_page=1" \
            | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 || true)"
    fi
    [ -n "$tag" ] || die "could not determine latest release for ${REPO}; set PAW_VERSION explicitly"
    printf '%s' "$tag"
}

verify_sha256() {
    archive_path="$1"
    archive_name="$2"
    sums_path="$3"

    expected="$(awk -v name="$archive_name" '
        {
            sub(/\r$/, "")
            if ($2 == name || $2 == ("*" name)) {
                print tolower($1)
                exit
            }
        }
    ' "$sums_path")"
    [ -n "$expected" ] || die "checksum for ${archive_name} not found in SHA256SUMS.txt"
    case "$expected" in
        *[!0-9a-f]*) die "malformed SHA-256 checksum for ${archive_name}" ;;
    esac
    [ "${#expected}" -eq 64 ] || die "malformed SHA-256 checksum length for ${archive_name}"

    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$archive_path" | awk '{ print tolower($1) }')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$archive_path" | awk '{ print tolower($1) }')"
    else
        die "neither sha256sum nor shasum found to verify download integrity"
    fi

    [ "$expected" = "$actual" ] || die "SHA-256 mismatch for ${archive_name} (expected ${expected}, got ${actual})"
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd install
    need_cmd awk
    need_cmd sed
    need_cmd mktemp
    need_cmd head
    need_cmd uname

    validate_repo "$REPO"
    validate_install_dir "$INSTALL_DIR"

    target="$(detect_target)"
    if [ -z "$VERSION" ]; then
        VERSION="$(resolve_latest_version)"
    fi
    validate_version "$VERSION"

    archive_name="paw-${VERSION}-${target}.tar.gz"
    stage_rel="paw-${VERSION}-${target}"
    if [ -n "$BASE_URL" ]; then
        download_base="${BASE_URL%/}"
    else
        download_base="https://github.com/${REPO}/releases/download/${VERSION}"
    fi

    TMP_DIR="$(mktemp -d)"
    trap cleanup EXIT
    trap 'cleanup; exit 130' INT
    trap 'cleanup; exit 143' TERM

    printf 'Downloading paw %s (%s)...\n' "$VERSION" "$target"
    fetch_file "${download_base}/${archive_name}" "${TMP_DIR}/${archive_name}"
    fetch_file "${download_base}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"

    verify_sha256 "${TMP_DIR}/${archive_name}" "$archive_name" "${TMP_DIR}/SHA256SUMS.txt"
    printf 'SHA-256 verified.\n'

    tar -xzf "${TMP_DIR}/${archive_name}" -C "${TMP_DIR}" \
        "${stage_rel}/paw" \
        "${stage_rel}/pawd" \
        "${stage_rel}/paw-node"

    extracted="${TMP_DIR}/${stage_rel}"
    [ ! -L "$extracted" ] && [ -d "$extracted" ] || die "invalid release archive layout"

    install -d -m 0755 -- "$INSTALL_DIR"
    for bin in paw pawd paw-node; do
        src="${extracted}/${bin}"
        dest="${INSTALL_DIR}/${bin}"
        [ ! -L "$src" ] && [ -f "$src" ] || die "release archive missing regular binary: ${bin}"
        [ ! -d "$dest" ] || die "destination path is a directory: ${dest}"
        TMP_DEST="$(mktemp "${INSTALL_DIR}/.${bin}.tmp.XXXXXX")"
        install -m 0755 -- "$src" "$TMP_DEST"
        mv -f -- "$TMP_DEST" "$dest"
        TMP_DEST=""
    done

    printf '\nInstalled paw, pawd, and paw-node (%s) to %s\n' "$VERSION" "$INSTALL_DIR"
    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *) printf 'Note: add %s to your PATH (e.g. export PATH="%s:$PATH")\n' "$INSTALL_DIR" "$INSTALL_DIR" ;;
    esac
    printf '\nNext steps:\n'
    printf '  paw init\n'
    printf '  paw start\n'
    printf '  paw doctor\n'
}

main "$@"
