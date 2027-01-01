//! Single source of truth for `argv[0]` identity, dialect locking, `OSH_NO_JIT`,
//! and symlink-preserving shell executable path resolution.

use std::path::{Path, PathBuf};

use osh_core::{DialectId, ShellProfile, SmallBytes};
use osh_state::bash_params::HostFacts;
use osh_state::{EmulationMode, ShellState};
use osh_sys::OsWorld;

use crate::cli::CliError;

/// Classification of how the shell binary was invoked via `argv[0]`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum EntryKind {
    /// Exact `osh` multicall host binary name.
    /// Acts strictly as dispatcher and shim manager (never executes shell flags directly).
    MulticallHost,
    /// Shell applet invoked directly (`zsh`, `bash`, `rbash`, `sh`, `dash`, `ksh`)
    /// or dispatched via `osh [--no-jit] <applet> ...`.
    Applet,
}

/// Resolved startup identity derived from `argv[0]`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct InvocationIdentity {
    pub entry: EntryKind,
    pub dialect: DialectId,
    pub profile: ShellProfile,
    pub argv0_emulate: Option<EmulationMode>,
    pub login: bool,
    pub restricted: bool,
    pub sh_letters: bool,
}

/// Extracts the normalized basename and login-shell indicator from raw `argv[0]`.
///
/// Detects and strips a single leading `-` login marker before splitting on `/` or `\`,
/// and strips a trailing `.exe` suffix ASCII case-insensitively.
#[must_use]
pub fn argv0_basename(raw_argv0: &[u8]) -> (&[u8], bool) {
    let (without_login, login) = match raw_argv0.strip_prefix(b"-") {
        Some(rest) => (rest, true),
        None => (raw_argv0, false),
    };
    let after_sep = without_login
        .rsplit(|&b| b == b'/' || b == b'\\')
        .next()
        .unwrap_or(without_login);
    let clean =
        if after_sep.len() >= 4 && after_sep[after_sep.len() - 4..].eq_ignore_ascii_case(b".exe") {
            &after_sep[..after_sep.len() - 4]
        } else {
            after_sep
        };
    (clean, login)
}

fn normalize_name<'a>(clean: &[u8], buf: &'a mut [u8; 32]) -> Option<&'a [u8]> {
    if clean.len() > buf.len() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(clean.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    Some(&buf[..clean.len()])
}

fn match_applet(name: &[u8], login: bool) -> Option<InvocationIdentity> {
    let make = |profile: ShellProfile, argv0_emulate, restricted, sh_letters| InvocationIdentity {
        entry: EntryKind::Applet,
        dialect: profile.base_dialect(),
        profile,
        argv0_emulate,
        login,
        restricted,
        sh_letters,
    };
    match name {
        b"sh" => Some(make(
            ShellProfile::PosixSh,
            Some(EmulationMode::Sh),
            false,
            true,
        )),
        b"dash" => Some(make(ShellProfile::Dash, None, false, true)),
        b"bash" => Some(make(ShellProfile::Bash, None, false, false)),
        b"rbash" => Some(make(ShellProfile::Rbash, None, true, false)),
        b"zsh" => Some(make(ShellProfile::Zsh, None, false, false)),
        b"ksh" => Some(make(
            ShellProfile::Ksh,
            Some(EmulationMode::Ksh),
            false,
            true,
        )),
        _ => None,
    }
}

/// Resolves a shell applet name (`zsh`, `bash`, `rbash`, `sh`, `dash`, `ksh`) into an
/// [`EntryKind::Applet`] identity. Accepts login `-<applet>`, path prefixes, `.exe`, and
/// ASCII case-insensitivity via [`argv0_basename`].
///
/// # Errors
///
/// Returns [`CliError`] with exit code 2 for `fish` or any unknown applet name.
pub fn resolve_applet(raw_applet: &[u8]) -> Result<InvocationIdentity, CliError> {
    let (clean, login) = argv0_basename(raw_applet);
    let mut lower = [0u8; 32];
    let Some(name) = normalize_name(clean, &mut lower) else {
        let display = String::from_utf8_lossy(clean);
        return Err(CliError {
            message: format!(
                "{display}: unknown applet (expected zsh, bash, rbash, sh, dash, or ksh)"
            ),
            exit_code: 2,
        });
    };
    if let Some(id) = match_applet(name, login) {
        return Ok(id);
    }
    if name == b"fish" {
        return Err(CliError {
            message: "the fish dialect is not supported".to_owned(),
            exit_code: 2,
        });
    }
    let display = String::from_utf8_lossy(name);
    Err(CliError {
        message: format!("{display}: unknown applet (expected zsh, bash, rbash, sh, dash, or ksh)"),
        exit_code: 2,
    })
}

