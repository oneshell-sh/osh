//! Safe login-shell management commands (`osh login-shell [status|set <zsh|bash>|revert]`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use osh_core::SmallBytes;

use crate::cli::CliError;
use crate::invocation::{file_dev_ino, resolve_shims_dir};
use crate::shims::SHIM_NAMES;

const PREVIOUS_SHELL_REL: &str = "osh/previous-shell";
const ETC_SHELLS_PATH: &str = "/etc/shells";
const FALLBACK_SHELLS: &[&str] = &[
    "/usr/bin/zsh",
    "/bin/zsh",
    "/usr/bin/bash",
    "/bin/bash",
    "/bin/sh",
];

/// Dialect shim allowed as a system login shell.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum LoginDialect {
    /// Zsh dialect shim (`<shims-dir>/zsh`).
    Zsh,
    /// Bash dialect shim (`<shims-dir>/bash`).
    Bash,
}

impl LoginDialect {
    /// Returns the shim filename for this dialect.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Bash => "bash",
        }
    }
}

/// Action selected by `osh login-shell [status|set <zsh|bash>|revert]`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum LoginShellAction {
    /// Display current account shell, `$SHELL`, shims status, and recorded previous shell.
    Status,
    /// Smoke-test a dialect shim, register it in `/etc/shells`, record previous shell, and run `chsh`.
    Set {
        dialect: LoginDialect,
        dry_run: bool,
    },
    /// Revert the account login shell to the recorded previous shell or first safe system shell.
    Revert { dry_run: bool },
}

/// Parses arguments for `osh login-shell [status|set <zsh|bash> [--dry-run]|revert [--dry-run]]`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on invalid subcommands, bare `osh`, or unsupported dialects.
pub fn parse_login_shell_args(raw_args: &[SmallBytes]) -> Result<LoginShellAction, CliError> {
    let sub = raw_args.get(2).map(SmallBytes::as_bytes);
    match sub {
        None | Some(b"status") => {
            if raw_args.len() > 3 {
                return Err(CliError {
                    message: "login-shell status takes no arguments".to_owned(),
                    exit_code: 2,
                });
            }
            Ok(LoginShellAction::Status)
        }
        Some(b"set") => parse_set_args(&raw_args[3..]),
        Some(b"revert") => parse_revert_args(&raw_args[3..]),
        Some(other) => Err(CliError {
            message: format!(
                "login-shell: unknown subcommand '{}' (expected status, set <zsh|bash>, or revert)",
                String::from_utf8_lossy(other)
            ),
            exit_code: 2,
        }),
    }
}

fn parse_set_args(args: &[SmallBytes]) -> Result<LoginShellAction, CliError> {
    let mut dialect: Option<LoginDialect> = None;
    let mut dry_run = false;
    for arg in args {
        match arg.as_bytes() {
            b"--dry-run" if !dry_run => dry_run = true,
            b"--dry-run" => {
                return Err(CliError {
                    message: "login-shell set: duplicate --dry-run flag".to_owned(),
                    exit_code: 2,
                });
            }
            b"zsh" if dialect.is_none() => dialect = Some(LoginDialect::Zsh),
            b"bash" if dialect.is_none() => dialect = Some(LoginDialect::Bash),
            b"osh" | b"sh" | b"dash" | b"rbash" | b"ksh" | b"fish" => {
                return Err(CliError {
                    message: "login-shell set requires 'zsh' or 'bash' (never register bare osh)"
                        .to_owned(),
                    exit_code: 2,
                });
            }
            other if dialect.is_some() => {
                return Err(CliError {
                    message: format!(
                        "login-shell set: unexpected argument '{}'",
                        String::from_utf8_lossy(other)
                    ),
                    exit_code: 2,
                });
            }
            other => {
                return Err(CliError {
                    message: format!(
                        "login-shell set: unsupported dialect '{}' (expected 'zsh' or 'bash'; never register bare osh)",
                        String::from_utf8_lossy(other)
                    ),
                    exit_code: 2,
                });
            }
        }
    }
    let Some(dialect) = dialect else {
        return Err(CliError {
            message: "login-shell set requires 'zsh' or 'bash' (never register bare osh)"
                .to_owned(),
            exit_code: 2,
        });
    };
    Ok(LoginShellAction::Set { dialect, dry_run })
}

