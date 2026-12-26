//! Special simple-command handling (`exec` permanent redirs/`-a`/`-c`/`-l` and Zsh `NULLCMD`).

use osh_core::{DialectId, ExitStatus, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::{LaunchError, ScopeFrame, ScopeKind};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields, expand_word_fields_with_glob};
use crate::redir::apply_redirs_unrestored;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::{
    advance_exec_opt_scan, is_unshadowed_builtin_cmd, word_has_attached_exec_a,
};
use crate::vm::diag::write_diag_stderr;
use crate::vm::exec::{build_external_spawn_spec, resolve_command_path};
use crate::vm::external::format_argv_cmd;
use crate::vm::pipeline::FgJobControl;
use crate::vm::traps::{deadline_spawn_pgid, wait_pid_deadline};

fn allow_command_exec(state: &osh_state::ShellState) -> bool {
    state.core.options.dialect != DialectId::Zsh
        || state.core.options.get(osh_core::OptId::PosixBuiltins)
}

fn is_cmd_shadowed(state: &osh_state::ShellState, name: &[u8]) -> bool {
    state.core.interner.lookup(name).is_some_and(|sym| {
        state.core.functions.contains(sym) || state.session.autoloads.contains(sym)
    })
}

fn parse_command_exec_target(argv: &[SmallBytes]) -> Option<(usize, bool)> {
    let mut p = 1usize;
    let mut query = false;
    let mut use_std_path = false;
    while let Some(arg) = argv.get(p).map(SmallBytes::as_bytes) {
        if arg == b"--" {
            p += 1;
            break;
        }
        if !arg.starts_with(b"-") || arg.len() == 1 {
            break;
        }
        for &c in &arg[1..] {
            match c {
                b'p' => use_std_path = true,
                b'v' | b'V' => query = true,
                _ => {}
            }
        }
        p += 1;
    }
    (!query && argv.get(p).map(SmallBytes::as_bytes) == Some(b"exec")).then_some((p, use_std_path))
}

/// Handles dynamically expanded `exec` (including `builtin exec` and `command exec`) so it
/// shares the exact same in-place `execve`, `-a`/`-c`/`-l`, `execfail`, and `EXIT`-trap logic as
/// statically recognized `exec`.
pub(crate) fn try_exec_expanded_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &osh_hir::SimpleCmd,
    argv: &[SmallBytes],
) -> Result<Option<ExitStatus>, VmError> {
    if ctx
        .state
        .core
        .disabled_builtins
        .contains(b"exec".as_slice())
    {
        return Ok(None);
    }
    let first = argv.first().map(SmallBytes::as_bytes);
    let posix_special = ctx.state.core.options.posix_builtins();
    let (exec_pos, use_std_path, under_command) = if first == Some(b"builtin")
        && argv.get(1).map(SmallBytes::as_bytes) == Some(b"exec")
        && is_unshadowed_builtin_cmd(ctx.state)
    {
        (1usize, false, false)
    } else if first == Some(b"command")
        && !ctx
            .state
            .core
            .disabled_builtins
            .contains(b"command".as_slice())
        && allow_command_exec(ctx.state)
        && (posix_special || !is_cmd_shadowed(ctx.state, b"command"))
    {
        let Some((p, std_path)) = parse_command_exec_target(argv) else {
            return Ok(None);
        };
        (p, std_path, true)
    } else if first == Some(b"exec") && (posix_special || !is_cmd_shadowed(ctx.state, b"exec")) {
        (0usize, false, false)
    } else {
        return Ok(None);
    };
    exec_expanded_exec_body(
        ctx,
        unit,
        cmd,
        argv,
        exec_pos,
        use_std_path,
        under_command,
        false,
    )
}

