#!/usr/bin/env bash
set -euo pipefail

EXPLICIT_REPO=0
if [[ -n "${OSH_REPO:-}" ]]; then
    EXPLICIT_REPO=1
fi
REPO="${OSH_REPO:-oneshell-sh/osh}"
BLOOD_EDITION=0
EXPLICIT_DEST=0
EXPLICIT_SHIMS=0
REPLACE_BLOOD=0
VERSION="latest"
DEST="${HOME}/.local/bin"
WITH_SHIMS=1
SHIMS_DIR=""
DRY_RUN=0
UNINSTALL=0
TMP_DIR=""
TMP_BIN=""
SYSTEM_BIN_DIRS=(/bin /usr/bin /sbin /usr/sbin /usr/local/bin /opt/homebrew/bin)

usage() {
    cat <<'EOF'
Usage: install.sh [--blood] [--replace] [--version <tag|latest>] [--dest <dir>] [--shims-dir <dir>] [--no-shims] [--dry-run] [--uninstall]

Downloads a prebuilt `osh` release tarball from GitHub Releases, verifies its
SHA256 checksum, validates the staged binary, installs `osh` into <dir>
(default: ~/.local/bin), and installs multicall shims (zsh, bash, rbash, sh,
dash) via `osh --install-shims`.

Use --blood to install the experimental Blood edition from oneshell-sh/osh-blood
isolated into ~/.local/opt/osh-blood/bin with --no-shims by default (resolves
the latest release including pre-releases; Linux x86-64/ARM64 and macOS Apple
Silicon). Combine --blood with --dest <dir> --replace to explicitly overwrite an
existing non-Blood `osh` binary (refused if it is your active login shell).
Use --uninstall to remove `osh` and matching symlinks from the shims directory.
Use --dry-run to inspect planned actions without network requests or writes.

For private repositories or higher API limits, set GITHUB_TOKEN or GH_TOKEN,
or authenticate `gh`.
EOF
}

cleanup() {
    if [[ -n "$TMP_BIN" && -e "$TMP_BIN" ]]; then
        rm -f "$TMP_BIN"
    fi
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
}

has_gh_auth() {
    command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1
}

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

detect_account_login_shell() {
    local user_name os
    user_name="${USER:-$(id -un)}"
    os="$(uname -s)"
    case "$os" in
        Linux)
            if command -v getent >/dev/null 2>&1; then
                getent passwd "$user_name" | cut -d: -f7 || true
            fi
            ;;
        Darwin)
            if command -v dscl >/dev/null 2>&1; then
                dscl . -read "/Users/${user_name}" UserShell 2>/dev/null | awk '{print $2}' || true
            fi
            ;;
    esac
}

normalize_dir_path() {
    local p="$1"
    if [[ -z "$p" ]]; then
        printf '%s\n' ""
        return
    fi
    if [[ -d "$p" ]]; then
        (cd -P -- "$p" 2>/dev/null && pwd -P) && return
    fi
    while [[ "$p" == *"/./"* ]]; do
        p="${p//\/.\//\/}"
    done
    while [[ "$p" == *"//"* ]]; do
        p="${p//\/\//\/}"
    done
    if [[ "$p" == */. ]]; then
        p="${p%/.}"
    fi
    while [[ "$p" != "/" && "$p" == */ ]]; do
        p="${p%/}"
    done
    if [[ -z "$p" ]]; then
        p="/"
    fi
    printf '%s\n' "$p"
}

normalize_file_path() {
    local p="$1"
    local dir base dir_norm
    if [[ -z "$p" ]]; then
        printf '%s\n' ""
        return
    fi
    dir="$(dirname -- "$p")"
    base="$(basename -- "$p")"
    dir_norm="$(normalize_dir_path "$dir")"
    if [[ "$dir_norm" == "/" ]]; then
        printf '/%s\n' "$base"
    else
        printf '%s/%s\n' "$dir_norm" "$base"
    fi
}

