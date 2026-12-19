//! Call-site argument analysis and expansion guards for inlined shell function calls.
//!
//! An unquoted `$x` is dropped when empty, and is split and globbed under `sh_word_split` /
//! `glob_subst`, which would shift `$1`, `$2`, and `$#`. Integers always expand to one canonical
//! decimal field (given a default `IFS`); byte strings are checked natively before each call.

use osh_core::SmallBytes;
use osh_hir::{ParamTarget, WordId, WordPart, literal_text};
use osh_mir::{CmpOp, CompiledPattern, MirVal};
use osh_state::ShellState;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{is_plain_named_param, unwrap_single_part};
use crate::osr::func_plan::{FuncBytesOrigin, FuncIntOrigin, FuncPlan};
use crate::osr::inline_call::{bytes_expr_may_have_effect, int_expr_may_have_effect};
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::lower_stmt::MirLowerCtx;
use crate::osr::plan::{OsrBytesExpr, OsrInlineArg, OsrIntExpr};

/// Matches values holding any byte outside a set that never splits (default `IFS`) or globs.
const MAY_EXPAND_PATTERN: &[u8] = b"*[!A-Za-z0-9_./:,@%+-]*";

/// How a callee consumes positional parameter `$pos`.
struct ParamUse {
    int: bool,
    int_text: bool,
    bytes: bool,
    /// The callee reads some positional or `$#`, so dropping or splitting an argument matters.
    any_positional: bool,
}

impl ParamUse {
    fn of(plan: &FuncPlan, pos: u32) -> Self {
        let int_var = plan
            .int_vars
            .iter()
            .find(|v| v.origin == FuncIntOrigin::Positional(pos));
        Self {
            int: int_var.is_some(),
            int_text: int_var.is_some_and(|v| v.uses.str_entry),
            bytes: plan
                .bytes_vars
                .iter()
                .any(|v| v.origin == FuncBytesOrigin::Positional(pos)),
            any_positional: plan.max_pos_arg > 0
                || plan
                    .int_vars
                    .iter()
                    .any(|v| v.origin == FuncIntOrigin::ArgCount),
        }
    }
}

/// Analyzes the argument words of an inlined call to `plan`, in source order.
pub(super) fn analyze_call_args(
    analyzer: &mut Analyzer<'_>,
    plan: &FuncPlan,
    words: &[WordId],
) -> Option<Vec<OsrInlineArg>> {
    // A missing argument expands to empty text, which no integer can represent.
    if plan.int_vars.iter().any(|v| {
        v.uses.str_entry
            && matches!(v.origin, FuncIntOrigin::Positional(pos) if pos as usize > words.len())
    }) {
        return None;
    }
    let mut args = Vec::with_capacity(words.len());
    for (i, &wid) in words.iter().enumerate() {
        let param = ParamUse::of(plan, u32::try_from(i + 1).ok()?);
        args.push(analyze_call_arg(analyzer, wid, &param)?);
    }
    Some(args)
}

fn analyze_call_arg(
    analyzer: &mut Analyzer<'_>,
    wid: WordId,
    param: &ParamUse,
) -> Option<OsrInlineArg> {
    let unit = analyzer.unit;
    let parts = &unit.word(wid)?.0.parts;
    // An unquoted leading `=` expands to a command path in Zsh.
    if let Some(WordPart::Literal {
        bytes,
        quoted: false,
    }) = parts.first()
        && bytes.as_bytes().starts_with(b"=")
    {
        return None;
    }
    let unquoted = param.any_positional && is_unquoted_expansion(parts);
    if unquoted {
        analyzer.unquoted_args = Some(args_split(analyzer.state));
    }

    match (param.int, param.bytes) {
        (true, true) => {
            let int = analyzer.analyze_int_arg(wid, param.int_text || unquoted)?;
            let (bytes, _) = analyzer.analyze_bytes_arg(wid, false)?;
            if int_expr_may_have_effect(unit, &int) || bytes_expr_may_have_effect(unit, &bytes) {
                return None;
            }
            Some(OsrInlineArg::Both { bytes, int })
        }
        (true, false) => Some(OsrInlineArg::Int {
            expr: analyzer.analyze_int_arg(wid, param.int_text || unquoted)?,
            bind: true,
        }),
        (false, true) => {
            let (expr, guard) = analyzer.analyze_bytes_arg(wid, unquoted)?;
            Some(OsrInlineArg::Bytes {
                expr,
                bind: true,
                guard,
            })
        }
        (false, false) => {
            let (expr, guard) = analyzer.analyze_bytes_arg(wid, unquoted)?;
            Some(if guard || bytes_expr_may_have_effect(unit, &expr) {
                OsrInlineArg::Bytes {
                    expr,
                    bind: false,
                    guard,
                }
            } else {
                OsrInlineArg::PureUnused
            })
        }
    }
}

