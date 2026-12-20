//! Unified 2-phase execution of [`DeclCmd`] (`declare`/`typeset`/`local`/`export`/`readonly`
//! with compound array assignments) as one logical builtin operation.

use osh_core::{ArrayBase, ExitStatus, SmallBytes, Symbol};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, Assignment, DeclCmd, DeclOperand, HirUnit, Stmt, StmtId,
};
use osh_state::{ScopeCell, ScopeFrame, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields, expand_word_fields_with_glob};
use crate::redir::apply_redirs_unrestored;
use crate::store_attr::StoreAttr;
use crate::traits::BuiltinDispatcher;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::array_init::{
    AssocInitDelta, IndexedInitDelta, IndexedInitOp, apply_assoc_delta, build_bash_sparse_decl,
    eval_assoc_array_delta, eval_indexed_array_delta, promote_existing_to_dense,
};
use crate::vm::assign::special::AssignOutcome;
use crate::vm::{ExecCtx, xtrace};

const MAX_DENSE_ARRAY_LEN: usize = 1_048_576;

struct DeclHeaderInfo<'a> {
    is_readonly: bool,
    is_nameref: bool,
    is_inherit: bool,
    is_global: bool,
    is_assoc: bool,
    is_array: bool,
    pre_cmd: &'a [u8],
    pre_flags: Vec<SmallBytes>,
}

enum ExpandedArray {
    Assoc(AssocInitDelta),
    Indexed(IndexedInitDelta),
}

struct ExpandedDeclPlan {
    header_words: Vec<SmallBytes>,
    operands: Vec<ExpandedDeclOperand>,
    /// The operands as the trace shows them.
    traced: Vec<Vec<u8>>,
}

enum ExpandedDeclOperand {
    Word(Vec<SmallBytes>),
    ArrayFinalize {
        name: SmallBytes,
        pre_status: ExitStatus,
        finalize_on_err: bool,
    },
    SubscriptArray(Assignment),
}

/// Executes a [`Stmt::DeclCmd`] as a single atomic declaration builtin in 2 phases:
/// 1. Expands header and all operands in source order under pre-mutation shell state
///    (so later operands do not observe mutations from earlier operands or `TempEnv`).
/// 2. Applies redirections and optional `TempEnv` prefix assignments, then commits all
///    pre-expanded declarations in source order, preserving recoverable operand errors,
///    empty-expansion silence, and builtin exit status across failing element `$(...)`.
pub(super) fn exec_decl_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<(), VmError> {
    let Some((Stmt::DeclCmd(cmd), _)) = unit.stmt(stmt_id) else {
        return Ok(());
    };
    exec_decl_cmd_inner(ctx, unit, cmd)
}

