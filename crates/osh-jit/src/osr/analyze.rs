//! Decides whether a hot loop or shell function can run natively and records the variables it uses.

use osh_core::{DialectId, Symbol};
use osh_hir::{HirUnit, LoopStmt, Stmt, StmtId};
use osh_state::{ShellState, Value, VarFlags};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::analyze_helpers::is_lazy_special_name;
use crate::osr::def_writes::{DefWrites, loop_def_writes, stmt_def_writes};
use crate::osr::feedback::BailoutFeedback;
use crate::osr::plan::{
    ArithExists, ArrayVar, AssocVar, BytesOrigin, BytesVar, Footprint, FuncPlan, IntOrigin, IntVar,
    LoopKind, LoopPlan, NativeStmt,
};
use crate::osr::prescan::VarHints;

/// Highest `$n` that native code reads.
const MAX_POSITIONAL: u32 = 32;

/// What the analyzed code compiles to.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Target {
    /// Iterations of a running loop. Native code starts with the current variable values and can
    /// resume Tier-1 at the next iteration.
    Loop,
    /// A whole function call. Native code must finish it or leave no trace.
    Function,
}

pub(super) struct Analyzer<'a> {
    pub unit: &'a HirUnit,
    pub state: &'a ShellState,
    pub target: Target,
    pub feedback: &'a BailoutFeedback,
    pub hints: VarHints,
    pub local_syms: FxHashSet<Symbol>,
    pub int_index: FxHashMap<Symbol, usize>,
    pos_int_index: FxHashMap<u32, usize>,
    arg_count_idx: Option<usize>,
    bytes_index: FxHashMap<Symbol, usize>,
    pos_bytes_index: FxHashMap<u32, usize>,
    array_index: FxHashMap<Symbol, u16>,
    assoc_index: FxHashMap<Symbol, u16>,
    pub footprint: Footprint,
    /// Integer slots given a value on every path from the start of the code to this point.
    pub int_assigned: FxHashSet<usize>,
    /// `(dst, src, src_at_entry)` for `dst=$src` copies into local integer slots.
    pub int_copies: Vec<(usize, usize, bool)>,
    pub exists: ArithExists,
    pub inlined_funcs: Vec<(Symbol, u64)>,
    pub inline_depth: u8,
    pub max_inline_depth: u8,
    pub inlined_stmts: usize,
    pub active_callees: SmallVec<[u64; 4]>,
    pub has_arg_guard: bool,
    pub has_loops: bool,
    pub has_deopt_fallback: bool,
    pub loop_depth: u32,
    pub cond_depth: u32,
}

impl<'a> Analyzer<'a> {
    fn new(
        unit: &'a HirUnit,
        state: &'a ShellState,
        target: Target,
        feedback: &'a BailoutFeedback,
        hints: VarHints,
        inline_depth: u8,
        active_callees: SmallVec<[u64; 4]>,
    ) -> Self {
        Self {
            unit,
            state,
            target,
            feedback,
            hints,
            local_syms: FxHashSet::default(),
            int_index: FxHashMap::default(),
            pos_int_index: FxHashMap::default(),
            arg_count_idx: None,
            bytes_index: FxHashMap::default(),
            pos_bytes_index: FxHashMap::default(),
            array_index: FxHashMap::default(),
            assoc_index: FxHashMap::default(),
            footprint: Footprint::default(),
            int_assigned: FxHashSet::default(),
            int_copies: Vec::new(),
            exists: ArithExists::default(),
            inlined_funcs: Vec::new(),
            inline_depth,
            max_inline_depth: 0,
            inlined_stmts: 0,
            active_callees,
            has_arg_guard: false,
            has_loops: false,
            has_deopt_fallback: false,
            loop_depth: u32::from(target == Target::Loop),
            cond_depth: 0,
        }
    }

    pub fn is_function(&self) -> bool {
        self.target == Target::Function
    }

    pub fn mark_builtin_checked(&mut self, name: &'static [u8]) {
        if !self.footprint.checked_builtins.contains(&name) {
            self.footprint.checked_builtins.push(name);
        }
    }