impl Analyzer<'_> {
    /// `exact` requires the argument text to be the canonical decimal form of the integer.
    pub(super) fn analyze_int_arg(&mut self, wid: WordId, exact: bool) -> Option<OsrIntExpr> {
        if exact {
            let parts = &self.unit.word(wid)?.0.parts;
            if let Some(lit) = literal_text(parts) {
                return parse_canonical_decimal(lit.as_bytes()).map(OsrIntExpr::Const);
            }
            if let Some(WordPart::Param(p)) = unwrap_single_part(parts)
                && is_plain_named_param(p)
                && let ParamTarget::Named(sym) = p.target
            {
                return self.read_int_text(sym).map(OsrIntExpr::Var);
            }
        }
        self.analyze_int_word(wid)
    }

    /// Returns the argument text and whether it needs a native expansion guard.
    pub(super) fn analyze_bytes_arg(
        &mut self,
        wid: WordId,
        unquoted: bool,
    ) -> Option<(OsrBytesExpr, bool)> {
        let parts = &self.unit.word(wid)?.0.parts;
        let int = match unwrap_single_part(parts) {
            Some(WordPart::Arith(_)) => Some(self.analyze_int_word(wid)?),
            Some(WordPart::Param(p)) if is_plain_named_param(p) => match p.target {
                ParamTarget::Named(sym) if self.is_int_sym(sym) => {
                    Some(OsrIntExpr::Var(self.read_int_text(sym)?))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(expr) = int {
            return Some((OsrBytesExpr::IntToStr(Box::new(expr)), false));
        }
        let expr = self.analyze_bytes_word(wid)?;
        if unquoted {
            // A failed guard replays the iteration in Tier-1, so nothing may be committed before it.
            if self.has_assoc_set {
                return None;
            }
            self.has_arg_guard = true;
        }
        Some((expr, unquoted))
    }
}

/// Returns `true` for a word that is a single unquoted `$x` or `$((e))`.
pub(super) fn is_unquoted_expansion(parts: &[WordPart]) -> bool {
    matches!(parts, [WordPart::Param(_)] | [WordPart::Arith(_)])
}

/// Returns `true` when unquoted expansions undergo field splitting or globbing.
pub(super) fn args_split(state: &ShellState) -> bool {
    state.policy.word_split_default || state.policy.glob_on_expansion
}

/// Checks on every OSR entry that unquoted call arguments still expand as compiled.
pub(super) fn unquoted_args_allow_osr(compiled: Option<bool>, state: &ShellState) -> bool {
    let Some(splits) = compiled else {
        return true;
    };
    if splits != args_split(state) {
        return false;
    }
    !splits
        || state
            .interner
            .lookup(b"IFS")
            .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
            .and_then(|slot| slot.value.as_ref())
            .is_none_or(|ifs| {
                ifs.to_scalar_bytes(b' ')
                    .as_bytes()
                    .iter()
                    .all(|b| matches!(b, b' ' | b'\t' | b'\n' | 0))
            })
}

/// Replays the iteration in Tier-1 unless `val` expands to exactly one unchanged field.
pub(super) fn lower_arg_guard(outer: &mut MirLowerCtx<'_>, val: MirVal, splits: bool) {
    let span = outer.span;
    let deopt_bb = outer.b.create_block();
    let ok_bb = outer.b.create_block();
    let len = outer.b.bytes_len(val, span);
    let zero = outer.b.const_int(0, span);
    let non_empty = outer.b.icmp(CmpOp::Ne, len, zero, span);
    if splits {
        let check_bb = outer.b.create_block();
        outer
            .b
            .branch(non_empty, check_bb, vec![], deopt_bb, vec![]);
        outer.b.switch_to_block(check_bb);
        let raw = SmallBytes::from_slice(MAY_EXPAND_PATTERN);
        let pat = outer.register_match_pattern(&CompiledPattern::Glob(raw.clone()), &raw);
        let may_expand = outer.b.pattern_match(val, pat, span);
        outer.b.branch(may_expand, deopt_bb, vec![], ok_bb, vec![]);
    } else {
        outer.b.branch(non_empty, ok_bb, vec![], deopt_bb, vec![]);
    }
    outer.b.switch_to_block(deopt_bb);
    let one = outer.b.const_int(1, span);
    let bad_epoch = outer.b.iadd(outer.expected_epoch, one, span);
    outer.b.guard_epoch(bad_epoch, outer.deopt_header, span);
    outer.b.jump(ok_bb, vec![]);
    outer.b.switch_to_block(ok_bb);
}
