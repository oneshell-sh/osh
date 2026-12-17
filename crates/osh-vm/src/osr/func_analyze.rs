//! HIR function eligibility analysis entry point, variable slots, and pre-scan helpers.

use osh_core::Symbol;
use osh_hir::{
    BlockScopeKind, HirUnit, ListOp, LoopStmt, ParamTarget, Stmt, StmtId, WordId, WordPart,
};
use osh_mir::LocalSlot;
use osh_state::{ShellState, Value};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::analyze_helpers::{
    def_arith, extract_pure_literal, is_plain_named_param, prescan_var_hints, unwrap_single_part,
};
use crate::osr::func_plan::{
    FuncBytesExpr, FuncBytesOrigin, FuncBytesVar, FuncIntOrigin, FuncIntVar, FuncPlan, FuncStmt,
};
use crate::osr::plan::{OsrArrayVar, OsrAssocVar};

pub(super) struct FuncAnalyzer<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) state: &'a ShellState,
    pub(super) forced_int: FxHashSet<Symbol>,
    pub(super) forced_bytes: FxHashSet<Symbol>,
    pub(super) local_syms: FxHashSet<Symbol>,
    pub(super) int_index: FxHashMap<Symbol, usize>,
    pos_int_index: FxHashMap<u32, usize>,
    arg_count_idx: Option<usize>,
    pub(super) int_vars: Vec<FuncIntVar>,
    pub(super) bytes_index: FxHashMap<Symbol, usize>,
    pos_bytes_index: FxHashMap<u32, usize>,
    pub(super) bytes_vars: Vec<FuncBytesVar>,
    array_index: FxHashMap<Symbol, u16>,
    pub(super) array_vars: Vec<OsrArrayVar>,
    assoc_index: FxHashMap<Symbol, u16>,
    pub(super) assoc_vars: Vec<OsrAssocVar>,
    pub(super) max_pos_arg: usize,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_loops: bool,
    pub(super) has_fallible_arith: bool,
    pub(super) has_deopt_fallback: bool,
    pub(super) has_local_decl: bool,
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    pub(super) arith_word_assoc_exists: FxHashMap<WordId, (u16, Symbol, FuncBytesExpr)>,
    pub(super) arith_word_always_one: FxHashSet<WordId>,
    pub(super) loop_depth: u32,
    pub(super) cond_depth: u32,
}

impl<'a> FuncAnalyzer<'a> {
    fn new(
        unit: &'a HirUnit,
        state: &'a ShellState,
        forced_int: FxHashSet<Symbol>,
        forced_bytes: FxHashSet<Symbol>,
    ) -> Self {
        Self {
            unit,
            state,
            forced_int,
            forced_bytes,
            local_syms: FxHashSet::default(),
            int_index: FxHashMap::default(),
            pos_int_index: FxHashMap::default(),
            arg_count_idx: None,
            int_vars: Vec::new(),
            bytes_index: FxHashMap::default(),
            pos_bytes_index: FxHashMap::default(),
            bytes_vars: Vec::new(),
            array_index: FxHashMap::default(),
            array_vars: Vec::new(),
            assoc_index: FxHashMap::default(),
            assoc_vars: Vec::new(),
            max_pos_arg: 0,
            has_bytes_len: false,
            has_array_index_get: false,
            has_assoc_get: false,
            has_assoc_set: false,
            has_loops: false,
            has_fallible_arith: false,
            has_deopt_fallback: false,
            has_local_decl: false,
            checked_builtins: SmallVec::new(),
            arith_word_assoc_exists: FxHashMap::default(),
            arith_word_always_one: FxHashSet::default(),
            loop_depth: 0,
            cond_depth: 0,
        }
    }

    pub(super) fn mark_builtin_checked(&mut self, name: &'static [u8]) {
        if !self.checked_builtins.contains(&name) {
            self.checked_builtins.push(name);
        }
    }

