//! Unified 2-phase execution of [`DeclCmd`] (`declare`/`typeset`/`local`/`export`/`readonly`
//! with compound array assignments) as one logical builtin operation.

use osh_core::{ArrayBase, ExitStatus, SmallBytes, Symbol};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, DeclCmd, DeclOperand, HirUnit,
    Stmt, StmtId,
};
use osh_state::{ScopeCell, ScopeFrame, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::apply_redirs;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::AssignOutcome;

const MAX_DENSE_ARRAY_LEN: usize = 1_048_576;

struct DeclHeaderInfo<'a> {
    is_readonly: bool,
    is_global: bool,
    is_assoc: bool,
    is_array: bool,
    pre_cmd: &'a [u8],
    pre_flags: Vec<SmallBytes>,
}

enum ExpandedIndexedOp {
    Push(SmallBytes),
    Keyed {
        idx: i64,
        val: SmallBytes,
        append: bool,
    },
}

enum ExpandedArrayPayload {
    AssocPairs(Vec<SmallBytes>),
    AssocKeyed(Vec<(SmallBytes, SmallBytes, bool)>),
    IndexedValues(Vec<SmallBytes>),
    IndexedOps(Vec<ExpandedIndexedOp>),
}

struct ExpandedDeclPlan {
    header_words: Vec<SmallBytes>,
    operands: Vec<ExpandedDeclOperand>,
}

enum ExpandedDeclOperand {
    Word(Vec<SmallBytes>),
    ArrayFinalize {
        name: SmallBytes,
        pre_status: ExitStatus,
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

    let redir_res = apply_redirs(ctx, unit, &cmd.redirs);
    let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
    let mut saved_redirs = match redir_res {
        Ok(s) => s,
        Err(err @ (VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_))) => {
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            return Err(err);
        }
        Err(err) => {
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            crate::vm::xtrace::write_diag_stderr(
                ctx.state,
                ctx.world,
                None,
                err.to_string().as_bytes(),
            );
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(());
        }
    };
    saved_redirs.extend_proc_subs(psubs);

