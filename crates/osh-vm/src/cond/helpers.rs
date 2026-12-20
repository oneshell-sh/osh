//! Auxiliary helpers for `[[ ... ]]` conditional evaluation (`-R` and module conditions).

use osh_core::{DialectId, SmallBytes, is_valid_ident};
use osh_hir::{HirUnit, WordId, WordPart};
use osh_pattern::escape_pattern_bytes;
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{ArithVal, coerce_scalar_to_arith};
use crate::error::VmError;
use crate::expand::param::slice_ops::first_ifs_sep;
use crate::expand::{WordFragment, expand_part};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// `-R name`: whether `name` is a Bash nameref.
#[must_use]
pub fn is_nameref(state: &ShellState, raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Some(sym) = state.interner.lookup(raw) else {
        return false;
    };
    state
        .scopes
        .lookup_nameref_direct(sym, state.policy.scope_mode)
        .is_some()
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

pub(super) fn cmp_arith_vals(op: &[u8], a: ArithVal, b: ArithVal) -> bool {
    if matches!(a, ArithVal::Float(_)) || matches!(b, ArithVal::Float(_)) {
        let af = a.to_float();
        let bf = b.to_float();
        match op {
            b"-eq" => af == bf,
            b"-ne" => af != bf,
            b"-lt" => af < bf,
            b"-le" => af <= bf,
            b"-gt" => af > bf,
            b"-ge" => af >= bf,
            _ => unreachable!(),
        }
    } else {
        let ai = a.to_int();
        let bi = b.to_int();
        match op {
            b"-eq" => ai == bi,
            b"-ne" => ai != bi,
            b"-lt" => ai < bi,
            b"-le" => ai <= bi,
            b"-gt" => ai > bi,
            b"-ge" => ai >= bi,
            _ => unreachable!(),
        }
    }
}

pub(super) fn expand_bash_cond_pattern<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let (word, _) = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?;
    let mut fragments = Vec::with_capacity(word.parts.len());
    let mut qualifiers = Vec::new();
    for part in &word.parts {
        let frag = expand_part(ctx, unit, part, false, &mut qualifiers)?;
        fragments.push((part_uses_space_sep(unit, part), frag));
    }
    let ifs_sep = first_ifs_sep(ctx);
    let mut buf = Vec::new();
    for (use_space, frag) in &fragments {
        let sep = if *use_space { b" " } else { ifs_sep.as_bytes() };
        match frag {
            WordFragment::Single(segs) => {
                for s in segs {
                    if s.quoted {
                        escape_pattern_bytes(s.bytes.as_bytes(), &mut buf);
                    } else {
                        buf.extend_from_slice(s.bytes.as_bytes());
                    }
                }
            }
            WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
                for (i, segs) in items.iter().enumerate() {
                    if i > 0 {
                        buf.extend_from_slice(sep);
                    }
                    for s in segs {
                        if s.quoted {
                            escape_pattern_bytes(s.bytes.as_bytes(), &mut buf);
                        } else {
                            buf.extend_from_slice(s.bytes.as_bytes());
                        }
                    }
                }
            }
        }
    }
    Ok(SmallBytes::from(buf))
}

fn part_uses_space_sep(unit: &HirUnit, part: &WordPart) -> bool {
    match part {
        WordPart::Param(p) => crate::expand::param::keeps_elements_in_dquotes(unit, p),
        WordPart::DoubleQuoted(inner) => inner.iter().any(|sub| part_uses_space_sep(unit, sub)),
        _ => false,
    }
}

pub(super) fn has_literal_cond_bracket(unit: &HirUnit, word_id: WordId) -> bool {
    let raw = unit.written_text(word_id);
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
        } else if in_dq {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            } else if b == b'[' {
                return true;
            }
            i += 1;
        } else if b == b'\\' {
            i += 2;
        } else if b == b'$' && raw.get(i + 1) == Some(&b'\'') {
            i += 2;
            while i < raw.len() {
                if raw[i] == b'\\' {
                    i += 2;
                } else if raw[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if b == b'\'' {
            in_sq = true;
            i += 1;
        } else if b == b'"' {
            in_dq = true;
            i += 1;
        } else if b == b'[' {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

pub(super) fn eval_cond_v_with_bracket<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Result<bool, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return crate::expand::var_ref::is_set_cond(ctx, raw);
    }
    let Some(open) = raw.iter().position(|&b| b == b'[') else {
        return crate::expand::var_ref::is_set_cond(ctx, raw);
    };
    let name = &raw[..open];
    if !raw.ends_with(b"]") || !is_valid_ident(name) {
        return crate::expand::var_ref::is_set_cond(ctx, raw);
    }
    let is_assoc = if let Some(sym) = ctx.state.interner.lookup(name) {
        ctx.state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .is_some_and(|slot| {
                matches!(slot.value, Some(Value::AssocArray(_)))
                    || slot.flags.contains(VarFlags::ASSOC)
            })
    } else {
        false
    };
    if is_assoc {
        return crate::expand::var_ref::is_set_cond(ctx, raw);
    }
    let sub = &raw[open + 1..raw.len() - 1];
    if sub.is_empty() {
        return Ok(false);
    }
    if matches!(sub, b"@" | b"*") {
        return crate::expand::var_ref::is_set_cond(ctx, raw);
    }
    let idx = match coerce_scalar_to_arith(ctx, sub, 0) {
        Ok(val) => val.to_int(),
        Err(err) => {
            crate::vm::diag::report_arith_error(ctx.state, ctx.world, "", err)?;
            return Ok(false);
        }
    };
    let normalized = format!("{}[{idx}]", String::from_utf8_lossy(name));
    crate::expand::var_ref::is_set_cond(ctx, normalized.as_bytes())
}