    pub(super) fn is_local_sym(&self, sym: Symbol) -> bool {
        self.local_syms.contains(&sym)
    }

    pub(super) fn is_forbidden_sym(&self, sym: Symbol) -> bool {
        self.state.interner.try_resolve(sym).is_some_and(|name| {
            name.is_empty()
                || name.iter().all(u8::is_ascii_digit)
                || name.starts_with(b"$+")
                || matches!(
                    name,
                    b"SECONDS"
                        | b"RANDOM"
                        | b"ZSH_SUBSHELL"
                        | b"_"
                        | b"sysparams"
                        | b"OPTIND"
                        | b"OPTARG"
                        | b"LINENO"
                        | b"ERRNO"
                        | b"FUNCNEST"
                        | b"TRY_BLOCK_ERROR"
                        | b"IFS"
                        | b"PATH"
                        | b"FPATH"
                        | b"CDPATH"
                        | b"MANPATH"
                        | b"MAILPATH"
                        | b"MODULE_PATH"
                        | b"PIPESTATUS"
                        | b"pipestatus"
                        | b"status"
                        | b"argv"
                        | b"ARGC"
                        | b"functions"
                        | b"aliases"
                        | b"galiases"
                        | b"saliases"
                        | b"builtins"
                        | b"commands"
                        | b"options"
                        | b"parameters"
                        | b"dirstack"
                        | b"funcstack"
                        | b"functrace"
                        | b"funcfiletrace"
                        | b"funcsourcetrace"
                        | b"zsh_eval_context"
                        | b"MATCH"
                        | b"MBEGIN"
                        | b"MEND"
                        | b"match"
                        | b"mbegin"
                        | b"mend"
                        | b"signals"
                        | b"histwords"
                        | b"history"
                        | b"userdirs"
                        | b"nameddirs"
                        | b"dis_aliases"
                        | b"dis_builtins"
                        | b"dis_functions"
                        | b"dis_galiases"
                        | b"dis_reswords"
                        | b"dis_saliases"
                        | b"reswords"
                )
        })
    }

    fn is_non_scalar_sym(&self, sym: Symbol) -> bool {
        self.array_index.contains_key(&sym) || self.assoc_index.contains_key(&sym)
    }

    pub(super) fn use_arg_count(&mut self) -> usize {
        if let Some(idx) = self.arg_count_idx {
            return idx;
        }
        let idx = self.int_vars.len();
        self.arg_count_idx = Some(idx);
        self.int_vars.push(FuncIntVar {
            origin: FuncIntOrigin::ArgCount,
            slot: LocalSlot(0),
            written: false,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: false,
            written_as_scalar: false,
            read_before_write: false,
        });
        idx
    }

    pub(super) fn use_pos_int(&mut self, pos: u32) -> Option<usize> {
        let pos_usize = usize::try_from(pos).ok()?;
        if pos == 0 || pos_usize > 32 {
            return None;
        }
        self.max_pos_arg = self.max_pos_arg.max(pos_usize);
        if let Some(&idx) = self.pos_int_index.get(&pos) {
            return Some(idx);
        }
        let idx = self.int_vars.len();
        self.pos_int_index.insert(pos, idx);
        self.int_vars.push(FuncIntVar {
            origin: FuncIntOrigin::Positional(pos),
            slot: LocalSlot(0),
            written: false,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: false,
            written_as_scalar: false,
            read_before_write: false,
        });
        Some(idx)
    }

    pub(super) fn use_pos_bytes(&mut self, pos: u32) -> Option<usize> {
        let pos_usize = usize::try_from(pos).ok()?;
        if pos == 0 || pos_usize > 32 {
            return None;
        }
        self.max_pos_arg = self.max_pos_arg.max(pos_usize);
        if let Some(&idx) = self.pos_bytes_index.get(&pos) {
            return Some(idx);
        }
        let idx = self.bytes_vars.len();
        self.pos_bytes_index.insert(pos, idx);
        self.bytes_vars.push(FuncBytesVar {
            origin: FuncBytesOrigin::Positional(pos),
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: false,
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: false,
        });
        Some(idx)
    }

