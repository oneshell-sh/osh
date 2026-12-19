//! HIR loop eligibility analysis for Tier-2 Forge OSR compilation.

use osh_core::Symbol;
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, BlockScopeKind, FlowControl, HirUnit, ListOp, LoopStmt,
    ParamOp, ParamTarget, Stmt, StmtId, WordId, WordPart,
};
use osh_mir::LocalSlot;
use osh_state::{ShellState, Value};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::analyze_helpers::{
    compute_definitely_written, extract_pure_literal, flatten_seq, has_no_param_mods,
    is_flow_count_one, is_plain_named_param, prescan_var_hints, unwrap_single_part,
    word_has_subscript_flags,
};
use crate::osr::inline_call::try_analyze_inline_call;
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::plan::{
    OsrArrayVar, OsrAssocVar, OsrBytesExpr, OsrBytesVar, OsrIntExpr, OsrIntVar, OsrLoopKind,
    OsrLoopPlan, OsrStmt,
};

pub(super) struct Analyzer<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) state: &'a ShellState,
    pub(super) forced_int: FxHashSet<Symbol>,
    forced_bytes: FxHashSet<Symbol>,
    pub(super) int_index: FxHashMap<Symbol, usize>,
    pub(super) int_vars: Vec<OsrIntVar>,
    /// Integer slots assigned on every path from the start of the iteration to this point.
    pub(super) int_assigned: FxHashSet<usize>,
    int_read: Vec<bool>,
    bytes_index: FxHashMap<Symbol, usize>,
    bytes_vars: Vec<OsrBytesVar>,
    bytes_read: Vec<bool>,
    array_index: FxHashMap<Symbol, u16>,
    array_vars: Vec<OsrArrayVar>,
    assoc_index: FxHashMap<Symbol, u16>,
    assoc_vars: Vec<OsrAssocVar>,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_fallible_arith: bool,
    pub(super) uses_flow_builtins: bool,
    pub(super) has_local_decl: bool,
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    pub(super) inlined_funcs: Vec<(Symbol, u64)>,
    pub(super) has_arg_guard: bool,
    pub(super) unquoted_args: Option<bool>,
}

