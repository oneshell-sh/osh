//! Zsh dynamic named directories (`zsh_directory_name`), `EQUALS` (`=cmd`), and `MAGIC_EQUAL_SUBST`.

use osh_core::{DialectId, NoMatchPolicy, SmallBytes, is_valid_ident};
use osh_hir::{TildePrefix, WordPart};
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::Segment;
use crate::expand::glob_ifs::expand_tilde;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::ExecCtx;

/// Calls `zsh_directory_name n <name>` to resolve `~[name]`.
///
/// Returns `Ok(Some(dir))` on match, `Ok(None)` when unmatched with `NO_NOMATCH`,
/// or `Err` with `no directory expansion: ~[name]` when unmatched with `NOMATCH`.
pub(crate) fn expand_dynamic_named_dir<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
) -> Result<Option<SmallBytes>, VmError> {
    let has_fn = ctx
        .state
        .core
        .interner
        .lookup(b"zsh_directory_name")
        .is_some_and(|sym| ctx.state.core.functions.contains(sym));
    if has_fn {
        let saved_status = ctx.state.core.last_status;
        let saved_lineno = ctx.state.core.current_lineno;
        let reply_sym = ctx.state.intern_str("reply");
        let _ = ctx.state.core.scopes.unset_var(reply_sym);
        let args = [SmallBytes::from("n"), SmallBytes::from_slice(name)];
        let res = ctx
            .host
            .call_function(ctx.state, ctx.world, b"zsh_directory_name", &args);
        ctx.state.core.current_lineno = saved_lineno;
        let resolved = if res.as_ref().is_ok_and(|st| st.is_success()) {
            ctx.state
                .core
                .scopes
                .get(reply_sym)
                .and_then(|slot| slot.value.as_ref())
                .and_then(|v| v.as_slice_elements().into_iter().next())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        ctx.state.core.last_status = saved_status;
        if let Some(dir) = resolved {
            return Ok(Some(dir));
        }
    }
    if ctx.state.core.options.glob_nomatch() == NoMatchPolicy::KeepLiteral {
        Ok(None)
    } else {
        Err(VmError::Runtime(format!(
            "no directory expansion: ~[{}]",
            String::from_utf8_lossy(name)
        )))
    }
}

/// Calls `zsh_directory_name d <pwd>` to contract `pwd` to `~[label]<rest>` for `%~` prompts.
///
/// Returns `None` if `zsh_directory_name` is undefined, already executing on the call stack
/// (preventing infinite recursion during `PS4` xtrace), or returns non-zero.
pub(crate) fn contract_dynamic_named_dir<W: OsWorld, H: EvalHost<W> + ?Sized>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
    pwd: &[u8],
) -> Option<SmallBytes> {
    let fn_sym = state.core.interner.lookup(b"zsh_directory_name")?;
    if !state.core.functions.contains(fn_sym) {
        return None;
    }
    // Re-entrancy guard: do not re-invoke `zsh_directory_name` while it is already running.
    if state
        .core
        .scopes
        .frames
        .iter()
        .any(|f| matches!(f.kind, ScopeKind::Function { name, .. } if name == fn_sym))
    {
        return None;
    }
    let saved_status = state.core.last_status;
    let saved_lineno = state.core.current_lineno;
    let reply_sym = state.intern_str("reply");
    let _ = state.core.scopes.unset_var(reply_sym);
    let args = [SmallBytes::from("d"), SmallBytes::from_slice(pwd)];
    let res = host.call_function(state, world, b"zsh_directory_name", &args);
    state.core.current_lineno = saved_lineno;
    let elems = if res.as_ref().is_ok_and(|st| st.is_success()) {
        state
            .core
            .scopes
            .get(reply_sym)
            .and_then(|slot| slot.value.as_ref())
            .map(osh_state::Value::as_slice_elements)
    } else {
        None
    };
    state.core.last_status = saved_status;
    let elems = elems?;
    let label = elems.first()?;
    let len: usize = elems
        .get(1)
        .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
        .and_then(|s| s.trim().parse().ok())?;
    if len == 0 || len > pwd.len() {
        return None;
    }
    let mut out = Vec::with_capacity(label.len() + 3 + (pwd.len() - len));
    out.extend_from_slice(b"~[");
    out.extend_from_slice(label.as_bytes());
    out.push(b']');
    out.extend_from_slice(&pwd[len..]);
    Some(SmallBytes::from(out))
}