    pub(super) fn declare_local_int(&mut self, sym: Symbol) -> Option<usize> {
        if self.is_forbidden_sym(sym)
            || self.bytes_index.contains_key(&sym)
            || self.is_non_scalar_sym(sym)
            || self.forced_bytes.contains(&sym)
        {
            return None;
        }
        if let Some(&idx) = self.int_index.get(&sym) {
            return self.local_syms.contains(&sym).then_some(idx);
        }
        self.local_syms.insert(sym);
        self.has_local_decl = true;
        let idx = self.int_vars.len();
        self.int_index.insert(sym, idx);
        self.int_vars.push(FuncIntVar {
            origin: FuncIntOrigin::Local(sym),
            slot: LocalSlot(0),
            written: true,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: true,
            written_as_scalar: false,
            read_before_write: false,
        });
        Some(idx)
    }

    pub(super) fn declare_local_bytes(&mut self, sym: Symbol) -> Option<usize> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.is_non_scalar_sym(sym)
            || self.forced_int.contains(&sym)
        {
            return None;
        }
        if let Some(&idx) = self.bytes_index.get(&sym) {
            return self.local_syms.contains(&sym).then_some(idx);
        }
        self.local_syms.insert(sym);
        self.has_local_decl = true;
        let idx = self.bytes_vars.len();
        self.bytes_index.insert(sym, idx);
        self.bytes_vars.push(FuncBytesVar {
            origin: FuncBytesOrigin::Local(sym),
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: true,
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: false,
        });
        Some(idx)
    }

    pub(super) fn use_int_var(
        &mut self,
        sym: Symbol,
        is_read: bool,
        write_arith: bool,
        write_scalar: bool,
    ) -> Option<usize> {
        if self.is_forbidden_sym(sym)
            || self.bytes_index.contains_key(&sym)
            || self.is_non_scalar_sym(sym)
            || self.forced_bytes.contains(&sym)
        {
            return None;
        }
        let is_write = write_arith || write_scalar;
        if let Some(&idx) = self.int_index.get(&sym) {
            let entry = &mut self.int_vars[idx];
            if is_read && !entry.written {
                entry.read_before_write = true;
            }
            if is_write {
                entry.written = true;
            }
            if write_arith {
                entry.written_as_arith = true;
            }
            if write_scalar {
                entry.written_as_scalar = true;
            }
            return Some(idx);
        }
        let idx = self.int_vars.len();
        self.int_index.insert(sym, idx);
        self.int_vars.push(FuncIntVar {
            origin: FuncIntOrigin::Global(sym),
            slot: LocalSlot(0),
            written: is_write,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: write_arith,
            written_as_scalar: write_scalar,
            read_before_write: is_read,
        });
        Some(idx)
    }

    pub(super) fn use_bytes_var(
        &mut self,
        sym: Symbol,
        is_read: bool,
        is_write: bool,
    ) -> Option<usize> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.is_non_scalar_sym(sym)
            || self.forced_int.contains(&sym)
        {
            return None;
        }
        if let Some(&idx) = self.bytes_index.get(&sym) {
            let entry = &mut self.bytes_vars[idx];
            if is_read && !entry.written {
                entry.read_before_write = true;
            }
            if is_write {
                entry.written = true;
            }
            return Some(idx);
        }
        let idx = self.bytes_vars.len();
        self.bytes_index.insert(sym, idx);
        self.bytes_vars.push(FuncBytesVar {
            origin: FuncBytesOrigin::Global(sym),
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: is_write,
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: is_read,
        });
        Some(idx)
    }

    pub(super) fn use_array_var(&mut self, sym: Symbol) -> Option<u16> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.bytes_index.contains_key(&sym)
            || self.assoc_index.contains_key(&sym)
        {
            return None;
        }
        if let Some(&slot) = self.array_index.get(&sym) {
            return Some(slot);
        }
        let slot = u16::try_from(self.array_vars.len()).ok()?;
        self.array_index.insert(sym, slot);
        self.array_vars.push(OsrArrayVar {
            sym,
            arr_slot: slot,
        });
        Some(slot)
    }

    pub(super) fn use_assoc_var(&mut self, sym: Symbol, is_write: bool) -> Option<u16> {
        if self.is_forbidden_sym(sym)
            || self.int_index.contains_key(&sym)
            || self.bytes_index.contains_key(&sym)
            || self.array_index.contains_key(&sym)
        {
            return None;
        }
        if let Some(&slot) = self.assoc_index.get(&sym) {
            if is_write {
                self.assoc_vars[slot as usize].written = true;
            }
            return Some(slot);
        }
        let slot = u16::try_from(self.assoc_vars.len()).ok()?;
        self.assoc_index.insert(sym, slot);
        self.assoc_vars.push(OsrAssocVar {
            sym,
            assoc_slot: slot,
            written: is_write,
        });
        Some(slot)
    }

    pub(super) fn runtime_value_kind(&self, sym: Symbol) -> Option<&Value> {
        self.state
            .scopes
            .try_get(sym, self.state.policy.scope_mode)
            .ok()
            .flatten()
            .and_then(|slot| slot.value.as_ref())
    }
}

