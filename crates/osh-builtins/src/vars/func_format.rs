//! Function formatting (`functions`, `typeset -f`, `which`, `whence -f`, `declare -f`).

use osh_core::DialectId;
use osh_hir::bash_text::format_bash_function;
use osh_hir::zsh_text::{format_zsh_func_body, format_zsh_stmt_with_indent};
use osh_hir::{BlockScopeKind, Stmt};
use osh_state::{AutoloadSpec, FunctionEntry, ShellState};

fn make_indent(tab_spaces: Option<usize>) -> Vec<u8> {
    match tab_spaces {
        Some(n) => vec![b' '; n],
        None => vec![b'\t'],
    }
}

/// Formats a function name using Zsh's `$'...'` nice-quoting when it contains control bytes
/// or non-ASCII bytes in a non-UTF-8 locale (e.g. `LC_ALL=C`).
fn format_func_name(name: &[u8], state: &ShellState, out: &mut Vec<u8>) {
    let utf8 = crate::util::is_utf8_locale(state);
    let needs_dollar_quote = name.iter().any(|&b| b < 0x20 || b == 0x7f)
        || (!utf8 && name.iter().any(|&b| b >= 0x80))
        || (utf8 && std::str::from_utf8(name).is_err());
    if !needs_dollar_quote {
        out.extend_from_slice(name);
        return;
    }
    out.extend_from_slice(b"$'");
    for &b in name {
        if b >= 0x80 && !utf8 {
            out.extend_from_slice(b"\\M-");
            push_nice_ascii(b & 0x7f, out);
        } else if b >= 0x80 {
            out.push(b);
        } else {
            push_nice_ascii(b, out);
        }
    }
    out.push(b'\'');
}

fn push_nice_ascii(b: u8, out: &mut Vec<u8>) {
    match b {
        b'\'' => out.extend_from_slice(b"\\'"),
        b'\\' => out.extend_from_slice(b"\\\\"),
        0x00..=0x1f => {
            out.extend_from_slice(b"\\C-");
            out.push(b + b'@');
        }
        0x7f => out.extend_from_slice(b"\\C-?"),
        _ => out.push(b),
    }
}

/// Formats an autoload stub function (`# undefined` + `builtin autoload -X...`).
pub(crate) fn format_autoload_entry(
    name: &[u8],
    spec: &AutoloadSpec,
    tab_spaces: Option<usize>,
    state: &ShellState,
    out: &mut Vec<u8>,
) {
    let indent = make_indent(tab_spaces);
    format_func_name(name, state, out);
    out.extend_from_slice(b" () {\n");
    out.extend_from_slice(&indent);
    out.extend_from_slice(b"# undefined\n");
    out.extend_from_slice(&indent);
    out.extend_from_slice(b"builtin autoload -X");
    if spec.unaliased {
        out.push(b'U');
    }
    if spec.zsh_style {
        out.push(b'z');
    }
    if spec.ksh_style {
        out.push(b'k');
    }
    out.extend_from_slice(b"\n}\n");
}

fn is_bash_assignment_func_name(name: &[u8]) -> bool {
    let Some(eq) = name.iter().position(|&b| b == b'=') else {
        return false;
    };
    let lhs = name[..eq].strip_suffix(b"+").unwrap_or(&name[..eq]);
    crate::util::is_valid_ident(lhs)
}

/// Formats a shell function definition the way the shell of the dialect prints it.
pub(crate) fn format_function_entry(
    name: &[u8],
    entry: &FunctionEntry,
    tab_spaces: Option<usize>,
    state: &mut ShellState,
    out: &mut Vec<u8>,
) {
    let interner = std::sync::Arc::make_mut(&mut state.core.interner);
    if state.core.options.dialect != DialectId::Zsh {
        if let Ok(hir) = entry.try_hir_with_interner(interner) {
            let text = format_bash_function(name, hir, entry.root, interner);
            if is_bash_assignment_func_name(name) && !text.starts_with(b"function ") {
                out.extend_from_slice(b"function ");
            }
            out.extend_from_slice(&text);
            out.push(b'\n');
        }
        return;
    }
    let indent = make_indent(tab_spaces);
    format_func_name(name, state, out);
    out.extend_from_slice(b" () {\n");
    if entry.traced {
        out.extend_from_slice(&indent);
        out.extend_from_slice(b"# traced\n");
    }

    let interner = std::sync::Arc::make_mut(&mut state.core.interner);
    let Ok(hir) = entry.try_hir_with_interner(interner) else {
        out.extend_from_slice(b"}\n");
        return;
    };
    let has_trailing_redirs = matches!(
        hir.stmt(entry.root),
        Some((
            Stmt::Block {
                scope: BlockScopeKind::Shared,
                redirs,
                ..
            },
            _,
        )) if !redirs.is_empty()
    );
    if has_trailing_redirs {
        let block = format_zsh_stmt_with_indent(hir, entry.root, &state.core.interner, &indent, 0);
        let rest = block
            .strip_prefix(b"{\n")
            .or_else(|| block.strip_prefix(b"{"))
            .unwrap_or(&block);
        out.extend_from_slice(rest);
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    } else {
        let body = format_zsh_func_body(hir, entry.root, &state.core.interner, &indent);
        if !body.is_empty() {
            out.extend_from_slice(&body);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(b"}\n");
    }
}
