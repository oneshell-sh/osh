//! `zsh/zle`, `zsh/complete`, `zsh/computil`, and `zsh/compctl` builtins:
//! `zle`, `bindkey`, `compdef`, `compinit`, `compadd`, `compset`, `compdescribe`,
//! `compquote`, `comptags`, `comptry`, `compvalues`, `comparguments`, `compfiles`,
//! `compgroups`, and `compctl`.

mod bindkey;
mod ops;

pub(crate) use bindkey::builtin_bindkey;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, WidgetKind};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{shell_quote_zsh, write_all_fd, write_stderr};

/// `zle [-N widget [func] | -C widget builtin func | -A old new | -D widget... | -l[aL] | ...]`
pub(crate) fn builtin_zle<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.modules.load("zsh/zle");
    // `zle` with 0 arguments checks whether a ZLE widget is currently active.
    let Some(first) = args.first() else {
        return Ok(if state.zle_active {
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
                state.widgets.delete(w.as_bytes());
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
                write_stderr(world, "zle", "not enough arguments for -K");
                return Ok(ExitStatus::FAILURE);
            };
            if state.keymaps.select_main(km.clone()) {
                Ok(ExitStatus::SUCCESS)
            } else {
                write_stderr(
                    world,
                    "zle",
                    &format!("no such keymap: {}", String::from_utf8_lossy(km.as_bytes())),
                );
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-F" | b"-FL" | b"-LF" | b"-Fw" | b"-wF" => ops::zle_fd_handler(args, state, world),
        b"-I" => ops::zle_invalidate(state),
        b"-R" | b"-Rc" | b"-cR" => ops::zle_redisplay(args, state),
        b"-M" => ops::zle_message(&args[1..], state, world),
        b"-U" => ops::zle_unget(&args[1..], state, world),
        b"-f" | b"-c" | b"-T" => Ok(ExitStatus::SUCCESS),
        _ => Ok(ExitStatus::FAILURE),
    }
}

fn zle_invoke_widget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.zle_active {
        return Ok(ExitStatus::FAILURE);
    }
    let mut idx = 0usize;
    let mut set_widget_name = false;
    while let Some(arg) = args.get(idx) {
        match arg.as_bytes() {
            b"-w" => {
                set_widget_name = true;
                idx += 1;
            }
            b"--" => {
                idx += 1;
                break;
            }
            _ => break,
        }
    }
    let Some(widget) = args.get(idx) else {
        return Ok(ExitStatus::FAILURE);
    };
    let mut rest = &args[idx + 1..];
    // Parse Zsh post-widget options: `zle widget [-f flag] [-n num] [-K keymap] [-N] [-w] [--] [args...]`
    while let Some(opt) = rest.first() {
        let b = opt.as_bytes();
        if b == b"--" {
            rest = &rest[1..];
            break;
        }
        if b == b"-f" || b == b"-n" || b == b"-K" {
            rest = if rest.len() >= 2 { &rest[2..] } else { &[] };
            continue;
        }
        if b.len() >= 2 && b[0] == b'-' && b[1..].iter().all(|&c| c == b'N' || c == b'w') {
            if b[1..].contains(&b'w') {
                set_widget_name = true;
            }
            rest = &rest[1..];
            continue;
        }
        break;
    }

    let raw_name = widget.as_bytes();
    if let Some(builtin_name) = raw_name.strip_prefix(b".") {
        return Ok(run_builtin_zle_widget(builtin_name, state));
    }

    match state.widgets.get(raw_name).cloned() {
        Some(WidgetKind::User(func_name)) => {
            let saved_widget = if set_widget_name {
                let sym = state.intern(b"WIDGET");
                let prev = state
                    .scopes
                    .get(sym, state.policy.scope_mode)
                    .and_then(|s| s.value.clone());
                let policy = std::sync::Arc::clone(&state.policy);
                let _ = state.scopes.set_var(
                    sym,
                    Value::Scalar(widget.clone()),
                    AssignScope::Default,
                    &policy,
                );
                Some((sym, prev))
            } else {
                None
            };
            let mut cmd = Vec::with_capacity(func_name.len() + 16);
            cmd.extend_from_slice(&shell_quote_zsh(func_name.as_bytes()));
            for a in rest {
                cmd.push(b' ');
                cmd.extend_from_slice(&shell_quote_zsh(a.as_bytes()));
            }
            let dialect = state.policy.dialect;
            let status_res = host.eval_bytes(state, world, dialect, &cmd);
            if let Some((sym, prev)) = saved_widget {
                let policy = std::sync::Arc::clone(&state.policy);
                match prev {
                    Some(val) => {
                        let _ = state
                            .scopes
                            .set_var(sym, val, AssignScope::Default, &policy);
                    }
                    None => {
                        let _ = state.scopes.unset_var(sym, policy.scope_mode);
                    }
                }
            }
            status_res
        }
        Some(WidgetKind::Builtin(b)) => Ok(run_builtin_zle_widget(b.as_bytes(), state)),
        Some(WidgetKind::Completion { .. }) => Ok(ExitStatus::SUCCESS),
        None => Ok(run_builtin_zle_widget(raw_name, state)),
    }
}