impl<'a> Analyzer<'a> {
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
            int_index: FxHashMap::default(),
            int_vars: Vec::new(),
            int_assigned: FxHashSet::default(),
            int_read: Vec::new(),
            bytes_index: FxHashMap::default(),
            bytes_vars: Vec::new(),
            bytes_read: Vec::new(),
            array_index: FxHashMap::default(),
            array_vars: Vec::new(),
            assoc_index: FxHashMap::default(),
            assoc_vars: Vec::new(),
            has_bytes_len: false,
            has_array_index_get: false,
            has_assoc_get: false,
            has_assoc_set: false,
            has_fallible_arith: false,
            uses_flow_builtins: false,
            has_local_decl: false,
            checked_builtins: SmallVec::new(),
            inlined_funcs: Vec::new(),
            has_arg_guard: false,
            unquoted_args: None,
        }
    }

    fn is_forbidden_sym(&self, sym: Symbol) -> bool {
        self.state.interner.try_resolve(sym).is_some_and(|name| {
            name.is_empty()
                || name.iter().all(u8::is_ascii_digit)
                || is_lazy_special_name(name)
                || name.starts_with(b"$+")
        })
    }

    fn is_non_scalar_sym(&self, sym: Symbol) -> bool {
        self.array_index.contains_key(&sym) || self.assoc_index.contains_key(&sym)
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
            if is_read {
                self.int_read[idx] = true;
                if !entry.written {
                    entry.read_before_write = true;
                }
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
        self.int_read.push(is_read);
        self.int_vars.push(OsrIntVar {
            sym,
            slot: LocalSlot(0),
            written: is_write,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: write_arith,
            written_as_scalar: write_scalar,
            read_before_write: is_read,
            is_local: false,
            str_read: false,
            str_entry: false,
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
            if is_read {
                self.bytes_read[idx] = true;
                if !entry.written {
                    entry.read_before_write = true;
                }
            }
            if is_write {
                entry.written = true;
            }
            return Some(idx);
        }
        let idx = self.bytes_vars.len();
        self.bytes_index.insert(sym, idx);
        self.bytes_read.push(is_read);
        self.bytes_vars.push(OsrBytesVar {
            sym,
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: is_write,
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: is_read,
            is_local: false,
        });
        Some(idx)
    }

    /// Allocates a private loop-local byte slot (never read from or written to `ShellState`)
    /// used as a `BytesCopy` ping-pong pool for inlined shell-function local variables.
    pub(super) fn alloc_private_bytes_slot(&mut self, sym: Symbol) -> usize {
        let idx = self.bytes_vars.len();
        self.bytes_read.push(false);
        self.bytes_vars.push(OsrBytesVar {
            sym,
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: true,
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: false,
            is_local: true,
        });
        idx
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

    /// Analyzes a statement that may not run, so its assignments do not count afterwards.
    fn analyze_conditional(&mut self, stmt_id: StmtId) -> Option<OsrStmt> {
        let assigned = self.int_assigned.clone();
        let stmt = self.analyze_stmt(stmt_id);
        self.int_assigned = assigned;
        stmt
    }

    fn analyze_stmt(&mut self, stmt_id: StmtId) -> Option<OsrStmt> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::Empty => Some(OsrStmt::Empty),
            Stmt::List { first, op, second } => match op {
                ListOp::Seq => {
                    let mut seq = Vec::new();
                    flatten_seq(self.analyze_stmt(*first)?, &mut seq);
                    flatten_seq(self.analyze_stmt(*second)?, &mut seq);
                    Some(match seq.len() {
                        0 => OsrStmt::Empty,
                        1 => seq.pop().expect("len 1"),
                        _ => OsrStmt::Seq(seq),
                    })
                }
                ListOp::And => {
                    let a = self.analyze_stmt(*first)?;
                    let b = self.analyze_conditional(*second)?;
                    Some(OsrStmt::And {
                        first: Box::new(a),
                        second: Box::new(b),
                    })
                }
                ListOp::Or => {
                    let a = self.analyze_stmt(*first)?;
                    let b = self.analyze_conditional(*second)?;
                    Some(OsrStmt::Or {
                        first: Box::new(a),
                        second: Box::new(b),
                    })
                }
                ListOp::Async | ListOp::Disown => None,
            },
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } if redirs.is_empty() => self.analyze_stmt(*body),
            Stmt::Pipeline {
                stages,
                negated,
                timed: false,
                ..
            } if stages.len() == 1 => {
                let inner = self.analyze_stmt(stages[0])?;
                Some(if *negated {
                    OsrStmt::Not(Box::new(inner))
                } else {
                    inner
                })
            }
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                self.mark_arith_stmt_assigned(*expr);
                Some(OsrStmt::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => {
                Some(OsrStmt::Cond(self.analyze_cond_expr(*expr)?))
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } if redirs.is_empty() => {
                let mut out_branches = Vec::with_capacity(branches.len());
                for &(cond_stmt, body_stmt) in branches {
                    let c = self.analyze_cond_stmt(cond_stmt)?;
                    let b = self.analyze_conditional(body_stmt)?;
                    out_branches.push((c, b));
                }
                let else_s = match else_body {
                    Some(eb) => Some(Box::new(self.analyze_conditional(*eb)?)),
                    None => None,
                };
                Some(OsrStmt::If {
                    branches: out_branches,
                    else_body: else_s,
                })
            }
            Stmt::Flow(fc) => match fc {
                FlowControl::Break(opt) if is_flow_count_one(self.unit, *opt) => {
                    Some(OsrStmt::Break)
                }
                FlowControl::Continue(opt) if is_flow_count_one(self.unit, *opt) => {
                    Some(OsrStmt::Continue)
                }
                _ => None,
            },
            Stmt::Simple(cmd)
                if cmd.assigns.is_empty() && cmd.redirs.is_empty() && !cmd.args.is_empty() =>
            {
                let first = extract_pure_literal(&self.unit.word(cmd.args[0])?.0.parts)?;
                if matches!(cmd.args.len(), 1 | 2)
                    && matches!(first.as_bytes(), b"break" | b"continue")
                {
                    if !is_flow_count_one(self.unit, cmd.args.get(1).copied()) {
                        return None;
                    }
                    self.uses_flow_builtins = true;
                    return Some(if first.as_bytes() == b"break" {
                        OsrStmt::Break
                    } else {
                        OsrStmt::Continue
                    });
                }
                try_analyze_inline_call(self, cmd)
            }
            Stmt::Simple(cmd) if cmd.args.is_empty() && cmd.redirs.is_empty() => {
                let mut seq = Vec::with_capacity(cmd.assigns.len());
                for assign in &cmd.assigns {
                    if assign.scope != AssignScope::Default || assign.append {
                        return None;
                    }
                    let AssignRhs::Scalar(rhs_word) = assign.rhs else {
                        return None;
                    };
                    match assign.target {
                        AssignTarget::Var(dst_sym) => {
                            seq.push(self.analyze_var_assign(dst_sym, rhs_word)?);
                        }
                        AssignTarget::Subscript { var, index } => {
                            if !matches!(self.runtime_value_kind(var), Some(Value::AssocArray(_))) {
                                return None;
                            }
                            if word_has_subscript_flags(self.unit, index) {
                                return None;
                            }
                            let key = self.analyze_assign_bytes_word(index)?;
                            let val = self.analyze_assign_bytes_word(rhs_word)?;
                            let assoc_slot = self.use_assoc_var(var, true)?;
                            self.has_assoc_set = true;
                            seq.push(OsrStmt::AssocSet {
                                assoc_slot,
                                var_sym: var,
                                key,
                                val,
                            });
                        }
                    }
                }
                Some(match seq.len() {
                    0 => OsrStmt::Empty,
                    1 => seq.pop().expect("len 1"),
                    _ => OsrStmt::Seq(seq),
                })
            }
            _ => None,
        }
    }

    fn analyze_var_assign(&mut self, dst_sym: Symbol, rhs_word: WordId) -> Option<OsrStmt> {
        let stmt = self.analyze_var_assign_inner(dst_sym, rhs_word)?;
        if let OsrStmt::IntAssign { dst, .. } = &stmt {
            self.int_assigned.insert(*dst);
        }
        Some(stmt)
    }

    fn analyze_var_assign_inner(&mut self, dst_sym: Symbol, rhs_word: WordId) -> Option<OsrStmt> {
        let word = &self.unit.word(rhs_word)?.0;

        if let Some(part) = unwrap_single_part(&word.parts) {
            match part {
                WordPart::Arith(aid) => {
                    self.check_arith(*aid)?;
                    let dst = self.use_int_var(dst_sym, false, false, true)?;
                    return Some(OsrStmt::IntAssign {
                        dst,
                        expr: OsrIntExpr::Arith(*aid),
                    });
                }
                WordPart::Param(p)
                    if matches!(p.op, ParamOp::Length)
                        && p.subscript.is_none()
                        && has_no_param_mods(p) =>
                {
                    let ParamTarget::Named(src_sym) = p.target else {
                        return None;
                    };
                    let src = self.use_bytes_var(src_sym, true, false)?;
                    let dst = self.use_int_var(dst_sym, false, false, true)?;
                    self.has_bytes_len = true;
                    return Some(OsrStmt::IntAssign {
                        dst,
                        expr: OsrIntExpr::BytesLen(Box::new(OsrBytesExpr::Var(src))),
                    });
                }
                WordPart::Param(p) if is_plain_named_param(p) => {
                    let ParamTarget::Named(src_sym) = p.target else {
                        return None;
                    };
                    if self.forced_int.contains(&dst_sym) || self.is_int_sym(src_sym) {
                        let src = self.read_int_text(src_sym)?;
                        let dst = self.use_int_var(dst_sym, false, false, true)?;
                        return Some(OsrStmt::IntAssign {
                            dst,
                            expr: OsrIntExpr::Var(src),
                        });
                    }
                }
                _ => {}
            }
        }

        if self.forced_int.contains(&dst_sym)
            && let Some(lit) = extract_pure_literal(&word.parts)
            && let Some(n) = parse_canonical_decimal(lit.as_bytes())
        {
            let dst = self.use_int_var(dst_sym, false, false, true)?;
            return Some(OsrStmt::IntAssign {
                dst,
                expr: OsrIntExpr::Const(n),
            });
        }

        let expr = self.analyze_assign_bytes_word(rhs_word)?;
        let dst = self.use_bytes_var(dst_sym, false, true)?;
        Some(OsrStmt::BytesAssign { dst, expr })
    }
}

