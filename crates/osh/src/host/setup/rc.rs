//! Idempotent managed shell RC block editing, atomic file writes, and terminal snippets.

use std::path::{Path, PathBuf};

use crate::login_shell::LoginDialect;

/// Start delimiter for `osh setup` managed shell RC blocks.
pub const BLOCK_START: &str = "# >>> osh >>>";
/// End delimiter for `osh setup` managed shell RC blocks.
pub const BLOCK_END: &str = "# <<< osh <<<";

const STANDARD_SYSTEM_BIN_DIRS: [&str; 6] = [
    "/bin",
    "/usr/bin",
    "/sbin",
    "/usr/sbin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
];

/// Outcome of an idempotent config or managed-block operation.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RcEditOutcome {
    Added,
    Updated,
    Unchanged,
    Removed,
    NotPresent,
}

impl RcEditOutcome {
    /// Concise human-readable status label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::Removed => "removed",
            Self::NotPresent => "not present",
        }
    }
}

/// Single-quotes a string safely for POSIX shells (`'` becomes `'\''`).
#[must_use]
pub fn shell_single_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Returns `raw` unquoted when it contains only safe ASCII path characters,
/// otherwise delegates to [`shell_single_quote`].
#[must_use]
pub fn shell_quote_if_needed(raw: &str) -> String {
    let is_safe = !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'@' | b':' | b'+')
        });
    if is_safe {
        raw.to_owned()
    } else {
        shell_single_quote(raw)
    }
}