    let run_res = match expanded {
        None => Ok(ExitStatus::SUCCESS),
        Some(plan) => run_decl_phase2(ctx, unit, cmd, &plan.header_words, plan.operands),
    };
    let restore_res = saved_redirs.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    match run_res {
        Ok(agg_status) => {
            restore_res?;
            ctx.state.last_status = agg_status;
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
    for op in &cmd.operands {
        match op {
            DeclOperand::Word(wid) => {
                expanded_ops.push(ExpandedDeclOperand::Word(expand_word_fields(
                    ctx, unit, *wid,
                )?));
            }
            DeclOperand::Array(arr_a) => match arr_a.target {
                AssignTarget::Var(sym) => {
                    let name = ctx.state.interner.resolve_small(sym).clone();
                    let is_assoc = resolve_operand_is_assoc(ctx.state, sym, target_scope, &hdr);
                    let payload = match &arr_a.rhs {
                        AssignRhs::Array(items) => {
                            expand_array_payload(ctx, unit, items, is_assoc)?
                        }
                        AssignRhs::Scalar(w) => {
                            let s = expand_word_scalar(ctx, unit, *w)?;
                            ExpandedArrayPayload::IndexedValues(vec![s])
                        }
                    };
                    // Bash `W_COMPASSIGN`: compound array operands assign during word expansion
                    // (without applying `-r` yet) so later operands observe the array value
                    // while ordinary scalar `x=new` operands still wait for builtin dispatch.
                    call_args.clear();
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
                        commit_expanded_array(
                            ctx,
                            sym,
                            &name,
                            arr_a.append,
                            is_assoc,
                            payload,
                            target_scope,
                        )?
                    } else {
                        pre_st
                    };
                    expanded_ops.push(ExpandedDeclOperand::ArrayFinalize {
                        name,
                        pre_status: op_status,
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
    }))
}

fn run_decl_phase2<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &DeclCmd,
    header_words: &[SmallBytes],
    expanded_ops: Vec<ExpandedDeclOperand>,
) -> Result<ExitStatus, VmError> {
    let Some((cmd_word, flags)) = header_words.split_first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    let cmd_name = cmd_word.as_bytes();
    let hdr = parse_decl_header(cmd_name, flags);

    let has_temp_env = !cmd.assigns.is_empty();
    let mut agg_status = ExitStatus::SUCCESS;
    if has_temp_env {
        ctx.state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        match apply_assignments(ctx, unit, &cmd.assigns, true) {
            Ok(AssignOutcome::Ok) => {}
            Ok(AssignOutcome::AbortCommand) => {
                let _ = ctx.state.scopes.pop_frame();
                return Ok(ExitStatus::FAILURE);
            }
            Err(VmError::State(err)) => {
                let msg = err.format_with_interner(&ctx.state.interner);
                crate::vm::xtrace::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                let _ = ctx.state.scopes.pop_frame();
                return Ok(ExitStatus::FAILURE);
            }
            Err(err) => {
                let _ = ctx.state.scopes.pop_frame();
                return Err(err);
            }
        }
    }

    let commit_res = commit_decl_operands(
        ctx,
        unit,
        cmd_name,
        flags,
        &hdr,
        expanded_ops,
        &mut agg_status,
    );

    if has_temp_env {
        let _ = ctx.state.scopes.pop_frame();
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
            ExpandedDeclOperand::ArrayFinalize { name, pre_status } => {
                if !pre_status.is_success() {
                    *agg_status = pre_status;
                    continue;
                }
                if hdr.is_readonly {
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
                        let msg = err.format_with_interner(&ctx.state.interner);
                        crate::vm::xtrace::write_diag_stderr(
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

fn expand_array_payload<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
    is_assoc: bool,
) -> Result<ExpandedArrayPayload, VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    if is_assoc {
        let has_positional = items.iter().any(|it| matches!(it, ArrayInitItem::Value(_)));
        if has_keyed && has_positional {
            return Err(VmError::Runtime(
                "bad [key]=value syntax for associative array".to_owned(),
            ));
        }
        if has_keyed {
            let mut ops = Vec::with_capacity(items.len());
            for item in items {
                if let ArrayInitItem::Keyed { key, value, append } = item {
                    let k = expand_assoc_key_word(ctx, unit, *key)?;
                    let v = expand_word_scalar(ctx, unit, *value)?;
                    ops.push((k, v, *append));
                }
            }
            return Ok(ExpandedArrayPayload::AssocKeyed(ops));
        }
        let mut flat = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Value(w) = item {
                flat.extend(expand_word_fields(ctx, unit, *w)?);
            }
        }
        if !flat.len().is_multiple_of(2) {
            return Err(VmError::Runtime(
                "bad set of key/value pairs for associative array".to_owned(),
            ));
        }
        return Ok(ExpandedArrayPayload::AssocPairs(flat));
    }

    if !has_keyed {
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Value(w) = item {
                values.extend(expand_word_fields(ctx, unit, *w)?);
            }
        }
        return Ok(ExpandedArrayPayload::IndexedValues(values));
    }
    let mut ops = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ArrayInitItem::Value(w) => {
                for field in expand_word_fields(ctx, unit, *w)? {
                    ops.push(ExpandedIndexedOp::Push(field));
                }
            }
            ArrayInitItem::Keyed { key, value, append } => {
                let k_str = expand_word_scalar(ctx, unit, *key)?;
                let idx = coerce_scalar_to_arith(ctx, k_str.as_bytes(), 0)?.to_int();
                let val = expand_word_scalar(ctx, unit, *value)?;
                ops.push(ExpandedIndexedOp::Keyed {
                    idx,
                    val,
                    append: *append,
                });
            }
        }
    }
    Ok(ExpandedArrayPayload::IndexedOps(ops))
}

fn commit_expanded_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    name: &SmallBytes,
    append: bool,
    is_assoc: bool,
    payload: ExpandedArrayPayload,
    scope: AssignScope,
) -> Result<ExitStatus, VmError> {
    let val = if is_assoc {
        let mut map = if append {
            match lookup_target_slot(ctx.state, sym, scope).and_then(|s| s.value.as_ref()) {
                Some(Value::AssocArray(old)) => (**old).clone(),
                _ => FxHashMap::default(),
            }
        } else {
            FxHashMap::default()
        };
        match payload {
            ExpandedArrayPayload::AssocPairs(flat) => {
                map.reserve(flat.len() / 2);
                let mut iter = flat.into_iter();
                while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
                    map.insert(k, v);
                }
            }
            ExpandedArrayPayload::AssocKeyed(ops) => {
                map.reserve(ops.len());
                for (k, v, item_append) in ops {
                    if item_append && let Some(existing) = map.get_mut(&k) {
                        *existing = concat_small_bytes(existing.as_bytes(), v.as_bytes());
                    } else {
                        map.insert(k, v);
                    }
                }
            }
            ExpandedArrayPayload::IndexedValues(_) | ExpandedArrayPayload::IndexedOps(_) => {}
        }
        Value::AssocArray(Box::new(map))
    } else if ctx.state.policy.dialect == osh_core::DialectId::Bash {
        use crate::vm::assign::array_init as ai;
        let existing = lookup_target_slot(ctx.state, sym, scope).and_then(|s| s.value.as_ref());
        let delta = match payload {
            ExpandedArrayPayload::IndexedValues(v) => Some(ai::IndexedInitDelta::Values(v)),
            ExpandedArrayPayload::IndexedOps(ops) => Some(ai::IndexedInitDelta::Ops(
                ops.into_iter()
                    .map(|op| match op {
                        ExpandedIndexedOp::Push(v) => ai::IndexedInitOp::Push(v),
                        ExpandedIndexedOp::Keyed { idx, val, append } => {
                            ai::IndexedInitOp::Keyed { idx, val, append }
                        }
                    })
                    .collect(),
            )),
            ExpandedArrayPayload::AssocPairs(_) | ExpandedArrayPayload::AssocKeyed(_) => None,
        };
        match ai::build_bash_sparse_decl(existing, append, delta) {
            Ok(v) => v,
            Err(msg) => {
                crate::vm::xtrace::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else {
        let mut elems = if append {
            match lookup_target_slot(ctx.state, sym, scope).and_then(|s| s.value.as_ref()) {
                Some(Value::DenseArray(old)) => old.clone(),
                Some(Value::Scalar(s)) => vec![s.clone()],
                Some(Value::Integer(n)) => vec![SmallBytes::from(n.to_string())],
                Some(Value::Float(f)) => vec![SmallBytes::from(format!("{f}"))],
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let base = ctx.state.policy.array_base;
        let ksh_zero = ctx.state.hot_opt(osh_state::HotOptions::KSH_ZERO_SUBSCRIPT);
        let bounds_res = match payload {
            ExpandedArrayPayload::IndexedValues(values) => {
                if elems
                    .len()
                    .checked_add(values.len())
                    .is_none_or(|n| n > MAX_DENSE_ARRAY_LEN)
                {
                    Err(format!(
                        "{}: array length exceeds maximum dense array length ({MAX_DENSE_ARRAY_LEN})",
                        String::from_utf8_lossy(name.as_bytes()),
                    ))
                } else {
                    elems.extend(values);
                    Ok(())
                }
            }
            ExpandedArrayPayload::IndexedOps(ops) => {
                apply_indexed_ops(name, &mut elems, ops, base, ksh_zero)
            }
            ExpandedArrayPayload::AssocPairs(_) | ExpandedArrayPayload::AssocKeyed(_) => Ok(()),
        };
        if let Err(msg) = bounds_res {
            crate::vm::xtrace::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(ExitStatus::FAILURE);
        }
        Value::DenseArray(elems)
    };

    ctx.state
        .scopes
        .set_var(sym, val, scope, &ctx.state.policy)
        .map_err(|e| VmError::Runtime(e.format_with_interner(&ctx.state.interner)))?;
    if matches!(name.as_bytes(), b"PATH" | b"path") {
        ctx.state.path_cache.clear();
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

fn apply_indexed_ops(
    name: &SmallBytes,
    elems: &mut Vec<SmallBytes>,
    ops: Vec<ExpandedIndexedOp>,
    base: ArrayBase,
    ksh_zero: bool,
) -> Result<(), String> {
    let mut next_pos = elems.len();
    for op in ops {
        let (pos, val, append) = match op {
            ExpandedIndexedOp::Push(field) => (next_pos, field, false),
            ExpandedIndexedOp::Keyed { idx, val, append } => {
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
            concat_small_bytes(elems[pos].as_bytes(), val.as_bytes())
        } else {
            val
        };
        next_pos = needed;
    }
    Ok(())
}

fn concat_small_bytes(a: &[u8], b: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    SmallBytes::from(out)
}

fn array_target_scope(state: &ShellState, cmd_name: &[u8], is_global: bool) -> AssignScope {
    if is_global {
        // Zsh `-g` resolves to the innermost visible parameter; Bash `-g` to the global frame.
        match state.policy.dialect {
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
    match scope {
        AssignScope::Global => {
            let frame = state.scopes.global_frame();
            let idx = frame.find_slot(sym)?;
            match &frame.slots[idx] {
                ScopeCell::Slot(slot) => Some(slot),
                _ => None,
            }
        }
        AssignScope::Local => {
            let frame = &state.scopes.frames[state.scopes.active_local_frame_idx()];
            let idx = frame.find_slot(sym)?;
            match &frame.slots[idx] {
                ScopeCell::Slot(slot) => Some(slot),
                _ => None,
            }
        }
        _ => state.scopes.get(sym, state.policy.scope_mode),
    }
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
    lookup_target_slot(state, sym, target_scope).is_some_and(|slot| {
        matches!(slot.value, Some(Value::AssocArray(_)))
            || (slot.value.is_none() && slot.flags.contains(VarFlags::ASSOC))
    })
}

fn parse_decl_header<'a>(cmd_name: &'a [u8], flags: &[SmallBytes]) -> DeclHeaderInfo<'a> {
    let mut is_readonly = cmd_name == b"readonly";
    let mut is_global = cmd_name == b"readonly";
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

    if !is_readonly {
        return DeclHeaderInfo {
            is_readonly,
            is_global,
            is_assoc,
            is_array,
            pre_cmd: cmd_name,
            pre_flags: flags.to_vec(),
        };
    }

    let mut pre_flags = Vec::with_capacity(flags.len() + 1);
    let pre_cmd = if cmd_name == b"readonly" {
        pre_flags.push(SmallBytes::from("-g"));
        b"declare".as_slice()
    } else {
        cmd_name
    };
    past_double_dash = false;
    for f in flags {
        let b = f.as_bytes();
        if !past_double_dash && b == b"--" {
            past_double_dash = true;
            pre_flags.push(f.clone());
            continue;
        }
        if !past_double_dash && b.starts_with(b"-") && b.contains(&b'r') {
            let stripped: Vec<u8> = b.iter().copied().filter(|&c| c != b'r').collect();
            if stripped.len() > 1 {
                pre_flags.push(SmallBytes::from(stripped));
            }
            continue;
        }
        pre_flags.push(f.clone());
    }
    DeclHeaderInfo {
        is_readonly,
        is_global,
        is_assoc,
        is_array,
        pre_cmd,
        pre_flags,
    }
}