/// Inspects a word starting with `~[name]...` (parsed as `Tilde(Home)` or unquoted `Literal("~")`,
/// followed by `[name]` as a `Literal`), returning `(name, tail_bytes, consumed_parts)`.
pub(crate) fn extract_dyn_tilde_prefix(parts: &[WordPart]) -> Option<(Vec<u8>, Vec<u8>, usize)> {
    let first = parts.first()?;
    if let WordPart::Literal {
        bytes,
        quoted: false,
    } = first
        && let Some(rest) = bytes.as_bytes().strip_prefix(b"~[")
        && let Some(close) = rest.iter().position(|&b| b == b']')
    {
        return Some((rest[..close].to_vec(), rest[close + 1..].to_vec(), 1));
    }
    let is_leading_tilde = matches!(first, WordPart::Tilde(TildePrefix::Home))
        || matches!(
            first,
            WordPart::Literal { bytes, quoted: false } if bytes.as_bytes() == b"~"
        );
    if !is_leading_tilde || parts.len() < 2 {
        return None;
    }
    match &parts[1] {
        WordPart::Literal {
            bytes,
            quoted: false,
        } => {
            let rest = bytes.as_bytes().strip_prefix(b"[")?;
            let close = rest.iter().position(|&b| b == b']')?;
            Some((rest[..close].to_vec(), rest[close + 1..].to_vec(), 2))
        }
        _ => None,
    }
}

/// Expands a single-literal scalar word, applying Zsh `EQUALS` (`=cmd`) substitution when unquoted.
pub(crate) fn expand_scalar_literal<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    bytes: &SmallBytes,
    quoted: bool,
) -> Result<SmallBytes, VmError> {
    if !quoted
        && ctx.state.core.options.dialect == DialectId::Zsh
        && ctx.state.core.options.get(osh_core::OptId::Equals)
        && let Some(cmd) = bytes.as_bytes().strip_prefix(b"=")
        && !cmd.is_empty()
        && !cmd.contains(&b'/')
        && let Some(found) = ctx.resolve_command_path(cmd)
    {
        return Ok(SmallBytes::from_slice(found.as_bytes()));
    }
    Ok(bytes.clone())
}

/// Returns `true` if post-expansion `=cmd` substitution should run on expanded fields.
///
/// Under `SH_FILE_EXPANSION`, filename expansion runs before brace/parameter expansion, so only
/// words that originally started as a plain unquoted `=cmd` literal without brace syntax qualify.
pub(crate) fn allow_post_equals_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    parts: &[WordPart],
    has_brace: bool,
) -> bool {
    if !ctx.state.core.options.get(osh_core::OptId::ShFileExpansion) {
        return true;
    }
    !has_brace
        && matches!(
            parts,
            [WordPart::Literal { bytes, quoted: false }] if bytes.as_bytes().starts_with(b"=")
        )
}