fn exec_decl_cmd_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &DeclCmd,
) -> Result<(), VmError> {
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, &cmd.redirs);

    // Phase 1: expand header + all operands in source order before any mutations or redirs.
    let expanded = match expand_decl_phase1(ctx, unit, cmd) {
        Ok(exp) => exp,
        Err(err) => {
            let psubs = ctx.vm.pop_proc_sub_scope(ctx.state);
            ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, psubs);
            return Err(err);
        }
    };

    let redir_res = apply_redirs_unrestored(ctx, unit, &cmd.redirs);
    let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
    let mut saved_redirs = match redir_res {
        Ok(s) => s,
        Err(boxed) => {
            let (err, partial) = *boxed;
            if matches!(
                err,
                VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
            ) {
                let _ = partial.restore(ctx.state, ctx.world);
                ctx.vm
                    .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
                return Err(err);
            }
            crate::vm::diag::write_redir_error(
                ctx.vm,
                ctx.state,
                ctx.world,
                unit,
                &cmd.redirs,
                &err,
            );
            let _ = partial.restore(ctx.state, ctx.world);
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            ctx.state.core.last_status = ExitStatus::FAILURE;
            return Ok(());
        }
    };
    saved_redirs.extend_proc_subs(psubs);

    let run_res = match expanded {
        None => Ok(ExitStatus::SUCCESS),
        Some(plan) => run_decl_phase2(ctx, unit, cmd, plan),
    };
    let restore_res = saved_redirs.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    match run_res {
        Ok(agg_status) => {
            restore_res?;
            ctx.state.core.last_status = agg_status;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn expand_decl_phase1<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &DeclCmd,
) -> Result<Option<ExpandedDeclPlan>, VmError> {
    let mut header_words: Vec<SmallBytes> = Vec::with_capacity(cmd.header.len());
    for &wid in &cmd.header {
        header_words.extend(expand_word_fields(ctx, unit, wid)?);
    }
    let Some((cmd_word, flags)) = header_words.split_first() else {
        return Ok(None);
    };
    let cmd_name = cmd_word.as_bytes();
    let hdr = parse_decl_header(cmd_name, flags);
    let target_scope = array_target_scope(ctx.state, cmd_name, hdr.is_global);

    let mut call_args: Vec<SmallBytes> = Vec::with_capacity(hdr.pre_flags.len() + 1);
    let mut expanded_ops = Vec::with_capacity(cmd.operands.len());
    let is_traced = xtrace::is_xtrace_active(ctx.state);
    let mut traced = Vec::new();
    let decl_glob_mode = if ctx.state.core.options.dialect == osh_core::DialectId::Bash
        || !ctx.state.core.options.get(osh_core::OptId::GlobAssign)
    {
        GlobMode::SuppressOnAssign
    } else {
        GlobMode::Normal
    };
    for op in &cmd.operands {
        match op {
            DeclOperand::Word(wid) => {
                let fields = expand_word_fields_with_glob(ctx, unit, *wid, decl_glob_mode)?;
                if is_traced {
                    traced.extend(fields.iter().map(|field| {
                        let mut text = Vec::new();
                        xtrace::quote_operand(ctx.state, field.as_bytes(), true, &mut text);
                        text
                    }));
                }
                expanded_ops.push(ExpandedDeclOperand::Word(fields));
            }
            DeclOperand::Array(arr_a) => match arr_a.target {
                AssignTarget::Var(sym) => {
                    let name = ctx.state.core.interner.resolve_small(sym).clone();
                    let is_assoc = resolve_operand_is_assoc(ctx.state, sym, target_scope, &hdr);
                    let items = match &arr_a.rhs {
                        AssignRhs::Array(items) => items.as_slice(),
                        AssignRhs::Scalar(_) => &[],
                    };
                    let outer = is_traced.then(|| xtrace::begin_rhs(ctx));
                    let payload = if is_assoc {
                        eval_assoc_array_delta(ctx, unit, items).map(ExpandedArray::Assoc)
                    } else {
                        eval_indexed_array_delta(ctx, unit, items).map(ExpandedArray::Indexed)
                    };
                    if let Some(outer) = outer {
                        let rhs = xtrace::end_rhs(ctx, outer);
                        traced.push(trace_array(ctx, &name, arr_a.append, &rhs));
                    }
                    let payload = payload?;
                    // Bash `W_COMPASSIGN`: compound array operands assign during word expansion
                    // (without applying `-r` yet) so later operands observe the array value
                    // while ordinary scalar `x=new` operands still wait for builtin dispatch.
                    if ctx.state.core.options.dialect == osh_core::DialectId::Bash
                        && let Some(finalize_on_err) = crate::vm::diag::precheck_bash_compound_decl(
                            ctx.state,
                            ctx.world,
                            cmd_name,
                            (hdr.is_array, hdr.is_assoc, hdr.is_global, hdr.is_inherit),
                            lookup_target_slot(ctx.state, sym, AssignScope::Local),
                            if cmd_name == b"local" {
                                ctx.state.core.scopes.get(sym)
                            } else {
                                lookup_target_or_inherited_slot(
                                    ctx.state,
                                    sym,
                                    target_scope,
                                    hdr.is_inherit,
                                    hdr.is_global,
                                )
                            },
                            &name,
                        )
                    {
                        if !finalize_on_err {
                            return Err(VmError::Aborted(ExitStatus::FAILURE));
                        }
                        expanded_ops.push(ExpandedDeclOperand::ArrayFinalize {
                            name,
                            pre_status: ExitStatus::FAILURE,
                            finalize_on_err,
                        });
                        continue;
                    }
                    call_args.clear();
                    if cmd_name == b"readonly"
                        && ctx.state.in_function()
                        && lookup_target_slot(ctx.state, sym, AssignScope::Local).is_none()
                    {
                        call_args.push(SmallBytes::from("-g"));
                    }
                    call_args.extend_from_slice(&hdr.pre_flags);
                    call_args.push(name.clone());
                    let pre_st = ctx.builtins.run_builtin(
                        hdr.pre_cmd,
                        &call_args,
                        ctx.state,
                        ctx.world,
                        ctx.host,
                    )?;
                    let op_status = if pre_st.is_success() {
                        commit_expanded_array(ctx, sym, &name, arr_a.append, payload, target_scope)?
                    } else {
                        pre_st
                    };
                    expanded_ops.push(ExpandedDeclOperand::ArrayFinalize {
                        name,
                        pre_status: op_status,
                        finalize_on_err: false,
                    });
                }
                AssignTarget::Subscript { .. } => {
                    expanded_ops.push(ExpandedDeclOperand::SubscriptArray(arr_a.clone()));
                }
            },
        }
    }
    Ok(Some(ExpandedDeclPlan {
        header_words,
        operands: expanded_ops,
        traced,
    }))
}

/// Traces an array operand, which Bash shows as an assignment of its own. Returns what the line of
/// the command shows.
fn trace_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &SmallBytes,
    append: bool,
    rhs: &[u8],
) -> Vec<u8> {
    let operator = if append { b"+=".as_slice() } else { b"=" };
    let text = [name.as_bytes(), operator, rhs].concat();
    if ctx.state.core.options.dialect == osh_core::DialectId::Zsh {
        return text;
    }
    xtrace::emit_line(ctx.state, ctx.world, ctx.host, &text);
    name.as_bytes().to_vec()
}

