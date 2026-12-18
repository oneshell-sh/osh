//! Zsh dynamic named directories (`zsh_directory_name`), `EQUALS` (`=cmd`), and `MAGIC_EQUAL_SUBST`.

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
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
        .interner
        .lookup(b"zsh_directory_name")
        .is_some_and(|sym| ctx.state.functions.contains(sym));
    if has_fn {
        let saved_status = ctx.state.last_status;
        let saved_lineno = ctx.state.current_lineno;
        let reply_sym = ctx.state.intern_str("reply");
        let _ = ctx
            .state
            .scopes
            .unset_var(reply_sym, ctx.state.policy.scope_mode);
        let cmd = build_dyn_dir_call(b"n", name);
        let dialect = ctx.state.policy.dialect;
        ctx.state.suppress_next_xtrace = true;
        let res = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &cmd);
        ctx.state.suppress_next_xtrace = false;
        ctx.state.current_lineno = saved_lineno;
        let resolved = if res.as_ref().is_ok_and(|st| st.is_success()) {
            ctx.state
                .scopes
                .get(reply_sym, ctx.state.policy.scope_mode)
                .and_then(|slot| slot.value.as_ref())
                .and_then(|v| v.as_slice_elements().into_iter().next())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        ctx.state.last_status = saved_status;
        if let Some(dir) = resolved {
            return Ok(Some(dir));
        }
    }
    if ctx.state.policy.glob_nomatch == NoMatchPolicy::KeepLiteral {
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
pub(crate) fn contract_dynamic_named_dir<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    pwd: &[u8],
) -> Option<SmallBytes> {
    let fn_sym = state.interner.lookup(b"zsh_directory_name")?;
    if !state.functions.contains(fn_sym) {
        return None;
    }
    // Re-entrancy guard: do not re-invoke `zsh_directory_name` while it is already running.
    if state
        .scopes
        .frames
        .iter()
        .any(|f| matches!(f.kind, ScopeKind::Function { name, .. } if name == fn_sym))
    {
        return None;
    }
    let saved_status = state.last_status;
    let saved_lineno = state.current_lineno;
    let reply_sym = state.intern_str("reply");
    let _ = state.scopes.unset_var(reply_sym, state.policy.scope_mode);
    let cmd = build_dyn_dir_call(b"d", pwd);
    let dialect = state.policy.dialect;
    state.suppress_next_xtrace = true;
    let res = host.eval_bytes(state, world, dialect, &cmd);
    state.suppress_next_xtrace = false;
    state.current_lineno = saved_lineno;
    let elems = if res.as_ref().is_ok_and(|st| st.is_success()) {
        state
            .scopes
            .get(reply_sym, state.policy.scope_mode)
            .and_then(|slot| slot.value.as_ref())
            .map(osh_state::Value::as_slice_elements)
    } else {
        None
    };
    state.last_status = saved_status;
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

fn build_dyn_dir_call(mode: &[u8], arg: &[u8]) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(28 + arg.len());
    cmd.extend_from_slice(b"zsh_directory_name ");
    cmd.extend_from_slice(mode);
    cmd.extend_from_slice(b" '");
    for &b in arg {
        if b == b'\'' {
            cmd.extend_from_slice(b"'\\''");
        } else {
            cmd.push(b);
        }
    }
    cmd.push(b'\'');
    cmd
}

/// Inspects a word starting with `~[name]...` (parsed as `Tilde(Home)` or unquoted `Literal("~")`,
/// followed by `[name]` as a `Literal` or `Glob(CharClass)`), returning `(name, tail_bytes, consumed_parts)`.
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
        WordPart::Glob(osh_hir::GlobPart::CharClass { negated, items }) => {
            let mut name = Vec::new();
            if *negated {
                name.push(b'^');
            }
            for item in items {
                match item {
                    osh_hir::CharClassItem::Byte(b) => name.push(*b),
                    osh_hir::CharClassItem::Range(lo, hi) => {
                        name.push(*lo);
                        name.push(b'-');
                        name.push(*hi);
                    }
                    osh_hir::CharClassItem::Named(n) => {
                        name.extend_from_slice(b"[:");
                        name.extend_from_slice(n.as_bytes());
                        name.extend_from_slice(b":]");
                    }
                }
            }
            Some((name, Vec::new(), 2))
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
        && ctx.state.policy.dialect == DialectId::Zsh
        && ctx.state.hot_opt(osh_state::HotOptions::EQUALS)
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
    if !ctx.state.hot_opt(osh_state::HotOptions::SH_FILE_EXPANSION) {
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
        || ctx.state.policy.dialect != DialectId::Zsh
        || !ctx.state.hot_opt(osh_state::HotOptions::EQUALS)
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
    if !ctx.state.hot_opt(osh_state::HotOptions::MAGIC_EQUAL_SUBST) {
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
