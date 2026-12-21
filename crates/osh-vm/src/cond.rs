//! Full `[[ ... ]]` conditional expression evaluator.

mod helpers;
pub(crate) mod posix_ere;

use helpers::{
    cmp_arith_vals, eval_cond_v_with_bracket, example_infix_ex_enabled, expand_bash_cond_pattern,
    has_literal_cond_bracket, pcre_cond_enabled, try_eval_simple_cond_pattern,
};
use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignTarget, CondExpr, CondId, FlowControl, HirUnit, ListOp,
    RedirKind, Stmt, StmtId, TestBinaryOp, WordId,
};
use osh_pattern::{PatternEnv, PatternOpts};
use osh_state::ShellState;
use osh_state::{eval_file_binary, eval_file_unary, is_nameref};
use osh_sys::OsWorld;

use crate::arith::{coerce_scalar_to_arith, pure_builtin_head};
use crate::cond_regex::{eval_regex_match, try_match_glob_backrefs};
use crate::error::VmError;
use crate::expand::param::backref::has_backref_or_match_flag;
use crate::expand::{expand_word_fields, expand_word_pattern, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::{ExecCtx, xtrace};

/// 4-state outcome of a `[[ ... ]]` conditional node (Zsh returns 2 on bad pattern, 3 on `-o invalidopt`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum CondOutcome {
    True,
    False,
    BadPattern,
    InvalidOption,
}

