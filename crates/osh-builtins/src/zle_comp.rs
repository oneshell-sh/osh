//! `zsh/zle`, `zsh/complete`, `zsh/computil`, and `zsh/compctl` builtins:
//! `zle`, `bindkey`, `compdef`, `compinit`, `compadd`, `compset`, `compdescribe`,
//! `compquote`, `comptags`, `comptry`, `compvalues`, `comparguments`, `compfiles`,
//! `compgroups`, and `compctl`.

mod bindkey;
mod ops;

pub(crate) use bindkey::builtin_bindkey;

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
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let mut fp_pre = FlagParser::new(args);
    let mut set_widget_name = false;
    while let Some((_, c)) = fp_pre.next_flag() {
        if c == b'w' {
            set_widget_name = true;
        }
    }
    let after_pre = fp_pre.rest();
    let Some(widget) = after_pre.first() else {
        return Ok(ExitStatus::FAILURE);
    };
    // Parse Zsh post-widget options: `zle widget [-f flag] [-n num] [-K keymap] [-N] [-w] [--] [args...]`
    let mut fp_post = FlagParser::new(&after_pre[1..]);
    while let Some((_, c)) = fp_post.next_flag() {
        match c {
            b'f' | b'n' | b'K' => {
                let _ = fp_post.take_arg();
            }
            b'w' => set_widget_name = true,
            _ => {}
        }
    }
    let rest = fp_post.rest();

    let raw_name = widget.as_bytes();
    match state
        .zle_ref()
        .and_then(|z| z.widgets.get(raw_name).cloned())
    {
        Some(WidgetKind::User(func_name)) => {
            let saved_widget = if set_widget_name {
                let sym = state.intern(b"WIDGET");
                let prev = state.core.scopes.get(sym).and_then(|s| s.value.clone());
                let policy = state.core.options;
                let _ = state.core.scopes.set_var(
                    sym,
                    Value::Scalar(widget.clone()),
                    AssignScope::Default,
                    &policy,
                );
                Some((sym, prev))
            } else {
                None
            };
            let status_res = host.call_function(state, world, func_name.as_bytes(), rest);
            if let Some((sym, prev)) = saved_widget {
                let policy = state.core.options;
                match prev {
                    Some(val) => {
                        let _ = state
                            .core
                            .scopes
                            .set_var(sym, val, AssignScope::Default, &policy);
                    }
                    None => {
                        let _ = state.core.scopes.unset_var(sym);
                    }
                }
            }
            status_res
        }
        Some(WidgetKind::Builtin(b)) => Ok(run_builtin_zle_widget(b.as_bytes(), state)),
        Some(WidgetKind::Completion { name, builtin }) => crate::comp::invoke_completion_widget(
            builtin.as_bytes(),
            name.as_bytes(),
            rest,
            state,
            world,
            host,
        ),
        None => Ok(run_builtin_zle_widget(raw_name, state)),
    }
}

/// Runs built-in widget `name` on the editor that is executing the current user widget.
fn run_builtin_zle_widget(name: &[u8], state: &mut ShellState) -> ExitStatus {
    let base = name.strip_prefix(b".").unwrap_or(name);
    if matches!(base, b"kill-whole-line" | b"kill-buffer") {
        state.ensure_completion_mut().reset_menu();
    }
    if let Some(engine) = state.zle_ref().and_then(|z| z.engine.clone())
        && let Ok(mut engine) = engine.try_lock()
        && let Some(status) = engine.run_widget(name, state)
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

/// `zcompile [-UzkRMcat] file [name ...]` — compiles scripts to `OSHB` `.zwc` bundles or validates with `-t`.
pub(crate) fn builtin_zcompile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut test_only = false;
    let mut unaliased = false;
    let mut compile_funcs = false;
    let mut compile_autoloads = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, flag)) = fp.next_flag() {
        match flag {
            b't' => test_only = true,
            b'U' => unaliased = true,
            b'c' => compile_funcs = true,
            b'a' => compile_autoloads = true,
            _ => {}
        }
    }
    let rest = fp.rest();
    if test_only {
        let Some(file) = rest.first() else {
            return Ok(ExitStatus::FAILURE);
        };
        let Some(raw) = read_file_bytes_via_world(world, file.as_bytes()) else {
            return Ok(ExitStatus::FAILURE);
        };
        return Ok(if osh_vm::verify_bytecode_bundle_header(&raw).is_ok() {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        });
    }
    let Some(first) = rest.first() else {
        write_builtin_stderr(state, world, "zcompile", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let zwc_path = ensure_zwc_ext(first.as_bytes());
    if compile_funcs || compile_autoloads {
        let Some(src) =
            collect_zcompile_funcs(state, world, &rest[1..], compile_funcs, compile_autoloads)
        else {
            return Ok(ExitStatus::FAILURE);
        };
        return compile_bytes_as_zwc(state, world, host, &zwc_path, &src, unaliased);
    }
    if rest.len() == 1 {
        return host.compile_zwc_file(state, world, first, &zwc_path, unaliased);
    }
    let mut combined = Vec::new();
    for src_arg in &rest[1..] {
        let Some(bytes) = read_file_bytes_via_world(world, src_arg.as_bytes()) else {
            let name = String::from_utf8_lossy(src_arg.as_bytes());
            write_builtin_stderr(
                state,
                world,
                "zcompile",
                &format!("can't read file: {name}"),
            );
            return Ok(ExitStatus::FAILURE);
        };
        combined.extend_from_slice(&bytes);
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            combined.push(b'\n');
        }
    }
    compile_bytes_as_zwc(state, world, host, &zwc_path, &combined, unaliased)
}

