//! Auxiliary helpers for `[[ ... ]]` conditional evaluation (`-v` subscript probing and `zsh/pcre` gating).

use osh_core::{ArrayBase, DialectId, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{Value, resolve_sparse_index};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::param::eval_lazy_exists;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(super) fn check_var_nameref<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    raw: &[u8],
) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Some(sym) = ctx.state.interner.lookup(raw) else {
        return false;
    };
    ctx.state
        .scopes
        .lookup_nameref_direct(sym, ctx.state.policy.scope_mode)
        .is_some()
}

pub(super) fn check_var_set<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> bool {
    if raw.is_empty() {
        return false;
    }
    if let Some(open) = raw.iter().position(|&b| b == b'[') {
        let mut depth = 0usize;
        let mut close_pos = None;
        for (i, &b) in raw[open..].iter().enumerate() {
            if b == b'[' {
                depth += 1;
            } else if b == b']' {
                depth -= 1;
                if depth == 0 {
                    close_pos = Some(open + i);
                    break;
                }
            }
        }
        // Reject trailing characters or double subscripts (`arr[2][1]`, `arr[3]extra`).
        let Some(close) = close_pos else {
            return false;
        };
        if close + 1 != raw.len() {
            return false;
        }
        let name = &raw[..open];
        let key = &raw[open + 1..close];
        let Some(sym) = ctx.state.interner.lookup(name) else {
            return false;
        };
        let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) else {
            return false;
        };
        let Some(ref val) = slot.value else {
            return false;
        };
        let popts = PatternOpts {
            extended_glob: ctx.state.syntax.extended_glob,
            ksh_glob: ctx.state.syntax.ksh_glob,
            nocase: ctx.state.policy.glob_nocase,
        };
        return match val {
            Value::AssocArray(map) => {
                if let Some((flags, pat_body)) = split_sub_flags(key) {
                    if flags.contains(&b'e') {
                        return map.contains_key(pat_body);
                    }
                    if flags.iter().any(|f| matches!(f, b'i' | b'I')) {
                        let pat = compile_pattern_bytes(pat_body, popts);
                        return map.keys().any(|k| pat.is_match(k.as_bytes()));
                    }
                    if flags.iter().any(|f| matches!(f, b'r' | b'R')) {
                        let pat = compile_pattern_bytes(pat_body, popts);
                        return map.values().any(|v| pat.is_match(v.as_bytes()));
                    }
                }
                val.get_assoc(key).is_some()
            }
            Value::DenseArray(elems) => {
                check_array_subscript_set(elems, key, ctx.state.policy.array_base, popts)
            }
            Value::SparseArray(map) => {
                if matches!(key, b"@" | b"*") {
                    return !map.is_empty();
                }
                let map_clone = map.clone();
                let idx = if ctx.state.policy.dialect == DialectId::Bash {
                    coerce_scalar_to_arith(ctx, key, 0)
                        .ok()
                        .map(|av| av.to_int())
                } else {
                    std::str::from_utf8(key)
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                };
                idx.and_then(|i| resolve_sparse_index(i, &map_clone, ctx.state.policy.array_base))
                    .is_some_and(|k| map_clone.contains_key(&k))
            }
            // Zsh: `[[ -v scalar[idx] ]]` is always false for scalars/numbers.
            Value::Scalar(_) | Value::Integer(_) | Value::Float(_) => false,
        };
    }

    if let Some(sym) = ctx.state.interner.lookup(raw)
        && let Ok(Some((target_sym, sub))) = ctx
            .state
            .scopes
            .resolve_nameref_subscript(sym, ctx.state.policy.scope_mode)
        && let Some(target_name) = ctx.state.interner.try_resolve(target_sym)
    {
        let mut combined = Vec::with_capacity(target_name.len() + sub.len() + 2);
        combined.extend_from_slice(target_name);
        combined.push(b'[');
        combined.extend_from_slice(sub.as_bytes());
        combined.push(b']');
        return check_var_set(ctx, &combined);
    }

    if raw == b"0" {
        return true;
    }
    if raw.iter().all(u8::is_ascii_digit) {
        return std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|n| n >= 1 && n <= ctx.state.scopes.positional_params().len());
    }
    eval_lazy_exists(ctx, raw, None)
}

fn split_sub_flags(key: &[u8]) -> Option<(&[u8], &[u8])> {
    if !key.starts_with(b"(") {
        return None;
    }
    let end = key[1..].iter().position(|&b| b == b')')? + 1;
    Some((&key[1..end], &key[end + 1..]))
}

fn check_array_subscript_set(
    elems: &[SmallBytes],
    key: &[u8],
    base: ArrayBase,
    popts: PatternOpts,
) -> bool {
    if let Some((flags, pat_body)) = split_sub_flags(key)
        && flags.iter().any(|f| matches!(f, b'i' | b'I' | b'r' | b'R'))
    {
        if flags.contains(&b'e') {
            return elems.iter().any(|e| e.as_bytes() == pat_body);
        }
        let pat = compile_pattern_bytes(pat_body, popts);
        return elems.iter().any(|e| pat.is_match(e.as_bytes()));
    }
    if let Some(comma) = key.iter().position(|&b| b == b',') {
        let Ok(lo) = std::str::from_utf8(&key[..comma])
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or(())
        else {
            return false;
        };
        let Ok(hi) = std::str::from_utf8(&key[comma + 1..])
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or(())
        else {
            return false;
        };
        let len = elems.len() as i64;
        if len == 0 {
            return false;
        }
        let norm = |idx: i64| -> Option<i64> {
            let z = if idx < 0 {
                len + idx
            } else if base == ArrayBase::OneBased {
                idx - 1
            } else {
                idx
            };
            (0..len).contains(&z).then_some(z)
        };
        return match (norm(lo), norm(hi)) {
            (Some(a), Some(b)) => a <= b,
            _ => false,
        };
    }
    let Ok(idx) = std::str::from_utf8(key)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .ok_or(())
    else {
        return false;
    };
    let len = elems.len() as i64;
    let z = if idx < 0 {
        len + idx
    } else if base == ArrayBase::OneBased {
        if idx == 0 {
            return false;
        }
        idx - 1
    } else {
        idx
    };
    z >= 0 && z < len
}

pub(super) fn pcre_cond_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Result<bool, VmError> {
    infix_cond_enabled(ctx, b"zsh/pcre", b"pcre-match")
}

pub(super) fn example_infix_ex_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Result<bool, VmError> {
    infix_cond_enabled(ctx, b"zsh/example", b"ex")
}

fn infix_cond_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    module: &[u8],
    cond_name: &[u8],
) -> Result<bool, VmError> {
    if !ctx.state.modules.is_loaded(module) {
        match crate::vm::mod_autoload::try_autoload_module_feature(
            ctx,
            osh_state::zsh_ext::ModuleFeatureKind::InfixCond,
            cond_name,
        )? {
            crate::vm::mod_autoload::ModAutoloadOutcome::Loaded => {}
            crate::vm::mod_autoload::ModAutoloadOutcome::Failed => {
                return Err(VmError::Control(crate::error::ControlFlow::Return(
                    osh_core::ExitStatus(2),
                )));
            }
            crate::vm::mod_autoload::ModAutoloadOutcome::NotRegistered => return Ok(false),
        }
    }
    Ok(ctx
        .state
        .modules
        .features
        .enabled_features(module)
        .is_none_or(|feats| {
            feats.iter().any(|f| {
                f.kind == osh_state::zsh_ext::ModuleFeatureKind::InfixCond
                    && f.name.as_bytes() == cond_name
            })
        }))
}