/// Evaluates a `[[ ... ]]` [`CondExpr`] node and returns the Zsh exit status (`0`, `1`, `2`, or `3`).
pub(crate) fn eval_cond_status<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: CondId,
) -> Result<ExitStatus, VmError> {
    let outer = xtrace::begin_cond(ctx);
    let outcome = eval_cond_outcome(ctx, unit, id);
    xtrace::end_cond(ctx, outer);
    Ok(match outcome? {
        CondOutcome::True => ExitStatus::SUCCESS,
        CondOutcome::False => ExitStatus::FAILURE,
        CondOutcome::BadPattern => ExitStatus(2),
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
            xtrace::cond_term(ctx, None, b"-n", s.as_bytes());
            Ok(if s.is_empty() {
                CondOutcome::False
            } else {
                CondOutcome::True
            })
        }
        CondExpr::Not(inner) => {
            let mut negated = unit.cond(*inner);
            while let Some((CondExpr::Not(inner), _)) = negated {
                negated = unit.cond(*inner);
            }
            let is_term = matches!(
                negated,
                Some((CondExpr::Unary { .. } | CondExpr::Binary { .. }, _))
            );
            // Bash shows `!` with a term only.
            if is_term || ctx.state.core.options.dialect == DialectId::Zsh {
                xtrace::cond_operator(ctx, b"! ");
            }
            Ok(match eval_cond_outcome(ctx, unit, *inner)? {
                CondOutcome::True => CondOutcome::False,
                CondOutcome::False => CondOutcome::True,
                other => other,
            })
        }
        CondExpr::And(lhs, rhs) => match eval_cond_outcome(ctx, unit, *lhs)? {
            CondOutcome::True => {
                xtrace::cond_operator(ctx, b" && ");
                eval_cond_outcome(ctx, unit, *rhs)
            }
            other => Ok(other),
        },
        CondExpr::Or(lhs, rhs) => match eval_cond_outcome(ctx, unit, *lhs)? {
            CondOutcome::True => Ok(CondOutcome::True),
            CondOutcome::BadPattern => Ok(CondOutcome::BadPattern),
            CondOutcome::False | CondOutcome::InvalidOption => {
                xtrace::cond_operator(ctx, b" || ");
                eval_cond_outcome(ctx, unit, *rhs)
            }
        },
        CondExpr::Unary { op, arg } => eval_unary_cond(ctx, unit, op.as_bytes(), *arg),
        CondExpr::Binary { op, lhs, rhs } => eval_binary_cond(ctx, unit, op.as_bytes(), *lhs, *rhs),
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
                    | b"-R"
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
                    | b"-N"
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
                || ((sc.redirs.len() == 1 || !state.core.options.multios())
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
                return sc.redirs.is_empty()
                    || state.core.options.dialect != osh_core::DialectId::Zsh
                    || state.core.options.sh_nullcmd();
            }
            if !sc.args.iter().all(|&w| pure_w(w)) {
                return false;
            }
            let Some(head) = pure_builtin_head(unit, &sc.args, state) else {
                return false;
            };
            let cmd = head.name.as_bytes();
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
            ) || (cmd == b"let" && state.session.math_funcs.is_empty())
                || (cmd == b"command"
                    && head
                        .args
                        .first()
                        .is_some_and(|&w| unit.arg_is(w, b"-v") || unit.arg_is(w, b"-V")))
        }
        Stmt::ArithCmd { expr, redirs } => {
            redirs.is_empty()
                && state.session.math_funcs.is_empty()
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
            timed: None,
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
    let has_forced_qual = ctx.state.core.options.get(osh_core::OptId::ExtendedGlob)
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
    xtrace::cond_term(ctx, None, op, raw);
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
                    let msg = format!("no such option: {}", String::from_utf8_lossy(raw));
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    Ok(CondOutcome::InvalidOption)
                }
            }
        };
    }
    if op == b"-t" && ctx.state.core.options.cond_validates_fd_int() && !is_bash_int(raw) {
        let msg = format!("[[: {}: integer expected", String::from_utf8_lossy(raw));
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(CondOutcome::BadPattern);
    }
    if let [b'-', letter] = *op
        && let Some(matched) = eval_file_unary(letter, raw, ctx.state, ctx.world)
    {
        return Ok(if matched {
            CondOutcome::True
        } else {
            CondOutcome::False
        });
    }
    let matched = match op {
        b"-z" => raw.is_empty(),
        b"-n" => !raw.is_empty(),
        b"-v" => {
            if has_literal_cond_bracket(unit, arg_id) {
                eval_cond_v_with_bracket(ctx, raw)?
            } else {
                crate::expand::var_ref::is_set(ctx, raw)?
            }
        }
        b"-R" if ctx.state.core.options.cond_supports_nameref_test() => is_nameref(ctx.state, raw),
        other => {
            if let Some(cname) = other.strip_prefix(b"-") {
                let _ = crate::vm::mod_autoload::try_autoload_module_feature(
                    ctx,
                    osh_state::zsh_ext::ModuleFeatureKind::Condition,
                    cname,
                )?;
            }
            let msg = format!("unknown condition: {}", String::from_utf8_lossy(other));
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Err(VmError::Control(crate::error::ControlFlow::Return(
                osh_core::ExitStatus(2),
            )));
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
) -> Result<CondOutcome, VmError> {
    let to_outcome = |b: bool| {
        if b {
            CondOutcome::True
        } else {
            CondOutcome::False
        }
    };
    if ctx.state.core.options.dialect == DialectId::Bash
        && matches!(op, b"-eq" | b"-ne" | b"-lt" | b"-le" | b"-gt" | b"-ge")
    {
        let (lhs_text, lhs_res) = crate::arith::expand_arith_string(ctx, unit, lhs_id)?;
        let (rhs_text, rhs_res) = crate::arith::expand_arith_string(ctx, unit, rhs_id)?;
        xtrace::cond_term(ctx, Some(lhs_text.as_bytes()), op, rhs_text.as_bytes());
        let (a, b) = match lhs_res.and_then(|a| Ok((a, rhs_res?))) {
            Ok(operands) => operands,
            Err(err) => {
                crate::vm::diag::report_arith_error(ctx.state, ctx.world, "[[", err)?;
                return Ok(CondOutcome::False);
            }
        };
        return Ok(to_outcome(cmp_arith_vals(op, a, b)));
    }
    let lhs = expand_cond_word_maybe_glob(ctx, unit, lhs_id)?;
    match op {
        b"==" | b"=" | b"!=" => {
            if let Some(matched) = try_eval_simple_cond_pattern(ctx, unit, lhs.as_bytes(), rhs_id)?
            {
                return Ok(to_outcome(if op == b"!=" { !matched } else { matched }));
            }
            let pat_bytes = if ctx.state.core.options.bash_cond_pattern_escapes() {
                expand_bash_cond_pattern(ctx, unit, rhs_id)?
            } else {
                expand_word_pattern(ctx, unit, rhs_id)?
            };
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, pat_bytes.as_bytes());
            let pb = pat_bytes.as_bytes();
            let nocase = ctx.state.core.options.glob_nocase() || ctx.state.bash_nocasematch();
            if !nocase
                && !pb.iter().any(|&c| {
                    matches!(
                        c,
                        b'*' | b'?' | b'[' | b'\\' | b'(' | b'~' | b'^' | b'#' | b'<' | b'|'
                    )
                })
            {
                let matched = lhs.as_bytes() == pb;
                return Ok(to_outcome(if op == b"!=" { !matched } else { matched }));
            }
            if ctx.state.core.options.get(osh_core::OptId::ExtendedGlob)
                && !ctx
                    .state
                    .core
                    .disabled_patterns
                    .iter()
                    .any(|p| matches!(p.as_bytes(), b"(" | b"(#" | b"#"))
                && has_misplaced_count_flag(pb)
            {
                let msg = format!("bad pattern: {}", String::from_utf8_lossy(pb));
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                return Ok(CondOutcome::BadPattern);
            }
            if ctx.state.core.options.get(osh_core::OptId::ExtendedGlob)
                && has_backref_or_match_flag(pb).0
                && let Some(matched) = try_match_glob_backrefs(ctx, lhs.as_bytes(), pb)?
            {
                return Ok(to_outcome(if op == b"!=" { !matched } else { matched }));
            }
            let mut opts = PatternOpts::of(&ctx.state.syntax_view(), nocase);
            // `[[` of Bash has extended globs without `extglob` too.
            opts.ksh_glob |=
                ctx.state.core.options.cond_glob_mode() == osh_core::CondGlobMode::AlwaysKshGlob;
            let disabled_mask = if ctx.state.core.disabled_patterns.is_empty() {
                0
            } else {
                osh_pattern::pattern_disable::mask_from_bytes(
                    ctx.state
                        .core
                        .disabled_patterns
                        .iter()
                        .map(SmallBytes::as_bytes),
                )
            };
            let flags = osh_pattern::PatternCompileFlags {
                disabled_mask,
                ..osh_pattern::PatternCompileFlags::default()
            };
            let needs_char_class_env = pb.windows(2).any(|w| w == b"[:");
            let core = &ctx.state.core;
            let env_scalar = |name: &[u8]| {
                core.interner
                    .lookup(name)
                    .and_then(|s| core.scopes.get(s))
                    .and_then(|slot| slot.value.as_ref())
                    .map(|v| v.to_scalar_bytes(b' '))
            };
            let env_ifs = needs_char_class_env.then(|| env_scalar(b"IFS")).flatten();
            let env_wc = needs_char_class_env
                .then(|| env_scalar(b"WORDCHARS"))
                .flatten();
            let def = PatternEnv::default();
            let penv = PatternEnv {
                ifs: env_ifs.as_ref().map_or(def.ifs, SmallBytes::as_bytes),
                wordchars: env_wc.as_ref().map_or(def.wordchars, SmallBytes::as_bytes),
                posix_identifiers: ctx
                    .state
                    .core
                    .options
                    .get(osh_core::OptId::PosixIdentifiers),
            };
            let mb = crate::expand::locale::active_str_indexing(ctx).is_utf8();
            let pat =
                osh_pattern::compile_pattern_bytes_full(pb, opts, penv, flags).with_multibyte(mb);
            let matched = pat.is_match(lhs.as_bytes());
            Ok(to_outcome(if op == b"!=" { !matched } else { matched }))
        }
        b"=~" => {
            let regex_word = if ctx.state.core.options.bash_regex_word_quotes() {
                crate::cond_regex::expand_bash_regex_word(ctx, unit, rhs_id)?
            } else {
                expand_word_scalar(ctx, unit, rhs_id)?
            };
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, regex_word.as_bytes());
            match eval_regex_match(ctx, lhs.as_bytes(), regex_word.as_bytes()) {
                Ok(matched) => Ok(to_outcome(matched)),
                Err(VmError::Runtime(msg))
                    if ctx.state.core.options.cond_regex_error_is_bad_pattern() =>
                {
                    let formatted = format!("[[: {msg}");
                    crate::vm::diag::write_diag_stderr(
                        ctx.state,
                        ctx.world,
                        None,
                        formatted.as_bytes(),
                    );
                    Ok(CondOutcome::BadPattern)
                }
                Err(err) => Err(err),
            }
        }
        b"<" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            Ok(to_outcome(lhs.as_bytes() < rhs.as_bytes()))
        }
        b">" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            Ok(to_outcome(lhs.as_bytes() > rhs.as_bytes()))
        }
        b"-eq" | b"-ne" | b"-lt" | b"-le" | b"-gt" | b"-ge" => {
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            let operands = coerce_scalar_to_arith(ctx, lhs.as_bytes(), 0)
                .and_then(|a| Ok((a, coerce_scalar_to_arith(ctx, rhs.as_bytes(), 0)?)));
            let (a, b) = match operands {
                Ok(operands) => operands,
                Err(err) if ctx.state.core.options.cond_arith_error_is_fatal() => {
                    return Err(err);
                }
                Err(err) => {
                    crate::vm::diag::report_arith_error(ctx.state, ctx.world, "[[", err)?;
                    return Ok(CondOutcome::False);
                }
            };
            Ok(to_outcome(cmp_arith_vals(op, a, b)))
        }
        b"-ef" | b"-nt" | b"-ot" => {
            let rhs = expand_cond_word_maybe_glob(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            let op = match op {
                b"-ef" => TestBinaryOp::SameFile,
                b"-nt" => TestBinaryOp::Newer,
                _ => TestBinaryOp::Older,
            };
            let dialect = ctx.state.core.options.dialect;
            let matched = eval_file_binary(op, lhs.as_bytes(), rhs.as_bytes(), dialect, ctx.world);
            Ok(to_outcome(matched == Some(true)))
        }
        b"-ex" => {
            if !example_infix_ex_enabled(ctx)? {
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    b"unknown condition: -ex",
                );
                return Err(VmError::Control(crate::error::ControlFlow::Return(
                    osh_core::ExitStatus(2),
                )));
            }
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            let mut combined = Vec::with_capacity(lhs.len() + rhs.len());
            combined.extend_from_slice(lhs.as_bytes());
            combined.extend_from_slice(rhs.as_bytes());
            Ok(to_outcome(combined == b"example"))
        }
        b"-pcre-match" => {
            if !pcre_cond_enabled(ctx)? {
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    b"unknown condition: -pcre-match",
                );
                return Err(VmError::Control(crate::error::ControlFlow::Return(
                    osh_core::ExitStatus(2),
                )));
            }
            let rhs = expand_word_scalar(ctx, unit, rhs_id)?;
            xtrace::cond_term(ctx, Some(lhs.as_bytes()), op, rhs.as_bytes());
            let prev = ctx.state.core.options.get(osh_core::OptId::RematchPcre);
            ctx.state
                .core
                .options
                .set(osh_core::OptId::RematchPcre, true);
            let res = eval_regex_match(ctx, lhs.as_bytes(), rhs.as_bytes());
            ctx.state
                .core
                .options
                .set(osh_core::OptId::RematchPcre, prev);
            Ok(to_outcome(res?))
        }
        other => {
            if let Some(cname) = other.strip_prefix(b"-") {
                let _ = crate::vm::mod_autoload::try_autoload_module_feature(
                    ctx,
                    osh_state::zsh_ext::ModuleFeatureKind::InfixCond,
                    cname,
                )?;
            }
            let msg = format!("unknown condition: {}", String::from_utf8_lossy(other));
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            Err(VmError::Control(crate::error::ControlFlow::Return(
                osh_core::ExitStatus(2),
            )))
        }
    }
}

