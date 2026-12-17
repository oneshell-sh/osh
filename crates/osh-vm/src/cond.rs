//! Full `[[ ... ]]` conditional expression evaluator.

use osh_core::{ArrayBase, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignTarget, CondExpr, CondId, FlowControl, HirUnit, ListOp,
    RedirKind, Stmt, StmtId, WordId,
};
use osh_pattern::{PatternEnv, PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::{FileMeta, OsWorld};

use crate::arith::{coerce_scalar_to_arith, pure_builtin_head, static_literal_bytes};
use crate::cond_regex::{eval_regex_match, try_match_glob_backrefs};
use crate::error::VmError;
use crate::expand::param::eval_lazy_exists;
use crate::expand::{expand_word_fields, expand_word_pattern, expand_word_scalar};
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// 3-state outcome of a `[[ ... ]]` conditional node (Zsh returns status 3 on `-o invalidopt`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum CondOutcome {
    True,
    False,
    InvalidOption,
}

/// Evaluates a `[[ ... ]]` [`CondExpr`] node and returns the Zsh exit status (`0`, `1`, or `3`).
pub(crate) fn eval_cond_status<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: CondId,
) -> Result<ExitStatus, VmError> {
    Ok(match eval_cond_outcome(ctx, unit, id)? {
        CondOutcome::True => ExitStatus::SUCCESS,
        CondOutcome::False => ExitStatus::FAILURE,
        CondOutcome::InvalidOption => ExitStatus(3),
    })
}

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
    Ok(matches!(
        eval_cond_outcome(ctx, unit, id)?,
        CondOutcome::True
    ))
}

fn eval_cond_outcome<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: CondId,
) -> Result<CondOutcome, VmError> {
    let (expr, _) = unit
        .cond(id)
        .ok_or_else(|| VmError::Runtime(format!("invalid cond handle {id}")))?;

    match expr {
        CondExpr::WordNonEmpty(word_id) => {
            let s = expand_word_scalar(ctx, unit, *word_id)?;
            Ok(if s.is_empty() {
                CondOutcome::False
            } else {
                CondOutcome::True
            })
        }
        CondExpr::Not(inner) => Ok(match eval_cond_outcome(ctx, unit, *inner)? {
            CondOutcome::True => CondOutcome::False,
            CondOutcome::False => CondOutcome::True,
            CondOutcome::InvalidOption => CondOutcome::InvalidOption,
        }),
        CondExpr::And(lhs, rhs) => match eval_cond_outcome(ctx, unit, *lhs)? {
            CondOutcome::True => eval_cond_outcome(ctx, unit, *rhs),
            other => Ok(other),
        },
        CondExpr::Or(lhs, rhs) => match eval_cond_outcome(ctx, unit, *lhs)? {
            CondOutcome::True => Ok(CondOutcome::True),
            CondOutcome::False | CondOutcome::InvalidOption => eval_cond_outcome(ctx, unit, *rhs),
        },
        CondExpr::Unary { op, arg } => eval_unary_cond(ctx, unit, op.as_bytes(), *arg),
        CondExpr::Binary { op, lhs, rhs } => {
            Ok(if eval_binary_cond(ctx, unit, op.as_bytes(), *lhs, *rhs)? {
                CondOutcome::True
            } else {
                CondOutcome::False
            })
        }
    }
}

/// Returns `true` when `[[ ... ]]` conditional `id` uses only pure words and side-effect-free ops.
pub(crate) fn cond_is_pure(unit: &HirUnit, id: CondId) -> bool {
    cond_is_pure_rec(unit, id, 0)
}

fn cond_is_pure_rec(unit: &HirUnit, id: CondId, depth: u8) -> bool {
    if depth > 32 {
        return false;
    }
    let Some((expr, _)) = unit.cond(id) else {
        return false;
    };
    let pure_w = |w| crate::vm::word_is_pure_no_side_effect(unit, w);
    match expr {
        CondExpr::WordNonEmpty(w) => pure_w(*w),
        CondExpr::Not(inner) => cond_is_pure_rec(unit, *inner, depth + 1),
        CondExpr::And(a, b) | CondExpr::Or(a, b) => {
            cond_is_pure_rec(unit, *a, depth + 1) && cond_is_pure_rec(unit, *b, depth + 1)
        }
        CondExpr::Unary { op, arg } => {
            matches!(
                op.as_bytes(),
                b"-z"
                    | b"-n"
                    | b"-v"
                    | b"-o"
                    | b"-e"
                    | b"-a"
                    | b"-f"
                    | b"-d"
                    | b"-L"
                    | b"-h"
                    | b"-s"
                    | b"-r"
                    | b"-w"
                    | b"-x"
                    | b"-u"
                    | b"-g"
                    | b"-k"
                    | b"-b"
                    | b"-c"
                    | b"-p"
                    | b"-S"
                    | b"-O"
                    | b"-G"
                    | b"-t"
            ) && pure_w(*arg)
        }
        CondExpr::Binary { op, lhs, rhs } => {
            matches!(
                op.as_bytes(),
                b"=="
                    | b"="
                    | b"!="
                    | b"=~"
                    | b"<"
                    | b">"
                    | b"-eq"
                    | b"-ne"
                    | b"-lt"
                    | b"-le"
                    | b"-gt"
                    | b"-ge"
                    | b"-ef"
                    | b"-nt"
                    | b"-ot"
            ) && pure_w(*lhs)
                && pure_w(*rhs)
        }
    }
}