    pub fn is_local_sym(&self, sym: Symbol) -> bool {
        self.local_syms.contains(&sym)
    }

    pub fn is_int_sym(&self, sym: Symbol) -> bool {
        self.hints.ints.contains(&sym) || self.int_index.contains_key(&sym)
    }

    pub fn is_bytes_sym(&self, sym: Symbol) -> bool {
        self.hints.bytes.contains(&sym) || self.bytes_index.contains_key(&sym)
    }

    fn is_forbidden_sym(&self, sym: Symbol) -> bool {
        self.state
            .core
            .interner
            .try_resolve(sym)
            .is_some_and(|name| {
                name.is_empty()
                    || name.iter().all(u8::is_ascii_digit)
                    || is_lazy_special_name(name)
                    || name.starts_with(b"$+")
            })
    }

    fn can_be_int(&self, sym: Symbol) -> bool {
        !self.is_forbidden_sym(sym)
            && !self.is_bytes_sym(sym)
            && !self.array_index.contains_key(&sym)
            && !self.assoc_index.contains_key(&sym)
    }

    fn can_be_bytes(&self, sym: Symbol) -> bool {
        !self.is_forbidden_sym(sym)
            && !self.is_int_sym(sym)
            && !self.array_index.contains_key(&sym)
            && !self.assoc_index.contains_key(&sym)
    }

    fn push_int_var(&mut self, origin: IntOrigin) -> usize {
        let idx = self.footprint.int_vars.len();
        self.footprint.int_vars.push(IntVar::new(origin));
        idx
    }

    fn push_bytes_var(&mut self, origin: BytesOrigin) -> usize {
        let idx = self.footprint.bytes_vars.len();
        self.footprint.bytes_vars.push(BytesVar::new(origin, idx));
        idx
    }

    pub fn use_int_var(
        &mut self,
        sym: Symbol,
        is_read: bool,
        write_arith: bool,
        write_scalar: bool,
    ) -> Option<usize> {
        if !self.can_be_int(sym) {
            return None;
        }
        let idx = match self.int_index.get(&sym) {
            Some(&idx) => idx,
            None => {
                let idx = self.push_int_var(IntOrigin::Global(sym));
                self.int_index.insert(sym, idx);
                idx
            }
        };
        let uses = &mut self.footprint.int_vars[idx].uses;
        uses.note(is_read, write_arith, write_scalar);
        Some(idx)
    }

    pub fn use_bytes_var(&mut self, sym: Symbol, is_read: bool, is_write: bool) -> Option<usize> {
        if !self.can_be_bytes(sym) {
            return None;
        }
        let idx = match self.bytes_index.get(&sym) {
            Some(&idx) => idx,
            None => {
                let idx = self.push_bytes_var(BytesOrigin::Global(sym));
                self.bytes_index.insert(sym, idx);
                idx
            }
        };
        self.footprint.bytes_vars[idx].note(is_read, is_write);
        Some(idx)
    }

    /// Allocates a byte slot for a local variable of an inlined function. The loop owns it because
    /// values copied into it must survive until the next iteration.
    pub fn lend_bytes_slot(&mut self, sym: Symbol) -> usize {
        self.push_bytes_var(BytesOrigin::Lent(sym))
    }

    /// Reads `$#` of the compiled function.
    pub fn use_arg_count(&mut self) -> Option<usize> {
        if !self.is_function() {
            return None;
        }
        Some(match self.arg_count_idx {
            Some(idx) => idx,
            None => {
                let idx = self.push_int_var(IntOrigin::ArgCount);
                self.arg_count_idx = Some(idx);
                idx
            }
        })
    }

    fn note_positional(&mut self, pos: u32) -> Option<()> {
        if !self.is_function() || pos == 0 || pos > MAX_POSITIONAL {
            return None;
        }
        self.footprint.max_pos_arg = self.footprint.max_pos_arg.max(pos as usize);
        Some(())
    }

