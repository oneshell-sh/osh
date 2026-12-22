//! [`EvalHost`] trait implementation for [`SessionHost`].

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{AliasMode, DialectId, ExitStatus, NulFreeBytes, SmallBytes};
use osh_hir::HirUnit;
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld, stack_bounds};
use osh_vm::{ArithVal, ControlFlow, EvalHost, FileStamp, VmError};

use crate::bc_cache::{
    FileCacheCtx, ZwcLoadResult, disabled_reswords_fp, encode_recorded_bundle_with_zwc,
    read_file_with_meta_via_world, try_load_zwc_deferred, write_file_atomic_via_world,
    write_zwc_corrupted_diag,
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

/// Joins a relative path onto an absolute `base` directory and collapses `.` / `..` lexically.
fn normalize_abs_path(base: &[u8], rel: &[u8]) -> SmallBytes {
    let mut parts: Vec<&[u8]> = Vec::new();
    for comp in base.split(|&b| b == b'/').chain(rel.split(|&b| b == b'/')) {
        match comp {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return SmallBytes::from("/");
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    SmallBytes::from(out)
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
        let prev_dialect = state.core.options.dialect;
        if prev_dialect != dialect {
            state.core.options.dialect = dialect;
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
        if state.core.options.dialect != prev_dialect {
            state.core.options.dialect = prev_dialect;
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
        let zwc_prefix = state.diag_prefix(None);
        let target_dialect = dialect.unwrap_or(state.core.options.dialect);
        let mut preloaded_zwc = None;
        let mut skip_zwc_probe = false;
        let can_try_deferred_zwc = target_dialect == DialectId::Zsh
            && !state.core.options.no_exec()
            && self.bc_cache.is_eligible(usize::MAX)
            && !std::env::var_os("OSH_NO_CACHE").is_some_and(|v| !v.is_empty() && v != "0")
            && state
                .core
                .traps
                .get(osh_state::TrapTrigger::Debug)
                .is_none();
        if can_try_deferred_zwc
            && let Ok(nfb) = NulFreeBytes::new(path.as_bytes())
            && let Ok(src_meta) = world.stat(&nfb)
            && src_meta.is_file
            && (src_meta.dev != 0 || src_meta.ino != 0)
        {
            let source_id = self.alloc_source_id();
            match try_load_zwc_deferred(
                world,
                path.as_bytes(),
                src_meta,
                source_id,
                Arc::make_mut(&mut state.core.interner),
            ) {
                ZwcLoadResult::Valid(entries) => preloaded_zwc = Some(entries),
                ZwcLoadResult::Corrupted { zwc_path, name } => {
                    write_zwc_corrupted_diag(
                        world,
                        &zwc_prefix,
                        zwc_path.as_bytes(),
                        name.as_bytes(),
                    );
                    skip_zwc_probe = true;
                }
                ZwcLoadResult::Absent | ZwcLoadResult::ForeignValid => skip_zwc_probe = true,
                ZwcLoadResult::Stale => {}
            }
        }
        let (bytes, meta) = if preloaded_zwc.is_some() {
            (Vec::new(), None)
        } else {
            read_file_with_meta_via_world(world, path.as_bytes())?
        };
        self.enter_eval()?;
        let source_path = if state.core.options.dialect == DialectId::Bash
            && state.get_bash_shopt("bash_source_fullpath") == Some(true)
            && !path.as_bytes().starts_with(b"/")
        {
            world
                .getcwd()
                .map(|cwd| normalize_abs_path(cwd.as_bytes(), path.as_bytes()))
                .unwrap_or_else(|_| path.clone())
        } else {
            path.clone()
        };
        let prev_source = state.core.current_source_file.replace(source_path.clone());
        let prev_script_name = state.core.script_name.replace(source_path);
        let prev_lineno = state.core.current_lineno;
        state.core.current_lineno = 1;
        let prev_line_base = std::mem::take(&mut state.core.text_line_base);
        state.core.eval_context.push(SmallBytes::from("file"));
        let prev_arg0 = if state.get_zsh_option("function_argzero").unwrap_or(true) {
            Some(std::mem::replace(&mut state.core.arg0, path.clone()))
        } else {
            None
        };
        let prev_positional = if args.is_empty() {
            None
        } else {
            let old = state.core.scopes.positional_params().to_vec();
            state.core.scopes.set_positional_params(args.to_vec());
            Some(old)
        };
        let saved_options = (state.core.options.dialect != target_dialect).then(|| {
            let saved = state.save_options();
            state.switch_dialect_options(target_dialect);
            saved
        });
        let uninherited_traps = (state.core.options.dialect == DialectId::Bash
            && !state.core.traps.is_empty())
        .then(|| state.take_uninherited_traps(false));
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = if let Some(entries) = preloaded_zwc {
            self.exec_zwc_entries(state, world, &mut nested_vm, &mut builtins, entries)
        } else {
            let fctx = meta.map(|m| FileCacheCtx {
                path: path.as_bytes(),
                meta: m,
                diag_prefix: &zwc_prefix,
                skip_zwc_probe,
            });
            self.eval_incremental(
                state,
                world,
                &mut nested_vm,
                &mut builtins,
                &bytes,
                true,
                fctx,
            )
        };
        self.return_vm(nested_vm);
        if let Some(saved) = saved_options {
            state.restore_options(saved);
        }
        state.core.eval_context.pop();
        state.core.current_lineno = prev_lineno;
        state.core.text_line_base = prev_line_base;
        state.core.current_source_file = prev_source;
        state.core.script_name = prev_script_name;
        if let Some(prev) = prev_arg0 {
            state.core.arg0 = prev;
        }
        if let Some(old) = prev_positional {
            let after = state.core.scopes.positional_params();
            if after == args || (after.len() < args.len() && args.ends_with(after)) {
                state.core.scopes.set_positional_params(old);
            }
        }
        self.eval_depth -= 1;
        let out = match res {
            Err(VmError::Control(ControlFlow::Return(status))) => {
                state.core.last_status = status;
                Ok(status)
            }
            other => other,
        };
        let return_trap = state
            .core
            .traps
            .get(osh_state::TrapTrigger::Return)
            .or_else(|| {
                uninherited_traps
                    .as_ref()
                    .and_then(|t| t.get(osh_state::TrapTrigger::Return))
            })
            .cloned();
        if let Ok(st) = out
            && state.core.options.dialect == DialectId::Bash
            && let Some(action) = return_trap
        {
            state.core.last_status = st;
            let source_site = state
                .core
                .call_trace
                .last()
                .is_some_and(|s| s.callee.is_none())
                .then(|| state.core.call_trace.pop())
                .flatten();
            let ret = osh_vm::run_return_trap(action, state, world, self);
            if let Some(site) = source_site {
                state.core.call_trace.push(site);
            }
            if let Ok(Some(ControlFlow::Return(r))) = ret {
                state.core.last_status = r;
            }
        }
        if let Some(taken) = uninherited_traps {
            state.core.traps.restore_uninherited(taken);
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
        let prev_dialect = state.core.options.dialect;
        if prev_dialect != dialect {
            state.core.options.dialect = dialect;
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
        if state.core.options.dialect != prev_dialect {
            state.core.options.dialect = prev_dialect;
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
        mapped: bool,
        members: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        let (bytes, meta_opt) = read_file_with_meta_via_world(world, src_path.as_bytes())?;
        let meta = meta_opt.unwrap_or(FileMeta {
            size: bytes.len() as u64,
            is_file: true,
            ..FileMeta::default()
        });
        let source_id = self.alloc_source_id();
        let mut syntax_opts = state.syntax_view();
        syntax_opts.interactive_comments = true;
        if unaliased {
            syntax_opts.alias_mode = AliasMode::Disabled;
        }
        let alias_fp = if unaliased {
            0
        } else {
            self.current_alias_content_fp(state)
        };
        let dis_fp = disabled_reswords_fp(&state.core.disabled_reswords);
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
        let encoded = encode_recorded_bundle_with_zwc(
            stamp,
            &recorded,
            &state.core.interner,
            mapped,
            members,
        );
        write_file_atomic_via_world(world, zwc_path.as_bytes(), &encoded)?;
        Ok(ExitStatus::SUCCESS)
    }
}