/// Resolves the [`InvocationIdentity`] from raw `argv[0]`.
///
/// Exact `osh` enters [`EntryKind::MulticallHost`]. Known applet names select their matching
/// dialect under [`EntryKind::Applet`]. Arbitrary unrecognized `argv[0]` labels (such as
/// `exec -a specialname "$BASH"`) also run as [`EntryKind::Applet`] defaulting to Zsh with no
/// host-management privileges.
///
/// # Errors
///
/// Returns [`CliError`] with exit code 2 when invoked as `fish`, `osh-fish`, or a retired
/// `osh-*` alias.
pub fn resolve_invocation(raw_argv0: &[u8]) -> Result<InvocationIdentity, CliError> {
    let (clean, login) = argv0_basename(raw_argv0);
    let fallback_applet = || InvocationIdentity {
        entry: EntryKind::Applet,
        dialect: DialectId::Zsh,
        profile: ShellProfile::Zsh,
        argv0_emulate: None,
        login,
        restricted: false,
        sh_letters: false,
    };
    let mut lower = [0u8; 32];
    let Some(name) = normalize_name(clean, &mut lower) else {
        return Ok(fallback_applet());
    };
    let retired = |applet: &str, shell: &str| {
        let display = String::from_utf8_lossy(name);
        Err(CliError {
            message: format!(
                "{display}: retired alias; use 'osh {applet} ...' or '$(osh shims-dir)/{shell}'"
            ),
            exit_code: 2,
        })
    };

    match name {
        b"osh" => Ok(InvocationIdentity {
            entry: EntryKind::MulticallHost,
            dialect: DialectId::Zsh,
            profile: ShellProfile::Zsh,
            argv0_emulate: None,
            login: false,
            restricted: false,
            sh_letters: false,
        }),
        b"fish" | b"osh-fish" => Err(CliError {
            message: "the fish dialect is not supported".to_owned(),
            exit_code: 2,
        }),
        b"osh-zsh" => retired("zsh", "zsh"),
        b"osh-bash" => retired("bash", "bash"),
        b"osh-rbash" => retired("rbash", "rbash"),
        b"osh-sh" | b"osh-posix" => retired("sh", "sh"),
        b"osh-ksh" => retired("ksh", "ksh"),
        _ => Ok(match_applet(name, login).unwrap_or_else(fallback_applet)),
    }
}

/// Returns `true` when an `OSH_NO_JIT` value is set to a non-empty string other than `"0"`.
#[must_use]
pub fn env_disables_jit_value(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Returns `true` when `OSH_NO_JIT` is set to a non-empty value other than `"0"`.
///
/// Mirrors the `OSH_NO_CACHE` check in `bc_cache.rs`.
#[must_use]
pub fn env_disables_jit() -> bool {
    env_disables_jit_value(std::env::var_os("OSH_NO_JIT").as_deref())
}

/// Resolves the shell executable path while preserving symlink names (for `$BASH`).
///
/// Prefers `raw_argv0` (resolved against `cwd` or `path_env`) only when its metadata
/// matches the running binary's `(dev, ino)` on Unix, falling back to `std::env::current_exe()`.
#[must_use]
pub fn resolve_shell_program_path(
    raw_argv0: &[u8],
    cwd: Option<&[u8]>,
    path_env: Option<&[u8]>,
) -> SmallBytes {
    resolve_shell_program_path_with_host(raw_argv0, None, cwd, path_env)
}

/// Resolves the shell executable path while preserving symlink names, checking
/// `<resolve_shims_dir(host_argv0)>/<clean_basename>` when `raw_argv0` does not match directly.
#[must_use]
pub fn resolve_shell_program_path_with_host(
    raw_argv0: &[u8],
    host_argv0: Option<&[u8]>,
    cwd: Option<&[u8]>,
    path_env: Option<&[u8]>,
) -> SmallBytes {
    let current_exe = std::env::current_exe().ok();
    #[cfg(unix)]
    let expected_id = current_exe
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| file_dev_ino(&m));
    #[cfg(not(unix))]
    let expected_id: Option<(u64, u64)> = None;
    resolve_shell_program_path_inner(
        raw_argv0,
        host_argv0,
        cwd,
        path_env,
        current_exe.as_deref(),
        expected_id,
    )
}

