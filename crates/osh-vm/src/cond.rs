//! Full `[[ ... ]]` conditional expression evaluator.

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::{AssignScope, CondExpr, CondId, HirUnit, WordId};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::Value;
use osh_sys::{FileMeta, OsWorld};
use regex::bytes::RegexBuilder;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::{expand_word_pattern, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates a `[[ ... ]]` [`CondExpr`] node in `unit`.
///
/// # Errors
///
/// Returns [`VmError`] if a referenced HIR handle is invalid, regex compilation fails,
/// or an expansion fails.
pub fn eval_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: CondId,
) -> Result<bool, VmError> {
    let expr = unit
        .cond(id)
        .ok_or_else(|| VmError::Runtime(format!("invalid cond handle {id}")))?
        .0
        .clone();

    match expr {
        CondExpr::WordNonEmpty(word_id) => {
            let s = expand_word_scalar(ctx, unit, word_id)?;
            Ok(!s.is_empty())
        }
        CondExpr::Not(inner) => Ok(!eval_cond(ctx, unit, inner)?),
        CondExpr::And(lhs, rhs) => {
            if !eval_cond(ctx, unit, lhs)? {
                return Ok(false);
            }
            eval_cond(ctx, unit, rhs)
        }
        CondExpr::Or(lhs, rhs) => {
            if eval_cond(ctx, unit, lhs)? {
                return Ok(true);
            }
            eval_cond(ctx, unit, rhs)
        }
        CondExpr::Unary { op, arg } => eval_unary_cond(ctx, unit, op.as_bytes(), arg),
        CondExpr::Binary { op, lhs, rhs } => eval_binary_cond(ctx, unit, op.as_bytes(), lhs, rhs),
    }
}

fn eval_unary_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: &[u8],
    arg_id: WordId,
) -> Result<bool, VmError> {
    let arg = expand_word_scalar(ctx, unit, arg_id)?;
    let raw = arg.as_bytes();
    match op {
        b"-z" => Ok(raw.is_empty()),
        b"-n" => Ok(!raw.is_empty()),
        b"-v" => Ok(check_var_set(ctx, raw)),
        b"-o" => Ok(std::str::from_utf8(raw)
            .ok()
            .and_then(|name| ctx.state.get_zsh_option(name))
            .unwrap_or(false)),
        b"-e" | b"-a" => Ok(stat_path(ctx.world, raw, true).is_some()),
        b"-f" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| m.is_file)),
        b"-d" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| m.is_dir)),
        b"-L" | b"-h" => Ok(stat_path(ctx.world, raw, false).is_some_and(|m| m.is_symlink)),
        b"-s" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| m.size > 0)),
        b"-r" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o444) != 0)),
        b"-w" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o222) != 0)),
        b"-x" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o111) != 0)),
        b"-u" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o4000) != 0)),
        b"-g" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o2000) != 0)),
        b"-k" => Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o1000) != 0)),
        b"-b" => {
            Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o060_000))
        }
        b"-c" => {
            Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o020_000))
        }
        b"-p" => {
            Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o010_000))
        }
        b"-S" => {
            Ok(stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o140_000))
        }
        b"-O" | b"-G" => Ok(stat_path(ctx.world, raw, true).is_some()),
        b"-t" => {
            // Check whether numeric FD is open (non-error dup/stat proxy not available on OsWorld;
            // non-negative small fd check via dup_high_cloexec + close_fd).
            let Ok(fd_num) = std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .ok_or(())
            else {
                return Ok(false);
            };
            let Ok(fd) = osh_core::Fd::new(fd_num) else {
                return Ok(false);
            };
            let Ok(min_fd) = osh_core::Fd::new(10) else {
                return Ok(false);
            };
            if let Ok(duped) = ctx.world.dup_high_cloexec(fd, min_fd) {
                let _ = ctx.world.close_fd(duped);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        other => Err(VmError::Runtime(format!(
            "unknown unary conditional operator: {}",
            String::from_utf8_lossy(other)
        ))),
    }
}

