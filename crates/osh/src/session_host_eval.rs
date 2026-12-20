//! [`EvalHost`] trait implementation for [`SessionHost`].

use osh_builtins::BuiltinRegistry;
use osh_core::{AliasMode, DialectId, ExitStatus, SmallBytes};
use osh_hir::HirUnit;
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld, stack_bounds};
use osh_vm::{ArithVal, ControlFlow, EvalHost, FileStamp, VmError};

use crate::bc_cache::{
    FileCacheCtx, disabled_reswords_fp, encode_recorded_bundle, read_file_with_meta_via_world,
    write_file_via_world,
};
use crate::session_host::{ParseOrigin, SessionHost};

/// How deep `eval`, `source` and trap commands can nest if the stack has room, as in Zsh.
const MAX_EVAL_DEPTH: u32 = 1000;

/// The depth at which to look up how much stack there is, which takes too long for every `eval`.
/// A stack of 2 MiB, the default for a thread, has room for more than this in any build.
const CHECK_STACK_DEPTH: u32 = 24;

/// How much more stack to use if the system does not say how much there is.
const UNKNOWN_STACK_ROOM: usize = 4 << 20;

impl SessionHost {
    /// Enters a nested evaluation, or fails if it could overflow the native stack. The caller
    /// decrements `eval_depth` when it is done.
    fn enter_eval(&mut self) -> Result<(), VmError> {
        if self.eval_depth >= CHECK_STACK_DEPTH {
            let local = 0u8;
            let here = &raw const local as usize;
            if self.eval_depth == CHECK_STACK_DEPTH {
                // A quarter is for whatever runs inside the innermost evaluation.
                self.eval_stack_floor = stack_bounds().map_or_else(
                    || here.saturating_sub(UNKNOWN_STACK_ROOM),
                    |bounds| bounds.start + bounds.len() / 4,
                );
            }
            if self.eval_depth >= MAX_EVAL_DEPTH || here < self.eval_stack_floor {
                return Err(VmError::MaxCallDepth);
            }
        }
        self.eval_depth += 1;
        Ok(())
    }
}

