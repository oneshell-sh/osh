//! Management CLI commands (`osh doctor`, `osh cache [status|clear]`).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use osh_core::SmallBytes;
use osh_sys::TrustedDir;

use crate::bc_cache::{EVAL_SEEN_FILE, resolve_cache_dir_for_diagnostics};
use crate::cli::{CliError, version_banner};
use crate::invocation::{argv0_basename, env_disables_jit, file_dev_ino, resolve_shims_dir};
use crate::login_shell::{detect_account_login_shell, is_osh_shell_path};
use crate::setup::mcp_clients::{ALL_MCP_CLIENTS, McpConfigStatus, inspect_client};
use crate::setup::rc::{find_managed_rc_files, shell_quote_if_needed};
use crate::setup::ui::UiStyle;
use crate::shims::SHIM_NAMES;

const CACHEDIR_TAG_FILE: &str = "CACHEDIR.TAG";

/// Action selected by `osh cache [status|clear]`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CacheAction {
    /// Print bytecode cache directory, file count, total bytes, and `CACHEDIR.TAG` status.
    Status,
    /// Remove `.oshbc` artifacts and `eval_seen.bin`, keeping `CACHEDIR.TAG`.
    Clear,
}

/// Parses arguments for `osh cache [status|clear]`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on unknown subcommands or extra arguments.
pub fn parse_cache_args(raw_args: &[SmallBytes]) -> Result<CacheAction, CliError> {
    if raw_args.len() > 3 {
        return Err(CliError {
            message: "cache accepts at most one subcommand: status or clear".to_owned(),
            exit_code: 2,
        });
    }
    match raw_args.get(2).map(SmallBytes::as_bytes) {
        None | Some(b"status") => Ok(CacheAction::Status),
        Some(b"clear") => Ok(CacheAction::Clear),
        Some(other) => Err(CliError {
            message: format!(
                "cache: unknown subcommand '{}' (expected status or clear)",
                String::from_utf8_lossy(other)
            ),
            exit_code: 2,
        }),
    }
}

#[derive(Default)]
struct CacheStats {
    exists: bool,
    oshbc_files: usize,
    oshbc_bytes: u64,
    has_eval_seen: bool,
    has_cachedir_tag: bool,
}

fn inspect_cache_dir(path: &Path) -> CacheStats {
    let mut stats = CacheStats::default();
    let Ok(Some(dir)) = TrustedDir::open_existing(path) else {
        return stats;
    };
    stats.exists = true;
    let Ok(entries) = dir.list_regular_entries() else {
        return stats;
    };
    for ent in entries {
        if ent.name == CACHEDIR_TAG_FILE {
            stats.has_cachedir_tag = true;
        } else if ent.name == EVAL_SEEN_FILE {
            stats.has_eval_seen = true;
        } else if ent.name.ends_with(".oshbc") {
            stats.oshbc_files += 1;
            stats.oshbc_bytes = stats.oshbc_bytes.saturating_add(ent.size);
        }
    }
    stats
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn shims_path_position(shims_dir: &Path) -> String {
    let Some(path_os) = std::env::var_os("PATH") else {
        return "PATH unset".to_owned();
    };
    let mut shims_idx: Option<usize> = None;
    let mut usr_bin_idx: Option<usize> = None;
    for (idx, entry) in std::env::split_paths(&path_os).enumerate() {
        if shims_idx.is_none() && entry == shims_dir {
            shims_idx = Some(idx);
        }
        if usr_bin_idx.is_none() && (entry == Path::new("/usr/bin") || entry == Path::new("/bin")) {
            usr_bin_idx = Some(idx);
        }
    }
    match (shims_idx, usr_bin_idx) {
        (Some(s), Some(u)) if s < u => "on PATH ahead of /usr/bin".to_owned(),
        (Some(_), Some(_)) => "on PATH after /usr/bin".to_owned(),
        (Some(_), None) => "on PATH".to_owned(),
        (None, _) => format!(
            "not on PATH (add export PATH=\"{}:$PATH\")",
            shims_dir.display()
        ),
    }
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

fn osh_path_status(exe: Option<&Path>) -> (String, Option<String>) {
    let Some(path_os) = std::env::var_os("PATH") else {
        return ("PATH unset".to_owned(), None);
    };
    let mut first_match: Option<PathBuf> = None;
    for dir in std::env::split_paths(&path_os) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join("osh");
        if cand.is_file() {
            first_match = Some(cand);
            break;
        }
    }
    match (first_match, exe) {
        (Some(found), Some(cur)) if same_unix_file(&found, cur) => {
            (format!("ok ({})", found.display()), None)
        }
        (Some(found), Some(cur)) => (
            format!("shadowed by {}", found.display()),
            Some(format!(
                "Add {} earlier on PATH than {}",
                cur.parent().map_or_else(|| cur.display(), Path::display),
                found
                    .parent()
                    .map_or_else(|| found.display(), Path::display)
            )),
        ),
        (Some(found), None) => (format!("found ({})", found.display()), None),
        (None, Some(cur)) => {
            let dir = cur.parent().unwrap_or(cur);
            (
                "not on PATH".to_owned(),
                Some(format!("export PATH=\"{}:$PATH\"", dir.display())),
            )
        }
        (None, None) => ("not on PATH".to_owned(), None),
    }
}

fn shim_status_line(
    shims_dir: &Path,
    name: &str,
    exe: Option<&Path>,
    style: UiStyle,
) -> (String, bool) {
    let target = shims_dir.join(name);
    let badge_ok = if style.color || style.unicode {
        format!("{} ", style.ok_badge())
    } else {
        String::new()
    };
    let badge_warn = if style.color || style.unicode {
        format!("{} ", style.warn_badge())
    } else {
        String::new()
    };
    let badge_fail = if style.color || style.unicode {
        format!("{} ", style.fail_badge())
    } else {
        String::new()
    };
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let link = std::fs::read_link(&target)
                .map_or_else(|_| "?".to_owned(), |p| p.display().to_string());
            if !target.exists() {
                (
                    format!("  {badge_fail}{name}: broken -> {link} (dangling)"),
                    false,
                )
            } else if exe.is_some_and(|e| !same_unix_file(&target, e)) {
                (
                    format!("  {badge_warn}{name}: stale -> {link} (different binary)"),
                    false,
                )
            } else {
                (format!("  {badge_ok}{name}: ok -> {link}"), true)
            }
        }
        Ok(_) => (
            format!("  {badge_fail}{name}: present (non-symlink)"),
            false,
        ),
        Err(_) => (format!("  {badge_fail}{name}: missing"), false),
    }
}