/// Applies Zsh `EQUALS` (`=cmd` -> `$PATH` lookup) to a single expanded field.
pub(crate) fn try_apply_equals_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    field: &mut Vec<Segment>,
) -> Result<(), VmError> {
    let Some(first) = field.first() else {
        return Ok(());
    };
    if first.quoted
        || !first.glob_eligible
        || !first.bytes.as_bytes().starts_with(b"=")
        || !field.iter().all(|s| !s.quoted)
        || ctx.state.core.options.dialect != DialectId::Zsh
        || !ctx.state.core.options.get(osh_core::OptId::Equals)
    {
        return Ok(());
    }
    let mut full = Vec::new();
    for seg in field.iter() {
        full.extend_from_slice(seg.bytes.as_bytes());
    }
    let cmd = &full[1..];
    if cmd.is_empty() || cmd.contains(&b'/') {
        return Ok(());
    }
    if let Some(found) = ctx.resolve_command_path(cmd) {
        field.clear();
        field.push(Segment {
            bytes: SmallBytes::from_slice(found.as_bytes()),
            quoted: true,
            split_eligible: false,
            glob_eligible: false,
        });
        Ok(())
    } else {
        Err(VmError::Runtime(format!(
            "{} not found",
            String::from_utf8_lossy(cmd)
        )))
    }
}

/// Applies Zsh `MAGIC_EQUAL_SUBST`: expands unquoted `~` immediately after an unquoted `=` (or
/// `:` after `=`) in non-assignment command arguments (`var=~`, `'a/b'=~`).
pub(crate) fn try_apply_magic_equal_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    field: &mut Vec<Segment>,
) {
    if !ctx.state.core.options.get(osh_core::OptId::MagicEqualSubst) {
        return;
    }
    let mut seen_eq = false;
    let mut out: Vec<Segment> = Vec::with_capacity(field.len());
    for seg in field.iter() {
        if seg.quoted {
            out.push(seg.clone());
            continue;
        }
        let b = seg.bytes.as_bytes();
        if !seen_eq {
            let Some(eq_pos) = b.iter().position(|&c| c == b'=') else {
                out.push(seg.clone());
                continue;
            };
            seen_eq = true;
            let after_eq = &b[eq_pos + 1..];
            if let Some(expanded) = expand_magic_tilde_rhs(ctx, after_eq) {
                let mut combined = Vec::with_capacity(eq_pos + 1 + expanded.len());
                combined.extend_from_slice(&b[..=eq_pos]);
                combined.extend_from_slice(expanded.as_bytes());
                out.push(Segment {
                    bytes: SmallBytes::from(combined),
                    quoted: false,
                    split_eligible: seg.split_eligible,
                    glob_eligible: seg.glob_eligible,
                });
            } else {
                out.push(seg.clone());
            }
        } else {
            out.push(seg.clone());
        }
    }
    *field = out;
}

fn expand_magic_tilde_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    rhs: &[u8],
) -> Option<SmallBytes> {
    if !rhs.starts_with(b"~") {
        return None;
    }
    let (prefix, rest) = if rhs == b"~" || rhs.starts_with(b"~/") {
        (TildePrefix::Home, &rhs[1..])
    } else if rhs == b"~+" || rhs.starts_with(b"~+/") {
        (TildePrefix::Pwd, &rhs[2..])
    } else if rhs == b"~-" || rhs.starts_with(b"~-/") {
        (TildePrefix::OldPwd, &rhs[2..])
    } else {
        return None;
    };
    let dir = expand_tilde(ctx, &prefix);
    let mut buf = Vec::with_capacity(dir.len() + rest.len());
    buf.extend_from_slice(dir.as_bytes());
    buf.extend_from_slice(rest);
    Some(SmallBytes::from(buf))
}

