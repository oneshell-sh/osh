#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO_BIN="${CARGO_HOME:-${HOME}/.cargo}/bin/cargo"
if [[ ! -x "$CARGO_BIN" ]]; then
    CARGO_BIN="$(command -v cargo || true)"
fi
DEST="${HOME}/.local/bin"
WITH_SHIMS=1
SHIMS_DIR=""
DRY_RUN=0
PGO=0

usage() {
    cat <<'EOF'
Usage: scripts/install-local.sh [--dest <dir>] [--shims-dir <dir>] [--no-shims] [--pgo] [--dry-run]

Builds a locally tuned release binary of `osh` with full LTO and
`-C target-cpu=native` using `~/.cargo/bin/cargo`, then installs it
into <dir> (default: ~/.local/bin). Does not modify /etc/shells or
invoke chsh.

By default, unprefixed shims (zsh, bash, rbash, sh, dash) are installed
via `osh --install-shims` into <prefix>/libexec/osh when normalized
--dest ends in /bin with a non-empty <prefix>, or into
~/.local/libexec/osh otherwise. Pass --no-shims to skip shim creation.

Options:
  --dest <dir>       Install directory (default: ~/.local/bin)
  --shims-dir <dir>  Override shims directory (must differ from --dest)
  --no-shims         Skip installing unprefixed shims
  --pgo              Run 2-stage Profile-Guided Optimization build via llvm-profdata
  --dry-run          Run preflight checks and print commands without executing them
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
        --no-shims)
            WITH_SHIMS=0
            SHIMS_DIR=""
            shift
            ;;
        --shims-dir)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "install-local.sh: --shims-dir requires a directory argument" >&2
                exit 2
            fi
            WITH_SHIMS=1
            SHIMS_DIR="$2"
            shift 2
            ;;
        --shims-dir=*)
            SHIMS_DIR="${1#*=}"
            if [[ -z "$SHIMS_DIR" ]]; then
                echo "install-local.sh: --shims-dir requires a directory argument" >&2
                exit 2
            fi
            WITH_SHIMS=1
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
LEGACY_ALIAS_NAMES=(osh-zsh osh-bash osh-sh)
SHIMS=(zsh bash rbash sh dash)
SYSTEM_BIN_DIRS=(/bin /usr/bin /sbin /usr/sbin /usr/local/bin /opt/homebrew/bin)

# Resolve a possibly nonexistent directory path to an absolute normalized path
# by canonicalizing the deepest existing ancestor via `cd -P && pwd` and
# collapsing `.`/`..` components in the nonexistent tail.
norm_dir() {
    local p="$1"
    if [[ -z "$p" ]]; then
        return 1
    fi
    if [[ "$p" != /* ]]; then
        p="${PWD}/${p}"
    fi
    while [[ "$p" != "/" && "$p" == */ ]]; do
        p="${p%/}"
    done

    local -a tail=()
    while [[ ! -d "$p" ]]; do
        local base="${p##*/}"
        tail=("$base" "${tail[@]+"${tail[@]}"}")
        if [[ "$p" == "${p%/*}" || -z "${p%/*}" ]]; then
            p="/"
            break
        fi
        p="${p%/*}"
        while [[ "$p" != "/" && "$p" == */ ]]; do
            p="${p%/}"
        done
    done

    local resolved
    resolved="$(cd -P "$p" && pwd)"

    local -a parts=()
    if [[ "$resolved" != "/" ]]; then
        local IFS=/
        read -r -a parts <<< "${resolved#/}"
    fi

    local comp
    for comp in "${tail[@]+"${tail[@]}"}"; do
        case "$comp" in
            ""|".")
                continue
                ;;
            "..")
                if [[ "${#parts[@]}" -gt 0 ]]; then
                    unset 'parts[${#parts[@]}-1]'
                fi
                ;;
            *)
                parts+=("$comp")
                ;;
        esac
    done

    if [[ "${#parts[@]}" -eq 0 ]]; then
        printf '/\n'
    else
        local out=""
        for comp in "${parts[@]}"; do
            out+="/${comp}"
        done
        printf '%s\n' "$out"
    fi
}