/// Analyzes a shell function body (`unit`, `root`) for Whole-Function Tier-2 Forge JIT eligibility.
pub(super) fn analyze_jit_function(
    unit: &HirUnit,
    root: StmtId,
    state: &ShellState,
) -> Option<FuncPlan> {
    let (_stmt, span) = unit.stmt(root)?;

    let mut forced_int = FxHashSet::default();
    let mut forced_bytes = FxHashSet::default();
    prescan_var_hints(unit, root, &mut forced_int, &mut forced_bytes);
    prescan_func_extra_hints(unit, root, state, &mut forced_int, &mut forced_bytes);
    if forced_int.iter().any(|s| forced_bytes.contains(s)) {
        return None;
    }

    let mut analyzer = FuncAnalyzer::new(unit, state, forced_int, forced_bytes);
    let body = analyzer.analyze_stmt(root)?;

    if !stmt_has_completing_path(&body) {
        return None;
    }
    // Transactional atomicity: disallow in-place `AssocSet` alongside any construct that can
    // deopt after the first statement (loops, fallible division, or speculative fallback).
    if analyzer.has_assoc_set
        && (analyzer.has_deopt_fallback || analyzer.has_loops || analyzer.has_fallible_arith)
    {
        return None;
    }

    let mut def_ints = vec![false; analyzer.int_vars.len()];
    let mut def_bytes = vec![false; analyzer.bytes_vars.len()];
    compute_func_def_written(
        &body,
        &analyzer.int_index,
        unit,
        &mut def_ints,
        &mut def_bytes,
    );
    for (idx, var) in analyzer.int_vars.iter_mut().enumerate() {
        if var.is_global() && var.written && !def_ints[idx] {
            var.conditionally_written = true;
        }
    }
    for (idx, var) in analyzer.bytes_vars.iter_mut().enumerate() {
        if var.is_global() && var.written && !def_bytes[idx] {
            var.conditionally_written = true;
        }
    }

    Some(FuncPlan {
        body,
        int_vars: analyzer.int_vars,
        bytes_vars: analyzer.bytes_vars,
        array_vars: analyzer.array_vars,
        assoc_vars: analyzer.assoc_vars,
        max_pos_arg: analyzer.max_pos_arg,
        has_bytes_len: analyzer.has_bytes_len,
        has_array_index_get: analyzer.has_array_index_get,
        has_assoc_get: analyzer.has_assoc_get,
        has_assoc_set: analyzer.has_assoc_set,
        has_loops: analyzer.has_loops,
        has_fallible_arith: analyzer.has_fallible_arith,
        has_deopt_fallback: analyzer.has_deopt_fallback,
        has_local_decl: analyzer.has_local_decl,
        checked_builtins: analyzer.checked_builtins,
        arith_word_assoc_exists: analyzer.arith_word_assoc_exists,
        arith_word_always_one: analyzer.arith_word_always_one,
        span: *span,
    })
}