/// Conservative static purity predicate for zero-fork in-process subshell execution.
pub(crate) fn is_inproc_pure_subshell(
    unit: &HirUnit,
    stmt_id: StmtId,
    state: &ShellState,
    depth: u8,
) -> bool {
    if depth > 32 {
        return false;
    }
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return false;
    };
    let pure_w = |w| crate::vm::word_is_pure_no_side_effect(unit, w);
    match stmt {
        Stmt::Empty => true,
        Stmt::Simple(sc) => {
            let assigns_ok = sc.assigns.iter().all(|a| {
                matches!(a.target, AssignTarget::Var(_))
                    && match &a.rhs {
                        AssignRhs::Scalar(w) => pure_w(*w),
                        AssignRhs::Array(items) => items.iter().all(|it| match it {
                            ArrayInitItem::Value(w) => pure_w(*w),
                            ArrayInitItem::Keyed { key, value, .. } => {
                                pure_w(*key) && pure_w(*value)
                            }
                        }),
                    }
            });
            let redirs_ok = sc.redirs.is_empty()
                || ((sc.redirs.len() == 1 || !state.policy.multios)
                    && sc.redirs.iter().all(|&rid| {
                        unit.redir(rid).is_some_and(|(r, _)| match &r.kind {
                            RedirKind::Close => true,
                            RedirKind::File { target, .. }
                            | RedirKind::Dup {
                                target,
                                move_fd: false,
                            } => pure_w(*target),
                            _ => false,
                        })
                    }));
            if !redirs_ok || !assigns_ok {
                return false;
            }
            if sc.args.is_empty() {
                return true;
            }
            if !sc.args.iter().all(|&w| pure_w(w)) {
                return false;
            }
            let Some((cmd, idx, _)) = pure_builtin_head(unit, &sc.args, state) else {
                return false;
            };
            matches!(
                cmd,
                b":" | b"true"
                    | b"false"
                    | b"type"
                    | b"whence"
                    | b"which"
                    | b"test"
                    | b"["
                    | b"setopt"
                    | b"unsetopt"
                    | b"typeset"
                    | b"local"
                    | b"export"
                    | b"unset"
                    | b"set"
                    | b"shift"
            ) || (cmd == b"let" && state.math_funcs.is_empty())
                || (cmd == b"command"
                    && sc
                        .args
                        .get(idx + 1)
                        .and_then(|&w| static_literal_bytes(unit, w))
                        .is_some_and(|f| matches!(f, b"-v" | b"-V")))
        }
        Stmt::ArithCmd { expr, redirs } => {
            redirs.is_empty()
                && state.math_funcs.is_empty()
                && crate::arith::arith_is_pure(unit, *expr)
        }
        Stmt::CondCmd { expr, redirs } => redirs.is_empty() && cond_is_pure(unit, *expr),
        Stmt::Flow(
            FlowControl::Exit(w)
            | FlowControl::Return(w)
            | FlowControl::Break(w)
            | FlowControl::Continue(w),
        ) => w.is_none_or(pure_w),
        Stmt::List { first, op, second } => {
            matches!(op, ListOp::Seq | ListOp::And | ListOp::Or)
                && is_inproc_pure_subshell(unit, *first, state, depth + 1)
                && is_inproc_pure_subshell(unit, *second, state, depth + 1)
        }
        Stmt::Pipeline {
            stages,
            timed: false,
            ..
        } => stages.len() == 1 && is_inproc_pure_subshell(unit, stages[0], state, depth + 1),
        Stmt::Block { body, redirs, .. } | Stmt::Subshell { body, redirs, .. } => {
            redirs.is_empty() && is_inproc_pure_subshell(unit, *body, state, depth + 1)
        }
        Stmt::If {
            branches,
            else_body,
            redirs,
        } => {
            redirs.is_empty()
                && branches.iter().all(|&(cond, body)| {
                    is_inproc_pure_subshell(unit, cond, state, depth + 1)
                        && is_inproc_pure_subshell(unit, body, state, depth + 1)
                })
                && else_body.is_none_or(|eb| is_inproc_pure_subshell(unit, eb, state, depth + 1))
        }
        _ => false,
    }
}

