//! Zsh `(e)` parameter expansion flag evaluation (`${(e)var}`) and `(p)` separator parameter expansion.

use osh_core::SmallBytes;
use osh_state::{ScopeFrame, ScopeKind, Value, VarFlags};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::lazy_params::{resolve_arg0, resolve_named};
use crate::expand::lazy_tables::shell_pid;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates Zsh `(e)` parameter/command/arithmetic expansion across `val`.
///
/// When `in_double_quotes` is `false`, unquoted command substitutions (`$(...)` / `` `...` ``)
/// undergo standard Zsh IFS splitting while literal text and `$var` expansions remain subject
/// only to `SH_WORD_SPLIT` / `=`.
pub(super) fn eval_zsh_e_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    in_double_quotes: bool,
) -> Result<ParamVal, VmError> {
    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => {
            if !in_double_quotes && (s.as_bytes().contains(&b'$') || s.as_bytes().contains(&b'`')) {
                let fields = eval_e_unquoted_fields(ctx, s)?;
                return Ok(ParamVal::Array(fields));
            }
            Ok(ParamVal::Scalar(eval_e_string(ctx, s)?))
        }
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for elem in elems {
                if !in_double_quotes
                    && (elem.as_bytes().contains(&b'$') || elem.as_bytes().contains(&b'`'))
                {
                    out.extend(eval_e_unquoted_fields(ctx, elem)?);
                } else {
                    out.push(eval_e_string(ctx, elem)?);
                }
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, eval_e_string(ctx, v)?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
}

/// Evaluates an unquoted `(e)` string that contains `$` or `` ` `` so parameter/command
/// substitutions undergo normal Zsh IFS splitting while literal segments remain quoted.
fn eval_e_unquoted_fields<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    input: SmallBytes,
) -> Result<Vec<SmallBytes>, VmError> {
    let tmp_name = b"__osh_e_flag_tmp__";
    let tmp_sym = ctx.state.intern(tmp_name);
    ctx.state
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    let _ = ctx.state.scopes.declare_local(
        tmp_sym,
        Some(Value::DenseArray(Vec::new())),
        VarFlags::LOCAL,
    );

    let script = build_e_unquoted_array_script(tmp_name, input.as_bytes());
    let dialect = ctx.state.policy.dialect;
    let saved_glob = ctx.state.hot_opt(osh_state::HotOptions::GLOB);
    let _ = ctx.state.set_zsh_option("glob", false);
    let eval_res = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &script);
    let _ = ctx.state.set_zsh_option("glob", saved_glob);
    let captured = ctx
        .state
        .scopes
        .get(tmp_sym, ctx.state.policy.scope_mode)
        .and_then(|slot| slot.value.as_ref())
        .map(Value::as_slice_elements);
    let _ = ctx.state.scopes.pop_frame();

    match eval_res {
        Ok(_) => Ok(captured.unwrap_or_else(|| vec![input])),
        Err(VmError::Runtime(ref msg)) if msg.contains("NoopEvalHost") => {
            Ok(vec![expand_simple_dollar_lossy(ctx, input.as_bytes())])
        }
        Err(VmError::SyntaxError(ref msg))
            if msg == "unmatched \""
                || msg == "unterminated double-quoted string"
                || msg.contains("unterminated '${...}'") =>
        {
            Err(VmError::Runtime("bad substitution".to_owned()))
        }
        Err(err) => Err(err),
    }
}