fn parse_revert_args(args: &[SmallBytes]) -> Result<LoginShellAction, CliError> {
    match args {
        [] => Ok(LoginShellAction::Revert { dry_run: false }),
        [flag] if flag.as_bytes() == b"--dry-run" => Ok(LoginShellAction::Revert { dry_run: true }),
        _ => Err(CliError {
            message: "login-shell revert accepts only optional --dry-run".to_owned(),
            exit_code: 2,
        }),
    }
}

/// Returns `true` when `content` (from `/etc/shells`) contains an exact non-comment line matching `shell_path`.
#[must_use]
pub fn etc_shells_contains(content: &str, shell_path: &str) -> bool {
    content.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed == shell_path
    })
}

/// Returns the path where `osh login-shell set` persists the user's previous login shell.
#[must_use]
pub fn previous_shell_record_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join(PREVIOUS_SHELL_REL));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join(PREVIOUS_SHELL_REL))
}

fn same_unix_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
            return false;
        };
        file_dev_ino(&ma) == file_dev_ino(&mb)
    }
    #[cfg(not(unix))]
    {
        a == b
    }
}

fn normalized_dir_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Returns `true` when `candidate` points to any `osh` binary or dialect shim.
#[must_use]
pub fn is_osh_shell_path(
    candidate: &Path,
    bin_path: Option<&Path>,
    shims_dir: Option<&Path>,
) -> bool {
    if candidate.file_name() == Some(std::ffi::OsStr::new("osh")) {
        return true;
    }
    if std::fs::canonicalize(candidate)
        .ok()
        .and_then(|p| p.file_name().map(|n| n == std::ffi::OsStr::new("osh")))
        == Some(true)
    {
        return true;
    }
    if let Some(name) = candidate.file_name().and_then(|n| n.to_str())
        && SHIM_NAMES.contains(&name)
        && let Some(parent) = candidate.parent()
        && parent.file_name() == Some(std::ffi::OsStr::new("osh"))
        && parent.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("libexec"))
    {
        return true;
    }
    if let Some(bin) = bin_path
        && (candidate == bin || same_unix_file(candidate, bin))
    {
        return true;
    }
    if let Some(dir) = shims_dir {
        if let Some(parent) = candidate.parent()
            && normalized_dir_match(parent, dir)
        {
            return true;
        }
        for name in SHIM_NAMES {
            let shim = dir.join(name);
            if candidate == shim || same_unix_file(candidate, &shim) {
                return true;
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Selects the safest rollback login shell, preferring a valid recorded `previous-shell`.
#[must_use]
pub fn pick_revert_target(
    saved: Option<&str>,
    etc_shells: Option<&str>,
    bin_path: Option<&Path>,
    shims_dir: Option<&Path>,
    candidates: &[&str],
) -> Option<PathBuf> {
    let allowed = |raw: &str| {
        if raw.is_empty() || !raw.starts_with('/') {
            return None;
        }
        let path = Path::new(raw);
        if is_osh_shell_path(path, bin_path, shims_dir) || !is_executable_file(path) {
            return None;
        }
        if let Some(content) = etc_shells
            && !etc_shells_contains(content, raw)
        {
            return None;
        }
        Some(path.to_path_buf())
    };
    if let Some(prev) = saved.map(str::trim).and_then(allowed) {
        return Some(prev);
    }
    for cand in candidates {
        if let Some(path) = allowed(cand) {
            return Some(path);
        }
    }
    let sh = Path::new("/bin/sh");
    if is_executable_file(sh) && !is_osh_shell_path(sh, bin_path, shims_dir) {
        return Some(sh.to_path_buf());
    }
    None
}

fn current_username() -> Option<String> {
    if let Some(u) = std::env::var_os("USER").filter(|v| !v.is_empty()) {
        return Some(u.to_string_lossy().into_owned());
    }
    let out = Command::new("id").arg("-un").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn detect_account_login_shell() -> Option<String> {
    let user = current_username()?;
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("dscl")
            .args([".", "-read", &format!("/Users/{user}"), "UserShell"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.split_whitespace()
            .nth(1)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let out = Command::new("getent")
            .args(["passwd", &user])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let shell = line.trim().split(':').nth(6)?;
        (!shell.is_empty()).then(|| shell.to_owned())
    }
}

/// Detects the user's preferred dialect (`bash` or `zsh`) from `$SHELL` or account shell.
#[must_use]
pub(crate) fn detect_default_dialect() -> LoginDialect {
    let raw = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(detect_account_login_shell);
    if let Some(shell) = raw {
        let base = Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if base.eq_ignore_ascii_case("bash") || base.eq_ignore_ascii_case("rbash") {
            return LoginDialect::Bash;
        }
    }
    LoginDialect::Zsh
}

fn read_saved_previous_shell() -> Option<String> {
    let path = previous_shell_record_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn save_previous_shell(shell: &str) -> Result<PathBuf, String> {
    let path = previous_shell_record_path()
        .ok_or_else(|| "cannot determine config path (set XDG_CONFIG_HOME or HOME)".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    std::fs::write(&path, format!("{shell}\n"))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(path)
}

fn run_chsh(target: &str) -> Result<(), String> {
    match Command::new("chsh").args(["-s", target]).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("chsh -s {target} exited with status {status}")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let user = current_username().unwrap_or_else(|| "$USER".to_owned());
            Err(format!(
                "chsh not found; run manually: sudo usermod -s '{target}' '{user}'"
            ))
        }
        Err(err) => Err(format!("failed to invoke chsh: {err}")),
    }
}

fn register_etc_shell(shim_str: &str) -> Result<(), String> {
    match std::fs::OpenOptions::new()
        .append(true)
        .open(ETC_SHELLS_PATH)
    {
        Ok(mut file) => {
            writeln!(file, "{shim_str}")
                .map_err(|err| format!("failed to write {ETC_SHELLS_PATH}: {err}"))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("Registering {shim_str} in {ETC_SHELLS_PATH} (requires sudo)...");
            let mut child = Command::new("sudo")
                .args(["tee", "-a", ETC_SHELLS_PATH])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to run sudo tee -a {ETC_SHELLS_PATH}: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                writeln!(stdin, "{shim_str}")
                    .map_err(|e| format!("failed to send shim path to sudo tee: {e}"))?;
            }
            let status = child
                .wait()
                .map_err(|e| format!("failed waiting for sudo tee: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "sudo tee -a {ETC_SHELLS_PATH} exited with status {status}"
                ));
            }
        }
        Err(err) => {
            return Err(format!("cannot open {ETC_SHELLS_PATH} for append: {err}"));
        }
    }
    let updated = std::fs::read_to_string(ETC_SHELLS_PATH)
        .map_err(|err| format!("cannot re-read {ETC_SHELLS_PATH}: {err}"))?;
    if !etc_shells_contains(&updated, shim_str) {
        return Err(format!(
            "{ETC_SHELLS_PATH} still does not contain {shim_str} after registration"
        ));
    }
    Ok(())
}

fn run_status(host_argv0: &[u8]) -> i32 {
    let exe = std::env::current_exe().ok();
    let shims_dir = resolve_shims_dir(host_argv0).ok();
    let account = detect_account_login_shell();
    let env_shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    let saved = read_saved_previous_shell();

    println!("account shell: {}", account.as_deref().unwrap_or("unknown"));
    if let Some(ref env_sh) = env_shell
        && account.as_deref() != Some(env_sh.as_str())
    {
        println!("session $SHELL: {env_sh}");
    }
    if let Some(ref acc) = account {
        let is_osh = is_osh_shell_path(Path::new(acc), exe.as_deref(), shims_dir.as_deref());
        println!("uses osh: {}", if is_osh { "yes" } else { "no" });
    }
    match shims_dir {
        Some(ref dir) => {
            println!("shims dir: {}", dir.display());
            for name in ["zsh", "bash"] {
                let p = dir.join(name);
                let ok = exe.as_deref().is_some_and(|e| same_unix_file(&p, e));
                println!(
                    "  {name} shim: {}",
                    if ok {
                        p.display().to_string()
                    } else {
                        "missing (run: osh install-shims)".to_owned()
                    }
                );
            }
        }
        None => println!("shims dir: unresolved"),
    }
    println!(
        "previous shell record: {}",
        saved.as_deref().unwrap_or("none")
    );
    0
}

fn run_set(host_argv0: &[u8], dialect: LoginDialect, dry_run: bool) -> i32 {
    let shims_dir = match resolve_shims_dir(host_argv0) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("osh: {err}");
            return err.exit_code;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(err) => {
            eprintln!("osh: cannot resolve current executable: {err}");
            return 1;
        }
    };
    let shim = shims_dir.join(dialect.as_str());
    if !same_unix_file(&shim, &exe) {
        eprintln!(
            "osh: shim {} is missing or does not match {}; run `osh install-shims` first",
            shim.display(),
            exe.display()
        );
        return 1;
    }
    let shim_str = shim.display().to_string();
    let smoke = match Command::new(&shim).args(["-lic", "exit 0"]).output() {
        Ok(out) => out,
        Err(err) => {
            eprintln!("osh: failed to smoke-test {shim_str}: {err}");
            return 1;
        }
    };
    if !smoke.status.success() {
        eprintln!(
            "osh: smoke test failed ({shim_str} -lic 'exit 0' -> {}); aborting",
            smoke.status
        );
        let stderr = String::from_utf8_lossy(&smoke.stderr);
        if !stderr.trim().is_empty() {
            eprintln!("{stderr}");
        }
        return 1;
    }

    let account = detect_account_login_shell();
    if let Some(ref cur) = account
        && (Path::new(cur) == shim || same_unix_file(Path::new(cur), &shim))
    {
        if dry_run {
            println!("mode: dry-run");
            println!("status: already set to {shim_str}");
        } else {
            println!("Login shell is already set to {shim_str}.");
        }
        return 0;
    }
    let etc_shells = std::fs::read_to_string(ETC_SHELLS_PATH).ok();
    let already_registered = etc_shells
        .as_deref()
        .is_some_and(|content| etc_shells_contains(content, &shim_str));

    if dry_run {
        println!("mode: dry-run");
        println!("shim: {shim_str}");
        println!("smoke test: ok");
        println!(
            "previous shell: {}",
            account.as_deref().unwrap_or("unknown")
        );
        if already_registered {
            println!("etc/shells: already registered");
        } else {
            println!("would run: printf '%s\\n' '{shim_str}' | sudo tee -a {ETC_SHELLS_PATH}");
        }
        println!("would run: chsh -s '{shim_str}'");
        return 0;
    }

    if let Some(ref prev) = account
        && !is_osh_shell_path(Path::new(prev), Some(&exe), Some(&shims_dir))
    {
        match save_previous_shell(prev) {
            Ok(path) => println!("Recorded previous shell ({prev}) in {}", path.display()),
            Err(msg) => {
                eprintln!("osh: warning: {msg}");
            }
        }
    }

    if !already_registered && let Err(msg) = register_etc_shell(&shim_str) {
        eprintln!("osh: {msg}");
        return 1;
    }
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!("Running chsh -s '{shim_str}' (you may be prompted for your password)...");
    }
    if let Err(msg) = run_chsh(&shim_str) {
        eprintln!("osh: {msg}");
        return 1;
    }
    println!("Login shell updated to {shim_str}");
    println!("Keep this terminal open. Open a new login session and verify:");
    println!("  \"$SHELL\" --version && osh --version");
    println!("Revert anytime with: osh login-shell revert");
    0
}

fn run_revert(host_argv0: &[u8], dry_run: bool) -> i32 {
    let exe = std::env::current_exe().ok();
    let shims_dir = resolve_shims_dir(host_argv0).ok();
    let account = detect_account_login_shell();
    if let Some(ref cur) = account
        && !is_osh_shell_path(Path::new(cur), exe.as_deref(), shims_dir.as_deref())
    {
        println!("Account login shell ({cur}) does not point to osh; nothing to revert.");
        return 0;
    }
    let saved = read_saved_previous_shell();
    let etc_shells = std::fs::read_to_string(ETC_SHELLS_PATH).ok();
    let Some(target) = pick_revert_target(
        saved.as_deref(),
        etc_shells.as_deref(),
        exe.as_deref(),
        shims_dir.as_deref(),
        FALLBACK_SHELLS,
    ) else {
        eprintln!("osh: could not find a safe system shell to revert to");
        return 1;
    };
    let target_str = target.display().to_string();
    if dry_run {
        println!("mode: dry-run");
        println!("current shell: {}", account.as_deref().unwrap_or("unknown"));
        println!("target shell: {target_str}");
        println!("would run: chsh -s '{target_str}'");
        return 0;
    }
    if let Err(msg) = run_chsh(&target_str) {
        eprintln!("osh: {msg}");
        return 1;
    }
    if let Some(record_path) = previous_shell_record_path() {
        let _ = std::fs::remove_file(record_path);
    }
    println!("Reverted login shell to {target_str}");
    0
}

/// Executes `osh login-shell` and returns the process exit code.
pub fn run_login_shell(host_argv0: &[u8], action: LoginShellAction) -> i32 {
    match action {
        LoginShellAction::Status => run_status(host_argv0),
        LoginShellAction::Set { dialect, dry_run } => run_set(host_argv0, dialect, dry_run),
        LoginShellAction::Revert { dry_run } => run_revert(host_argv0, dry_run),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb(items: &[&str]) -> Vec<SmallBytes> {
        items.iter().map(|s| SmallBytes::from(*s)).collect()
    }

    #[test]
    fn parses_valid_and_invalid_login_shell_commands() {
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell"])).unwrap(),
            LoginShellAction::Status
        );
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell", "status"])).unwrap(),
            LoginShellAction::Status
        );
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell", "set", "zsh"])).unwrap(),
            LoginShellAction::Set {
                dialect: LoginDialect::Zsh,
                dry_run: false
            }
        );
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell", "set", "--dry-run", "bash"]))
                .unwrap(),
            LoginShellAction::Set {
                dialect: LoginDialect::Bash,
                dry_run: true
            }
        );
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell", "set", "zsh", "--dry-run"]))
                .unwrap(),
            LoginShellAction::Set {
                dialect: LoginDialect::Zsh,
                dry_run: true
            }
        );
        assert_eq!(
            parse_login_shell_args(&sb(&["osh", "login-shell", "revert", "--dry-run"])).unwrap(),
            LoginShellAction::Revert { dry_run: true }
        );
        for bad in [
            &["osh", "login-shell", "set"][..],
            &["osh", "login-shell", "set", "osh"][..],
            &["osh", "login-shell", "set", "sh"][..],
            &["osh", "login-shell", "set", "dash"][..],
            &["osh", "login-shell", "set", "fish"][..],
            &["osh", "login-shell", "bogus"][..],
            &["osh", "login-shell", "status", "extra"][..],
        ] {
            let err = parse_login_shell_args(&sb(bad)).unwrap_err();
            assert_eq!(err.exit_code, 2, "expected exit 2 for {bad:?}");
        }
    }

    #[test]
    fn etc_shells_matches_exact_non_comment_lines() {
        let sample = "# /etc/shells\n/bin/sh\n/usr/bin/zsh\n";
        assert!(etc_shells_contains(sample, "/bin/sh"));
        assert!(etc_shells_contains(sample, "/usr/bin/zsh"));
        assert!(!etc_shells_contains(sample, "/bin/zsh"));
        assert!(!etc_shells_contains(sample, "/etc/shells"));
    }

    #[test]
    fn pick_revert_target_prefers_valid_saved_shell_and_skips_osh() {
        let fake_shims = Path::new("/tmp/nonexistent-osh-shims-dir");
        let picked = pick_revert_target(
            Some("/bin/sh"),
            Some("/bin/sh\n"),
            None,
            Some(fake_shims),
            &["/bin/sh"],
        );
        assert_eq!(picked, Some(PathBuf::from("/bin/sh")));

        let osh_saved = fake_shims.join("zsh");
        let fallback = pick_revert_target(
            osh_saved.to_str(),
            Some("/bin/sh\n"),
            None,
            Some(fake_shims),
            &["/bin/sh"],
        );
        assert_eq!(fallback, Some(PathBuf::from("/bin/sh")));
    }
}