fn trace_decl<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    header: &[SmallBytes],
    operands: &[Vec<u8>],
) {
    if !xtrace::is_xtrace_active(ctx.state) {
        return;
    }
    let mut words: Vec<Vec<u8>> = header
        .iter()
        .map(|word| {
            let mut text = Vec::new();
            xtrace::quote_operand(ctx.state, word.as_bytes(), false, &mut text);
            text
        })
        .collect();
    words.extend_from_slice(operands);
    xtrace::emit_line(ctx.state, ctx.world, ctx.host, &words.join(&b' '));
}

fn run_decl_phase2<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &DeclCmd,
    plan: ExpandedDeclPlan,
) -> Result<ExitStatus, VmError> {
    let ExpandedDeclPlan {
        header_words,
        operands,
        traced,
    } = plan;
    let Some((cmd_word, flags)) = header_words.split_first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    let cmd_name = cmd_word.as_bytes();
    let hdr = parse_decl_header(cmd_name, flags);

    let has_temp_env = !cmd.assigns.is_empty();
    let mut agg_status = ExitStatus::SUCCESS;
    if has_temp_env {
        ctx.state
            .core
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        match apply_assignments(ctx, unit, &cmd.assigns, true) {
            Ok(AssignOutcome::Ok) => {}
            Ok(AssignOutcome::AbortCommand) => {
                let _ = ctx.state.core.scopes.pop_frame();
                return Ok(ExitStatus::FAILURE);
            }
            Err(VmError::State(err)) => {
                let msg = ctx.state.describe_error(&err);
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                let _ = ctx.state.core.scopes.pop_frame();
                return Ok(ExitStatus::FAILURE);
            }
            Err(err) => {
                let _ = ctx.state.core.scopes.pop_frame();
                return Err(err);
            }
        }
    }

    trace_decl(ctx, &header_words, &traced);
    let commit_res =
        commit_decl_operands(ctx, unit, cmd_name, flags, &hdr, operands, &mut agg_status);

    if has_temp_env {
        let _ = ctx.state.core.scopes.pop_frame();
    }
    commit_res?;
    Ok(agg_status)
}