fn build_e_unquoted_array_script(tmp_name: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(tmp_name.len() + raw.len() + 16);
    script.extend_from_slice(tmp_name);
    script.extend_from_slice(b"=(");
    let mut in_dquote = false;
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            if !in_dquote {
                script.push(b'"');
                in_dquote = true;
            }
            let next = raw[i + 1];
            match next {
                b'$' | b'`' => {
                    script.push(b'\\');
                    script.push(next);
                }
                b'"' => {
                    script.extend_from_slice(b"\\\\\\\"");
                }
                b'\\' => {
                    script.extend_from_slice(b"\\\\\\\\");
                }
                _ => {
                    script.push(b'\\');
                    script.push(next);
                }
            }
            i += 2;
            continue;
        }
        if raw[i] == b'$'
            && let Some(end) = scan_dollar_subst_end(raw, i)
        {
            if in_dquote {
                script.push(b'"');
                in_dquote = false;
            }
            script.extend_from_slice(&raw[i..end]);
            i = end;
            continue;
        }
        if raw[i] == b'`' {
            if in_dquote {
                script.push(b'"');
                in_dquote = false;
            }
            let end = scan_backtick_end(raw, i + 1);
            script.extend_from_slice(&raw[i..end]);
            i = end;
            continue;
        }
        if !in_dquote {
            script.push(b'"');
            in_dquote = true;
        }
        if raw[i] == b'"' {
            script.push(b'\\');
            script.push(b'"');
        } else {
            script.push(raw[i]);
        }
        i += 1;
    }
    if in_dquote {
        script.push(b'"');
    }
    script.push(b')');
    script
}

fn scan_dollar_subst_end(raw: &[u8], start: usize) -> Option<usize> {
    let next = *raw.get(start + 1)?;
    if next == b'(' {
        if raw.get(start + 2) == Some(&b'(') {
            // `$((...))` arithmetic expansion
            let mut i = start + 3;
            let mut depth = 0usize;
            while i < raw.len() {
                if raw[i] == b'(' {
                    depth += 1;
                } else if raw[i] == b')' {
                    if depth == 0 && raw.get(i + 1) == Some(&b')') {
                        return Some(i + 2);
                    }
                    depth = depth.saturating_sub(1);
                }
                i += 1;
            }
            return Some(raw.len());
        }
        return Some(scan_cmd_subst_end(raw, start + 2));
    }
    if next == b'{' {
        return Some(scan_brace_param_end(raw, start + 2));
    }
    if next.is_ascii_alphabetic() || next == b'_' {
        let mut i = start + 2;
        while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
            i += 1;
        }
        if raw.get(i) == Some(&b'[') {
            let mut depth = 1usize;
            i += 1;
            while i < raw.len() && depth > 0 {
                if raw[i] == b'\\' && i + 1 < raw.len() {
                    i += 2;
                    continue;
                }
                if raw[i] == b'[' {
                    depth += 1;
                } else if raw[i] == b']' {
                    depth -= 1;
                }
                i += 1;
            }
        }
        return Some(i);
    }
    if next.is_ascii_digit() || matches!(next, b'@' | b'*' | b'#' | b'?' | b'$' | b'!' | b'-') {
        return Some(start + 2);
    }
    None
}

fn scan_brace_param_end(raw: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 1usize;
    let mut quote: Option<u8> = None;
    while i < raw.len() {
        let b = raw[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < raw.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < raw.len() => i += 2,
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    raw.len()
}

fn scan_cmd_subst_end(raw: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 1usize;
    let mut quote: Option<u8> = None;
    while i < raw.len() {
        let b = raw[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' && i + 1 < raw.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < raw.len() => i += 2,
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    raw.len()
}

fn scan_backtick_end(raw: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            i += 2;
            continue;
        }
        if raw[i] == b'`' {
            return i + 1;
        }
        i += 1;
    }
    raw.len()
}

/// Evaluates `$var` / `${var}` / `$(...)` / backticks inside a single string for `(e)` or `(p)`.
pub(crate) fn eval_e_string<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    input: SmallBytes,
) -> Result<SmallBytes, VmError> {
    let raw = input.as_bytes();
    if !raw.contains(&b'$') && !raw.contains(&b'`') {
        return Ok(input);
    }

    if let Some(fast) = try_expand_simple_dollar(ctx, raw) {
        return Ok(fast);
    }

    // Full `(e)` evaluation via `EvalHost::eval_bytes` inside an isolated `LexicalBlock` slot.
    let tmp_name = b"__osh_e_flag_tmp__";
    let tmp_sym = ctx.state.intern(tmp_name);
    ctx.state
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    let _ = ctx.state.scopes.declare_local(
        tmp_sym,
        Some(Value::Scalar(SmallBytes::empty())),
        VarFlags::LOCAL,
    );

    let script = build_e_eval_script(tmp_name, raw);
    let dialect = ctx.state.policy.dialect;
    let eval_res = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &script);
    let captured = ctx
        .state
        .scopes
        .get(tmp_sym, ctx.state.policy.scope_mode)
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    let _ = ctx.state.scopes.pop_frame();

    match eval_res {
        Ok(_) => Ok(captured.unwrap_or(input)),
        Err(VmError::Runtime(ref msg)) if msg.contains("NoopEvalHost") => {
            Ok(expand_simple_dollar_lossy(ctx, raw))
        }
        Err(VmError::SyntaxError(ref msg))
            if msg == "unmatched \""
                || msg == "unterminated double-quoted string"
                || msg.contains("unterminated '${...}'") =>
        {
            Err(VmError::Runtime("bad substitution".to_owned()))
        }
        Err(err) => Err(err),
    }
}