/// Prefixes each line of a managed block preview with a dimmed vertical gutter.
#[must_use]
pub fn format_preview_block(block: &str, style: super::ui::UiStyle) -> String {
    let gutter = style.dim(if style.unicode { "  │ " } else { "  | " });
    let mut out = String::with_capacity(block.len() + 64);
    for line in block.lines() {
        out.push_str(&gutter);
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Returns `true` when `dir` is a standard system binary directory already on default `PATH`.
#[must_use]
pub fn is_standard_system_bin_dir(dir: &Path) -> bool {
    let dir_str = dir.to_string_lossy();
    let trimmed = dir_str.trim_end_matches('/');
    STANDARD_SYSTEM_BIN_DIRS.contains(&trimmed)
}

/// Renders the idempotent POSIX managed RC block for `bin_dir` and/or `shims_dir`.
#[must_use]
pub fn render_managed_block(bin_dir: Option<&Path>, shims_dir: Option<&Path>) -> String {
    let mut out = String::with_capacity(256);
    out.push_str(BLOCK_START);
    out.push('\n');
    out.push_str("# Managed by `osh setup` — remove with `osh setup undo`\n");
    if let Some(bin) = bin_dir
        && !is_standard_system_bin_dir(bin)
    {
        let q = shell_single_quote(&bin.to_string_lossy());
        out.push_str(&format!(
            "case \":$PATH:\" in *:{q}:*) ;; *) export PATH={q}:\"$PATH\" ;; esac\n"
        ));
    }
    if let Some(shims) = shims_dir {
        let q = shell_single_quote(&shims.to_string_lossy());
        out.push_str(&format!(
            "case \"$PATH\" in {q}|{q}:*) ;; *) export PATH={q}:\"$PATH\" ;; esac\n"
        ));
    }
    out.push_str(BLOCK_END);
    out.push('\n');
    out
}

fn find_block_byte_range(content: &str) -> Result<Option<(usize, usize)>, String> {
    let mut start: Option<usize> = None;
    let mut end: Option<usize> = None;
    let mut offset = 0usize;
    for chunk in content.split_inclusive('\n') {
        let trimmed = chunk.trim_end_matches(['\r', '\n']);
        if trimmed == BLOCK_START {
            if start.is_some() {
                return Err(format!("duplicate '{BLOCK_START}' marker found"));
            }
            if end.is_some() {
                return Err(format!("'{BLOCK_END}' appears before '{BLOCK_START}'"));
            }
            start = Some(offset);
        } else if trimmed == BLOCK_END {
            if start.is_none() {
                return Err(format!("unmatched '{BLOCK_END}' marker found"));
            }
            if end.is_some() {
                return Err(format!("duplicate '{BLOCK_END}' marker found"));
            }
            end = Some(offset + chunk.len());
        }
        offset += chunk.len();
    }
    // Handle trailing line without newline.
    if offset < content.len() {
        let trimmed = content[offset..].trim_end_matches(['\r', '\n']);
        if trimmed == BLOCK_START {
            return Err(format!("unclosed '{BLOCK_START}' marker found"));
        }
        if trimmed == BLOCK_END {
            if start.is_none() {
                return Err(format!("unmatched '{BLOCK_END}' marker found"));
            }
            end = Some(content.len());
        }
    }
    match (start, end) {
        (Some(s), Some(e)) => Ok(Some((s, e))),
        (Some(_), None) => Err(format!("unclosed '{BLOCK_START}' marker found")),
        (None, Some(_)) => Err(format!("unmatched '{BLOCK_END}' marker found")),
        (None, None) => Ok(None),
    }
}

/// Checks whether `content` contains a well-formed managed `osh` block.
///
/// # Errors
///
/// Returns an error if markers are unmatched, unclosed, duplicated, or out of order.
pub fn has_managed_block(content: &str) -> Result<bool, String> {
    Ok(find_block_byte_range(content)?.is_some())
}

/// Inserts or updates a managed block inside `existing` without touching unrelated content.
///
/// # Errors
///
/// Returns an error if existing markers are malformed.
pub fn upsert_managed_block(
    existing: &str,
    block: &str,
) -> Result<(String, RcEditOutcome), String> {
    let normalized_block = if block.ends_with('\n') {
        block.to_owned()
    } else {
        format!("{block}\n")
    };
    if let Some((start, end)) = find_block_byte_range(existing)? {
        let current = &existing[start..end];
        if current == normalized_block
            || current.trim_end_matches(['\r', '\n']) == normalized_block.trim_end_matches('\n')
        {
            return Ok((existing.to_owned(), RcEditOutcome::Unchanged));
        }
        let mut out = String::with_capacity(existing.len() + normalized_block.len());
        out.push_str(&existing[..start]);
        out.push_str(&normalized_block);
        out.push_str(&existing[end..]);
        return Ok((out, RcEditOutcome::Updated));
    }

    let mut out = String::with_capacity(existing.len() + normalized_block.len() + 2);
    out.push_str(existing);
    if !existing.is_empty() {
        if !existing.ends_with('\n') {
            out.push('\n');
        }
        if !existing.ends_with("\n\n") {
            out.push('\n');
        }
    }
    out.push_str(&normalized_block);
    Ok((out, RcEditOutcome::Added))
}

/// Removes a managed block (and at most one adjacent separator blank line) from `existing`.
///
/// # Errors
///
/// Returns an error if existing markers are malformed.
pub fn remove_managed_block(existing: &str) -> Result<(String, RcEditOutcome), String> {
    let Some((mut start, mut end)) = find_block_byte_range(existing)? else {
        return Ok((existing.to_owned(), RcEditOutcome::NotPresent));
    };
    if start >= 2 && existing[..start].ends_with("\n\n") {
        start -= 1;
    } else if start == 1 && existing.starts_with('\n') {
        start = 0;
    } else if end < existing.len() && existing[end..].starts_with('\n') {
        end += 1;
    }
    let mut out = String::with_capacity(existing.len());
    out.push_str(&existing[..start]);
    out.push_str(&existing[end..]);
    Ok((out, RcEditOutcome::Removed))
}

/// Writes `content` to `path` atomically via a sibling temp file and rename.
///
/// Preserves existing Unix file permissions when overwriting.
///
/// # Errors
///
/// Returns an error message on directory creation, write, or rename failures.
pub fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
    let name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{name}.osh-tmp.{}", std::process::id()));
    let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());

    if let Err(e) = std::fs::write(&tmp, content.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write temp file {}: {e}", tmp.display()));
    }
    if let Some(perms) = existing_perms {
        let _ = std::fs::set_permissions(&tmp, perms);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot rename {} into place: {e}", path.display()));
    }
    Ok(())
}