/// Analyzes `stmt_id` for Tier-2 Forge OSR eligibility across `while`, `until`, `for (( ... ))`,
/// `repeat`, and single-variable `for x in ...` loops.
pub(super) fn analyze_osr_loop(
    unit: &HirUnit,
    stmt_id: StmtId,
    state: &ShellState,
) -> Option<OsrLoopPlan> {
    let (stmt, span) = unit.stmt(stmt_id)?;
    let Stmt::Loop(lp) = stmt else {
        return None;
    };

    let mut forced_int = FxHashSet::default();
    let mut forced_bytes = FxHashSet::default();
    prescan_var_hints(unit, stmt_id, &mut forced_int, &mut forced_bytes);
    if forced_int.iter().any(|s| forced_bytes.contains(s)) {
        return None;
    }

    let mut analyzer = Analyzer::new(unit, state, forced_int, forced_bytes);

    let (kind, body_id) = match lp {
        LoopStmt::While { cond, body, redirs } if redirs.is_empty() => {
            let c = analyzer.analyze_cond_stmt(*cond)?;
            (OsrLoopKind::While(c), *body)
        }
        LoopStmt::Until { cond, body, redirs } if redirs.is_empty() => {
            let c = analyzer.analyze_cond_stmt(*cond)?;
            (OsrLoopKind::Until(c), *body)
        }
        LoopStmt::CFor {
            cond,
            step,
            body,
            redirs,
            ..
        } if redirs.is_empty() => {
            if let Some(c) = cond {
                analyzer.check_arith(*c)?;
            }
            if let Some(s) = step {
                analyzer.check_arith(*s)?;
            }
            (
                OsrLoopKind::CFor {
                    cond: *cond,
                    step: *step,
                },
                *body,
            )
        }
        LoopStmt::Repeat { body, redirs, .. } if redirs.is_empty() => (OsrLoopKind::Repeat, *body),
        LoopStmt::ForIn {
            var, body, redirs, ..
        } if redirs.is_empty() && unit.for_extra_vars_for(stmt_id).is_empty() => {
            let var_idx = analyzer.use_bytes_var(*var, false, true)?;
            (
                OsrLoopKind::ForIn {
                    var: var_idx,
                    iter_arr_slot: 0,
                },
                *body,
            )
        }
        _ => return None,
    };

    let body = analyzer.analyze_stmt(body_id)?;
    if matches!(body, OsrStmt::Empty) && matches!(kind, OsrLoopKind::CFor { step: None, .. }) {
        return None;
    }
    if analyzer.has_fallible_arith && analyzer.has_assoc_set {
        return None;
    }

    let kind = match kind {
        OsrLoopKind::ForIn { var, .. } => OsrLoopKind::ForIn {
            var,
            iter_arr_slot: u16::try_from(analyzer.array_vars.len()).ok()?,
        },
        other => other,
    };

    let (def_ints, def_bytes) = compute_definitely_written(
        unit,
        &kind,
        &body,
        &analyzer.int_index,
        analyzer.int_vars.len(),
        analyzer.bytes_vars.len(),
    );
    for (idx, var) in analyzer.int_vars.iter_mut().enumerate() {
        var.conditionally_written = !var.is_local && var.written && !def_ints[idx];
        if var.conditionally_written && analyzer.int_read[idx] {
            var.read_before_write = true;
        }
    }
    for (idx, var) in analyzer.bytes_vars.iter_mut().enumerate() {
        var.conditionally_written = !var.is_local && var.written && !def_bytes[idx];
        if var.conditionally_written && analyzer.bytes_read[idx] {
            var.read_before_write = true;
        }
    }

    Some(OsrLoopPlan {
        kind,
        body,
        int_vars: analyzer.int_vars,
        bytes_vars: analyzer.bytes_vars,
        array_vars: analyzer.array_vars,
        assoc_vars: analyzer.assoc_vars,
        has_bytes_len: analyzer.has_bytes_len,
        has_array_index_get: analyzer.has_array_index_get,
        has_assoc_get: analyzer.has_assoc_get,
        has_assoc_set: analyzer.has_assoc_set,
        has_fallible_arith: analyzer.has_fallible_arith,
        uses_flow_builtins: analyzer.uses_flow_builtins,
        has_local_decl: analyzer.has_local_decl,
        checked_builtins: analyzer.checked_builtins,
        inlined_funcs: analyzer.inlined_funcs,
        has_arg_guard: analyzer.has_arg_guard,
        unquoted_args: analyzer.unquoted_args,
        span: *span,
    })
}

