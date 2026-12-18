//! Unified execution of [`DeclCmd`] (`declare`/`typeset`/`local`/`export`/`readonly` with
//! compound array assignments) as one logical builtin operation.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::{AssignScope, AssignTarget, DeclCmd, DeclOperand, HirUnit, Stmt, StmtId};
use osh_state::{ScopeFrame, ScopeKind};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_fields;
use crate::redir::{apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::AssignOutcome;
use crate::vm::{ExecCtx, ShellVm};

/// Executes a [`Stmt::DeclCmd`] as a single atomic declaration builtin:
/// - applies redirections once around the entire command,
/// - expands and runs operands strictly in source order,
/// - skips empty word expansions so synthetic calls never dump shell variables,
/// - continues past recoverable operand errors while aggregating exit status,
/// - preserves array assignment success across failing command substitutions inside elements,
/// - evaluates prefix assignments (`EnvPrefix`) once inside a temporary environment frame.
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
    ctx.vm.push_proc_sub_scope();
    let redir_res = apply_redirs(ctx, unit, &cmd.redirs);
    let psubs = ctx.vm.pop_proc_sub_scope();
    let mut saved_redirs = match redir_res {
        Ok(s) => s,
        Err(err @ (VmError::Exit(_) | VmError::Control(_))) => {
            ShellVm::cleanup_proc_subs(ctx.world, psubs);
            return Err(err);
        }
        Err(err) => {
            ShellVm::cleanup_proc_subs(ctx.world, psubs);
            let _ = write_all_fd(ctx.world, Fd::STDERR, format!("osh: {err}\n").as_bytes());
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(());
        }
    };
    saved_redirs.extend_proc_subs(psubs);

    let run_res = run_decl_body(ctx, unit, cmd);
    let restore_res = saved_redirs.restore(ctx.world);
    match run_res {
        Ok(agg_status) => {
            restore_res?;
            ctx.state.last_status = agg_status;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn run_decl_body<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &DeclCmd,
) -> Result<ExitStatus, VmError> {
    let mut header_words: Vec<SmallBytes> = Vec::with_capacity(cmd.header.len());
    for &wid in &cmd.header {
        header_words.extend(expand_word_fields(ctx, unit, wid)?);
    }
    let Some((cmd_word, flags)) = header_words.split_first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    let cmd_name = cmd_word.as_bytes();
    let (is_readonly, pre_cmd, pre_flags) = split_predeclare_header(cmd_name, flags);

    let mut agg_status = ExitStatus::SUCCESS;
    let mut call_args: Vec<SmallBytes> = Vec::with_capacity(flags.len() + 2);

    for op in &cmd.operands {
        match op {
            DeclOperand::Word(wid) => {
                let fields = expand_word_fields(ctx, unit, *wid)?;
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
                    agg_status = st;
                }
            }
            DeclOperand::Array(arr_a) => {
                let name_sb = match arr_a.target {
                    AssignTarget::Var(sym) => Some(ctx.state.interner.resolve_small(sym).clone()),
                    AssignTarget::Subscript { .. } => None,
                };
                if let Some(ref name) = name_sb {
                    call_args.clear();
                    call_args.extend_from_slice(&pre_flags);
                    call_args.push(name.clone());
                    let pre_st = ctx
                        .builtins
                        .run_builtin(pre_cmd, &call_args, ctx.state, ctx.world, ctx.host)?;
                    if !pre_st.is_success() {
                        agg_status = pre_st;
                        continue;
                    }
                }
                let mut cloned = arr_a.clone();
                cloned.scope = AssignScope::Default;
                match apply_assignments(ctx, unit, &[cloned], false) {
                    Ok(AssignOutcome::Ok) => {}
                    Ok(AssignOutcome::AbortCommand) => {
                        agg_status = ExitStatus::FAILURE;
                        continue;
                    }
                    Err(VmError::State(err)) => {
                        let msg =
                            format!("osh: {}\n", err.format_with_interner(&ctx.state.interner));
                        let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                        agg_status = ExitStatus::FAILURE;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
                if is_readonly && let Some(name) = name_sb {
                    call_args.clear();
                    call_args.extend_from_slice(flags);
                    call_args.push(name);
                    let ro_st = ctx
                        .builtins
                        .run_builtin(cmd_name, &call_args, ctx.state, ctx.world, ctx.host)?;
                    if !ro_st.is_success() {
                        agg_status = ro_st;
                    }
                }
            }
        }
    }

    if !cmd.assigns.is_empty() {
        ctx.state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        let prefix_res = apply_assignments(ctx, unit, &cmd.assigns, true);
        let _ = ctx.state.scopes.pop_frame();
        match prefix_res {
            Ok(AssignOutcome::Ok) => {}
            Ok(AssignOutcome::AbortCommand) => agg_status = ExitStatus::FAILURE,
            Err(VmError::State(err)) => {
                let msg = format!("osh: {}\n", err.format_with_interner(&ctx.state.interner));
                let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                agg_status = ExitStatus::FAILURE;
            }
            Err(err) => return Err(err),
        }
    }

    Ok(agg_status)
}

fn split_predeclare_header<'a>(
    cmd_name: &'a [u8],
    flags: &[SmallBytes],
) -> (bool, &'a [u8], Vec<SmallBytes>) {
    let mut is_readonly = cmd_name == b"readonly";
    let mut past_double_dash = false;
    for f in flags {
        let b = f.as_bytes();
        if !past_double_dash && b == b"--" {
            past_double_dash = true;
            continue;
        }
        if !past_double_dash && b.starts_with(b"-") && b.contains(&b'r') {
            is_readonly = true;
        }
    }
    if !is_readonly {
        return (false, cmd_name, flags.to_vec());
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
    (true, pre_cmd, pre_flags)
}