pub(super) fn collect_seq_stmts(unit: &HirUnit, stmt_id: StmtId, out: &mut Vec<StmtId>) {
    match unit.stmt(stmt_id).map(|(s, _)| s) {
        Some(Stmt::List {
            first,
            op: ListOp::Seq,
            second,
        }) => {
            collect_seq_stmts(unit, *first, out);
            collect_seq_stmts(unit, *second, out);
        }
        Some(Stmt::Block {
            body,
            scope: BlockScopeKind::Shared,
            redirs,
        }) if redirs.is_empty() => collect_seq_stmts(unit, *body, out),
        _ => out.push(stmt_id),
    }
}

pub(super) fn flatten_func_seq(stmt: FuncStmt, out: &mut Vec<FuncStmt>) {
    match stmt {
        FuncStmt::Empty => {}
        FuncStmt::Seq(items) => out.extend(items),
        other => out.push(other),
    }
}

pub(super) fn stmt_can_return(stmt: &FuncStmt) -> bool {
    match stmt {
        FuncStmt::Return(_) => true,
        FuncStmt::Seq(items) => items.iter().any(stmt_can_return),
        FuncStmt::If {
            branches,
            else_body,
        } => {
            branches.iter().any(|(_, b)| stmt_can_return(b))
                || else_body.as_deref().is_some_and(stmt_can_return)
        }
        FuncStmt::Case { arms, .. } => arms.iter().any(|a| stmt_can_return(&a.body)),
        FuncStmt::Loop { body, .. } => stmt_can_return(body),
        FuncStmt::And { first, second } | FuncStmt::Or { first, second } => {
            stmt_can_return(first) || stmt_can_return(second)
        }
        FuncStmt::Not(inner) => stmt_can_return(inner),
        _ => false,
    }
}

fn stmt_has_completing_path(stmt: &FuncStmt) -> bool {
    match stmt {
        FuncStmt::DeoptFallback => false,
        FuncStmt::Return(_)
        | FuncStmt::Empty
        | FuncStmt::Arith(_)
        | FuncStmt::Cond(_)
        | FuncStmt::IntAssign { .. }
        | FuncStmt::BytesAssign { .. }
        | FuncStmt::AssocSet { .. }
        | FuncStmt::SetStatus(_)
        | FuncStmt::Break
        | FuncStmt::Continue => true,
        FuncStmt::Seq(items) => {
            for item in items {
                if stmt_can_return(item) {
                    return true;
                }
                if !stmt_has_completing_path(item) {
                    return false;
                }
            }
            true
        }
        FuncStmt::If {
            branches,
            else_body,
        } => {
            branches.iter().any(|(_, b)| stmt_has_completing_path(b))
                || else_body.as_deref().is_none_or(stmt_has_completing_path)
        }
        FuncStmt::Case { arms, .. } => {
            arms.is_empty() || arms.iter().any(|a| stmt_has_completing_path(&a.body))
        }
        FuncStmt::Loop { .. } => true,
        FuncStmt::And { first, second } | FuncStmt::Or { first, second } => {
            stmt_has_completing_path(first) || stmt_has_completing_path(second)
        }
        FuncStmt::Not(inner) => stmt_has_completing_path(inner),
    }
}