paths_refer_same_file() {
    local a="$1"
    local b="$2"
    [[ -n "$a" && -n "$b" ]] || return 1
    if [[ -e "$a" && -e "$b" && "$a" -ef "$b" ]]; then
        return 0
    fi
    [[ "$(normalize_file_path "$a")" == "$(normalize_file_path "$b")" ]]
}

shim_belongs_to_bin() {
    local link_path="$1"
    local bin_path="$2"
    local link_target resolved link_dir
    [[ -L "$link_path" ]] || return 1
    if [[ -e "$bin_path" && "$link_path" -ef "$bin_path" ]]; then
        return 0
    fi
    link_target="$(readlink "$link_path")"
    if [[ "$link_target" == /* ]]; then
        resolved="$link_target"
    else
        link_dir="$(dirname -- "$link_path")"
        resolved="${link_dir}/${link_target}"
    fi
    [[ "$(normalize_file_path "$resolved")" == "$(normalize_file_path "$bin_path")" ]]
}

is_osh_shell_path() {
    local candidate="$1"
    local bin_path="$2"
    local target_shims="$3"
    local shims_norm cand_dir name
    [[ -n "$candidate" ]] || return 1
    if paths_refer_same_file "$candidate" "$bin_path"; then
        return 0
    fi
    if [[ -n "$target_shims" ]]; then
        shims_norm="$(normalize_dir_path "$target_shims")"
        cand_dir="$(normalize_dir_path "$(dirname -- "$candidate")")"
        if [[ "$cand_dir" == "$shims_norm" ]]; then
            return 0
        fi
        for name in zsh bash rbash sh dash; do
            if paths_refer_same_file "$candidate" "${shims_norm}/${name}"; then
                return 0
            fi
        done
    fi
    return 1
}

preflight_install() {
    local dest_dir bin_dest with_shims target_shims
    local dest_norm shims_norm bin_target sys_dir sys_norm
    local name entry entry_target
    dest_dir="$1"
    bin_dest="$2"
    with_shims="$3"
    target_shims="$4"
    dest_norm="$(normalize_dir_path "$dest_dir")"

    if [[ ( -e "$dest_dir" || -L "$dest_dir" ) && ! -d "$dest_dir" ]]; then
        echo "install.sh: install directory ${dest_dir} exists and is not a directory" >&2
        exit 2
    fi

    if [[ -d "$bin_dest" ]]; then
        echo "install.sh: refusing to replace directory ${bin_dest}" >&2
        exit 2
    fi

    if [[ -L "$bin_dest" ]]; then
        bin_target="$(readlink "$bin_dest")"
        if [[ "${bin_target##*/}" != "osh" ]]; then
            echo "install.sh: refusing to replace symlink ${bin_dest} -> ${bin_target} (target basename is not osh)" >&2
            exit 2
        fi
    fi

    if [[ "$with_shims" -eq 1 ]]; then
        shims_norm="$(normalize_dir_path "$target_shims")"
        if [[ ( -e "$target_shims" || -L "$target_shims" ) && ! -d "$target_shims" ]]; then
            echo "install.sh: shims directory ${target_shims} exists and is not a directory" >&2
            exit 2
        fi
        if [[ "$shims_norm" == "$dest_norm" ]]; then
            echo "install.sh: --shims-dir (${target_shims}) must differ from --dest (${dest_dir})" >&2
            exit 2
        fi
        for sys_dir in ${SYSTEM_BIN_DIRS[@]+"${SYSTEM_BIN_DIRS[@]}"}; do
            sys_norm="$(normalize_dir_path "$sys_dir")"
            if [[ "$shims_norm" == "$sys_norm" ]]; then
                echo "install.sh: refusing to install shims into system bin directory ${target_shims}" >&2
                exit 2
            fi
        done
        if [[ -d "$target_shims" ]]; then
            for name in zsh bash rbash sh dash; do
                entry="${shims_norm}/${name}"
                if [[ -e "$entry" || -L "$entry" ]]; then
                    if [[ ! -L "$entry" ]]; then
                        echo "install.sh: refusing to overwrite non-symlink ${entry}" >&2
                        exit 2
                    fi
                    entry_target="$(readlink "$entry")"
                    if [[ "${entry_target##*/}" != "osh" ]] && ! shim_belongs_to_bin "$entry" "$bin_dest"; then
                        echo "install.sh: refusing to overwrite symlink ${entry} -> ${entry_target} (target is not osh)" >&2
                        exit 2
                    fi
                fi
            done
        fi
    fi

    if [[ "$BLOOD_EDITION" -eq 1 ]]; then
        local account_shell candidate existing_ver
        account_shell="$(detect_account_login_shell)"
        if [[ -n "$account_shell" ]]; then
            candidate="$account_shell"
        else
            candidate="${SHELL:-}"
        fi
        if [[ -n "$candidate" ]] && is_osh_shell_path "$candidate" "$bin_dest" "$target_shims"; then
            echo "install.sh: refusing to overwrite active login shell with experimental Blood alpha; omit --dest for isolated install or revert login shell first" >&2
            exit 1
        fi
        if [[ -e "$bin_dest" && "$REPLACE_BLOOD" -eq 0 ]]; then
            existing_ver="$("$bin_dest" --version 2>/dev/null || true)"
            case "$existing_ver" in
                *[Bb][Ll][Oo][Oo][Dd]*) ;;
                *)
                    echo "install.sh: ${bin_dest} already exists; omit --dest for isolated Blood install (~/.local/opt/osh-blood/bin) or pass --replace to overwrite" >&2
                    exit 2
                    ;;
            esac
        fi
    fi
}