fn ensure_zwc_ext(path: &[u8]) -> SmallBytes {
    if path.ends_with(b".zwc") {
        return SmallBytes::from_slice(path);
    }
    SmallBytes::from([path, b".zwc"].concat())
}

fn read_file_bytes_via_world<W: OsWorld>(world: &mut W, path: &[u8]) -> Option<Vec<u8>> {
    let nfb = osh_core::NulFreeBytes::new(path).ok()?;
    let fd = world.open_fd(&nfb, osh_sys::OpenFlags::READ_ONLY, 0).ok()?;
    let (mut raw, mut buf) = (Vec::new(), [0u8; 8192]);
    let ok = loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break true,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break false,
        }
    };
    let _ = world.close_fd(fd);
    ok.then_some(raw)
}

fn find_autoload_on_fpath<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
) -> Option<Vec<u8>> {
    let sym = state.core.interner.lookup(b"fpath")?;
    let Value::DenseArray(dirs) = state.core.scopes.get(sym)?.value.as_ref()? else {
        return None;
    };
    for dir in dirs.clone().into_iter().filter(|d| !d.is_empty()) {
        let mut path = dir.as_bytes().to_vec();
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        if let Some(body) = read_file_bytes_via_world(world, &path) {
            return Some(body);
        }
    }
    None
}

fn collect_zcompile_funcs<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    names: &[SmallBytes],
    compile_funcs: bool,
    compile_autoloads: bool,
) -> Option<Vec<u8>> {
    let mut targets: Vec<SmallBytes> = names.to_vec();
    if targets.is_empty() {
        let mut push_sym = |s| {
            if let Some(n) = state.core.interner.try_resolve(s) {
                let sb = SmallBytes::from_slice(n);
                if !targets.contains(&sb) {
                    targets.push(sb);
                }
            }
        };
        if compile_funcs {
            state.core.functions.iter().for_each(|(&s, _)| push_sym(s));
        }
        if compile_autoloads {
            state
                .session
                .autoloads
                .iter()
                .for_each(|(&s, _)| push_sym(s));
        }
        targets.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    }
    let mut out = Vec::new();
    for name in targets {
        let raw = name.as_bytes();
        let sym = state.core.interner.lookup(raw);
        if compile_funcs && let Some(entry) = sym.and_then(|s| state.core.functions.get(s)) {
            crate::vars::format::format_function_entry(raw, entry, None, state, &mut out);
        } else if compile_autoloads && let Some(body) = find_autoload_on_fpath(state, world, raw) {
            out.extend_from_slice(raw);
            out.extend_from_slice(b" () {\n");
            out.extend_from_slice(&body);
            if !body.is_empty() && !body.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(b"}\n");
        } else if compile_autoloads
            && let Some(spec) = sym.and_then(|s| state.session.autoloads.get(s))
        {
            crate::vars::format::format_autoload_entry(raw, spec, None, state, &mut out);
        } else if compile_autoloads
            && let Some(entry) = sym.and_then(|s| state.core.functions.get(s))
        {
            crate::vars::format::format_function_entry(raw, entry, None, state, &mut out);
        } else {
            let msg = format!("can't find function: {}", String::from_utf8_lossy(raw));
            write_builtin_stderr(state, world, "zcompile", &msg);
            return None;
        }
    }
    Some(out)
}

fn compile_bytes_as_zwc<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    zwc_path: &SmallBytes,
    bytes: &[u8],
    unaliased: bool,
) -> Result<ExitStatus, VmError> {
    let raw = zwc_path.as_bytes();
    let (dir, base) = match raw.iter().rposition(|&b| b == b'/') {
        Some(0) => (b"/".as_slice(), &raw[1..]),
        Some(pos) => (&raw[..pos], &raw[pos + 1..]),
        None => (b".".as_slice(), raw),
    };
    let tmp_name = format!(
        ".{}.osh-zwc-tmp-{}",
        String::from_utf8_lossy(base),
        world.pid().0
    );
    let tmp_path = match dir {
        b"/" => format!("/{tmp_name}"),
        b"." => tmp_name.clone(),
        _ => format!("{}/{tmp_name}", String::from_utf8_lossy(dir)),
    };
    let (Ok(dir_nfb), Ok(name_nfb), Ok(tmp_nfb)) = (
        osh_core::NulFreeBytes::new(dir),
        osh_core::NulFreeBytes::new(tmp_name.as_bytes()),
        osh_core::NulFreeBytes::new(tmp_path.as_bytes()),
    ) else {
        write_builtin_stderr(state, world, "zcompile", "invalid output path");
        return Ok(ExitStatus::FAILURE);
    };
    let flags = osh_sys::OpenFlags {
        write: true,
        create: true,
        trunc: true,
        excl: true,
        cloexec: true,
        ..osh_sys::OpenFlags::default()
    };
    let dirfd = match world.open_dir_fd(&dir_nfb) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "zcompile", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let fd = match world.open_fd_at(dirfd, &name_nfb, flags, 0o600) {
        Ok(fd) => fd,
        Err(err) => {
            let _ = world.close_fd(dirfd);
            write_builtin_stderr(state, world, "zcompile", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let write_res = write_all_fd(world, fd, bytes);
    let _ = world.close_fd(fd);
    let tmp_sb = SmallBytes::from_slice(tmp_nfb.as_bytes());
    let res = write_res
        .map_err(VmError::Sys)
        .and_then(|()| host.compile_zwc_file(state, world, &tmp_sb, zwc_path, unaliased));
    let _ = world.unlink_at(dirfd, &name_nfb);
    let _ = world.close_fd(dirfd);
    res
}