fn prescan_func_extra_hints(
    unit: &HirUnit,
    stmt_id: StmtId,
    state: &ShellState,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return;
    };
    match stmt {
        Stmt::List { first, second, .. } => {
            prescan_func_extra_hints(unit, *first, state, forced_int, forced_bytes);
            prescan_func_extra_hints(unit, *second, state, forced_int, forced_bytes);
        }
        Stmt::Block { body, .. } => {
            prescan_func_extra_hints(unit, *body, state, forced_int, forced_bytes);
        }
        Stmt::Pipeline { stages, .. } => {
            for &s in stages {
                prescan_func_extra_hints(unit, s, state, forced_int, forced_bytes);
            }
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            for &(c, b) in branches {
                prescan_func_extra_hints(unit, c, state, forced_int, forced_bytes);
                prescan_func_extra_hints(unit, b, state, forced_int, forced_bytes);
            }
            if let Some(eb) = else_body {
                prescan_func_extra_hints(unit, *eb, state, forced_int, forced_bytes);
            }
        }
        Stmt::Case {
            scrutinee, arms, ..
        } => {
            if let Some((w, _)) = unit.word(*scrutinee)
                && let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
                && is_plain_named_param(p)
                && let ParamTarget::Named(sym) = p.target
            {
                forced_bytes.insert(sym);
            }
            for arm in arms {
                prescan_func_extra_hints(unit, arm.body, state, forced_int, forced_bytes);
            }
        }
        Stmt::Loop(lp) => {
            let body = match lp {
                LoopStmt::While { body, .. }
                | LoopStmt::Until { body, .. }
                | LoopStmt::ForIn { body, .. }
                | LoopStmt::CFor { body, .. }
                | LoopStmt::Repeat { body, .. }
                | LoopStmt::Select { body, .. } => *body,
            };
            prescan_func_extra_hints(unit, body, state, forced_int, forced_bytes);
        }
        Stmt::Simple(cmd) if cmd.assigns.is_empty() && !cmd.args.is_empty() => {
            let Some(first) = unit
                .word(cmd.args[0])
                .and_then(|(w, _)| extract_pure_literal(&w.parts))
            else {
                return;
            };
            let is_integer = first.as_bytes() == b"integer"
                || (matches!(first.as_bytes(), b"local" | b"typeset")
                    && cmd.args[1..].iter().any(|&w| {
                        unit.word(w)
                            .and_then(|(w, _)| extract_pure_literal(&w.parts))
                            .is_some_and(|l| l.as_bytes() == b"-i")
                    }));
            if is_integer {
                for &w in &cmd.args[1..] {
                    if let Some((word, _)) = unit.word(w) {
                        if let Some(lit) = extract_pure_literal(&word.parts) {
                            let b = lit.as_bytes();
                            if !b.starts_with(b"-") && !b.starts_with(b"+") {
                                let name = b.split(|&c| c == b'=').next().unwrap_or(b);
                                if let Some(sym) = state.interner.lookup(name) {
                                    forced_int.insert(sym);
                                }
                            }
                        } else if word.parts.len() == 1
                            && let WordPart::DoubleQuoted(inner) = &word.parts[0]
                            && let Some(WordPart::Literal { bytes: lhs, .. }) = inner.first()
                            && let Some(sym) = state.interner.lookup(lhs.as_bytes())
                        {
                            forced_int.insert(sym);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn compute_func_def_written(
    stmt: &FuncStmt,
    int_index: &FxHashMap<Symbol, usize>,
    unit: &HirUnit,
    def_ints: &mut [bool],
    def_bytes: &mut [bool],
) {
    match stmt {
        FuncStmt::Seq(items) => {
            for item in items {
                compute_func_def_written(item, int_index, unit, def_ints, def_bytes);
                if stmt_can_return(item) || matches!(item, FuncStmt::DeoptFallback) {
                    break;
                }
            }
        }
        FuncStmt::IntAssign { dst, .. } => def_ints[*dst] = true,
        FuncStmt::BytesAssign { dst, .. } => def_bytes[*dst] = true,
        FuncStmt::Arith(aid) => def_arith(unit, *aid, int_index, def_ints),
        FuncStmt::Not(inner) => {
            compute_func_def_written(inner, int_index, unit, def_ints, def_bytes);
        }
        _ => {}
    }
}