/// Resolves the preferred shell RC file for managed `PATH` activation.
#[must_use]
pub fn target_rc_path(
    home: &Path,
    zdotdir: Option<&Path>,
    dialect: LoginDialect,
    is_macos: bool,
) -> PathBuf {
    match dialect {
        LoginDialect::Zsh => zdotdir.unwrap_or(home).join(".zshrc"),
        LoginDialect::Bash => {
            if is_macos {
                let profile = home.join(".bash_profile");
                if profile.exists() {
                    return profile;
                }
            }
            home.join(".bashrc")
        }
    }
}

/// Returns a deduplicated list of candidate shell RC files to inspect or clean up.
#[must_use]
pub fn candidate_rc_paths(home: &Path, zdotdir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(5);
    let mut push_unique = |p: PathBuf| {
        if !paths.contains(&p) {
            paths.push(p);
        }
    };
    if let Some(z) = zdotdir.filter(|p| !p.as_os_str().is_empty()) {
        push_unique(z.join(".zshrc"));
    }
    push_unique(home.join(".zshrc"));
    push_unique(home.join(".bashrc"));
    push_unique(home.join(".bash_profile"));
    push_unique(home.join(".profile"));
    paths
}

/// Applies `block` to `rc_path` idempotently (or previews without writing when `dry_run` is true).
///
/// # Errors
///
/// Returns an error if reading, marker validation, or atomic writing fails.
pub fn apply_rc_path_block(
    rc_path: &Path,
    block: &str,
    dry_run: bool,
) -> Result<RcEditOutcome, String> {
    let existing = match std::fs::read_to_string(rc_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", rc_path.display())),
    };
    let (updated, outcome) = upsert_managed_block(&existing, block)
        .map_err(|e| format!("{}: {e}", rc_path.display()))?;
    if !dry_run && matches!(outcome, RcEditOutcome::Added | RcEditOutcome::Updated) {
        write_file_atomic(rc_path, &updated)?;
    }
    Ok(outcome)
}

/// Removes managed `osh` blocks from all existing candidate RC files.
///
/// # Errors
///
/// Returns an error if an existing RC file has malformed markers or cannot be written.
pub fn remove_rc_path_blocks(
    home: &Path,
    zdotdir: Option<&Path>,
    dry_run: bool,
) -> Result<Vec<(PathBuf, RcEditOutcome)>, String> {
    let mut results = Vec::new();
    for path in candidate_rc_paths(home, zdotdir) {
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let (updated, outcome) =
            remove_managed_block(&existing).map_err(|e| format!("{}: {e}", path.display()))?;
        if outcome == RcEditOutcome::Removed {
            if !dry_run {
                write_file_atomic(&path, &updated)?;
            }
            results.push((path, outcome));
        }
    }
    Ok(results)
}

/// Returns the list of candidate RC files that currently contain a valid managed `osh` block.
#[must_use]
pub fn find_managed_rc_files(home: &Path, zdotdir: Option<&Path>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for path in candidate_rc_paths(home, zdotdir) {
        if let Ok(text) = std::fs::read_to_string(&path)
            && matches!(has_managed_block(&text), Ok(true))
        {
            found.push(path);
        }
    }
    found
}