fn run_builtin_zle_widget(name: &[u8], state: &mut ShellState) -> ExitStatus {
    let mut lbuf = read_zle_str(state, b"LBUFFER");
    let mut rbuf = read_zle_str(state, b"RBUFFER");
    match name {
        b"self-insert" => {
            let keys = read_zle_str(state, b"KEYS");
            lbuf.push_str(&keys);
            write_zle_lr(state, &lbuf, &rbuf);
            ExitStatus::SUCCESS
        }
        b"magic-space" => {
            lbuf.push(' ');
            write_zle_lr(state, &lbuf, &rbuf);
            ExitStatus::SUCCESS
        }
        b"backward-delete-char" => {
            lbuf.pop();
            write_zle_lr(state, &lbuf, &rbuf);
            ExitStatus::SUCCESS
        }
        b"delete-char" | b"delete-char-or-list" => {
            if let Some(ch) = rbuf.chars().next() {
                rbuf.drain(..ch.len_utf8());
                write_zle_lr(state, &lbuf, &rbuf);
            }
            ExitStatus::SUCCESS
        }
        b"backward-char" | b"vi-backward-char" => {
            if let Some(ch) = lbuf.pop() {
                rbuf.insert(0, ch);
                write_zle_lr(state, &lbuf, &rbuf);
            }
            ExitStatus::SUCCESS
        }
        b"forward-char" | b"vi-forward-char" => {
            if let Some(ch) = rbuf.chars().next() {
                rbuf.drain(..ch.len_utf8());
                lbuf.push(ch);
                write_zle_lr(state, &lbuf, &rbuf);
            }
            ExitStatus::SUCCESS
        }
        b"beginning-of-line" => {
            let mut full = lbuf;
            full.push_str(&rbuf);
            write_zle_lr(state, "", &full);
            ExitStatus::SUCCESS
        }
        b"end-of-line" => {
            lbuf.push_str(&rbuf);
            write_zle_lr(state, &lbuf, "");
            ExitStatus::SUCCESS
        }
        b"kill-line" => {
            write_zle_lr(state, &lbuf, "");
            ExitStatus::SUCCESS
        }
        b"backward-kill-line" => {
            write_zle_lr(state, "", &rbuf);
            ExitStatus::SUCCESS
        }
        b"kill-whole-line" => {
            write_zle_lr(state, "", "");
            ExitStatus::SUCCESS
        }
        b"accept-line" | b"accept-and-hold" => {
            state.zle_accept_line = true;
            ExitStatus::SUCCESS
        }
        b"send-break" => {
            state.zle_send_break = true;
            ExitStatus::SUCCESS
        }
        b"reset-prompt" | b"redisplay" | b"clear-screen" | b"undefined-key" => ExitStatus::SUCCESS,
        _ => ExitStatus::FAILURE,
    }
}

fn read_zle_str(state: &ShellState, name: &[u8]) -> String {
    state
        .interner
        .lookup(name)
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned())
        .unwrap_or_default()
}

fn write_zle_lr(state: &mut ShellState, lbuf: &str, rbuf: &str) {
    let mut full = String::with_capacity(lbuf.len() + rbuf.len());
    full.push_str(lbuf);
    full.push_str(rbuf);
    let cursor = lbuf.chars().count() as i64;
    let policy = std::sync::Arc::clone(&state.policy);
    let sym_l = state.intern(b"LBUFFER");
    let sym_r = state.intern(b"RBUFFER");
    let sym_b = state.intern(b"BUFFER");
    let sym_c = state.intern(b"CURSOR");
    let _ = state.scopes.set_var(
        sym_l,
        Value::Scalar(SmallBytes::from(lbuf)),
        AssignScope::Default,
        &policy,
    );
    let _ = state.scopes.set_var(
        sym_r,
        Value::Scalar(SmallBytes::from(rbuf)),
        AssignScope::Default,
        &policy,
    );
    let _ = state.scopes.set_var(
        sym_b,
        Value::Scalar(SmallBytes::from(full)),
        AssignScope::Default,
        &policy,
    );
    let _ = state
        .scopes
        .set_var(sym_c, Value::Integer(cursor), AssignScope::Default, &policy);
}

fn strip_double_dash(args: &[SmallBytes]) -> &[SmallBytes] {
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
        write_stderr(world, "zle", "not enough arguments for -N");
        return Ok(ExitStatus::FAILURE);
    };
    let func = args.get(1).unwrap_or(widget);
    state.widgets.define_user(widget.clone(), func.clone());
    Ok(ExitStatus::SUCCESS)
}

