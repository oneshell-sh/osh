#!/usr/bin/env bash
set -euo pipefail

REPO="${OSH_REPO:-oneshell-sh/osh}"
VERSION="latest"
DEST="${HOME}/.local/bin"
WITH_SHIMS=1
SHIMS_DIR=""
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: scripts/install.sh [--version <tag|latest>] [--dest <dir>] [--shims-dir <dir>] [--no-shims] [--dry-run]

Downloads a prebuilt `osh` release tarball from GitHub Releases, verifies its
SHA256 checksum, installs `osh` into <dir> (default: ~/.local/bin), and installs
multicall shims (zsh, bash, rbash, sh, dash) via `osh --install-shims`.

For private repositories, set GITHUB_TOKEN or GH_TOKEN, or authenticate `gh`.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version)
            VERSION="${2:-}"
            [[ -n "$VERSION" ]] || { echo "install.sh: --version requires a value" >&2; exit 2; }
            shift 2
            ;;
        --version=*)
            VERSION="${1#*=}"
            [[ -n "$VERSION" ]] || { echo "install.sh: --version requires a value" >&2; exit 2; }
            shift
            ;;
        --dest)
            DEST="${2:-}"
            [[ -n "$DEST" ]] || { echo "install.sh: --dest requires a directory" >&2; exit 2; }
            shift 2
            ;;
        --dest=*)
            DEST="${1#*=}"
            [[ -n "$DEST" ]] || { echo "install.sh: --dest requires a directory" >&2; exit 2; }
            shift
            ;;
        --shims-dir)
            WITH_SHIMS=1
            SHIMS_DIR="${2:-}"
            [[ -n "$SHIMS_DIR" ]] || { echo "install.sh: --shims-dir requires a directory" >&2; exit 2; }
            shift 2
            ;;
        --shims-dir=*)
            WITH_SHIMS=1
            SHIMS_DIR="${1#*=}"
            [[ -n "$SHIMS_DIR" ]] || { echo "install.sh: --shims-dir requires a directory" >&2; exit 2; }
            shift
            ;;
        --no-shims)
            WITH_SHIMS=0
            SHIMS_DIR=""
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "install.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

detect_target() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}:${arch}" in
        Linux:x86_64|Linux:amd64) printf '%s\n' "x86_64-unknown-linux-gnu" ;;
        Linux:aarch64|Linux:arm64) printf '%s\n' "aarch64-unknown-linux-gnu" ;;
        Darwin:arm64|Darwin:aarch64) printf '%s\n' "aarch64-apple-darwin" ;;
        Darwin:x86_64) printf '%s\n' "x86_64-apple-darwin" ;;
        *)
            echo "install.sh: unsupported platform ${os}:${arch}" >&2
            exit 1
            ;;
    esac
}

verify_sha256() {
    local dir="$1"
    local file="$2"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$dir" && grep "  ${file}$" SHA256SUMS | sha256sum -c -)
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$dir" && grep "  ${file}$" SHA256SUMS | shasum -a 256 -c -)
    else
        echo "install.sh: neither sha256sum nor shasum found" >&2
        exit 1
    fi
}

resolve_shims_dir() {
    if [[ -n "$SHIMS_DIR" ]]; then
        printf '%s\n' "$SHIMS_DIR"
        return
    fi
    local norm="${DEST%/}"
    if [[ "$norm" == */bin && -n "${norm%/bin}" ]]; then
        printf '%s/libexec/osh\n' "${norm%/bin}"
    else
        printf '%s/.local/libexec/osh\n' "$HOME"
    fi
}

TARGET="$(detect_target)"
TAG="$VERSION"

if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "repo: $REPO"
    echo "version: $TAG"
    echo "target: $TARGET"
    echo "asset: osh-${TAG}-${TARGET}.tar.gz"
    echo "dest: $DEST/osh"
    if [[ "$WITH_SHIMS" -eq 1 ]]; then
        echo "shims-dir: $(resolve_shims_dir)"
    else
        echo "shims: disabled"
    fi
    exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

if [[ "$TAG" == "latest" ]]; then
    if command -v gh >/dev/null 2>&1; then
        TAG="$(gh release view --repo "$REPO" --json tagName --jq '.tagName')"
    elif [[ -n "${GITHUB_TOKEN:-${GH_TOKEN:-}}" ]]; then
        TAG="$(curl -fsSL -H "Authorization: Bearer ${GITHUB_TOKEN:-${GH_TOKEN:-}}" \
            "https://api.github.com/repos/${REPO}/releases/latest" \
            | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
            | head -n1)"
    else
        LATEST_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
        TAG="${LATEST_URL##*/}"
    fi
    if [[ -z "$TAG" || "$TAG" == "latest" ]]; then
        echo "install.sh: failed to resolve latest release tag for ${REPO}" >&2
        exit 1
    fi
fi

ASSET="osh-${TAG}-${TARGET}.tar.gz"

if command -v gh >/dev/null 2>&1; then
    gh release download "$TAG" --repo "$REPO" --dir "$TMP_DIR" --pattern "$ASSET" --pattern "SHA256SUMS"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
    AUTH_ARGS=()
    if [[ -n "${GITHUB_TOKEN:-${GH_TOKEN:-}}" ]]; then
        AUTH_ARGS=(-H "Authorization: Bearer ${GITHUB_TOKEN:-${GH_TOKEN:-}}")
    fi
    curl -fsSL "${AUTH_ARGS[@]}" "${BASE_URL}/${ASSET}" -o "${TMP_DIR}/${ASSET}"
    curl -fsSL "${AUTH_ARGS[@]}" "${BASE_URL}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS"
fi

verify_sha256 "$TMP_DIR" "$ASSET"

tar -xzf "${TMP_DIR}/${ASSET}" -C "$TMP_DIR"
BIN_SRC="${TMP_DIR}/osh-${TAG}-${TARGET}/osh"
if [[ ! -f "$BIN_SRC" ]]; then
    BIN_SRC="${TMP_DIR}/osh"
fi
[[ -f "$BIN_SRC" ]] || { echo "install.sh: extracted archive missing osh binary" >&2; exit 1; }

mkdir -p "$DEST"
install -m 0755 "$BIN_SRC" "${DEST}/osh.tmp.$$"
mv -f "${DEST}/osh.tmp.$$" "${DEST}/osh"
echo "Installed ${DEST}/osh (${TAG}, ${TARGET})"

if [[ "$WITH_SHIMS" -eq 1 ]]; then
    TARGET_SHIMS="$(resolve_shims_dir)"
    "${DEST}/osh" --install-shims "$TARGET_SHIMS"
    echo "Installed shims in ${TARGET_SHIMS}"
    echo "Add to PATH: export PATH=\"${TARGET_SHIMS}:\$PATH\""
fi
echo "Try with your current config: ${DEST}/osh zsh"
echo "Check setup: ${DEST}/osh doctor"