/// Handles `exec` (permanent redirections + `-a`/`-c`/`-l`) and Zsh `NULLCMD`/`READNULLCMD`
/// redirection-only commands before falling back to normal simple-command dispatch.
pub(crate) fn try_exec_special_simple_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<Option<ExitStatus>, VmError> {
    let Some(Stmt::Simple(cmd)) = unit.stmt(stmt_id).map(|(s, _)| s) else {
        return Ok(None);
    };

    // Zsh NULLCMD / READNULLCMD for redirection-only simple commands (`>file`, `<file`).
    if cmd.args.is_empty()
        && cmd.assigns.is_empty()
        && !cmd.redirs.is_empty()
        && ctx.state.core.options.dialect == DialectId::Zsh
        && !ctx.state.core.options.sh_nullcmd()
    {
        return super::nullcmd::try_exec_nullcmd(ctx, unit, &cmd.redirs);
    }

    let is_exec = cmd.args.first().is_some_and(|&w| unit.arg_is(w, b"exec"));
    let is_builtin_exec = !is_exec
        && cmd
            .args
            .first()
            .is_some_and(|&w| unit.arg_is(w, b"builtin"))
        && cmd.args.get(1).is_some_and(|&w| unit.arg_is(w, b"exec"))
        && is_unshadowed_builtin_cmd(ctx.state);
    let is_command_exec = !is_exec
        && !is_builtin_exec
        && allow_command_exec(ctx.state)
        && cmd
            .args
            .first()
            .is_some_and(|&w| unit.arg_is(w, b"command"))
        && !ctx
            .state
            .core
            .disabled_builtins
            .contains(b"command".as_slice())
        && cmd.args[1..].iter().any(|&w| unit.arg_is(w, b"exec"));
    if !is_exec && !is_builtin_exec && !is_command_exec {
        return Ok(None);
    }

    let exec_hint = if is_builtin_exec { 1usize } else { 0usize };
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, &cmd.redirs);
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(cmd.args.len());
    let (mut in_opts, mut next_no_glob) = (true, false);
    let expand_res: Result<(), VmError> = (|| {
        for (i, &wid) in cmd.args.iter().enumerate() {
            let is_opt_arg = next_no_glob;
            let attached_a =
                !is_opt_arg && in_opts && i > exec_hint && word_has_attached_exec_a(unit, wid);
            let no_glob = is_opt_arg || attached_a;
            next_no_glob = false;
            let fields = if no_glob {
                expand_word_fields_with_glob(ctx, unit, wid, GlobMode::Disabled)?
            } else {
                expand_word_fields(ctx, unit, wid)?
            };
            if !is_opt_arg && !attached_a && in_opts && i > exec_hint {
                advance_exec_opt_scan(&fields, &mut in_opts, &mut next_no_glob);
            }
            argv.extend(fields);
        }
        Ok(())
    })();
    if let Err(err) = expand_res {
        let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
        ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
        return Err(err);
    }
    let (exec_pos, use_std_path, under_command) = if is_builtin_exec
        && argv.first().map(SmallBytes::as_bytes) == Some(b"builtin")
        && argv.get(1).map(SmallBytes::as_bytes) == Some(b"exec")
    {
        (1usize, false, false)
    } else if is_command_exec && argv.first().map(SmallBytes::as_bytes) == Some(b"command") {
        let Some((p, std_path)) = parse_command_exec_target(&argv) else {
            let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
            ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
            return Ok(None);
        };
        (p, std_path, true)
    } else if argv.first().map(SmallBytes::as_bytes) == Some(b"exec") {
        (0usize, false, false)
    } else {
        let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
        ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
        return Ok(None);
    };

    if ctx.state.core.options.dialect != DialectId::Zsh {
        crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, &argv);
    }

    exec_expanded_exec_body(
        ctx,
        unit,
        cmd,
        &argv,
        exec_pos,
        use_std_path,
        under_command,
        true,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared static and expanded exec dispatch without extra wrapper struct"
)]
fn exec_expanded_exec_body<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &osh_hir::SimpleCmd,
    argv: &[SmallBytes],
    exec_pos: usize,
    use_std_path: bool,
    under_command: bool,
    pop_scope: bool,
) -> Result<Option<ExitStatus>, VmError> {
    let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
    let (mut clear_env, mut login_dash, mut argv0_override) = (false, false, None);
    let mut idx = exec_pos + 1;
    while let Some(arg) = argv.get(idx).map(SmallBytes::as_bytes) {
        if arg == b"--" || arg == b"-" {
            idx += 1;
            break;
        }
        if !arg.starts_with(b"-") || arg.len() == 1 {
            break;
        }
        let mut bad_opt = None;
        let mut missing_a = false;
        for (j, &c) in arg[1..].iter().enumerate() {
            match c {
                b'c' => clear_env = true,
                b'l' => login_dash = true,
                b'a' => {
                    if j + 2 < arg.len() {
                        argv0_override = Some(SmallBytes::from_slice(&arg[j + 2..]));
                    } else if idx + 1 < argv.len() {
                        idx += 1;
                        argv0_override = Some(argv[idx].clone());
                    } else {
                        missing_a = true;
                    }
                    break;
                }
                _ => {
                    bad_opt = Some(c);
                    break;
                }
            }
        }
        if is_bash && (bad_opt.is_some() || missing_a) {
            let ps = if pop_scope {
                ctx.vm.pop_proc_sub_scope(ctx.state)
            } else {
                ctx.vm.take_top_proc_sub_scope()
            };
            ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
            if let Some(c) = bad_opt {
                let msg = format!("-{}: invalid option", c as char);
                write_diag_stderr(ctx.state, ctx.world, Some("exec"), msg.as_bytes());
            } else {
                write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    Some("exec"),
                    b"-a: option requires an argument",
                );
            }
            let _ = osh_sys::write_all_fd(
                ctx.world,
                osh_core::Fd::STDERR,
                b"exec: usage: exec [-cl] [-a name] [command [argument ...]] [redirection ...]\n",
            );
            ctx.state.core.last_status = ExitStatus::MISUSE;
            return Ok(Some(ExitStatus::MISUSE));
        }
        if bad_opt.is_some() {
            break;
        }
        idx += 1;
    }

    let redir_res = apply_redirs_unrestored(ctx, unit, &cmd.redirs);
    let ps = if pop_scope {
        ctx.vm.pop_proc_sub_scope(ctx.state)
    } else {
        ctx.vm.take_top_proc_sub_scope()
    };
    let mut saved = match redir_res {
        Ok(s) => s,
        Err(boxed) => {
            let (err, partial) = *boxed;
            crate::vm::diag::finish_redir_err(
                ctx.vm,
                ctx.state,
                ctx.world,
                unit,
                &cmd.redirs,
                err,
                partial,
            )?;
            ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
            ctx.state.core.last_status = ExitStatus::FAILURE;
            if !under_command
                && ctx.state.core.options.posix_builtins()
                && !ctx.state.core.interactive
                && !ctx.state.core.options.get(osh_core::OptId::ContinueOnError)
            {
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Ok(Some(ExitStatus::FAILURE));
        }
    };
    let (psubs, temps) = ps;
    let rest = &argv[idx..];
    if rest.is_empty() {
        if !cmd.assigns.is_empty() {
            let persist_assigns = ctx.state.core.options.posix_builtins()
                || (ctx.state.core.options.dialect == DialectId::Zsh && cmd.redirs.is_empty());
            let assign_res = if persist_assigns {
                apply_assignments(ctx, unit, &cmd.assigns, false)
            } else {
                ctx.state
                    .core
                    .scopes
                    .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
                let r = apply_assignments(ctx, unit, &cmd.assigns, true);
                let _ = ctx.state.core.scopes.pop_frame();
                r
            };
            if let Err(err) = assign_res {
                let _ = saved.restore(ctx.state, ctx.world);
                ctx.vm
                    .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
                return Err(err);
            }
        }
        saved.commit_permanent(ctx.state, ctx.world);
        ctx.vm
            .detach_permanent_proc_subs(ctx.state, ctx.world, psubs);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        ctx.state.core.last_status = ExitStatus::SUCCESS;
        return Ok(Some(ExitStatus::SUCCESS));
    }
    let can_exec_replace = ctx.vm.allow_exec_replace && temps.is_empty() && psubs.is_empty();
    saved.extend_proc_subs(psubs);

    if ctx.state.core.options.get(osh_core::OptId::Restricted) {
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let msg = if is_bash {
            "restricted".to_owned()
        } else {
            format!("{}: restricted", rest[0].as_str().unwrap_or(""))
        };
        write_diag_stderr(ctx.state, ctx.world, Some("exec"), msg.as_bytes());
        ctx.state.core.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }

    let is_zsh_fn = !clear_env
        && !login_dash
        && argv0_override.is_none()
        && ctx.state.core.options.dialect == DialectId::Zsh
        && !ctx.state.core.options.get(osh_core::OptId::PosixBuiltins)
        && ctx
            .state
            .core
            .interner
            .lookup(rest[0].as_bytes())
            .is_some_and(|s| ctx.state.core.functions.contains(s));
    if is_zsh_fn {
        crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, rest);
        let eval_res = ctx
            .host
            .call_function(ctx.state, ctx.world, rest[0].as_bytes(), &rest[1..]);
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let st = eval_res?;
        ctx.state.core.last_status = st;
        return Err(VmError::Exit(st));
    }

    let mut envp = if clear_env {
        Vec::new()
    } else if !cmd.assigns.is_empty() {
        ctx.state
            .core
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, true);
        let pairs = ctx
            .state
            .core
            .scopes
            .export_env_pairs(&ctx.state.core.interner);
        let _ = ctx.state.core.scopes.pop_frame();
        if let Err(err) = assign_res {
            let _ = saved.restore(ctx.state, ctx.world);
            ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
            return Err(err);
        }
        pairs
    } else {
        ctx.state
            .core
            .scopes
            .export_env_pairs(&ctx.state.core.interner)
    };
    let dec_shlvl = !clear_env && (ctx.state.core.subshell_depth == 0 || ctx.vm.in_tail_exec);
    let argv0_env = crate::vm::unwind::adjust_owned_child_env(ctx.state, &mut envp, dec_shlvl);

    let command = rest[0].as_bytes();
    let execfail = is_bash
        && (ctx.state.get_bash_shopt("execfail").unwrap_or(false) || ctx.state.core.interactive);
    let program = if command.contains(&b'/') {
        NulFreeBytes::new(command).ok()
    } else if use_std_path {
        resolve_std_exec_path(ctx.world, command)
    } else {
        resolve_command_path(ctx, command).or_else(|| {
            (!is_bash).then_some(()).and(None).or_else(|| {
                NulFreeBytes::new(command)
                    .ok()
                    .filter(|p| ctx.world.stat(p).is_ok_and(|m| m.is_dir))
            })
        })
    };
    let Some(program) = program else {
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let error = LaunchError::unresolved(ctx.state.core.options.dialect, command);
        let status = error.report(ctx.state, ctx.world, command, Some("exec"));
        ctx.state.core.last_status = status;
        return if execfail {
            Ok(Some(status))
        } else {
            if ctx.state.core.options.dialect != DialectId::Posix {
                ctx.state.core.suppress_exit_trap = true;
            }
            Err(VmError::Exit(status))
        };
    };

    if let Some(pol) = ctx.state.core.exec_policy.clone()
        && let Err(reason) = pol.check_external_resolved(program.as_bytes(), command)
    {
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let status = crate::vm::external::deny_external_policy(ctx.state, ctx.world, reason);
        return Ok(Some(status));
    }

    if !clear_env {
        let mut entry = Vec::with_capacity(2 + program.as_bytes().len());
        entry.extend_from_slice(b"_=");
        entry.extend_from_slice(program.as_bytes());
        if let Ok(nfb) = NulFreeBytes::new(entry) {
            if let Some(slot) = envp.iter_mut().find(|p| p.as_bytes().starts_with(b"_=")) {
                *slot = nfb;
            } else {
                envp.push(nfb);
            }
        }
    }

    let base_arg0 = argv0_override
        .or(argv0_env)
        .unwrap_or_else(|| rest[0].clone());
    let first_arg = if login_dash && !base_arg0.as_bytes().starts_with(b"-") {
        SmallBytes::from([b"-", base_arg0.as_bytes()].concat())
    } else {
        base_arg0
    };
    let mut c_argv = Vec::with_capacity(rest.len());
    for raw in
        std::iter::once(first_arg.as_bytes()).chain(rest[1..].iter().map(SmallBytes::as_bytes))
    {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let Ok(nfb) = NulFreeBytes::new(&raw[..end]) else {
            let _ = saved.restore(ctx.state, ctx.world);
            ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
            return Err(VmError::Runtime("argument contains NUL".to_owned()));
        };
        c_argv.push(nfb);
    }

    let mut exec_spawn_failed = false;
    let status = 'exec_status: {
        if can_exec_replace {
            if ctx.state.core.interactive
                && ctx.state.core.subshell_depth == 0
                && ctx.state.core.options.dialect != DialectId::Bash
            {
                ctx.state.session.histfile.on_exit(
                    &ctx.state.core,
                    &mut ctx.state.session.history,
                    ctx.world,
                );
            }
            let replace_spec = build_external_spawn_spec(
                ctx.state,
                program.clone(),
                c_argv.clone(),
                Vec::new(),
                Vec::new(),
                None,
            );
            match ctx.world.exec_replace_with_envp(&replace_spec, &envp) {
                Ok(()) => unreachable!("execve only returns on error"),
                Err(err) if crate::redir::is_enosys(err) => {}
                Err(mut err) => {
                    if err.is_not_found()
                        && ctx.state.core.options.dialect == DialectId::Zsh
                        && crate::vm::external::is_exec_file(ctx.world, &replace_spec.program)
                        && let Some(new_spec) = crate::vm::autoload::build_slashless_shebang_spec(
                            ctx,
                            &replace_spec,
                            None,
                        )
                        && let Err(e2) = ctx.world.exec_replace_with_envp(&new_spec, &envp)
                    {
                        err = e2;
                    }
                    exec_spawn_failed = true;
                    let le = LaunchError::new(
                        ctx.state.core.options.dialect,
                        ctx.world,
                        &replace_spec.program,
                        err,
                    );
                    let builtin = if is_bash && command.contains(&b'/') {
                        None
                    } else {
                        Some("exec")
                    };
                    break 'exec_status le.report(ctx.state, ctx.world, command, builtin);
                }
            }
        }
        let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
        let spawn_pgid =
            deadline_spawn_pgid(ctx.state, fg.as_ref().map(FgJobControl::next_spawn_pgid));
        let own_pgrp = fg.is_none() && spawn_pgid == Some(osh_core::Pgid(0));
        let spec =
            build_external_spawn_spec(ctx.state, program, c_argv, envp, Vec::new(), spawn_pgid);
        ctx.state
            .core
            .record_spawned(&String::from_utf8_lossy(spec.program.as_bytes()));
        match ctx.world.spawn_external(&spec) {
            Ok(pid) => match fg.as_mut() {
                Some(job) => {
                    job.attach_child(ctx.world, pid, true);
                    job.wait_single(ctx.state, ctx.world, pid, |_| format_argv_cmd(rest))
                }
                None => wait_pid_deadline(ctx.world, ctx.state, pid, own_pgrp),
            },
            Err(error) => {
                exec_spawn_failed = true;
                let le = LaunchError::new(
                    ctx.state.core.options.dialect,
                    ctx.world,
                    &spec.program,
                    error,
                );
                let builtin = if is_bash && command.contains(&b'/') {
                    None
                } else {
                    Some("exec")
                };
                le.report(ctx.state, ctx.world, command, builtin)
            }
        }
    };
    let _ = saved.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    ctx.state.core.last_status = status;
    if exec_spawn_failed && execfail {
        Ok(Some(status))
    } else {
        if ctx.state.core.options.dialect != DialectId::Posix {
            ctx.state.core.suppress_exit_trap = true;
        }
        Err(VmError::Exit(status))
    }
}

fn resolve_std_exec_path<W: OsWorld>(world: &W, cmd: &[u8]) -> Option<NulFreeBytes> {
    if cmd.is_empty() || cmd.contains(&0) {
        return None;
    }
    for dir in ["/bin", "/usr/bin"] {
        let cand = format!("{dir}/{}", String::from_utf8_lossy(cmd));
        if let Ok(nfb) = NulFreeBytes::new(cand.as_bytes())
            && world
                .stat(&nfb)
                .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
        {
            return Some(nfb);
        }
    }
    None
}