run_uninstall() {
    local target_shims dest_norm shims_norm bin_path name link_path link_target removed=0
    local account_shell active_shell="" candidate
    dest_norm="$(normalize_dir_path "$DEST")"
    bin_path="${dest_norm}/osh"
    target_shims="$(resolve_shims_dir)"
    shims_norm="$(normalize_dir_path "$target_shims")"

    account_shell="$(detect_account_login_shell)"
    if [[ -n "$account_shell" ]]; then
        candidate="$account_shell"
    else
        candidate="${SHELL:-}"
    fi
    if [[ -n "$candidate" ]] && is_osh_shell_path "$candidate" "$bin_path" "$shims_norm"; then
        active_shell="$candidate"
    fi

    if [[ -n "$active_shell" ]]; then
        if [[ "$DRY_RUN" -eq 1 ]]; then
            echo "warning: login shell (${active_shell}) points to osh; revert with chsh before uninstalling"
        else
            echo "install.sh: refusing to uninstall while login shell (${active_shell}) points to osh." >&2
            echo "Revert first: osh login-shell revert (or chsh -s \"\$(PATH=/usr/bin:/bin command -v zsh || PATH=/usr/bin:/bin command -v bash || echo /bin/sh)\")" >&2
            exit 1
        fi
    fi

    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "mode: uninstall (dry-run)"
        if [[ -e "$bin_path" || -L "$bin_path" ]]; then
            echo "would remove: $bin_path"
        else
            echo "not present: $bin_path"
        fi
        if [[ -d "$shims_norm" ]]; then
            for name in zsh bash rbash sh dash; do
                link_path="${shims_norm}/${name}"
                if [[ -L "$link_path" ]] && shim_belongs_to_bin "$link_path" "$bin_path"; then
                    link_target="$(readlink "$link_path")"
                    echo "would remove shim: $link_path -> $link_target"
                fi
            done
        fi
        echo "note: remove any PATH export for ${shims_norm} from your shell profile."
        return 0
    fi

    if [[ -d "$shims_norm" ]]; then
        for name in zsh bash rbash sh dash; do
            link_path="${shims_norm}/${name}"
            if [[ -L "$link_path" ]] && shim_belongs_to_bin "$link_path" "$bin_path"; then
                rm -f "$link_path"
                echo "Removed shim ${link_path}"
                removed=1
            fi
        done
        rmdir "$shims_norm" 2>/dev/null || true
    fi

    if [[ -e "$bin_path" || -L "$bin_path" ]]; then
        rm -f "$bin_path"
        echo "Removed ${bin_path}"
        removed=1
    fi

    if [[ "$removed" -eq 0 ]]; then
        echo "Nothing to remove in ${dest_norm} or ${shims_norm}"
    fi
    echo "Remove any PATH export for ${target_shims} from your shell profile if present."
}