fn cache_section(out: &mut String) {
    let _ = writeln!(out, "cache:");
    match resolve_cache_dir_for_diagnostics() {
        None => {
            let _ = writeln!(out, "  status: disabled (OSH_NO_CACHE or no cache dir)");
        }
        Some(dir) => {
            let st = inspect_cache_dir(&dir);
            let _ = writeln!(out, "  dir: {}", dir.display());
            if st.exists {
                let _ = writeln!(
                    out,
                    "  artifacts: {} .oshbc files ({})",
                    st.oshbc_files,
                    format_bytes(st.oshbc_bytes)
                );
                let _ = writeln!(
                    out,
                    "  CACHEDIR.TAG: {}",
                    if st.has_cachedir_tag {
                        "present"
                    } else {
                        "missing"
                    }
                );
            } else {
                let _ = writeln!(out, "  artifacts: not created yet");
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn cmdline_is_osh_mcp(cmdline: &[u8]) -> bool {
    let mut has_osh = false;
    let mut has_mcp = false;
    for tok in cmdline.split(|&b| b == 0) {
        if tok.is_empty() {
            continue;
        }
        let base = tok.rsplit(|&b| b == b'/').next().unwrap_or(tok);
        if base == b"osh" || base == b"osh-blood" {
            has_osh = true;
        } else if tok == b"mcp" {
            has_mcp = true;
        }
    }
    has_osh && has_mcp
}

#[cfg(target_os = "linux")]
fn inspect_live_mcp_procs() -> Option<(usize, usize)> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut total = 0usize;
    let mut stale = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let Ok(cmdline) = std::fs::read(dir.join("cmdline")) else {
            continue;
        };
        if !cmdline_is_osh_mcp(&cmdline) {
            continue;
        }
        total += 1;
        if let Ok(target) = std::fs::read_link(dir.join("exe"))
            && target.to_string_lossy().ends_with(" (deleted)")
        {
            stale += 1;
        }
    }
    Some((total, stale))
}

#[cfg(not(target_os = "linux"))]
fn inspect_live_mcp_procs() -> Option<(usize, usize)> {
    None
}

fn mcp_section(out: &mut String) {
    let _ = writeln!(out, "mcp:");
    match inspect_live_mcp_procs() {
        Some((total, stale)) => {
            let _ = writeln!(
                out,
                "  live: {total} process(es) ({stale} on deleted binary)"
            );
        }
        None => {
            let _ = writeln!(out, "  live: unavailable (/proc not accessible)");
        }
    }
    let audit = std::env::var("OSH_MCP_AUDIT_LOG").unwrap_or_default();
    let _ = writeln!(
        out,
        "  audit_log: {}",
        if audit.is_empty() { "disabled" } else { &audit }
    );
}

/// Builds the plain-text diagnostic report printed by `osh doctor`.
#[must_use]
pub fn format_doctor_report(host_argv0: &[u8]) -> String {
    format_doctor_report_with_style(host_argv0, UiStyle::plain())
}

/// Builds the diagnostic report printed by `osh doctor` using the given [`UiStyle`].
#[must_use]
pub fn format_doctor_report_with_style(host_argv0: &[u8], style: UiStyle) -> String {
    let mut out = String::with_capacity(768);
    let mut fixes: Vec<String> = Vec::new();
    let use_badges = style.color || style.unicode;
    let _ = writeln!(
        out,
        "{} {}",
        style.bold("version:"),
        version_banner().trim()
    );
    let exe_path = std::env::current_exe().ok();
    let exe = exe_path
        .as_deref()
        .map_or_else(|| "unknown".to_owned(), |p| p.display().to_string());
    let _ = writeln!(out, "{} {exe}", style.bold("executable:"));
    let (path_status, path_fix) = osh_path_status(exe_path.as_deref());
    let path_badge = if use_badges {
        if path_status.starts_with("ok") || path_status.starts_with("found") {
            format!("{} ", style.ok_badge())
        } else {
            format!("{} ", style.warn_badge())
        }
    } else {
        String::new()
    };
    let _ = writeln!(out, "  {path_badge}PATH: {path_status}");
    if let Some(fix) = path_fix {
        fixes.push(fix);
    }

    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let zdotdir = std::env::var_os("ZDOTDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let managed_rcs = home
        .as_deref()
        .map(|h| find_managed_rc_files(h, zdotdir.as_deref()))
        .unwrap_or_default();

    let _ = writeln!(out, "{}", style.bold("shims:"));
    let resolved_shims = resolve_shims_dir(host_argv0).ok();
    match resolve_shims_dir(host_argv0) {
        Ok(dir) => {
            let _ = writeln!(out, "  dir: {}", dir.display());
            let shims_pos = shims_path_position(&dir);
            if shims_pos.starts_with("not on PATH")
                && let Some(first_rc) = managed_rcs.first()
            {
                let q = shell_quote_if_needed(&first_rc.to_string_lossy());
                fixes.push(format!("Reload shell: source {q}"));
            }
            let _ = writeln!(out, "  PATH: {shims_pos}");
            let mut shims_bad = false;
            for name in SHIM_NAMES {
                let (line, ok) = shim_status_line(&dir, name, exe_path.as_deref(), style);
                let _ = writeln!(out, "{line}");
                if !ok {
                    shims_bad = true;
                }
            }
            if shims_bad {
                fixes.push("Repair shims: osh install-shims".to_owned());
            }
        }
        Err(err) => {
            let _ = writeln!(out, "  dir: unresolved ({err})");
        }
    }

    let _ = writeln!(out, "{}", style.bold("setup:"));
    let account = detect_account_login_shell();
    let env_shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    let (shell_display, shell_candidate) = match (&account, &env_shell) {
        (Some(acc), _) => (acc.clone(), Some(acc.as_str())),
        (None, Some(env)) => (format!("{env} (from $SHELL)"), Some(env.as_str())),
        (None, None) => ("unknown".to_owned(), None),
    };
    let uses_osh = shell_candidate.is_some_and(|a| {
        is_osh_shell_path(Path::new(a), exe_path.as_deref(), resolved_shims.as_deref())
    });
    let _ = writeln!(
        out,
        "  login shell: {shell_display} (uses osh: {})",
        if uses_osh { "yes" } else { "no" }
    );
    if let Some(ref h) = home {
        if managed_rcs.is_empty() {
            let _ = writeln!(out, "  shell rc: none");
        } else {
            let list: Vec<String> = managed_rcs
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            let _ = writeln!(out, "  shell rc: {}", list.join(", "));
        }
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let path_env = std::env::var_os("PATH");
        let mut mcp_items = Vec::new();
        for c in ALL_MCP_CLIENTS {
            match inspect_client(c, h, xdg.as_deref()) {
                McpConfigStatus::Configured => mcp_items.push(format!("{}(configured)", c.slug())),
                McpConfigStatus::ParseError => mcp_items.push(format!("{}(parse-error)", c.slug())),
                McpConfigStatus::NotConfigured
                    if c.is_detected(h, xdg.as_deref(), path_env.as_deref()) =>
                {
                    mcp_items.push(format!("{}(detected)", c.slug()));
                }
                McpConfigStatus::NotConfigured => {}
            }
        }
        if mcp_items.is_empty() {
            let _ = writeln!(out, "  mcp clients: none detected");
        } else {
            let _ = writeln!(out, "  mcp clients: {}", mcp_items.join(", "));
        }
    }

    cache_section(&mut out);
    mcp_section(&mut out);

    let term = std::env::var("TERM").unwrap_or_default();
    let term_int = std::env::var("OSH_TERM_INTEGRATION").unwrap_or_default();
    let modern = term_int != "0" && osh_zle::term_supports_modern_ux(term.as_bytes());
    let _ = writeln!(out, "{}", style.bold("terminal:"));
    let _ = writeln!(
        out,
        "  TERM: {}",
        if term.is_empty() { "unset" } else { &term }
    );
    let _ = writeln!(
        out,
        "  modern UX (DEC 2026 + OSC 133): {}",
        if modern { "enabled" } else { "disabled" }
    );
    let _ = writeln!(
        out,
        "  OSH_TERM_INTEGRATION: {}",
        if term_int.is_empty() {
            "auto"
        } else {
            &term_int
        }
    );
    let _ = writeln!(
        out,
        "  JIT: {}",
        if env_disables_jit() {
            "disabled (OSH_NO_JIT)"
        } else {
            "enabled"
        }
    );
    let _ = writeln!(out, "{}", style.bold("next:"));
    for fix in fixes {
        let _ = writeln!(out, "  Fix: {}", style.cmd(&fix));
    }
    let _ = writeln!(out, "  Guided setup: {}", style.cmd("osh setup"));
    let _ = writeln!(
        out,
        "  Try safely: {}   (type 'exit' to return)",
        style.cmd("osh zsh")
    );
    let _ = writeln!(
        out,
        "  Login shell: {}",
        style.cmd("osh login-shell status")
    );
    let _ = writeln!(out, "  Clear cache: {}", style.cmd("osh cache clear"));
    out
}

/// Returns a shell-aware quick-start line appended to bare `osh` help output.
#[must_use]
pub fn quick_start_hint(shell_env: Option<&std::ffi::OsStr>) -> &'static str {
    let dialect = shell_env
        .map(|s| argv0_basename(s.as_encoded_bytes()).0)
        .unwrap_or_default();
    if dialect.eq_ignore_ascii_case(b"bash") {
        "\nQuick start: osh bash   (type 'exit' to return)\nGuided setup: osh setup\n"
    } else if dialect.eq_ignore_ascii_case(b"dash") {
        "\nQuick start: osh dash   (type 'exit' to return)\nGuided setup: osh setup\n"
    } else {
        "\nQuick start: osh zsh    (type 'exit' to return)\nGuided setup: osh setup\n"
    }
}

/// Prints the `osh doctor` diagnostic report and returns exit code `0`.
pub fn run_doctor(host_argv0: &[u8]) -> i32 {
    print!(
        "{}",
        format_doctor_report_with_style(host_argv0, UiStyle::detect())
    );
    0
}

fn clear_cache_dir(path: &Path) -> Result<(usize, u64), String> {
    let dir = match TrustedDir::open_existing(path) {
        Ok(Some(d)) => d,
        Ok(None) => return Ok((0, 0)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => {
            return Err(format!(
                "cache clear: cannot open {}: {err}",
                path.display()
            ));
        }
    };
    let entries = dir
        .list_regular_entries()
        .map_err(|err| format!("cache clear: cannot list {}: {err}", path.display()))?;
    let mut removed = 0usize;
    let mut freed = 0u64;
    for ent in entries {
        if ent.name == EVAL_SEEN_FILE || ent.name.ends_with(".oshbc") {
            dir.unlink_at(&ent.name)
                .map_err(|err| format!("cache clear: cannot remove {}: {err}", ent.name))?;
            removed += 1;
            freed = freed.saturating_add(ent.size);
        }
    }
    Ok((removed, freed))
}

/// Executes `osh cache [status|clear]` and returns the process exit code.
pub fn run_cache(action: CacheAction) -> i32 {
    let Some(dir): Option<PathBuf> = resolve_cache_dir_for_diagnostics() else {
        println!("cache disabled (OSH_NO_CACHE or no cache directory)");
        return 0;
    };
    match action {
        CacheAction::Status => {
            let mut out = String::new();
            cache_section(&mut out);
            print!("{out}");
            0
        }
        CacheAction::Clear => match clear_cache_dir(&dir) {
            Ok((count, freed)) => {
                println!(
                    "Cleared {count} cache file(s) ({}) from {}",
                    format_bytes(freed),
                    dir.display()
                );
                0
            }
            Err(msg) => {
                eprintln!("osh: {msg}");
                1
            }
        },
    }
}