fn eval_binary_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: &[u8],
    lhs_id: WordId,
    rhs_id: WordId,
) -> Result<bool, VmError> {
    let lhs = expand_word_scalar(ctx, unit, lhs_id)?;
    match op {
        b"==" | b"=" | b"!=" => {
            let pat_bytes = expand_word_pattern(ctx, unit, rhs_id)?;
            let opts = PatternOpts {
                extended_glob: ctx.state.syntax.extended_glob,
                ksh_glob: ctx.state.syntax.ksh_glob,
                nocase: ctx.state.policy.glob_nocase,
            };
            let pat = compile_pattern_bytes(pat_bytes.as_bytes(), opts);
            let matched = pat.is_match(lhs.as_bytes());
            Ok(if op == b"!=" { !matched } else { matched })
        }
        b"=~" => {
            let regex_word = expand_word_scalar(ctx, unit, rhs_id)?;
            eval_regex_match(ctx, lhs.as_bytes(), regex_word.as_bytes())
        }
        b"<" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            Ok(lhs.as_bytes() < rhs.as_bytes())
        }
        b">" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            Ok(lhs.as_bytes() > rhs.as_bytes())
        }
        b"-eq" | b"-ne" | b"-lt" | b"-le" | b"-gt" | b"-ge" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            let a = coerce_scalar_to_arith(ctx, lhs.as_bytes(), 0)?;
            let b = coerce_scalar_to_arith(ctx, rhs.as_bytes(), 0)?;
            let cmp = if matches!(a, crate::arith::ArithVal::Float(_))
                || matches!(b, crate::arith::ArithVal::Float(_))
            {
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
            };
            Ok(cmp)
        }
        b"-ef" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(match (m1, m2) {
                (Some(a), Some(b)) => {
                    lhs.as_bytes() == rhs.as_bytes()
                        || (a.size == b.size
                            && a.mode == b.mode
                            && a.is_file == b.is_file
                            && a.is_dir == b.is_dir
                            && normalize_rel(ctx.world, lhs.as_bytes())
                                == normalize_rel(ctx.world, rhs.as_bytes()))
                }
                _ => false,
            })
        }
        b"-nt" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(m1.is_some() && m2.is_none())
        }
        b"-ot" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(m1.is_none() && m2.is_some())
        }
        other => Err(VmError::Runtime(format!(
            "unknown binary conditional operator: {}",
            String::from_utf8_lossy(other)
        ))),
    }
}

fn eval_regex_match<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    haystack: &[u8],
    pattern: &[u8],
) -> Result<bool, VmError> {
    let pat_str = std::str::from_utf8(pattern)
        .map_err(|_| VmError::Runtime("invalid UTF-8 in =~ regular expression".to_owned()))?;
    let regex = RegexBuilder::new(pat_str)
        .case_insensitive(ctx.state.policy.glob_nocase)
        .build()
        .map_err(|err| VmError::Runtime(format!("invalid regex `{pat_str}`: {err}")))?;

    let Some(caps) = regex.captures(haystack) else {
        return Ok(false);
    };

    let whole = caps.get(0).expect("capture group 0 always exists");
    let matched_bytes = SmallBytes::from_slice(whole.as_bytes());

    let mut zsh_match: Vec<SmallBytes> = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut bash_rematch: Vec<SmallBytes> = Vec::with_capacity(caps.len());
    bash_rematch.push(matched_bytes.clone());
    for idx in 1..caps.len() {
        let val = caps
            .get(idx)
            .map_or_else(SmallBytes::empty, |m| SmallBytes::from_slice(m.as_bytes()));
        zsh_match.push(val.clone());
        bash_rematch.push(val);
    }

    let policy = ctx.state.policy.clone();
    let sym_match_upper = ctx.state.intern_str("MATCH");
    let sym_match_lower = ctx.state.intern_str("match");
    let sym_bash_rematch = ctx.state.intern_str("BASH_REMATCH");
    let sym_mbegin = ctx.state.intern_str("MBEGIN");
    let sym_mend = ctx.state.intern_str("MEND");

    ctx.state.scopes.set_var(
        sym_match_upper,
        Value::Scalar(matched_bytes),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_match_lower,
        Value::DenseArray(zsh_match),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_bash_rematch,
        Value::DenseArray(bash_rematch),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mbegin,
        Value::Integer((whole.start() + 1) as i64),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mend,
        Value::Integer(whole.end() as i64),
        AssignScope::Default,
        &policy,
    )?;

    Ok(true)
}

fn check_var_set<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>, raw: &[u8]) -> bool {
    if let Some(open) = raw.iter().position(|&b| b == b'[')
        && raw.ends_with(b"]")
    {
        let name = &raw[..open];
        let key = &raw[open + 1..raw.len() - 1];
        let Some(sym) = ctx.state.interner.lookup(name) else {
            return false;
        };
        let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) else {
            return false;
        };
        let Some(ref val) = slot.value else {
            return false;
        };
        return match val {
            Value::AssocArray(_) => val.get_assoc(key).is_some(),
            _ => std::str::from_utf8(key)
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .is_some_and(|idx| val.get_indexed(idx, ctx.state.policy.array_base).is_some()),
        };
    }

    let Some(sym) = ctx.state.interner.lookup(raw) else {
        return false;
    };
    ctx.state
        .scopes
        .get(sym, ctx.state.policy.scope_mode)
        .is_some_and(|slot| slot.value.is_some())
}

fn stat_path<W: OsWorld>(world: &W, raw: &[u8], follow: bool) -> Option<FileMeta> {
    let nfb = NulFreeBytes::new(raw).ok()?;
    if follow {
        world.stat(&nfb).ok()
    } else {
        world.lstat(&nfb).ok()
    }
}

fn normalize_rel<W: OsWorld>(world: &W, raw: &[u8]) -> Vec<u8> {
    if raw.starts_with(b"/") {
        return raw.to_vec();
    }
    let cwd = world
        .getcwd()
        .map(|c| c.as_bytes().to_vec())
        .unwrap_or_else(|_| b"/".to_vec());
    let mut out = cwd;
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(raw);
    out
}