/// Returns `true` if `pat` contains an unescaped Zsh `(#c...)` repetition flag with no
/// immediately preceding repeatable atom.
fn has_misplaced_count_flag(pat: &[u8]) -> bool {
    let mut i = 0usize;
    let mut has_prev_atom = false;
    while i < pat.len() {
        match pat[i] {
            b'\\' => {
                i = (i + 2).min(pat.len());
                has_prev_atom = true;
            }
            b'[' => {
                i += 1;
                if i < pat.len() && matches!(pat[i], b'^' | b'!') {
                    i += 1;
                }
                if i < pat.len() && pat[i] == b']' {
                    i += 1;
                }
                while i < pat.len() && pat[i] != b']' {
                    if pat[i] == b'\\' {
                        i = (i + 2).min(pat.len());
                    } else if pat[i..].starts_with(b"[:")
                        && let Some(rel) = pat[i + 2..].windows(2).position(|w| w == b":]")
                    {
                        i += rel + 4;
                    } else {
                        i += 1;
                    }
                }
                if i < pat.len() {
                    i += 1;
                }
                has_prev_atom = true;
            }
            b'(' if i + 1 < pat.len() && pat[i + 1] == b'#' => {
                if let Some(rel_close) = pat[i + 2..].iter().position(|&b| b == b')') {
                    let body = &pat[i + 2..i + 2 + rel_close];
                    let is_count = body.contains(&b'c');
                    if is_count && !has_prev_atom {
                        return true;
                    }
                    has_prev_atom = false;
                    i += rel_close + 3;
                } else {
                    has_prev_atom = true;
                    i += 1;
                }
            }
            b'(' | b'|' | b'~' | b'^' => {
                has_prev_atom = false;
                i += 1;
            }
            _ => {
                has_prev_atom = true;
                i += 1;
            }
        }
    }
    false
}

fn is_bash_int(raw: &[u8]) -> bool {
    let trimmed = raw.trim_ascii();
    let digits = trimmed
        .strip_prefix(b"+")
        .or_else(|| trimmed.strip_prefix(b"-"))
        .unwrap_or(trimmed);
    !digits.is_empty()
        && digits.iter().all(u8::is_ascii_digit)
        && std::str::from_utf8(trimmed)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .is_some()
}