fn expand_cond_word_maybe_glob<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let has_forced_qual = ctx.state.syntax.extended_glob
        && unit.word(word_id).is_some_and(|(w, _)| {
            w.parts.iter().any(|p| match p {
                osh_hir::WordPart::Literal { bytes, quoted } => {
                    !*quoted && bytes.as_bytes().windows(3).any(|win| win == b"(#q")
                }
                osh_hir::WordPart::Glob(osh_hir::GlobPart::ZshQualifiers(_)) => true,
                _ => false,
            })
        });
    if has_forced_qual {
        let fields = expand_word_fields(ctx, unit, word_id)?;
        return Ok(SmallBytes::from(
            fields
                .iter()
                .map(SmallBytes::as_bytes)
                .collect::<Vec<_>>()
                .join(&b' '),
        ));
    }
    expand_word_scalar(ctx, unit, word_id)
}

fn eval_unary_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: &[u8],
    arg_id: WordId,
) -> Result<CondOutcome, VmError> {
    let arg = expand_cond_word_maybe_glob(ctx, unit, arg_id)?;
    let raw = arg.as_bytes();
    if op == b"-o" {
        let opt_val = std::str::from_utf8(raw)
            .ok()
            .and_then(|name| ctx.state.get_zsh_option(name));
        return match opt_val {
            Some(true) => Ok(CondOutcome::True),
            Some(false) => Ok(CondOutcome::False),
            None => {
                if ctx.state.get_zsh_option("posixbuiltins").unwrap_or(false) {
                    Ok(CondOutcome::False)
                } else {
                    let msg = format!("osh: no such option: {}\n", String::from_utf8_lossy(raw));
                    let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                    Ok(CondOutcome::InvalidOption)
                }
            }
        };
    }
    let matched = match op {
        b"-z" => raw.is_empty(),
        b"-n" => !raw.is_empty(),
        b"-v" => check_var_set(ctx, raw),
        b"-e" | b"-a" => stat_path(ctx.world, raw, true).is_some(),
        b"-f" => stat_path(ctx.world, raw, true).is_some_and(|m| m.is_file),
        b"-d" => stat_path(ctx.world, raw, true).is_some_and(|m| m.is_dir),
        b"-L" | b"-h" => stat_path(ctx.world, raw, false).is_some_and(|m| m.is_symlink),
        b"-s" => stat_path(ctx.world, raw, true).is_some_and(|m| m.size > 0),
        b"-r" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o444) != 0),
        b"-w" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o222) != 0),
        b"-x" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o111) != 0),
        b"-u" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o4000) != 0),
        b"-g" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o2000) != 0),
        b"-k" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o1000) != 0),
        b"-b" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o060_000),
        b"-c" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o020_000),
        b"-p" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o010_000),
        b"-S" => stat_path(ctx.world, raw, true).is_some_and(|m| (m.mode & 0o170_000) == 0o140_000),
        b"-O" => stat_path(ctx.world, raw, true).is_some_and(|m| m.uid == ctx.world.euid()),
        b"-G" => stat_path(ctx.world, raw, true).is_some_and(|m| m.gid == ctx.world.egid()),
        b"-t" => {
            let Ok(fd_num) = std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .ok_or(())
            else {
                return Ok(CondOutcome::False);
            };
            let Ok(fd) = Fd::new(fd_num) else {
                return Ok(CondOutcome::False);
            };
            ctx.world.isatty(fd)
        }
        other => {
            if let Some(cname) = other.strip_prefix(b"-")
                && crate::vm::mod_autoload::try_autoload_module_feature(
                    ctx,
                    osh_state::zsh_ext::ModuleFeatureKind::Condition,
                    cname,
                )? == crate::vm::mod_autoload::ModAutoloadOutcome::Failed
            {
                return Err(VmError::Exit(osh_core::ExitStatus(2)));
            }
            let msg = format!(
                "osh: unknown condition: {}\n",
                String::from_utf8_lossy(other)
            );
            let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
            return Err(VmError::Exit(osh_core::ExitStatus(2)));
        }
    };
    Ok(if matched {
        CondOutcome::True
    } else {
        CondOutcome::False
    })
}