fn zle_define_completion<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_stderr(world, "zle", "not enough arguments for -C");
        return Ok(ExitStatus::FAILURE);
    }
    state
        .widgets
        .define_completion(args[0].clone(), args[1].clone(), args[2].clone());
    Ok(ExitStatus::SUCCESS)
}

fn zle_alias_widget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_stderr(world, "zle", "not enough arguments for -A");
        return Ok(ExitStatus::FAILURE);
    }
    let old_widget = args[0].as_bytes();
    let new_widget = args[1].clone();
    if state.widgets.alias_widget(new_widget, old_widget) {
        Ok(ExitStatus::SUCCESS)
    } else {
        write_stderr(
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
        .widgets
        .iter()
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
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'd' => delete_mode = true,
                b'n' => no_overwrite = true,
                b'a' | b'p' | b'P' | b'k' | b'K' | b'v' | b'e' | b'q' => {}
                _ => {}
            }
        }
        idx += 1;
    }

    let rest = &args[idx..];
    if delete_mode {
        for cmd in rest {
            let _ = state.compdefs.remove(cmd.as_bytes());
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
                if no_overwrite && state.compdefs.contains(cmd) {
                    continue;
                }
                let target = state
                    .compdefs
                    .get(svc)
                    .cloned()
                    .unwrap_or_else(|| SmallBytes::from_slice(svc));
                state.compdefs.set(SmallBytes::from_slice(cmd), target);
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
        if no_overwrite && state.compdefs.contains(cmd) {
            continue;
        }
        state
            .compdefs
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
    state.modules.load("zsh/complete");
    state.modules.load("zsh/computil");
    state.modules.load("zsh/zutil");
    Ok(ExitStatus::SUCCESS)
}

/// `compquote [-p] name...`
pub(crate) fn builtin_compquote<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut idx = 0usize;
    while idx < args.len() && args[idx].as_bytes().starts_with(b"-") {
        if args[idx].as_bytes() == b"--" {
            idx += 1;
            break;
        }
        idx += 1;
    }
    let policy = state.policy.clone();
    for name in &args[idx..] {
        let Some(sym) = state.interner.lookup(name.as_bytes()) else {
            continue;
        };
        let Some(val) = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.clone())
        else {
            continue;
        };
        let quoted = match val {
            Value::Scalar(s) => Value::Scalar(SmallBytes::from(shell_quote_zsh(s.as_bytes()))),
            Value::DenseArray(elems) => Value::DenseArray(
                elems
                    .iter()
                    .map(|e| SmallBytes::from(shell_quote_zsh(e.as_bytes())))
                    .collect(),
            ),
            other => other,
        };
        let _ = state
            .scopes
            .set_var(sym, quoted, AssignScope::Default, &policy);
    }
    Ok(ExitStatus::SUCCESS)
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

/// `zcompile [-UzkRMcat] file [name ...]` — compiles scripts to `OSHB` `.zwc` bundles or validates with `-t`.
pub(crate) fn builtin_zcompile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut test_only = false;
    let mut unaliased = false;
    let mut func_mode = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &flag in &b[1..] {
            match flag {
                b't' => test_only = true,
                b'U' => unaliased = true,
                b'c' | b'a' => func_mode = true,
                _ => {}
            }
        }
        idx += 1;
    }
    if test_only {
        let Some(file) = args.get(idx) else {
            return Ok(ExitStatus::FAILURE);
        };
        let Ok(nfb) = osh_core::NulFreeBytes::new(file.as_bytes()) else {
            return Ok(ExitStatus::FAILURE);
        };
        let Ok(fd) = world.open_fd(&nfb, osh_sys::OpenFlags::READ_ONLY, 0) else {
            return Ok(ExitStatus::FAILURE);
        };
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        let mut ok = true;
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let _ = world.close_fd(fd);
        return Ok(
            if ok && osh_vm::verify_bytecode_bundle_header(&raw).is_ok() {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            },
        );
    }
    if func_mode || args.len().saturating_sub(idx) != 1 {
        return Ok(ExitStatus::SUCCESS);
    }
    let src_path = &args[idx];
    let mut zwc_bytes = Vec::with_capacity(src_path.as_bytes().len() + 4);
    zwc_bytes.extend_from_slice(src_path.as_bytes());
    if !zwc_bytes.ends_with(b".zwc") {
        zwc_bytes.extend_from_slice(b".zwc");
    }
    let zwc_path = SmallBytes::from_slice(&zwc_bytes);
    host.compile_zwc_file(state, world, src_path, &zwc_path, unaliased)
}

/// Context-sensitive completion query helpers (`compset`, `compdescribe`, `comptags`,
/// `comptry`, `compvalues`, `comparguments`) return 1 outside an active completion widget.
pub(crate) fn builtin_comp_context_check<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::FAILURE)
}
