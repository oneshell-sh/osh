//! `zsh/zle`, `zsh/complete`, `zsh/computil`, and `zsh/compctl` builtins:
//! `zle`, `bindkey`, `compdef`, `compinit`, `compadd`, `compset`, `compdescribe`,
//! `compquote`, `comptags`, `comptry`, `compvalues`, `comparguments`, `compfiles`,
//! `compgroups`, and `compctl`.

mod bindkey;
mod ops;
mod zcompile;

pub(crate) use bindkey::builtin_bindkey;
pub(crate) use zcompile::builtin_zcompile;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{LineEnd, ShellState, Value, WidgetKind};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{shell_quote_zsh, write_all_fd, write_builtin_stderr};

/// `zle [-N widget [func] | -C widget builtin func | -A old new | -D widget... | -l[aL] | ...]`
pub(crate) fn builtin_zle<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.modules.load("zsh/zle");
    state.seed_zle_bracketed_paste();
    // `zle` with 0 arguments checks whether a ZLE widget is currently active.
    let Some(first) = args.first() else {
        return Ok(if state.zle_ref().is_some_and(|z| z.active) {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        });
    };
    let flag = first.as_bytes();
    if !flag.starts_with(b"-") || flag == b"-" || flag == b"--" || flag == b"-w" {
        return zle_invoke_widget(args, state, world, host);
    }

    match flag {
        b"-N" => zle_define_user(strip_double_dash(&args[1..]), state, world),
        b"-C" => zle_define_completion(strip_double_dash(&args[1..]), state, world),
        b"-A" => zle_alias_widget(strip_double_dash(&args[1..]), state, world),
        b"-D" => {
            for w in strip_double_dash(&args[1..]) {
                state.ensure_zle_mut().widgets.delete(w.as_bytes());
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"-l" | b"-la" | b"-al" | b"-lL" | b"-Ll" | b"-laL" | b"-alL" | b"-Lla" | b"-Lal" => {
            let include_all = flag.contains(&b'a');
            let as_commands = flag.contains(&b'L');
            zle_list_widgets(
                strip_double_dash(&args[1..]),
                include_all,
                as_commands,
                state,
                world,
            )
        }
        b"-K" => {
            let Some(km) = args.get(1) else {
                write_builtin_stderr(state, world, "zle", "not enough arguments for -K");
                return Ok(ExitStatus::FAILURE);
            };
            if state.ensure_zle_mut().keymaps.select_main(km.clone()) {
                Ok(ExitStatus::SUCCESS)
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    "zle",
                    &format!("no such keymap: {}", String::from_utf8_lossy(km.as_bytes())),
                );
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-F" | b"-FL" | b"-LF" | b"-Fw" | b"-wF" => ops::zle_fd_handler(args, state, world),
        b"-I" => ops::zle_invalidate(state, world),
        b"-R" | b"-Rc" | b"-cR" => ops::zle_redisplay(args, state),
        b"-M" => ops::zle_message(&args[1..], state, world),
        b"-U" => ops::zle_unget(&args[1..], state, world),
        b"-f" => ops::zle_flags(&args[1..], state),
        b"-c" => Ok(ExitStatus::SUCCESS),
        b"-T" | b"-Tr" | b"-rT" | b"-TL" | b"-LT" => ops::zle_transform(args, state, world),
        _ => Ok(ExitStatus::FAILURE),
    }
}

fn zle_invoke_widget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let Some(parsed) = ops::parse_invoke_args(args, state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let saved = ops::apply_invoke_overrides(state, &parsed);
    let raw_name = parsed.widget.as_bytes();
    let status_res = match state
        .zle_ref()
        .and_then(|z| z.widgets.get(raw_name).cloned())
    {
        Some(WidgetKind::User(func_name)) if func_name.as_bytes() == b"bracketed-paste-magic" => {
            Ok(run_builtin_zle_widget(
                b"bracketed-paste",
                parsed.rest,
                state,
            ))
        }
        Some(WidgetKind::User(func_name)) => {
            host.call_function(state, world, func_name.as_bytes(), parsed.rest)
        }
        Some(WidgetKind::Builtin(b)) => {
            Ok(run_builtin_zle_widget(b.as_bytes(), parsed.rest, state))
        }
        Some(WidgetKind::Completion { name, builtin }) => crate::comp::invoke_completion_widget(
            builtin.as_bytes(),
            name.as_bytes(),
            parsed.rest,
            state,
            world,
            host,
        ),
        None => Ok(run_builtin_zle_widget(raw_name, parsed.rest, state)),
    };
    ops::restore_invoke_overrides(state, saved);
    if !parsed.nolast
        && !state.zle_ref().is_some_and(|z| z.nolast)
        && matches!(status_res, Ok(s) if s.is_success())
    {
        let sym = state.intern(b"LASTWIDGET");
        let policy = state.core.options;
        let _ = state.core.scopes.set_var(
            sym,
            Value::Scalar(parsed.widget.clone()),
            AssignScope::Default,
            &policy,
        );
    }
    status_res
}

/// Runs built-in widget `name` on the editor that is executing the current user widget.
fn run_builtin_zle_widget(name: &[u8], args: &[SmallBytes], state: &mut ShellState) -> ExitStatus {
    let base = name.strip_prefix(b".").unwrap_or(name);
    if matches!(base, b"kill-whole-line" | b"kill-buffer") {
        state.ensure_completion_mut().reset_menu();
    }
    if let Some(engine) = state.zle_ref().and_then(|z| z.engine.clone())
        && let Ok(mut engine) = engine.try_lock()
        && let Some(status) = engine.run_widget_args(name, args, state)
    {
        return status;
    }
    match name {
        b"accept-and-hold" => {
            state.ensure_zle_mut().end_line(LineEnd::Accept);
            ExitStatus::SUCCESS
        }
        b"undefined-key" => ExitStatus::SUCCESS,
        _ => ExitStatus::FAILURE,
    }
}

pub(super) fn strip_double_dash(args: &[SmallBytes]) -> &[SmallBytes] {
    if args.first().is_some_and(|a| a.as_bytes() == b"--") {
        &args[1..]
    } else {
        args
    }
}

fn zle_define_user<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(widget) = args.first() else {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -N");
        return Ok(ExitStatus::FAILURE);
    };
    let func = args.get(1).unwrap_or(widget);
    state
        .ensure_zle_mut()
        .widgets
        .define_user(widget.clone(), func.clone());
    Ok(ExitStatus::SUCCESS)
}

fn zle_define_completion<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -C");
        return Ok(ExitStatus::FAILURE);
    }
    state.ensure_zle_mut().widgets.define_completion(
        args[0].clone(),
        args[1].clone(),
        args[2].clone(),
    );
    Ok(ExitStatus::SUCCESS)
}