fn build_e_eval_script(tmp_name: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(tmp_name.len() + raw.len() + 8);
    script.extend_from_slice(tmp_name);
    script.extend_from_slice(b"=\"");
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if depth == 0 && b == b'"' {
            script.push(b'\\');
            script.push(b'"');
            i += 1;
            continue;
        }
        if b == b'$' && matches!(raw.get(i + 1), Some(b'(' | b'{')) {
            depth += 1;
        } else if depth > 0 && matches!(b, b')' | b'}') {
            depth -= 1;
        }
        script.push(b);
        i += 1;
    }
    script.push(b'"');
    script
}

fn try_expand_simple_dollar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Option<SmallBytes> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'`' {
            return None;
        }
        if b != b'$' {
            out.push(b);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&next) = raw.get(i) else {
            out.push(b'$');
            break;
        };
        if next == b'(' {
            return None;
        }
        if next == b'{' {
            i += 1;
            let start = i;
            while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
                i += 1;
            }
            if raw.get(i) != Some(&b'}') || i == start {
                return None;
            }
            let name = &raw[start..i];
            i += 1;
            append_simple_var(ctx, name, &mut out);
        } else if next.is_ascii_alphabetic() || next == b'_' {
            let start = i;
            while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
                i += 1;
            }
            append_simple_var(ctx, &raw[start..i], &mut out);
        } else if next.is_ascii_digit() || matches!(next, b'?' | b'$' | b'#') {
            i += 1;
            append_simple_special(ctx, next, &mut out);
        } else {
            out.push(b'$');
            out.push(next);
            i += 1;
        }
    }
    Some(SmallBytes::from(out))
}

fn expand_simple_dollar_lossy<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> SmallBytes {
    try_expand_simple_dollar(ctx, raw).unwrap_or_else(|| SmallBytes::from_slice(raw))
}

fn append_simple_var<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    out: &mut Vec<u8>,
) {
    if name == b"0" {
        out.extend_from_slice(resolve_arg0(ctx).as_bytes());
        return;
    }
    if let Ok(s) = std::str::from_utf8(name)
        && let Ok(idx) = s.parse::<usize>()
        && idx > 0
    {
        if let Some(arg) = ctx.state.scopes.positional_params().get(idx - 1) {
            out.extend_from_slice(arg.as_bytes());
        }
        return;
    }
    let sym = ctx.state.intern(name);
    if let Ok(resolved) = resolve_named(ctx, sym) {
        let s = resolved.val.to_scalar(b" ");
        out.extend_from_slice(s.as_bytes());
    }
}

fn append_simple_special<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    ch: u8,
    out: &mut Vec<u8>,
) {
    match ch {
        b'?' => out.extend_from_slice(ctx.state.last_status.code().to_string().as_bytes()),
        b'$' => out.extend_from_slice(shell_pid(ctx).0.to_string().as_bytes()),
        b'#' => out.extend_from_slice(
            ctx.state
                .scopes
                .positional_params()
                .len()
                .to_string()
                .as_bytes(),
        ),
        b'0' => out.extend_from_slice(resolve_arg0(ctx).as_bytes()),
        d if d.is_ascii_digit() => {
            let idx = usize::from(d - b'0');
            if let Some(arg) = ctx.state.scopes.positional_params().get(idx - 1) {
                out.extend_from_slice(arg.as_bytes());
            }
        }
        _ => {}
    }
}