/// Expands unquoted `~` prefixes after `=` and `:` in Bash non-POSIX assignment arguments
/// (`echo foo=bar:~`, `export PPATH=$XPATH:~/bin`) before IFS splitting clears `split_eligible`.
pub(crate) fn try_apply_bash_assign_arg_tildes<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    field: &mut Vec<Segment>,
) {
    if ctx.state.core.options.dialect != DialectId::Bash || ctx.state.core.options.posix_mode() {
        return;
    }
    let mut lhs = Vec::new();
    let mut eq_loc: Option<(usize, usize)> = None;
    for (i, seg) in field.iter().enumerate() {
        if seg.quoted || seg.split_eligible {
            return;
        }
        let b = seg.bytes.as_bytes();
        if let Some(pos) = b.iter().position(|&c| c == b'=') {
            lhs.extend_from_slice(&b[..pos]);
            eq_loc = Some((i, pos));
            break;
        }
        lhs.extend_from_slice(b);
    }
    let Some((eq_seg, eq_pos)) = eq_loc else {
        return;
    };
    if !is_valid_ident(&lhs) {
        return;
    }
    let mut out = Vec::with_capacity(field.len() + 2);
    out.extend(field[..eq_seg].iter().cloned());
    let mut tilde_ok = true;
    for (i, seg) in field.iter().enumerate().skip(eq_seg) {
        let b = seg.bytes.as_bytes();
        let next_first = field
            .get(i + 1)
            .and_then(|s| s.bytes.as_bytes().first())
            .copied();
        if i == eq_seg {
            push_seg_slice(&mut out, seg, 0, eq_pos + 1);
            if !seg.quoted && !seg.split_eligible {
                tilde_ok = expand_bash_rhs_tildes(ctx, seg, eq_pos + 1, next_first, &mut out);
            } else {
                tilde_ok = false;
            }
            continue;
        }
        if seg.quoted || seg.split_eligible {
            out.push(seg.clone());
            tilde_ok = false;
            continue;
        }
        if tilde_ok {
            tilde_ok = expand_bash_rhs_tildes(ctx, seg, 0, next_first, &mut out);
        } else {
            let mut pos = 0usize;
            if let Some(colon) = b.iter().position(|&c| c == b':') {
                push_seg_slice(&mut out, seg, pos, colon + 1);
                pos = colon + 1;
                tilde_ok = expand_bash_rhs_tildes(ctx, seg, pos, next_first, &mut out);
            } else {
                out.push(seg.clone());
            }
        }
    }
    *field = out;
}

fn push_seg_slice(out: &mut Vec<Segment>, seg: &Segment, start: usize, end: usize) {
    if end > start {
        out.push(Segment {
            bytes: seg.bytes.slice(start..end),
            quoted: seg.quoted,
            split_eligible: seg.split_eligible,
            glob_eligible: seg.glob_eligible,
        });
    }
}

fn expand_bash_rhs_tildes<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    seg: &Segment,
    start: usize,
    next_first: Option<u8>,
    out: &mut Vec<Segment>,
) -> bool {
    let b = seg.bytes.as_bytes();
    let mut pos = start;
    let mut at_boundary = true;
    while pos < b.len() {
        if at_boundary && b[pos] == b'~' {
            let end = b[pos + 1..]
                .iter()
                .position(|&c| c == b'/' || c == b':')
                .map_or(b.len(), |p| pos + 1 + p);
            let touches_end = end == b.len();
            let blocked_by_next = touches_end && next_first.is_some_and(|c| c != b'/' && c != b':');
            let name = &b[pos + 1..end];
            let prefix = if blocked_by_next {
                None
            } else {
                match name {
                    b"" => Some(TildePrefix::Home),
                    b"+" => Some(TildePrefix::Pwd),
                    b"-" => Some(TildePrefix::OldPwd),
                    _ if name
                        .iter()
                        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')) =>
                    {
                        Some(TildePrefix::User(SmallBytes::from_slice(name)))
                    }
                    _ => None,
                }
            };
            if let Some(p) = prefix {
                out.push(Segment {
                    bytes: expand_tilde(ctx, &p),
                    quoted: true,
                    split_eligible: false,
                    glob_eligible: false,
                });
                pos = end;
                at_boundary = false;
                continue;
            }
        }
        let next_colon = b[pos..].iter().position(|&c| c == b':').map(|p| pos + p);
        if let Some(colon) = next_colon {
            push_seg_slice(out, seg, pos, colon + 1);
            pos = colon + 1;
            at_boundary = true;
        } else {
            push_seg_slice(out, seg, pos, b.len());
            return false;
        }
    }
    at_boundary
}