parse_args() {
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
                EXPLICIT_DEST=1
                shift 2
                ;;
            --dest=*)
                DEST="${1#*=}"
                [[ -n "$DEST" ]] || { echo "install.sh: --dest requires a directory" >&2; exit 2; }
                EXPLICIT_DEST=1
                shift
                ;;
            --shims-dir)
                WITH_SHIMS=1
                EXPLICIT_SHIMS=1
                SHIMS_DIR="${2:-}"
                [[ -n "$SHIMS_DIR" ]] || { echo "install.sh: --shims-dir requires a directory" >&2; exit 2; }
                shift 2
                ;;
            --shims-dir=*)
                WITH_SHIMS=1
                EXPLICIT_SHIMS=1
                SHIMS_DIR="${1#*=}"
                [[ -n "$SHIMS_DIR" ]] || { echo "install.sh: --shims-dir requires a directory" >&2; exit 2; }
                shift
                ;;
            --blood)
                BLOOD_EDITION=1
                if [[ "$EXPLICIT_REPO" -eq 0 ]]; then
                    REPO="oneshell-sh/osh-blood"
                fi
                shift
                ;;
            --replace)
                REPLACE_BLOOD=1
                shift
                ;;
            --no-shims)
                WITH_SHIMS=0
                EXPLICIT_SHIMS=1
                SHIMS_DIR=""
                shift
                ;;
            --dry-run)
                DRY_RUN=1
                shift
                ;;
            --uninstall)
                UNINSTALL=1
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
}