fn zle_alias_widget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -A");
        return Ok(ExitStatus::FAILURE);
    }
    let old_widget = args[0].as_bytes();
    let new_widget = args[1].clone();
    if state
        .ensure_zle_mut()
        .widgets
        .alias_widget(new_widget, old_widget)
    {
        Ok(ExitStatus::SUCCESS)
    } else {
        write_builtin_stderr(
            state,
            world,
            "zle",
            &format!("no such widget: {}", String::from_utf8_lossy(old_widget)),
        );
        Ok(ExitStatus::FAILURE)
    }
}

fn zle_list_widgets<W: OsWorld>(
    filter: &[SmallBytes],
    include_all: bool,
    as_commands: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut items: Vec<(&[u8], &WidgetKind)> = state
        .zle_ref()
        .into_iter()
        .flat_map(|z| z.widgets.iter())
        .filter_map(|(name, kind)| {
            if !include_all && matches!(kind, WidgetKind::Builtin(_)) {
                return None;
            }
            if !filter.is_empty() && !filter.iter().any(|f| f.as_bytes() == name.as_bytes()) {
                return None;
            }
            Some((name.as_bytes(), kind))
        })
        .collect();
    items.sort_unstable_by_key(|(name, _)| *name);

    let mut out = Vec::new();
    for (name, kind) in items {
        if as_commands {
            match kind {
                WidgetKind::User(func) => {
                    out.extend_from_slice(b"zle -N ");
                    out.extend_from_slice(&shell_quote_zsh(name));
                    if func.as_bytes() != name {
                        out.push(b' ');
                        out.extend_from_slice(&shell_quote_zsh(func.as_bytes()));
                    }
                    out.push(b'\n');
                }
                WidgetKind::Completion {
                    name: func,
                    builtin,
                } => {
                    out.extend_from_slice(b"zle -C ");
                    out.extend_from_slice(&shell_quote_zsh(name));
                    out.push(b' ');
                    out.extend_from_slice(&shell_quote_zsh(builtin.as_bytes()));
                    out.push(b' ');
                    out.extend_from_slice(&shell_quote_zsh(func.as_bytes()));
                    out.push(b'\n');
                }
                WidgetKind::Builtin(orig) => {
                    if orig.as_bytes() != name {
                        out.extend_from_slice(b"zle -A ");
                        out.extend_from_slice(&shell_quote_zsh(orig.as_bytes()));
                        out.push(b' ');
                        out.extend_from_slice(&shell_quote_zsh(name));
                        out.push(b'\n');
                    }
                }
            }
        } else {
            out.extend_from_slice(name);
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `compdef [-anpPKdeqv] func cmd... | -d cmd... | cmd=service...`
pub(crate) fn builtin_compdef<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut delete_mode = false;
    let mut no_overwrite = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'd' => delete_mode = true,
            b'n' => no_overwrite = true,
            _ => {}
        }
    }

    let rest = fp.rest();
    if delete_mode {
        for cmd in rest {
            let _ = state.ensure_completion_mut().defs.remove(cmd.as_bytes());
        }
        return Ok(ExitStatus::SUCCESS);
    }
    if rest.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }

    if rest[0].as_bytes().contains(&b'=') {
        for item in rest {
            let raw = item.as_bytes();
            if let Some(eq) = raw.iter().position(|&b| b == b'=') {
                let cmd = &raw[..eq];
                let svc = &raw[eq + 1..];
                if no_overwrite && state.completion_ref().is_some_and(|c| c.defs.contains(cmd)) {
                    continue;
                }
                let target = state
                    .completion_ref()
                    .and_then(|c| c.defs.get(svc).cloned())
                    .unwrap_or_else(|| SmallBytes::from_slice(svc));
                state
                    .ensure_completion_mut()
                    .defs
                    .set(SmallBytes::from_slice(cmd), target);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let func = rest[0].clone();
    for cmd_arg in &rest[1..] {
        let raw = cmd_arg.as_bytes();
        let cmd = match raw.iter().position(|&b| b == b'=') {
            Some(eq) => &raw[..eq],
            None => raw,
        };
        if no_overwrite && state.completion_ref().is_some_and(|c| c.defs.contains(cmd)) {
            continue;
        }
        state
            .ensure_completion_mut()
            .defs
            .set(SmallBytes::from_slice(cmd), func.clone());
    }
    Ok(ExitStatus::SUCCESS)
}

/// `compinit [-u] [-i] [-C] [-D] [-d dumpfile] ...`
pub(crate) fn builtin_compinit<W: OsWorld>(
    _args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.modules.load("zsh/complete");
    state.session.modules.load("zsh/computil");
    state.session.modules.load("zsh/zutil");
    Ok(ExitStatus::SUCCESS)
}

/// `compquote [-p] name...`
pub(crate) fn builtin_compquote<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut is_prefix = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, flag)) = fp.next_flag() {
        if flag == b'p' {
            is_prefix = true;
        }
    }
    let quote_char = crate::comp::read_compstate_entry(state, b"quote");
    let q = quote_char.as_bytes().first().copied();
    let policy = state.core.options;
    for name in fp.rest() {
        let Some(sym) = state.core.interner.lookup(name.as_bytes()) else {
            continue;
        };
        let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.clone()) else {
            continue;
        };
        let quoted = match val {
            Value::Scalar(s) => Value::Scalar(compquote_bytes(s.as_bytes(), q, is_prefix)),
            Value::DenseArray(elems) => Value::DenseArray(
                elems
                    .iter()
                    .map(|e| compquote_bytes(e.as_bytes(), q, is_prefix))
                    .collect(),
            ),
            other => other,
        };
        let _ = state
            .core
            .scopes
            .set_var(sym, quoted, AssignScope::Default, &policy);
    }
    Ok(ExitStatus::SUCCESS)
}

fn compquote_bytes(bytes: &[u8], quote_char: Option<u8>, _is_prefix: bool) -> SmallBytes {
    if bytes.is_empty() {
        return SmallBytes::empty();
    }
    match quote_char {
        Some(b'"') => {
            let mut out = Vec::with_capacity(bytes.len());
            for &b in bytes {
                if matches!(b, b'"' | b'\\' | b'$' | b'`') {
                    out.push(b'\\');
                }
                out.push(b);
            }
            SmallBytes::from(out)
        }
        Some(b'\'') => {
            let mut out = Vec::with_capacity(bytes.len());
            for &b in bytes {
                if b == b'\'' {
                    out.extend_from_slice(b"'\\''");
                } else {
                    out.push(b);
                }
            }
            SmallBytes::from(out)
        }
        _ => SmallBytes::from(shell_quote_zsh(bytes)),
    }
}

/// Completion registration helpers (`compadd`, `compctl`, `compgroups`, `compfiles`).
pub(crate) fn builtin_comp_noop_ok<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::SUCCESS)
}