fn commit_decl_operands<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd_name: &[u8],
    flags: &[SmallBytes],
    hdr: &DeclHeaderInfo<'_>,
    expanded_ops: Vec<ExpandedDeclOperand>,
    agg_status: &mut ExitStatus,
) -> Result<(), VmError> {
    let mut call_args: Vec<SmallBytes> = Vec::with_capacity(flags.len() + 2);

    for op in expanded_ops {
        match op {
            ExpandedDeclOperand::Word(fields) => {
                if fields.is_empty() {
                    continue;
                }
                call_args.clear();
                call_args.extend_from_slice(flags);
                call_args.extend(fields);
                let st = ctx
                    .builtins
                    .run_builtin(cmd_name, &call_args, ctx.state, ctx.world, ctx.host)?;
                if !st.is_success() {
                    *agg_status = st;
                }
            }
            ExpandedDeclOperand::ArrayFinalize {
                name,
                pre_status,
                finalize_on_err,
            } => {
                if !pre_status.is_success() {
                    *agg_status = pre_status;
                    if !finalize_on_err {
                        continue;
                    }
                }
                if hdr.is_readonly || hdr.is_nameref || finalize_on_err {
                    call_args.clear();
                    call_args.extend_from_slice(flags);
                    call_args.push(name);
                    let ro_st = ctx
                        .builtins
                        .run_builtin(cmd_name, &call_args, ctx.state, ctx.world, ctx.host)?;
                    if !ro_st.is_success() {
                        *agg_status = ro_st;
                    }
                }
            }
            ExpandedDeclOperand::SubscriptArray(mut arr_a) => {
                arr_a.scope = AssignScope::Default;
                match apply_assignments(ctx, unit, &[arr_a], false) {
                    Ok(AssignOutcome::Ok) => {}
                    Ok(AssignOutcome::AbortCommand) => *agg_status = ExitStatus::FAILURE,
                    Err(VmError::State(err)) => {
                        let msg = ctx.state.describe_error(&err);
                        crate::vm::diag::write_diag_stderr(
                            ctx.state,
                            ctx.world,
                            None,
                            msg.as_bytes(),
                        );
                        *agg_status = ExitStatus::FAILURE;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
    Ok(())
}

fn commit_expanded_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    name: &SmallBytes,
    append: bool,
    payload: ExpandedArray,
    scope: AssignScope,
) -> Result<ExitStatus, VmError> {
    let flags = lookup_target_slot(ctx.state, sym, scope).map_or(VarFlags::empty(), |s| s.flags);
    let attr = StoreAttr::of_elements(flags, ctx.state.core.options.dialect);
    let payload = match payload {
        ExpandedArray::Assoc(delta) => ExpandedArray::Assoc(delta.convert(ctx, attr)?),
        ExpandedArray::Indexed(delta) => ExpandedArray::Indexed(delta.convert(ctx, attr)?),
    };
    let existing = || lookup_target_slot(ctx.state, sym, scope).and_then(|s| s.value.as_ref());
    let is_bash = ctx.state.core.options.dialect == osh_core::DialectId::Bash;
    let built = match payload {
        ExpandedArray::Assoc(delta) => {
            let mut map = match existing() {
                Some(Value::AssocArray(old)) if append => (**old).clone(),
                _ => FxHashMap::default(),
            };
            apply_assoc_delta(&mut map, delta, attr, false);
            Ok(Value::AssocArray(Arc::new(map)))
        }
        ExpandedArray::Indexed(delta) if is_bash => {
            build_bash_sparse_decl(existing(), append, delta, attr)
        }
        ExpandedArray::Indexed(delta) => {
            let elems = if append {
                promote_existing_to_dense(existing()).0
            } else {
                Vec::new()
            };
            let ksh_zero = ctx
                .state
                .core
                .options
                .get(osh_core::OptId::KshZeroSubscript);
            apply_dense_decl(
                name,
                elems,
                delta,
                ctx.state.core.options.array_base(),
                ksh_zero,
            )
        }
    };
    let val = match built {
        Ok(val) => val,
        Err(msg) => {
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(ExitStatus::FAILURE);
        }
    };

    let core = &mut ctx.state.core;
    let set_res = core.scopes.set_var(sym, val, scope, &core.options);
    set_res.map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    if matches!(name.as_bytes(), b"PATH" | b"path") {
        ctx.state.core.path_table.clear();
    }
    Ok(ExitStatus::SUCCESS)
}

fn resolve_indexed_pos(
    name: &SmallBytes,
    idx: i64,
    len: usize,
    base: ArrayBase,
    ksh_zero: bool,
) -> Result<usize, String> {
    let var = String::from_utf8_lossy(name.as_bytes());
    let pos = if idx < 0 {
        usize::try_from(idx.unsigned_abs())
            .ok()
            .and_then(|d| len.checked_sub(d))
            .ok_or_else(|| format!("{var}: [{idx}]: bad array subscript"))?
    } else if base == ArrayBase::OneBased {
        if idx == 0 {
            if ksh_zero {
                0
            } else {
                return Err(format!("{var}: [{idx}]: bad array subscript"));
            }
        } else {
            usize::try_from(idx - 1)
                .map_err(|_| format!("{var}: [{idx}]: array subscript out of range"))?
        }
    } else {
        usize::try_from(idx).map_err(|_| format!("{var}: [{idx}]: array subscript out of range"))?
    };
    let needed = pos
        .checked_add(1)
        .ok_or_else(|| format!("{var}: [{idx}]: array subscript out of range"))?;
    if needed > MAX_DENSE_ARRAY_LEN {
        return Err(format!(
            "{var}: [{idx}]: array subscript exceeds maximum dense array length ({MAX_DENSE_ARRAY_LEN})"
        ));
    }
    Ok(pos)
}

/// Applies an initializer to the elements of a dense array and checks its subscripts.
fn apply_dense_decl(
    name: &SmallBytes,
    mut elems: Vec<SmallBytes>,
    delta: IndexedInitDelta,
    base: ArrayBase,
    ksh_zero: bool,
) -> Result<Value, String> {
    let ops = match delta {
        IndexedInitDelta::Values(values) => values.into_iter().map(IndexedInitOp::Push).collect(),
        IndexedInitDelta::Ops(ops) => ops,
    };
    let mut next_pos = elems.len();
    for op in ops {
        let (pos, val, append) = match op {
            IndexedInitOp::Push(field) => (next_pos, field, false),
            IndexedInitOp::Keyed { idx, val, append } => {
                let pos = resolve_indexed_pos(name, idx, elems.len(), base, ksh_zero)?;
                (pos, val, append)
            }
        };
        let needed = pos
            .checked_add(1)
            .filter(|&n| n <= MAX_DENSE_ARRAY_LEN)
            .ok_or_else(|| {
                format!(
                    "{}: array length exceeds maximum dense array length ({MAX_DENSE_ARRAY_LEN})",
                    String::from_utf8_lossy(name.as_bytes()),
                )
            })?;
        if needed > elems.len() {
            elems.resize(needed, SmallBytes::empty());
        }
        elems[pos] = if append {
            StoreAttr::Plain.append(&elems[pos], &val)
        } else {
            val
        };
        next_pos = needed;
    }
    Ok(Value::DenseArray(elems))
}

fn array_target_scope(state: &ShellState, cmd_name: &[u8], is_global: bool) -> AssignScope {
    if is_global {
        // Zsh `-g` resolves to the innermost visible parameter; Bash `-g` to the global frame.
        match state.core.options.dialect {
            osh_core::DialectId::Bash => AssignScope::Global,
            _ => AssignScope::Default,
        }
    } else if matches!(cmd_name, b"declare" | b"typeset" | b"local") {
        if state.in_function() {
            AssignScope::Local
        } else {
            AssignScope::Global
        }
    } else {
        AssignScope::Default
    }
}

fn lookup_target_slot(state: &ShellState, sym: Symbol, scope: AssignScope) -> Option<&VarSlot> {
    let target = state
        .core
        .scopes
        .resolve_nameref_for_declare(
            sym,
            scope == AssignScope::Local,
            scope == AssignScope::Global,
        )
        .ok()
        .map_or(sym, |(t, _, _, _)| t);
    if target != sym {
        return state.core.scopes.get(target);
    }
    let frame = match scope {
        AssignScope::Global => state.core.scopes.global_frame(),
        AssignScope::Local => &state.core.scopes.frames[state.core.scopes.active_local_frame_idx()],
        _ => return state.core.scopes.get(sym),
    };
    let idx = frame.find_slot(sym)?;
    match &frame.slots[idx] {
        ScopeCell::Slot(slot) => Some(slot),
        _ => None,
    }
}

fn lookup_target_or_inherited_slot(
    state: &ShellState,
    sym: Symbol,
    target_scope: AssignScope,
    is_inherit: bool,
    is_global: bool,
) -> Option<&VarSlot> {
    lookup_target_slot(state, sym, target_scope).or_else(|| {
        (!is_global
            && target_scope == AssignScope::Local
            && (is_inherit || state.get_bash_shopt("localvar_inherit") == Some(true)))
        .then(|| state.core.scopes.get(sym))
        .flatten()
    })
}

fn resolve_operand_is_assoc(
    state: &ShellState,
    sym: Symbol,
    target_scope: AssignScope,
    hdr: &DeclHeaderInfo<'_>,
) -> bool {
    if hdr.is_assoc {
        return true;
    }
    if hdr.is_array {
        return false;
    }
    lookup_target_or_inherited_slot(state, sym, target_scope, hdr.is_inherit, hdr.is_global)
        .is_some_and(|slot| {
            matches!(slot.value, Some(Value::AssocArray(_)))
                || (slot.value.is_none() && slot.flags.contains(VarFlags::ASSOC))
        })
}

fn parse_decl_header<'a>(cmd_name: &'a [u8], flags: &[SmallBytes]) -> DeclHeaderInfo<'a> {
    let mut is_readonly = cmd_name == b"readonly";
    let mut is_nameref = false;
    let mut is_inherit = false;
    let mut is_global = false;
    let mut is_assoc = false;
    let mut is_array = false;
    let mut past_double_dash = false;
    for f in flags {
        let b = f.as_bytes();
        if !past_double_dash && b == b"--" {
            past_double_dash = true;
            continue;
        }
        if !past_double_dash && b.len() >= 2 && matches!(b[0], b'-' | b'+') {
            let enable = b[0] == b'-';
            for &c in &b[1..] {
                match c {
                    b'r' if enable => is_readonly = true,
                    b'n' if enable && !matches!(cmd_name, b"export" | b"readonly") => {
                        is_nameref = true;
                    }
                    b'I' => is_inherit = enable,
                    b'g' => is_global = enable,
                    b'A' => {
                        is_assoc = enable;
                        if enable {
                            is_array = false;
                        }
                    }
                    b'a' => {
                        is_array = enable;
                        if enable {
                            is_assoc = false;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let (pre_cmd, pre_flags) = if !is_readonly && !is_nameref {
        (cmd_name, flags.to_vec())
    } else {
        let mut pre_flags = Vec::with_capacity(flags.len() + 1);
        let pre_cmd = if cmd_name == b"readonly" {
            b"declare".as_slice()
        } else {
            cmd_name
        };
        let mut past_double_dash = false;
        for f in flags {
            let b = f.as_bytes();
            if !past_double_dash && b == b"--" {
                past_double_dash = true;
            } else if !past_double_dash
                && b.starts_with(b"-")
                && ((is_readonly && b.contains(&b'r')) || (is_nameref && b.contains(&b'n')))
            {
                let stripped: Vec<u8> = b
                    .iter()
                    .copied()
                    .filter(|&c| !((is_readonly && c == b'r') || (is_nameref && c == b'n')))
                    .collect();
                if stripped.len() > 1 {
                    pre_flags.push(SmallBytes::from(stripped));
                }
                continue;
            }
            pre_flags.push(f.clone());
        }
        (pre_cmd, pre_flags)
    };
    DeclHeaderInfo {
        is_readonly,
        is_nameref,
        is_inherit,
        is_global,
        is_assoc,
        is_array,
        pre_cmd,
        pre_flags,
    }
}