/// Returns a tailored terminal emulator configuration snippet for `shim_path`.
#[must_use]
pub fn terminal_snippet(
    term_program: Option<&str>,
    in_tmux: bool,
    shim_path: &Path,
) -> (&'static str, String) {
    let s = shim_path.to_string_lossy();
    if in_tmux {
        return (
            "tmux (~/.tmux.conf)",
            format!("set -g default-shell \"{s}\""),
        );
    }
    match term_program
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "ghostty" => (
            "Ghostty (~/.config/ghostty/config)",
            format!("command = {s}"),
        ),
        "wezterm" => (
            "WezTerm (~/.wezterm.lua)",
            format!("config.default_prog = {{ \"{s}\" }}"),
        ),
        "iterm.app" => (
            "iTerm2",
            format!("Profiles -> General -> Command -> Custom Shell: {s}"),
        ),
        "kitty" => ("Kitty (~/.config/kitty/kitty.conf)", format!("shell {s}")),
        "alacritty" => (
            "Alacritty (~/.config/alacritty/alacritty.toml)",
            format!("[terminal.shell]\nprogram = \"{s}\""),
        ),
        "vscode" => (
            "VS Code (settings.json)",
            format!(
                "\"terminal.integrated.profiles.osx\": {{\n  \"osh\": {{ \"path\": \"{s}\" }}\n}}"
            ),
        ),
        _ => (
            "Generic terminal emulator",
            format!("Set custom shell command to: {s}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_single_quote_escapes_embedded_quotes() {
        assert_eq!(shell_single_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_single_quote("/tmp/it's"), "'/tmp/it'\\''s'");
        assert_eq!(
            shell_quote_if_needed("/Users/xus/.zshrc"),
            "/Users/xus/.zshrc"
        );
        assert_eq!(
            shell_quote_if_needed("/tmp/my dir/.zshrc"),
            "'/tmp/my dir/.zshrc'"
        );
    }

    #[test]
    fn upsert_and_remove_managed_block_are_idempotent() {
        let block = render_managed_block(
            Some(Path::new("/home/u/.local/bin")),
            Some(Path::new("/home/u/.local/libexec/osh")),
        );
        assert!(block.contains(BLOCK_START));
        assert!(block.contains(BLOCK_END));

        let (added, out1) = upsert_managed_block("export FOO=1\n", &block).unwrap();
        assert_eq!(out1, RcEditOutcome::Added);
        assert!(added.starts_with("export FOO=1\n\n# >>> osh >>>\n"));

        let (same, out2) = upsert_managed_block(&added, &block).unwrap();
        assert_eq!(out2, RcEditOutcome::Unchanged);
        assert_eq!(same, added);

        let updated_block = render_managed_block(None, Some(Path::new("/opt/osh/libexec/osh")));
        let (updated, out3) = upsert_managed_block(&added, &updated_block).unwrap();
        assert_eq!(out3, RcEditOutcome::Updated);
        assert!(updated.contains("/opt/osh/libexec/osh"));
        assert!(!updated.contains("/home/u/.local/bin"));

        let (removed, out4) = remove_managed_block(&updated).unwrap();
        assert_eq!(out4, RcEditOutcome::Removed);
        assert_eq!(removed, "export FOO=1\n");

        let (noop, out5) = remove_managed_block(&removed).unwrap();
        assert_eq!(out5, RcEditOutcome::NotPresent);
        assert_eq!(noop, removed);
    }

    #[test]
    fn malformed_markers_fail_closed() {
        assert!(has_managed_block("# >>> osh >>>\nexport A=1\n").is_err());
        assert!(has_managed_block("# <<< osh <<<\n").is_err());
        assert!(
            upsert_managed_block(
                "# >>> osh >>>\n# <<< osh <<<\n# >>> osh >>>\n# <<< osh <<<\n",
                "# >>> osh >>>\n# <<< osh <<<\n"
            )
            .is_err()
        );
    }

    #[test]
    fn standard_system_bin_dir_is_omitted_from_block() {
        let block = render_managed_block(
            Some(Path::new("/opt/homebrew/bin")),
            Some(Path::new("/opt/homebrew/opt/osh/libexec/osh")),
        );
        assert!(!block.contains(":/opt/homebrew/bin:"));
        assert!(block.contains("/opt/homebrew/opt/osh/libexec/osh"));
    }

    #[test]
    fn terminal_snippets_cover_known_terminals_and_tmux() {
        let shim = Path::new("/home/u/.local/libexec/osh/zsh");
        assert!(
            terminal_snippet(Some("ghostty"), false, shim)
                .1
                .contains("command = ")
        );
        assert!(
            terminal_snippet(Some("WezTerm"), false, shim)
                .1
                .contains("default_prog")
        );
        assert!(
            terminal_snippet(Some("iTerm.app"), false, shim)
                .0
                .contains("iTerm2")
        );
        assert!(
            terminal_snippet(Some("kitty"), false, shim)
                .1
                .contains("shell ")
        );
        assert!(
            terminal_snippet(Some("alacritty"), false, shim)
                .1
                .contains("[terminal.shell]")
        );
        assert!(
            terminal_snippet(Some("ghostty"), true, shim)
                .0
                .contains("tmux")
        );
    }
}