    /// Reads `$pos` of the compiled function as an integer.
    pub fn use_pos_int(&mut self, pos: u32) -> Option<usize> {
        self.note_positional(pos)?;
        Some(match self.pos_int_index.get(&pos) {
            Some(&idx) => idx,
            None => {
                let idx = self.push_int_var(IntOrigin::Positional(pos));
                self.pos_int_index.insert(pos, idx);
                idx
            }
        })
    }

    /// Reads `$pos` of the compiled function as text.
    pub fn use_pos_bytes(&mut self, pos: u32) -> Option<usize> {
        self.note_positional(pos)?;
        Some(match self.pos_bytes_index.get(&pos) {
            Some(&idx) => idx,
            None => {
                let idx = self.push_bytes_var(BytesOrigin::Positional(pos));
                self.pos_bytes_index.insert(pos, idx);
                idx
            }
        })
    }

    pub(super) fn match_nocase(&self) -> bool {
        self.state.core.options.glob_nocase()
            || (self.state.core.options.dialect == DialectId::Bash
                && self.state.core.options.bash_nocasematch())
    }

    pub(super) fn local_blocked_by_outer_readonly(&self, sym: Symbol) -> bool {
        if self.state.core.options.dialect != DialectId::Bash {
            return false;
        }
        match self.state.core.scopes.try_get(sym) {
            Ok(Some(outer)) => {
                outer.flags.contains(VarFlags::READONLY) && !outer.flags.contains(VarFlags::LOCAL)
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    pub fn declare_local_int(&mut self, sym: Symbol) -> Option<usize> {
        if !self.can_be_int(sym) {
            return None;
        }
        if let Some(&idx) = self.int_index.get(&sym) {
            return self.is_local_sym(sym).then_some(idx);
        }
        if self.local_blocked_by_outer_readonly(sym) {
            return None;
        }
        self.local_syms.insert(sym);
        self.footprint.has_local_decl = true;
        let idx = self.push_int_var(IntOrigin::Local(sym));
        self.int_index.insert(sym, idx);
        self.footprint.int_vars[idx].uses.note(false, true, false);
        Some(idx)
    }

    pub fn declare_local_bytes(&mut self, sym: Symbol) -> Option<usize> {
        if !self.can_be_bytes(sym) {
            return None;
        }
        if let Some(&idx) = self.bytes_index.get(&sym) {
            return self.is_local_sym(sym).then_some(idx);
        }
        if self.local_blocked_by_outer_readonly(sym) {
            return None;
        }
        self.local_syms.insert(sym);
        self.footprint.has_local_decl = true;
        let idx = self.push_bytes_var(BytesOrigin::Local(sym));
        self.bytes_index.insert(sym, idx);
        Some(idx)
    }

    pub fn use_array_var(&mut self, sym: Symbol, is_write: bool) -> Option<u16> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.bytes_index.contains_key(&sym)
            || self.assoc_index.contains_key(&sym)
        {
            return None;
        }
        let vars = &mut self.footprint.array_vars;
        if let Some(&slot) = self.array_index.get(&sym) {
            vars[slot as usize].written |= is_write;
            return Some(slot);
        }
        let slot = u16::try_from(vars.len()).ok()?;
        self.array_index.insert(sym, slot);
        vars.push(ArrayVar {
            sym,
            arr_slot: slot,
            written: is_write,
        });
        Some(slot)
    }

    pub fn use_assoc_var(&mut self, sym: Symbol, is_write: bool) -> Option<u16> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.bytes_index.contains_key(&sym)
            || self.array_index.contains_key(&sym)
        {
            return None;
        }
        let vars = &mut self.footprint.assoc_vars;
        if let Some(&slot) = self.assoc_index.get(&sym) {
            vars[slot as usize].written |= is_write;
            return Some(slot);
        }
        let slot = u16::try_from(vars.len()).ok()?;
        self.assoc_index.insert(sym, slot);
        vars.push(AssocVar {
            sym,
            assoc_slot: slot,
            written: is_write,
        });
        Some(slot)
    }

    pub fn runtime_value_kind(&self, sym: Symbol) -> Option<&Value> {
        self.state
            .core
            .scopes
            .try_get(sym)
            .ok()
            .flatten()
            .and_then(|slot| slot.value.as_ref())
    }

    /// Marks variables that some committing path leaves unwritten. Their earlier value stays
    /// visible, so any read of them counts as a read of that value.
    fn note_conditional_writes(&mut self, definite: &DefWrites) {
        for (var, &is_definite) in self.footprint.int_vars.iter_mut().zip(&definite.ints) {
            var.conditionally_written = var.global().is_some() && var.uses.written && !is_definite;
            var.uses.read_before_write |= var.conditionally_written && var.uses.read;
        }
        for (var, &is_definite) in self.footprint.bytes_vars.iter_mut().zip(&definite.bytes) {
            var.conditionally_written = var.global().is_some() && var.written && !is_definite;
            var.read_before_write |= var.conditionally_written && var.read;
        }
    }

    /// Associative array writes happen in place, so nothing after them may deoptimize.
    fn can_undo(&self) -> bool {
        !self.footprint.has_assoc_set
            || !(self.footprint.has_fallible_arith || self.has_deopt_fallback || self.has_loops)
    }
}

/// Analyzes the `while`, `until`, `for (( ... ))`, `repeat`, or single-variable `for x in ...`
/// loop `stmt_id`.
pub fn analyze_loop(
    unit: &HirUnit,
    stmt_id: StmtId,
    state: &ShellState,
    feedback: &BailoutFeedback,
) -> Option<LoopPlan> {
    let (stmt, span) = unit.stmt(stmt_id)?;
    let Stmt::Loop(lp) = stmt else {
        return None;
    };
    let hints = VarHints::of(unit, state, stmt_id, feedback);
    if hints.ints.iter().any(|s| hints.bytes.contains(s)) {
        return None;
    }

    let mut analyzer = Analyzer::new(
        unit,
        state,
        Target::Loop,
        feedback,
        hints,
        0,
        SmallVec::new(),
    );
    let (mut kind, body_id) = match lp {
        LoopStmt::While { cond, body, redirs } if redirs.is_empty() => {
            (LoopKind::While(analyzer.analyze_cond_stmt(*cond)?), *body)
        }
        LoopStmt::Until { cond, body, redirs } if redirs.is_empty() => {
            (LoopKind::Until(analyzer.analyze_cond_stmt(*cond)?), *body)
        }
        LoopStmt::CFor {
            cond,
            step,
            body,
            redirs,
            ..
        } if redirs.is_empty() => {
            for id in [cond, step].into_iter().flatten() {
                analyzer.check_arith(*id)?;
            }
            let (cond, step) = (*cond, *step);
            (LoopKind::CFor { cond, step }, *body)
        }
        LoopStmt::Repeat { body, redirs, .. } if redirs.is_empty() => (LoopKind::Repeat, *body),
        LoopStmt::ForIn {
            var, body, redirs, ..
        } if redirs.is_empty() && unit.for_extra_vars_for(stmt_id).is_empty() => {
            let var = analyzer.use_bytes_var(*var, false, true)?;
            (
                LoopKind::ForIn {
                    var,
                    iter_arr_slot: 0,
                },
                *body,
            )
        }
        _ => return None,
    };

    let body = analyzer.analyze_stmt(body_id)?;
    if matches!(body, NativeStmt::Empty) && matches!(kind, LoopKind::CFor { step: None, .. }) {
        return None;
    }
    if !analyzer.can_undo() {
        return None;
    }
    // Inner-loop safepoints deopt to the outer loop header; disallow heap mutations that cannot
    // be rolled back to the start of the current outer iteration.
    if analyzer.has_loops
        && (analyzer.footprint.has_assoc_set
            || analyzer.footprint.array_vars.iter().any(|v| v.written))
    {
        return None;
    }
    if let LoopKind::ForIn { iter_arr_slot, .. } = &mut kind {
        *iter_arr_slot = u16::try_from(analyzer.footprint.array_vars.len()).ok()?;
    }
    let definite = loop_def_writes(unit, &kind, &body, &analyzer.int_index, &analyzer.footprint);
    analyzer.note_conditional_writes(&definite);

    Some(LoopPlan {
        kind,
        body,
        footprint: analyzer.footprint,
        exists: analyzer.exists,
        inlined_funcs: analyzer.inlined_funcs,
        max_inline_depth: analyzer.max_inline_depth,
        has_arg_guard: analyzer.has_arg_guard,
        has_loops: analyzer.has_loops,
        span: *span,
    })
}

/// Analyzes the body `root` of a shell function.
pub fn analyze_function(
    unit: &HirUnit,
    root: StmtId,
    entry_id: u64,
    state: &ShellState,
    feedback: &BailoutFeedback,
) -> Option<FuncPlan> {
    let empty = FxHashSet::default();
    let mut active_callees = SmallVec::new();
    active_callees.push(entry_id);
    analyze_function_with_int_hints(unit, root, state, feedback, &empty, 0, &active_callees)
}

/// Analyzes the body `root` of a shell function, inheriting non-conflicting global integer hints
/// from an enclosing native loop or caller.
pub fn analyze_function_with_int_hints(
    unit: &HirUnit,
    root: StmtId,
    state: &ShellState,
    feedback: &BailoutFeedback,
    outer_ints: &FxHashSet<Symbol>,
    inline_depth: u8,
    active_callees: &SmallVec<[u64; 4]>,
) -> Option<FuncPlan> {
    let (_, span) = unit.stmt(root)?;
    let mut hints = VarHints::of(unit, state, root, feedback);
    hints.ints.extend(
        outer_ints
            .iter()
            .copied()
            .filter(|s| !hints.bytes.contains(s) && !hints.locals.contains(s)),
    );
    // Variables used both ways stay integers; their text is derived with `IntToStr`.
    let ints = &hints.ints;
    hints.bytes.retain(|s| !ints.contains(s));

    let mut analyzer = Analyzer::new(
        unit,
        state,
        Target::Function,
        feedback,
        hints,
        inline_depth,
        active_callees.clone(),
    );
    let body = analyzer.analyze_stmt(root)?;
    analyzer.resolve_text_reads()?;
    if !has_completing_path(&body) || !analyzer.can_undo() {
        return None;
    }
    let definite = stmt_def_writes(unit, &body, &analyzer.int_index, &analyzer.footprint);
    analyzer.note_conditional_writes(&definite);

    Some(FuncPlan {
        body,
        footprint: analyzer.footprint,
        exists: analyzer.exists,
        inlined_funcs: analyzer.inlined_funcs,
        max_inline_depth: analyzer.max_inline_depth,
        has_loops: analyzer.has_loops,
        has_deopt_fallback: analyzer.has_deopt_fallback,
        span: *span,
    })
}

/// Returns `false` when every path through `stmt` falls back to Tier-1.
fn has_completing_path(stmt: &NativeStmt) -> bool {
    match stmt {
        NativeStmt::DeoptFallback => false,
        NativeStmt::Seq(items) => {
            for item in items {
                if item.can_return() {
                    return true;
                }
                if !has_completing_path(item) {
                    return false;
                }
            }
            true
        }
        NativeStmt::If {
            branches,
            else_body,
        } => {
            branches.iter().any(|(_, b)| has_completing_path(b))
                || else_body.as_deref().is_none_or(has_completing_path)
        }
        NativeStmt::Case { arms, .. } => {
            arms.is_empty() || arms.iter().any(|a| has_completing_path(&a.body))
        }
        NativeStmt::And { first, second } | NativeStmt::Or { first, second } => {
            has_completing_path(first) || has_completing_path(second)
        }
        NativeStmt::Not(inner) => has_completing_path(inner),
        _ => true,
    }
}
