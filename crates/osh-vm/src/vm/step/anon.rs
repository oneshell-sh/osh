//! Anonymous function call dispatch (`Op::CallAnonFunc`).

use std::sync::Arc;

use osh_core::{OptId, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::bytecode::compile_hir_subroot;
use crate::error::VmError;
use crate::expand::expand_word_fields;
use crate::redir::SavedFdFrame;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::{CallFrame, ExecCtx, ShellVm};

/// Executes `Op::CallAnonFunc`, pushing a heap call frame with optional `function -T` tracing.
#[expect(
    clippy::too_many_arguments,
    reason = "anonymous function dispatch needs frame stack and execution context"
)]
pub(crate) fn exec_call_anon<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    frames: &mut Vec<CallFrame>,
    unit: &Arc<HirUnit>,
    stmt_id: StmtId,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let Some((
        Stmt::AnonFunc {
            body, args, traced, ..
        },
        _,
    )) = unit.stmt(stmt_id)
    else {
        return Ok(());
    };
    let anon_traced = *traced;
    if super::current_function_depth(state) >= super::effective_funcnest(vm, state) {
        return Err(VmError::MaxCallDepth);
    }
    vm.push_proc_sub_scope();
    let mut expanded_args = Vec::with_capacity(args.len());
    let expand_res: Result<(), VmError> = (|| {
        let mut ctx = ExecCtx::new(state, world, builtins, host, vm);
        for &w in args {
            expanded_args.extend(expand_word_fields(&mut ctx, unit, w)?);
        }
        Ok(())
    })();
    let (psubs, temps) = vm.pop_proc_sub_scope(state);
    let anon_chunk =
        match expand_res.and_then(|()| compile_hir_subroot(Arc::clone(unit), *body, None, None)) {
            Ok(c) => c,
            Err(err) => {
                vm.cleanup_proc_subs(state, world, (psubs, temps));
                return Err(err);
            }
        };
    crate::vm::xtrace::emit_line(state, world, host, b"'(anon)'");
    let saved_xtrace = anon_traced.then(|| {
        let prev = (
            state.core.options.get(OptId::Xtrace),
            state.core.xtrace_local,
        );
        let _ = state.set_zsh_option("xtrace", true);
        state.core.xtrace_local = true;
        prev
    });
    let anon_last_arg = expanded_args.last().cloned().unwrap_or_default();
    let anon_sym = state.intern_str("(anon)");
    crate::vm::sticky::push_call_site(state, Some(anon_sym));
    state.core.eval_context.push(SmallBytes::from("shfunc"));
    state.push_function_frame(anon_sym, unit.dialect, expanded_args);
    let mut saved_redirs = SavedFdFrame::new();
    saved_redirs.extend_proc_subs(psubs);
    let mut cf = CallFrame::new_function(anon_chunk, saved_redirs, false);
    cf.saved_optind = crate::vm::unwind::save_zsh_getopts_for_call(vm, state, unit.dialect);
    (cf.caller_temp_files, cf.saved_xtrace, cf.saved_underscore) =
        (temps, saved_xtrace, Some(anon_last_arg));
    (cf.pushed_eval_context, cf.pushed_call_trace) = (true, true);
    if let Some(ref mut zp) = state.session.zprof {
        let label = if state.core.current_lineno > 0 {
            let src = state
                .core
                .current_source_file
                .as_ref()
                .map(|s| s.as_bytes())
                .filter(|b| !b.is_empty())
                .or_else(|| {
                    (!state.core.zsh_name.is_empty()).then(|| state.core.zsh_name.as_bytes())
                })
                .unwrap_or(b"zsh");
            let mut buf = Vec::with_capacity(src.len() + 20);
            buf.extend_from_slice(b"(anon) [");
            buf.extend_from_slice(src);
            buf.push(b':');
            buf.extend_from_slice(state.core.current_lineno.to_string().as_bytes());
            buf.push(b']');
            SmallBytes::from(buf)
        } else {
            SmallBytes::from("(anon)")
        };
        zp.enter(label, osh_state::monotonic_to_ns(world.monotonic_now()));
        cf.zprof_active = true;
    }
    frames.push(cf);
    Ok(())
}