join_path() {
    local dir="$1" name="$2"
    if [[ "$dir" == "/" ]]; then
        printf '/%s\n' "$name"
    else
        printf '%s/%s\n' "$dir" "$name"
    fi
}

DEST_NORM="$(norm_dir "$DEST")"
BIN_DEST="$(join_path "$DEST_NORM" osh)"
SHIMS_NORM=""
if [[ "$WITH_SHIMS" -eq 1 ]]; then
    if [[ -z "$SHIMS_DIR" ]]; then
        if [[ "$DEST_NORM" == */bin && -n "${DEST_NORM%/bin}" ]]; then
            SHIMS_DIR="${DEST_NORM%/bin}/libexec/osh"
        else
            SHIMS_DIR="${HOME}/.local/libexec/osh"
        fi
    fi
    SHIMS_NORM="$(norm_dir "$SHIMS_DIR")"
fi

preflight() {
    if [[ ( -e "$DEST_NORM" || -L "$DEST_NORM" ) && ! -d "$DEST_NORM" ]]; then
        echo "install-local.sh: install directory ${DEST_NORM} exists and is not a directory" >&2
        exit 2
    fi

    if [[ -d "$BIN_DEST" ]]; then
        echo "install-local.sh: refusing to replace directory ${BIN_DEST}" >&2
        exit 2
    fi
    if [[ -L "$BIN_DEST" ]]; then
        local bin_target
        bin_target="$(readlink "$BIN_DEST")"
        if [[ "${bin_target##*/}" != "osh" ]]; then
            echo "install-local.sh: refusing to replace symlink ${BIN_DEST} -> ${bin_target} (target basename is not osh)" >&2
            exit 2
        fi
    fi

    if [[ "$WITH_SHIMS" -eq 1 ]]; then
        if [[ ( -e "$SHIMS_NORM" || -L "$SHIMS_NORM" ) && ! -d "$SHIMS_NORM" ]]; then
            echo "install-local.sh: shims directory ${SHIMS_NORM} exists and is not a directory" >&2
            exit 2
        fi
        if [[ "$SHIMS_NORM" == "$DEST_NORM" ]]; then
            echo "install-local.sh: --shims-dir (${SHIMS_NORM}) must differ from --dest (${DEST_NORM})" >&2
            exit 2
        fi

        local sys_dir sys_canon
        for sys_dir in "${SYSTEM_BIN_DIRS[@]}"; do
            sys_canon="$(norm_dir "$sys_dir")"
            if [[ "$SHIMS_NORM" == "$sys_dir" || "$SHIMS_NORM" == "$sys_canon" ]]; then
                echo "install-local.sh: refusing to install shims into system bin directory ${SHIMS_NORM}" >&2
                exit 2
            fi
        done

        local shim_name shim_path shim_target
        for shim_name in "${SHIMS[@]}"; do
            shim_path="$(join_path "$SHIMS_NORM" "$shim_name")"
            if [[ -e "$shim_path" || -L "$shim_path" ]]; then
                if [[ ! -L "$shim_path" ]]; then
                    echo "install-local.sh: refusing to overwrite non-symlink ${shim_path}" >&2
                    exit 2
                fi
                shim_target="$(readlink "$shim_path")"
                if [[ "${shim_target##*/}" != "osh" && ! "$shim_path" -ef "$BIN_DEST" ]]; then
                    echo "install-local.sh: refusing to overwrite unrelated symlink ${shim_path} -> ${shim_target}" >&2
                    exit 2
                fi
            fi
        done
    fi
}

print_install_cmds() {
    printf 'install -d %q\n' "$DEST_NORM"
    printf 'install -m 0755 %q %q\n' "$BIN_SRC" "${BIN_DEST}.tmp.$$"
    printf 'mv -f %q %q\n' "${BIN_DEST}.tmp.$$" "$BIN_DEST"
    if [[ "$WITH_SHIMS" -eq 1 ]]; then
        printf '%q --install-shims %q\n' "$BIN_DEST" "$SHIMS_NORM"
    fi
}