impl<W: OsWorld> EvalHost<W> for SessionHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        self.enter_eval()?;
        let prev_dialect = state.policy.dialect;
        if prev_dialect != dialect {
            state.policy_mut().dialect = dialect;
        }
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_batch(
            state,
            world,
            &mut nested_vm,
            &mut builtins,
            source,
            // Only the lines that a user types depend on the option.
            dialect == DialectId::Zsh,
            ParseOrigin::Eval,
        );
        self.return_vm(nested_vm);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        self.eval_depth -= 1;
        res
    }

    fn source_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        path: &SmallBytes,
        dialect: Option<DialectId>,
        args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        let (bytes, meta) = read_file_with_meta_via_world(world, path.as_bytes())?;
        self.enter_eval()?;
        let zwc_prefix = state.diag_prefix(None);
        let target_dialect = dialect.unwrap_or(state.policy.dialect);
        let prev_source = state.current_source_file.replace(path.clone());
        let prev_script_name = state.script_name.replace(path.clone());
        let prev_lineno = state.current_lineno;
        state.current_lineno = 1;
        let prev_line_base = std::mem::take(&mut state.text_line_base);
        state.eval_context.push(SmallBytes::from("file"));
        let prev_arg0 = if state.get_zsh_option("function_argzero").unwrap_or(true) {
            Some(std::mem::replace(&mut state.arg0, path.clone()))
        } else {
            None
        };
        let prev_positional = if args.is_empty() {
            None
        } else {
            let old = state.scopes.positional_params().to_vec();
            state.scopes.set_positional_params(args.to_vec());
            Some(old)
        };
        let saved_options = (state.policy.dialect != target_dialect).then(|| {
            let saved = state.save_options();
            state.switch_dialect_options(target_dialect);
            saved
        });
        let uninherited_traps = (state.policy.dialect == DialectId::Bash
            && !state.traps.is_empty())
        .then(|| state.take_uninherited_traps(false));
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let fctx = meta.map(|m| FileCacheCtx {
            path: path.as_bytes(),
            meta: m,
            diag_prefix: &zwc_prefix,
        });
        let res = self.eval_incremental(
            state,
            world,
            &mut nested_vm,
            &mut builtins,
            &bytes,
            true,
            fctx,
        );
        self.return_vm(nested_vm);
        if let Some(saved) = saved_options {
            state.restore_options(saved);
        }
        state.eval_context.pop();
        state.current_lineno = prev_lineno;
        state.text_line_base = prev_line_base;
        state.current_source_file = prev_source;
        state.script_name = prev_script_name;
        if let Some(prev) = prev_arg0 {
            state.arg0 = prev;
        }
        if let Some(old) = prev_positional {
            let after = state.scopes.positional_params();
            if after == args || (after.len() < args.len() && args.ends_with(after)) {
                state.scopes.set_positional_params(old);
            }
        }
        self.eval_depth -= 1;
        let out = match res {
            Err(VmError::Control(ControlFlow::Return(status))) => {
                state.last_status = status;
                Ok(status)
            }
            other => other,
        };
        let return_trap = state
            .traps
            .get(osh_state::TrapTrigger::Return)
            .or_else(|| {
                uninherited_traps
                    .as_ref()
                    .and_then(|t| t.get(osh_state::TrapTrigger::Return))
            })
            .cloned();
        if let Ok(st) = out
            && state.policy.dialect == DialectId::Bash
            && let Some(action) = return_trap
        {
            state.last_status = st;
            let source_site = state
                .call_trace
                .last()
                .is_some_and(|s| s.callee.is_none())
                .then(|| state.call_trace.pop())
                .flatten();
            let ret = osh_vm::run_return_trap(action, state, world, self);
            if let Some(site) = source_site {
                state.call_trace.push(site);
            }
            if let Ok(Some(ControlFlow::Return(r))) = ret {
                state.last_status = r;
            }
        }
        if let Some(taken) = uninherited_traps {
            state.traps.restore_uninherited(taken);
        }
        out
    }

    fn is_set(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: &[u8],
    ) -> Result<bool, VmError> {
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.is_set(state, world, &mut builtins, self, text);
        self.return_vm(nested_vm);
        res
    }

    fn expand_text(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: SmallBytes,
    ) -> Result<SmallBytes, VmError> {
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.expand_text(state, world, &mut builtins, self, text);
        self.return_vm(nested_vm);
        res
    }

    fn param_elements(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        name: &[u8],
        keys: bool,
    ) -> Result<Vec<SmallBytes>, VmError> {
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.param_elements(state, world, &mut builtins, self, name, keys);
        self.return_vm(nested_vm);
        res
    }

    fn eval_arith(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: &[u8],
    ) -> Result<ArithVal, VmError> {
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.eval_arith_text(state, world, &mut builtins, self, text);
        self.return_vm(nested_vm);
        res
    }

    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        self.enter_eval()?;
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.exec_hir(state, world, &mut builtins, self, unit);
        self.return_vm(nested_vm);
        self.eval_depth -= 1;
        res
    }

    fn eval_autoload_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        path: &SmallBytes,
        meta: FileMeta,
        source: &[u8],
        wrapped: bool,
    ) -> Result<ExitStatus, VmError> {
        let prev_dialect = state.policy.dialect;
        if prev_dialect != dialect {
            state.policy_mut().dialect = dialect;
        }
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_autoload_file(
            state,
            world,
            &mut nested_vm,
            &mut builtins,
            path.as_bytes(),
            meta,
            source,
            wrapped,
        );
        self.return_vm(nested_vm);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        res
    }

    fn compile_zwc_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        src_path: &SmallBytes,
        zwc_path: &SmallBytes,
        unaliased: bool,
    ) -> Result<ExitStatus, VmError> {
        let (bytes, meta_opt) = read_file_with_meta_via_world(world, src_path.as_bytes())?;
        let meta = meta_opt.unwrap_or(FileMeta {
            size: bytes.len() as u64,
            is_file: true,
            ..FileMeta::default()
        });
        let source_id = self.alloc_source_id();
        let mut syntax_opts = state.syntax;
        syntax_opts.interactive_comments = true;
        if unaliased {
            syntax_opts.alias_mode = AliasMode::Disabled;
        }
        let alias_fp = if unaliased {
            0
        } else {
            self.current_alias_content_fp(state)
        };
        let dis_fp = disabled_reswords_fp(&state.disabled_reswords);
        let recorded = self.parse_compile_batch(
            state,
            source_id,
            &bytes,
            syntax_opts,
            alias_fp,
            dis_fp,
            !unaliased,
            Some((src_path.as_bytes(), false)),
            ParseOrigin::Eval,
        )?;
        let stamp = FileStamp::from_meta_and_bytes(meta, &bytes);
        let encoded = encode_recorded_bundle(stamp, &recorded, &state.interner);
        write_file_via_world(world, zwc_path.as_bytes(), &encoded)?;
        Ok(ExitStatus::SUCCESS)
    }

    fn ensure_history_loaded(&mut self, state: &mut ShellState, world: &mut W) {
        if self.interactive_hist_enabled {
            self.hist_tracker.ensure_started_for_scope(state, world);
        }
    }

    fn is_history_file_write_protected(&self, file_id: Option<(u64, u64)>, path: &[u8]) -> bool {
        self.interactive_hist_enabled && self.hist_tracker.is_write_protected(file_id, path)
    }

    fn mark_history_file_loaded(&mut self, file_id: Option<(u64, u64)>, path: &[u8]) {
        if self.interactive_hist_enabled {
            self.hist_tracker.clear_unreadable(file_id, path);
        }
    }
}