fn eval_binary_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: &[u8],
    lhs_id: WordId,
    rhs_id: WordId,
) -> Result<bool, VmError> {
    let lhs = expand_cond_word_maybe_glob(ctx, unit, lhs_id)?;
    match op {
        b"==" | b"=" | b"!=" => {
            let pat_bytes = expand_word_pattern(ctx, unit, rhs_id)?;
            let pb = pat_bytes.as_bytes();
            let nocase = ctx.state.policy.glob_nocase || ctx.state.bash_nocasematch();
            if !nocase
                && !pb.iter().any(|&c| {
                    matches!(
                        c,
                        b'*' | b'?' | b'[' | b'\\' | b'(' | b'~' | b'^' | b'#' | b'<' | b'|'
                    )
                })
            {
                let matched = lhs.as_bytes() == pb;
                return Ok(if op == b"!=" { !matched } else { matched });
            }
            if ctx.state.syntax.extended_glob
                && pb.windows(4).any(|w| w == b"(#b)")
                && let Some(matched) = try_match_glob_backrefs(ctx, lhs.as_bytes(), pb)?
            {
                return Ok(if op == b"!=" { !matched } else { matched });
            }
            let opts = PatternOpts {
                extended_glob: ctx.state.syntax.extended_glob,
                ksh_glob: ctx.state.syntax.ksh_glob,
                nocase,
            };
            let disabled_mask = if ctx.state.disabled_patterns.is_empty() {
                0
            } else {
                osh_pattern::pattern_disable::mask_from_bytes(
                    ctx.state.disabled_patterns.iter().map(SmallBytes::as_bytes),
                )
            };
            let flags = osh_pattern::PatternCompileFlags {
                sh_glob: ctx.state.syntax.sh_glob,
                disabled_mask,
            };
            let needs_char_class_env = pb.windows(2).any(|w| w == b"[:");
            let env_ifs = needs_char_class_env
                .then(|| {
                    ctx.state
                        .interner
                        .lookup(b"IFS")
                        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
                        .and_then(|slot| slot.value.as_ref())
                        .map(|v| v.to_scalar_bytes(b' '))
                })
                .flatten();
            let env_wc = needs_char_class_env
                .then(|| {
                    ctx.state
                        .interner
                        .lookup(b"WORDCHARS")
                        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
                        .and_then(|slot| slot.value.as_ref())
                        .map(|v| v.to_scalar_bytes(b' '))
                })
                .flatten();
            let def = PatternEnv::default();
            let penv = PatternEnv {
                ifs: env_ifs.as_ref().map_or(def.ifs, SmallBytes::as_bytes),
                wordchars: env_wc.as_ref().map_or(def.wordchars, SmallBytes::as_bytes),
            };
            let pat = osh_pattern::compile_pattern_bytes_full(pb, opts, penv, flags);
            let matched = pat.is_match(lhs.as_bytes());
            Ok(if op == b"!=" { !matched } else { matched })
        }
        b"=~" => {
            let regex_word = if ctx.state.policy.dialect == osh_core::DialectId::Bash {
                crate::cond_regex::expand_bash_regex_word(ctx, unit, rhs_id)?
            } else {
                expand_word_scalar(ctx, unit, rhs_id)?
            };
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
            let rhs = expand_cond_word_maybe_glob(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(match (m1, m2) {
                (Some(a), Some(b)) => a.dev == b.dev && a.ino == b.ino,
                _ => false,
            })
        }
        b"-nt" => {
            let rhs = expand_cond_word_maybe_glob(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(match (m1, m2) {
                (Some(a), Some(b)) => (a.mtime_sec, a.mtime_nsec) > (b.mtime_sec, b.mtime_nsec),
                (Some(_), None) => true,
                _ => false,
            })
        }
        b"-ot" => {
            let rhs = expand_cond_word_maybe_glob(ctx, unit, rhs_id)?;
            let m1 = stat_path(ctx.world, lhs.as_bytes(), true);
            let m2 = stat_path(ctx.world, rhs.as_bytes(), true);
            Ok(match (m1, m2) {
                (Some(a), Some(b)) => (a.mtime_sec, a.mtime_nsec) < (b.mtime_sec, b.mtime_nsec),
                (None, Some(_)) => true,
                _ => false,
            })
        }
        other => {
            if let Some(cname) = other.strip_prefix(b"-")
                && crate::vm::mod_autoload::try_autoload_module_feature(
                    ctx,
                    osh_state::zsh_ext::ModuleFeatureKind::InfixCond,
                    cname,
                )? == crate::vm::mod_autoload::ModAutoloadOutcome::Failed
            {
                return Err(VmError::Exit(osh_core::ExitStatus(2)));
            }
            let msg = format!(
                "osh: unknown condition: {}\n",
                String::from_utf8_lossy(other)
            );
            let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
            Err(VmError::Exit(osh_core::ExitStatus(2)))
        }
    }
}

fn check_var_set<W: OsWorld, B: BuiltinDispatcher<W>>(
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
            // Zsh: `[[ -v scalar[idx] ]]` is always false for scalars/numbers.
            Value::Scalar(_) | Value::Integer(_) | Value::Float(_) => false,
        };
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

fn stat_path<W: OsWorld>(world: &W, raw: &[u8], follow: bool) -> Option<FileMeta> {
    let nfb = NulFreeBytes::new(raw).ok()?;
    if follow {
        world.stat(&nfb).ok()
    } else {
        world.lstat(&nfb).ok()
    }
}
