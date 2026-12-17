#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO_BIN="${HOME}/.cargo/bin/cargo"
DEST="${HOME}/.local/bin"
DRY_RUN=0
PGO=0

usage() {
    cat <<'EOF'
Usage: scripts/install-local.sh [--dest <dir>] [--pgo] [--dry-run]

Builds a locally tuned release binary of `osh` with full LTO and
`-C target-cpu=native` using `~/.cargo/bin/cargo`, then installs it
into <dir> (default: ~/.local/bin). Does not modify /etc/shells or
invoke chsh.

Options:
  --dest <dir>  Install directory (default: ~/.local/bin)
  --pgo         Run 2-stage Profile-Guided Optimization build via llvm-profdata
  --dry-run     Print commands without executing them
EOF
}

find_llvm_profdata() {
    local rustc_bin="${HOME}/.cargo/bin/rustc"
    if [[ ! -x "$rustc_bin" ]]; then
        rustc_bin="$(command -v rustc || true)"
    fi
    if [[ -n "$rustc_bin" ]]; then
        local sysroot host candidate
        sysroot="$("$rustc_bin" --print sysroot 2>/dev/null || true)"
        host="$("$rustc_bin" -vV 2>/dev/null | awk '/^host: / { print $2 }')"
        if [[ -n "$sysroot" && -n "$host" ]]; then
            candidate="${sysroot}/lib/rustlib/${host}/bin/llvm-profdata"
            if [[ -x "$candidate" ]]; then
                printf '%s\n' "$candidate"
                return 0
            fi
        fi
    fi
    if command -v llvm-profdata >/dev/null 2>&1; then
        command -v llvm-profdata
        return 0
    fi
    return 1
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
        --pgo)
            PGO=1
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

TRAIN_ARITH='i=0; while (( i < 20000 )); do (( i++ )); done'
TRAIN_TRIM='s="/usr/local/share/zsh/functions"; i=0; while (( i < 10000 )); do x=${s##*/}; y=${s%/*}; (( i++ )); done'

if [[ "$DRY_RUN" -eq 1 ]]; then
    if [[ "$PGO" -eq 1 ]]; then
        LLVM_PROFDATA="$(find_llvm_profdata || printf '%s' 'llvm-profdata')"
        PGO_DIR="${TMPDIR:-/tmp}/osh-pgo.$$"
        printf 'RUSTFLAGS="-C target-cpu=native -C profile-generate=%s"' "$PGO_DIR"
        printf ' %q' "${BUILD_CMD[@]}"
        printf '\n'
        printf '%q -fc %q\n' "$BIN_SRC" ':'
        printf '%q -fc %q\n' "$BIN_SRC" "$TRAIN_ARITH"
        printf '%q -fc %q\n' "$BIN_SRC" "$TRAIN_TRIM"
        if [[ -f "${HOME}/.zshrc" ]]; then
            printf '%q -ic %q\n' "$BIN_SRC" 'exit'
        fi
        printf '%q merge -o %q %q\n' "$LLVM_PROFDATA" "${PGO_DIR}/merged.profdata" "$PGO_DIR"
        printf 'CARGO_PROFILE_RELEASE_LTO=fat RUSTFLAGS="-C target-cpu=native -C profile-use=%s -C llvm-args=-pgo-warn-missing-function"' "${PGO_DIR}/merged.profdata"
        printf ' %q' "${BUILD_CMD[@]}"
        printf '\n'
        printf 'install -d %q\n' "$DEST"
        printf 'install -m 0755 %q %q\n' "$BIN_SRC" "${BIN_DEST}.tmp.$$"
        printf 'mv -f %q %q\n' "${BIN_DEST}.tmp.$$" "$BIN_DEST"
        printf 'rm -rf %q\n' "$PGO_DIR"
    else
        printf 'CARGO_PROFILE_RELEASE_LTO=fat RUSTFLAGS="-C target-cpu=native"'
        printf ' %q' "${BUILD_CMD[@]}"
        printf '\n'
        printf 'install -d %q\n' "$DEST"
        printf 'install -m 0755 %q %q\n' "$BIN_SRC" "${BIN_DEST}.tmp.$$"
        printf 'mv -f %q %q\n' "${BIN_DEST}.tmp.$$" "$BIN_DEST"
    fi
    exit 0
fi

if [[ ! -x "$CARGO_BIN" ]]; then
    echo "install-local.sh: cargo not found or not executable at ${CARGO_BIN}" >&2
    exit 1
fi

TMP_DEST="${BIN_DEST}.tmp.$$"
PGO_DIR=""
cleanup() {
    rm -f "$TMP_DEST"
    if [[ -n "$PGO_DIR" ]]; then
        rm -rf "$PGO_DIR"
    fi
}
trap cleanup EXIT

if [[ "$PGO" -eq 1 ]]; then
    if ! LLVM_PROFDATA="$(find_llvm_profdata)"; then
        echo "install-local.sh: llvm-profdata not found; install with 'rustup component add llvm-tools' or ensure llvm-profdata is in PATH" >&2
        exit 1
    fi
    PGO_DIR="$(mktemp -d "${TMPDIR:-/tmp}/osh-pgo.XXXXXX")"

    RUSTFLAGS="-C target-cpu=native -C profile-generate=${PGO_DIR}" \
        "${BUILD_CMD[@]}"

    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" -fc ':'
    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" -fc "$TRAIN_ARITH"
    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" -fc "$TRAIN_TRIM"
    if [[ -f "${HOME}/.zshrc" ]]; then
        LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" \
            "$BIN_SRC" -ic 'exit' </dev/null >/dev/null 2>&1 || true
    fi

    "$LLVM_PROFDATA" merge -o "${PGO_DIR}/merged.profdata" "$PGO_DIR"

    CARGO_PROFILE_RELEASE_LTO=fat \
    RUSTFLAGS="-C target-cpu=native -C profile-use=${PGO_DIR}/merged.profdata -C llvm-args=-pgo-warn-missing-function" \
        "${BUILD_CMD[@]}"
else
    CARGO_PROFILE_RELEASE_LTO=fat \
    RUSTFLAGS="-C target-cpu=native" \
        "${BUILD_CMD[@]}"
fi

install -d "$DEST"
install -m 0755 "$BIN_SRC" "$TMP_DEST"
mv -f "$TMP_DEST" "$BIN_DEST"
if [[ -n "$PGO_DIR" ]]; then
    rm -rf "$PGO_DIR"
    PGO_DIR=""
fi
trap - EXIT

echo "Installed ${BIN_DEST}"
