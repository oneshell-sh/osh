//! Call-site argument analysis and expansion guards for inlined shell function calls.
//!
//! An unquoted `$x` is dropped when empty, and is split and globbed under `sh_word_split` /
//! `glob_subst`, which would shift `$1`, `$2`, and `$#`. Integers always expand to one canonical
//! decimal field (given a default `IFS`); byte strings are checked natively before each call.

use osh_core::SmallBytes;
use osh_hir::{WordId, WordPart, literal_text};
use osh_mir::{CmpOp, CompiledPattern, MirVal};
use osh_state::ShellState;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::unwrap_single_part;
use crate::osr::inline_call::{bytes_expr_may_have_effect, int_expr_may_have_effect};
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::lower_ctx::LowerCtx;
use crate::osr::plan::{BytesExpr, BytesOrigin, Footprint, InlineArg, IntExpr, IntOrigin};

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
    fn of(callee: &Footprint, pos: u32) -> Self {
        let int_var = callee
            .int_vars
            .iter()
            .find(|v| v.origin == IntOrigin::Positional(pos));
        Self {
            int: int_var.is_some(),
            int_text: int_var.is_some_and(|v| v.uses.str_entry),
            bytes: callee
                .bytes_vars
                .iter()
                .any(|v| v.origin == BytesOrigin::Positional(pos)),
            any_positional: callee.max_pos_arg > 0
                || callee
                    .int_vars
                    .iter()
                    .any(|v| v.origin == IntOrigin::ArgCount),
        }
    }
}

/// Analyzes the argument words of an inlined call to a function, in source order.
pub(super) fn analyze_call_args(
    analyzer: &mut Analyzer<'_>,
    callee: &Footprint,
    words: &[WordId],
) -> Option<Vec<InlineArg>> {
    // A missing argument expands to empty text, which no integer can represent.
    if callee.int_vars.iter().any(|v| {
        v.uses.str_entry
            && matches!(v.origin, IntOrigin::Positional(pos) if pos as usize > words.len())
    }) {
        return None;
    }
    let mut args = Vec::with_capacity(words.len());
    for (i, &wid) in words.iter().enumerate() {
        let param = ParamUse::of(callee, u32::try_from(i + 1).ok()?);
        args.push(analyze_call_arg(analyzer, wid, &param)?);
    }
    Some(args)
}

fn analyze_call_arg(
    analyzer: &mut Analyzer<'_>,
    wid: WordId,
    param: &ParamUse,
) -> Option<InlineArg> {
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
        analyzer.footprint.unquoted_args = Some(args_split(analyzer.state));
    }

    match (param.int, param.bytes) {
        (true, true) => {
            let int = analyzer.analyze_int_arg(wid, param.int_text || unquoted)?;
            if matches!(unwrap_single_part(parts), Some(WordPart::Arith(_))) {
                return Some(InlineArg::IntBoth { expr: int });
            }
            let (bytes, _) = analyzer.analyze_bytes_arg(wid, false)?;
            if int_expr_may_have_effect(unit, &int) || bytes_expr_may_have_effect(unit, &bytes) {
                return None;
            }
            Some(InlineArg::Both { bytes, int })
        }
        (true, false) => Some(InlineArg::Int {
            expr: analyzer.analyze_int_arg(wid, param.int_text || unquoted)?,
            bind: true,
        }),
        (false, true) => {
            let (expr, guard) = analyzer.analyze_bytes_arg(wid, unquoted)?;
            Some(InlineArg::Bytes {
                expr,
                bind: true,
                guard,
            })
        }
        (false, false) => {
            let (expr, guard) = analyzer.analyze_bytes_arg(wid, unquoted)?;
            Some(if guard || bytes_expr_may_have_effect(unit, &expr) {
                InlineArg::Bytes {
                    expr,
                    bind: false,
                    guard,
                }
            } else {
                InlineArg::PureUnused
            })
        }
    }
}

impl Analyzer<'_> {
    /// `exact` requires the argument text to be the canonical decimal form of the integer.
    pub(super) fn analyze_int_arg(&mut self, wid: WordId, exact: bool) -> Option<IntExpr> {
        if exact {
            let parts = &self.unit.word(wid)?.0.parts;
            if let Some(lit) = literal_text(parts) {
                return parse_canonical_decimal(lit.as_bytes()).map(IntExpr::Const);
            }
        }
        let expr = self.analyze_int_word(wid)?;
        if let IntExpr::Var(idx) = expr
            && exact
        {
            self.note_text_read(idx)?;
        }
        Some(expr)
    }

    /// Returns the argument text and whether it needs a native expansion guard.
    pub(super) fn analyze_bytes_arg(
        &mut self,
        wid: WordId,
        unquoted: bool,
    ) -> Option<(BytesExpr, bool)> {
        let expr = self.analyze_bytes_word(wid)?;
        if !unquoted || matches!(expr, BytesExpr::IntToStr(_)) {
            return Some((expr, false));
        }
        // A failed guard replays the iteration in Tier-1, so nothing may be committed before it.
        // Function code has no guard.
        if self.footprint.has_assoc_set || self.is_function() {
            return None;
        }
        self.has_arg_guard = true;
        Some((expr, true))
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
pub(super) fn lower_arg_guard(outer: &mut LowerCtx<'_>, val: MirVal) {
    let span = outer.span;
    let deopt_bb = outer.b.create_block();
    let ok_bb = outer.b.create_block();
    let len = outer.b.bytes_len(val, span);
    let zero = outer.b.const_int(0, span);
    let non_empty = outer.b.icmp(CmpOp::Ne, len, zero, span);
    if outer.args_split {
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
    outer.b.guard_epoch(bad_epoch, outer.deopt_fallback, span);
    outer.b.jump(ok_bb, vec![]);
    outer.b.switch_to_block(ok_bb);
}