main() {
    parse_args "$@"

    if [[ "$UNINSTALL" -eq 1 ]]; then
        run_uninstall
        return 0
    fi

    if [[ "$BLOOD_EDITION" -eq 1 ]]; then
        if [[ "$EXPLICIT_DEST" -eq 0 ]]; then
            DEST="${HOME}/.local/opt/osh-blood/bin"
        fi
        if [[ "$EXPLICIT_SHIMS" -eq 0 ]]; then
            WITH_SHIMS=0
            SHIMS_DIR=""
        fi
    fi

    local target tag asset base_url latest_url bin_src target_shims token=""
    local -a auth_args=()

    target="$(detect_target)"
    if [[ "$BLOOD_EDITION" -eq 1 && "$target" == "x86_64-apple-darwin" ]]; then
        echo "install.sh: prebuilt Blood binaries target Linux x86-64/ARM64 and macOS Apple Silicon; build from source on Intel macOS" >&2
        exit 1
    fi
    tag="$VERSION"
    if [[ "$tag" != "latest" && "$tag" != v* ]]; then
        tag="v${tag}"
    fi

    target_shims=""
    if [[ "$WITH_SHIMS" -eq 1 ]]; then
        target_shims="$(resolve_shims_dir)"
    fi
    preflight_install "$DEST" "${DEST%/}/osh" "$WITH_SHIMS" "$target_shims"

    if [[ "$DRY_RUN" -eq 1 ]]; then
        echo "repo: $REPO"
        echo "version: $tag"
        echo "target: $target"
        if [[ "$tag" == "latest" ]]; then
            echo "asset: osh-<tag>-${target}.tar.gz (resolved at install time)"
        else
            echo "asset: osh-${tag}-${target}.tar.gz"
        fi
        echo "dest: $DEST/osh"
        if [[ "$WITH_SHIMS" -eq 1 ]]; then
            echo "shims-dir: ${target_shims}"
        else
            echo "shims: disabled"
        fi
        return 0
    fi

    trap cleanup EXIT
    TMP_DIR="$(mktemp -d)"

    token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
    if [[ -n "$token" ]]; then
        auth_args=(-H "Authorization: Bearer ${token}")
    fi

    if [[ "$tag" == "latest" ]]; then
        if [[ "$BLOOD_EDITION" -eq 1 ]]; then
            if has_gh_auth; then
                tag="$(gh release list --repo "$REPO" --limit 1 --json tagName --jq '.[0].tagName')"
            else
                tag="$(curl -fsSL ${auth_args[@]+"${auth_args[@]}"} \
                    "https://api.github.com/repos/${REPO}/releases?per_page=1" \
                    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
                    | head -n1)"
            fi
        elif has_gh_auth; then
            tag="$(gh release view --repo "$REPO" --json tagName --jq '.tagName')"
        elif [[ -n "$token" ]]; then
            tag="$(curl -fsSL ${auth_args[@]+"${auth_args[@]}"} \
                "https://api.github.com/repos/${REPO}/releases/latest" \
                | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
                | head -n1)"
        else
            latest_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
            tag="${latest_url##*/}"
        fi
        if [[ -z "$tag" || "$tag" == "latest" ]]; then
            echo "install.sh: failed to resolve latest release tag for ${REPO}" >&2
            exit 1
        fi
    fi

    asset="osh-${tag}-${target}.tar.gz"

    if has_gh_auth; then
        gh release download "$tag" --repo "$REPO" --dir "$TMP_DIR" --pattern "$asset" --pattern "SHA256SUMS"
    else
        base_url="https://github.com/${REPO}/releases/download/${tag}"
        curl -fsSL ${auth_args[@]+"${auth_args[@]}"} "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
        curl -fsSL ${auth_args[@]+"${auth_args[@]}"} "${base_url}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS"
    fi

    verify_sha256 "$TMP_DIR" "$asset"

    tar -xzf "${TMP_DIR}/${asset}" -C "$TMP_DIR"
    bin_src="${TMP_DIR}/osh-${tag}-${target}/osh"
    if [[ ! -f "$bin_src" ]]; then
        bin_src="${TMP_DIR}/osh"
    fi
    [[ -f "$bin_src" ]] || { echo "install.sh: extracted archive missing osh binary" >&2; exit 1; }

    mkdir -p "$DEST"
    TMP_BIN="${DEST%/}/osh.tmp.$$"
    install -m 0755 "$bin_src" "$TMP_BIN"

    if ! "$TMP_BIN" --version >/dev/null; then
        echo "install.sh: downloaded binary failed --version check; keeping any existing installation" >&2
        echo "Note: prebuilt Linux binaries require glibc 2.28+. Build from source on older systems: https://github.com/oneshell-sh/osh/blob/main/docs/install.md#build-from-source" >&2
        exit 1
    fi

    mv -f "$TMP_BIN" "${DEST%/}/osh"
    TMP_BIN=""
    echo "Installed ${DEST%/}/osh (${tag}, ${target})"

    local dest_norm
    dest_norm="$(normalize_dir_path "$DEST")"
    case ":${PATH}:" in
        *":${dest_norm}:"*) ;;
        *) echo "Add binary to PATH: export PATH=\"${DEST%/}:\$PATH\"" ;;
    esac

    if [[ "$WITH_SHIMS" -eq 1 ]]; then
        "${DEST%/}/osh" --install-shims "$target_shims"
        echo "Installed shims in ${target_shims}"
        echo "Optional (route zsh/bash/sh through osh): export PATH=\"${target_shims}:\$PATH\""
    fi
    echo "Try with your current config: ${DEST%/}/osh zsh"
    local help_out
    help_out="$("${DEST%/}/osh" --help 2>&1 || true)"
    if [[ "$help_out" == *doctor* ]]; then
        echo "Check setup: ${DEST}/osh doctor"
    else
        echo "Verify install: ${DEST}/osh --version"
    fi
}

main "$@"