preflight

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
        printf '%q zsh -fc %q\n' "$BIN_SRC" ':'
        printf '%q zsh -fc %q\n' "$BIN_SRC" "$TRAIN_ARITH"
        printf '%q zsh -fc %q\n' "$BIN_SRC" "$TRAIN_TRIM"
        if [[ -f "${HOME}/.zshrc" ]]; then
            printf '%q zsh -ic %q\n' "$BIN_SRC" 'exit'
        fi
        printf '%q merge -o %q %q\n' "$LLVM_PROFDATA" "${PGO_DIR}/merged.profdata" "$PGO_DIR"
        printf 'CARGO_PROFILE_RELEASE_LTO=fat RUSTFLAGS="-C target-cpu=native -C profile-use=%s -C llvm-args=-pgo-warn-missing-function"' "${PGO_DIR}/merged.profdata"
        printf ' %q' "${BUILD_CMD[@]}"
        printf '\n'
        print_install_cmds
        printf 'rm -rf %q\n' "$PGO_DIR"
    else
        printf 'CARGO_PROFILE_RELEASE_LTO=fat RUSTFLAGS="-C target-cpu=native"'
        printf ' %q' "${BUILD_CMD[@]}"
        printf '\n'
        print_install_cmds
    fi
    exit 0
fi

if [[ -z "$CARGO_BIN" || ! -x "$CARGO_BIN" ]]; then
    echo "install-local.sh: cargo not found (checked \${CARGO_HOME:-\$HOME/.cargo}/bin/cargo and PATH)" >&2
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

    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" zsh -fc ':'
    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" zsh -fc "$TRAIN_ARITH"
    LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" "$BIN_SRC" zsh -fc "$TRAIN_TRIM"
    if [[ -f "${HOME}/.zshrc" ]]; then
        LLVM_PROFILE_FILE="${PGO_DIR}/osh-%p-%m.profraw" \
            "$BIN_SRC" zsh -ic 'exit' </dev/null >/dev/null 2>&1 || true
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

install -d "$DEST_NORM"
install -m 0755 "$BIN_SRC" "$TMP_DEST"
mv -f "$TMP_DEST" "$BIN_DEST"
if [[ "$WITH_SHIMS" -eq 1 ]]; then
    "$BIN_DEST" --install-shims "$SHIMS_NORM"
fi
if [[ -n "$PGO_DIR" ]]; then
    rm -rf "$PGO_DIR"
    PGO_DIR=""
fi
trap - EXIT

echo "Installed ${BIN_DEST}"
case ":${PATH}:" in
    *":${DEST_NORM}:"*) ;;
    *) echo "Add binary to PATH: export PATH=\"${DEST_NORM}:\$PATH\"" ;;
esac

LEGACY_ALIASES=()
for legacy_name in "${LEGACY_ALIAS_NAMES[@]}"; do
    legacy_path="$(join_path "$DEST_NORM" "$legacy_name")"
    if [[ -L "$legacy_path" ]]; then
        legacy_target="$(readlink "$legacy_path")"
        if [[ "${legacy_target##*/}" == "osh" ]]; then
            LEGACY_ALIASES+=("$legacy_path")
        fi
    fi
done
if [[ "${#LEGACY_ALIASES[@]}" -gt 0 ]]; then
    echo "Note: retired legacy alias symlinks detected (not removed automatically):"
    for legacy_path in "${LEGACY_ALIASES[@]}"; do
        echo "  ${legacy_path}"
    done
    echo "They are retired and can be removed safely with:"
    printf '  rm -f'
    printf ' %q' "${LEGACY_ALIASES[@]}"
    printf '\n'
fi

if [[ "$WITH_SHIMS" -eq 1 ]]; then
    echo "Installed unprefixed shims in ${SHIMS_NORM}"
    echo "To activate them in a shell session, prepend to PATH:"
    echo "  export PATH=\"${SHIMS_NORM}:\$PATH\""
fi
echo "Guided setup: ${BIN_DEST} setup"
echo "Try safely: ${BIN_DEST} zsh"
echo "Check setup: ${BIN_DEST} doctor"