/// Returns `true` when `name` is a lazy/dynamic special parameter synthesized on demand
/// (matching `expand/lazy_params.rs` and `arith/parse.rs`), so Tier-2 OSR and Whole-Function
/// JIT must never treat an unmaterialized absence in `state.scopes` as `0` / `""`.
#[must_use]
pub(super) fn is_lazy_special_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"0" | b"_"
            | b"OPTIND"
            | b"OPTARG"
            | b"ZSH_VERSION"
            | b"ZSH_PATCHLEVEL"
            | b"ZSH_NAME"
            | b"ZSH_ARGZERO"
            | b"OSTYPE"
            | b"MACHTYPE"
            | b"CPUTYPE"
            | b"VENDOR"
            | b"HOST"
            | b"USERNAME"
            | b"UID"
            | b"EUID"
            | b"GID"
            | b"EGID"
            | b"PPID"
            | b"TTY"
            | b"LINENO"
            | b"EPOCHSECONDS"
            | b"EPOCHREALTIME"
            | b"epochtime"
            | b"ZSH_EVAL_CONTEXT"
            | b"zsh_eval_context"
            | b"IFS"
            | b"SECONDS"
            | b"RANDOM"
            | b"ZSH_SUBSHELL"
            | b"PWD"
            | b"ERRNO"
            | b"FUNCNEST"
            | b"TRY_BLOCK_ERROR"
            | b"PIPESTATUS"
            | b"pipestatus"
            | b"status"
            | b"sysparams"
            | b"modules"
            | b"widgets"
            | b"options"
            | b"functions"
            | b"functions_source"
            | b"funcstack"
            | b"functrace"
            | b"funcfiletrace"
            | b"funcsourcetrace"
            | b"parameters"
            | b"aliases"
            | b"galiases"
            | b"saliases"
            | b"dis_aliases"
            | b"dis_galiases"
            | b"dis_saliases"
            | b"dis_builtins"
            | b"dis_functions"
            | b"dis_reswords"
            | b"builtins"
            | b"reswords"
            | b"nameddirs"
            | b"userdirs"
            | b"langinfo"
            | b"dirstack"
            | b"argv"
            | b"ARGC"
            | b"path"
            | b"PATH"
            | b"fpath"
            | b"FPATH"
            | b"CDPATH"
            | b"MANPATH"
            | b"MAILPATH"
            | b"MODULE_PATH"
            | b"commands"
            | b"MATCH"
            | b"MBEGIN"
            | b"MEND"
            | b"match"
            | b"mbegin"
            | b"mend"
            | b"signals"
            | b"histwords"
            | b"historywords"
            | b"HISTCMD"
            | b"history"
    )
}