fn resolve_shell_program_path_inner(
    raw_argv0: &[u8],
    host_argv0: Option<&[u8]>,
    cwd: Option<&[u8]>,
    path_env: Option<&[u8]>,
    current_exe: Option<&Path>,
    expected_id: Option<(u64, u64)>,
) -> SmallBytes {
    let candidate = raw_argv0.strip_prefix(b"-").unwrap_or(raw_argv0);

    let accept_candidate = |raw_abs: &[u8], require_exec: bool| -> Option<SmallBytes> {
        let raw_path = path_from_bytes(raw_abs)?;
        #[cfg(unix)]
        let ok = matches_running_exe(raw_path, require_exec, expected_id);
        #[cfg(not(unix))]
        let ok = {
            let _ = expected_id;
            matches_running_exe(raw_path, require_exec)
        };
        if !ok {
            return None;
        }
        let norm = lexical_normalize_unix(raw_abs);
        if norm != raw_abs
            && let Some(norm_path) = path_from_bytes(&norm)
        {
            #[cfg(unix)]
            let norm_ok = matches_running_exe(norm_path, require_exec, expected_id);
            #[cfg(not(unix))]
            let norm_ok = matches_running_exe(norm_path, require_exec);
            if norm_ok {
                return Some(SmallBytes::from_slice(&norm));
            }
        }
        Some(SmallBytes::from_slice(raw_abs))
    };

    // Case A: explicit path containing `/`.
    if candidate.contains(&b'/') {
        let abs = if candidate.starts_with(b"/") {
            candidate.to_vec()
        } else if let Some(base) = current_dir_bytes(cwd) {
            join_unix_bytes(&base, candidate)
        } else {
            candidate.to_vec()
        };
        if let Some(resolved) = accept_candidate(&abs, false) {
            return resolved;
        }
    } else if !candidate.is_empty()
        && let Some(pe) = path_env
    {
        // Case B: bare command name searched along `$PATH`.
        for dir in pe.split(|&b| b == b':') {
            let full = if dir.is_empty() {
                if let Some(base) = current_dir_bytes(cwd) {
                    join_unix_bytes(&base, candidate)
                } else {
                    join_unix_bytes(b".", candidate)
                }
            } else {
                join_unix_bytes(dir, candidate)
            };
            let abs = if full.starts_with(b"/") {
                full
            } else if let Some(base) = current_dir_bytes(cwd) {
                join_unix_bytes(&base, &full)
            } else {
                full
            };
            if let Some(resolved) = accept_candidate(&abs, true) {
                return resolved;
            }
        }
    }

    // Case C: check `<shims_dir>/<clean_basename>` when dispatched via multicall host.
    if let Some(host) = host_argv0
        && let Ok(shims_dir) = resolve_shims_dir_inner(host, current_exe, expected_id)
    {
        let (clean, _) = argv0_basename(raw_argv0);
        if !clean.is_empty() {
            let joined = join_unix_bytes(shims_dir.as_os_str().as_encoded_bytes(), clean);
            let abs = if joined.starts_with(b"/") {
                joined
            } else if let Some(base) = current_dir_bytes(cwd) {
                join_unix_bytes(&base, &joined)
            } else {
                joined
            };
            if let Some(resolved) = accept_candidate(&abs, false) {
                return resolved;
            }
        }
    }

    // Case D: fallback to `current_exe()`.
    let exe = current_exe.unwrap_or_else(|| Path::new(""));
    SmallBytes::from_slice(exe.as_os_str().as_encoded_bytes())
}

/// Resolves the compatibility shims directory for `osh --shims-dir` and `--install-shims`.
///
/// Order: `OSH_SHIMS_DIR`, `<prefix>/libexec/osh` when present, Homebrew's
/// `<prefix>/opt/osh/libexec/osh` when `<prefix>/opt/osh/bin/osh` matches the running binary,
/// canonical `<real_prefix>/libexec/osh` when present, the derived `<prefix>/libexec/osh` path
/// when the logical `osh` path sits in `<prefix>/bin`, then `$HOME/.local/libexec/osh`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code 1 when none of those locations can be determined.
pub fn resolve_shims_dir(raw_argv0: &[u8]) -> Result<PathBuf, CliError> {
    if let Some(override_dir) = std::env::var_os("OSH_SHIMS_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_dir));
    }
    let current_exe = std::env::current_exe().ok();
    #[cfg(unix)]
    let expected_id = current_exe
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| file_dev_ino(&m));
    #[cfg(not(unix))]
    let expected_id: Option<(u64, u64)> = None;
    resolve_shims_dir_inner(raw_argv0, current_exe.as_deref(), expected_id)
}

