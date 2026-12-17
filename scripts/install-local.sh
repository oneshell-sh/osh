#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO_BIN="${HOME}/.cargo/bin/cargo"
DEST="${HOME}/.local/bin"
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: scripts/install-local.sh [--dest <dir>] [--dry-run]

Builds a locally tuned release binary of `osh` with full LTO and
`-C target-cpu=native` using `~/.cargo/bin/cargo`, then installs it
into <dir> (default: ~/.local/bin). Does not modify /etc/shells or
invoke chsh.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dest)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "install-local.sh: --dest requires a directory argument" >&2
                exit 2
            fi
            DEST="$2"
            shift 2
            ;;
        --dest=*)
            DEST="${1#*=}"
            if [[ -z "$DEST" ]]; then
                echo "install-local.sh: --dest requires a directory argument" >&2
                exit 2
            fi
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
            echo "install-local.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
BIN_SRC="${TARGET_DIR}/release/osh"
BIN_DEST="${DEST%/}/osh"

BUILD_CMD=(
    "$CARGO_BIN" build
    --manifest-path "${REPO_ROOT}/Cargo.toml"
    --locked
    --release
    --bin osh
)

if [[ "$DRY_RUN" -eq 1 ]]; then
    printf 'CARGO_PROFILE_RELEASE_LTO=fat RUSTFLAGS="-C target-cpu=native"'
    printf ' %q' "${BUILD_CMD[@]}"
    printf '\n'
    printf 'install -d %q\n' "$DEST"
    printf 'install -m 0755 %q %q\n' "$BIN_SRC" "${BIN_DEST}.tmp.$$"
    printf 'mv -f %q %q\n' "${BIN_DEST}.tmp.$$" "$BIN_DEST"
    exit 0
fi

if [[ ! -x "$CARGO_BIN" ]]; then
    echo "install-local.sh: cargo not found or not executable at ${CARGO_BIN}" >&2
    exit 1
fi

CARGO_PROFILE_RELEASE_LTO=fat \
RUSTFLAGS="-C target-cpu=native" \
    "${BUILD_CMD[@]}"

install -d "$DEST"
TMP_DEST="${BIN_DEST}.tmp.$$"
trap 'rm -f "$TMP_DEST"' EXIT
install -m 0755 "$BIN_SRC" "$TMP_DEST"
mv -f "$TMP_DEST" "$BIN_DEST"
trap - EXIT

echo "Installed ${BIN_DEST}"