fn resolve_shims_dir_inner(
    raw_argv0: &[u8],
    current_exe: Option<&Path>,
    expected_id: Option<(u64, u64)>,
) -> Result<PathBuf, CliError> {
    if let Some(override_dir) = std::env::var_os("OSH_SHIMS_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_dir));
    }
    let env_path = std::env::var_os("PATH").map(|p| p.into_encoded_bytes());
    let osh_bytes = resolve_shell_program_path_inner(
        raw_argv0,
        None,
        None,
        env_path.as_deref(),
        current_exe,
        expected_id,
    );
    if let Some(osh_path) = path_from_bytes(osh_bytes.as_bytes())
        && let Some(parent) = osh_path.parent()
        && parent.file_name() == Some(std::ffi::OsStr::new("bin"))
        && let Some(prefix) = parent.parent()
    {
        let derived = prefix.join("libexec").join("osh");
        if derived.is_dir() {
            return Ok(derived);
        }
        let brew_opt = prefix.join("opt").join("osh");
        let brew_opt_bin = brew_opt.join("bin").join("osh");
        let brew_opt_shims = brew_opt.join("libexec").join("osh");
        if brew_opt_shims.is_dir() && path_matches_exe(&brew_opt_bin, osh_path) {
            return Ok(brew_opt_shims);
        }
        if let Ok(real_osh) = std::fs::canonicalize(osh_path)
            && let Some(real_parent) = real_osh.parent()
            && real_parent.file_name() == Some(std::ffi::OsStr::new("bin"))
            && let Some(real_prefix) = real_parent.parent()
        {
            let real_shims = real_prefix.join("libexec").join("osh");
            if real_shims.is_dir() {
                return Ok(real_shims);
            }
        }
        return Ok(derived);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("libexec")
            .join("osh"));
    }
    Err(CliError {
        message:
            "cannot determine shims directory; pass an explicit directory or set OSH_SHIMS_DIR"
                .to_owned(),
        exit_code: 1,
    })
}

fn path_matches_exe(candidate: &Path, expected_exe: &Path) -> bool {
    #[cfg(unix)]
    {
        let expected_id = std::fs::metadata(expected_exe)
            .ok()
            .map(|m| file_dev_ino(&m));
        matches_running_exe(candidate, false, expected_id)
    }
    #[cfg(not(unix))]
    {
        let _ = expected_exe;
        matches_running_exe(candidate, false)
    }
}

#[cfg(unix)]
pub(crate) fn file_dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(unix)]
fn matches_running_exe(path: &Path, require_exec: bool, expected_id: Option<(u64, u64)>) -> bool {
    let Some(expected) = expected_id else {
        return false;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.is_dir() {
        return false;
    }
    if require_exec {
        use std::os::unix::fs::PermissionsExt;
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    file_dev_ino(&meta) == expected
}

#[cfg(not(unix))]
fn matches_running_exe(path: &Path, require_exec: bool) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if require_exec {
        meta.is_file()
    } else {
        !meta.is_dir()
    }
}

fn current_dir_bytes(cwd: Option<&[u8]>) -> Option<Vec<u8>> {
    if let Some(dir) = cwd.filter(|d| !d.is_empty()) {
        return Some(dir.to_vec());
    }
    let dir: PathBuf = std::env::current_dir().ok()?;
    Some(dir.into_os_string().into_encoded_bytes())
}

fn join_unix_bytes(dir: &[u8], child: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + 1 + child.len());
    out.extend_from_slice(dir);
    if !out.is_empty() && !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(child);
    out
}

/// Collapses `.` and `..` segments lexically without touching the filesystem or symlinks.
fn lexical_normalize_unix(path: &[u8]) -> Vec<u8> {
    let is_abs = path.starts_with(b"/");
    let mut parts: Vec<&[u8]> = Vec::new();
    for seg in path.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if let Some(&last) = parts.last() {
                if last != b".." {
                    parts.pop();
                    continue;
                }
            } else if is_abs {
                continue;
            }
            parts.push(seg);
        } else {
            parts.push(seg);
        }
    }
    let mut out = Vec::with_capacity(path.len().max(1));
    if is_abs {
        out.push(b'/');
    }
    for (i, seg) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(seg);
    }
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

fn path_from_bytes(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Some(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(Path::new)
    }
}

/// Seeds dialect startup parameters and resolves symlink-preserving `$BASH` from `state` or env.
pub(crate) fn init_session_params<W: OsWorld>(
    state: &mut ShellState,
    world: &W,
    raw_argv0: &[u8],
    host_argv0: Option<&[u8]>,
    verified_pwd: Option<&[u8]>,
) {
    state.init_defaults();
    if !state.core.options.dialect.caps().zsh_ext {
        let state_path = state
            .core
            .interner
            .lookup(b"PATH")
            .and_then(|sym| state.core.scopes.get(sym))
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' ').as_bytes().to_vec());
        let env_path = if state_path.is_none() {
            std::env::var_os("PATH").map(|p| p.into_encoded_bytes())
        } else {
            None
        };
        let path_bytes = state_path.as_deref().or(env_path.as_deref());
        let shell =
            resolve_shell_program_path_with_host(raw_argv0, host_argv0, verified_pwd, path_bytes);
        state.init_bash_params(&HostFacts {
            shell,
            hostname: world.hostname(),
            uid: world.uid(),
            euid: world.euid(),
            ppid: world.ppid().0,
        });
    }
}
