//! Runtime ZLE control operations: `zle -F`, `zle -I`, `zle -R`, `zle -M`, and `zle -U`.

use std::fmt::Write as _;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::VmError;

use super::strip_double_dash;
use crate::flags::FlagParser;
use crate::util::{parse_int_arg, shell_quote_zsh, write_all_fd, write_builtin_stderr};

pub(super) struct InvokeArgs<'a> {
    pub widget: &'a SmallBytes,
    pub rest: &'a [SmallBytes],
    pub set_widget_name: bool,
    pub nolast: bool,
    pub numeric: Option<Option<i64>>,
}

pub(super) struct SavedInvokeState {
    widget: Option<(osh_core::Symbol, Option<Value>)>,
    numeric: Option<(osh_core::Symbol, Option<Value>)>,
    last_widget: Option<(osh_core::Symbol, Option<Value>)>,
}

/// `zle -f <flag>...` — sets runtime widget flags (currently `nolast`).
pub(super) fn zle_flags(
    args: &[SmallBytes],
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    for arg in strip_double_dash(args) {
        if arg.as_bytes() == b"nolast" {
            state.ensure_zle_mut().nolast = true;
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// Parses pre- and post-widget options for `zle [-w] widget [-f flag] [-n num] [-K keymap] [-N] [-w] [--] [args...]`.
pub(super) fn parse_invoke_args<'a, W: OsWorld>(
    args: &'a [SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Option<InvokeArgs<'a>> {
    let mut fp_pre = FlagParser::new(args);
    let mut set_widget_name = false;
    while let Some((_, c)) = fp_pre.next_flag() {
        if c == b'w' {
            set_widget_name = true;
        }
    }
    let after_pre = fp_pre.rest();
    let widget = after_pre.first()?;
    let mut nolast = false;
    let mut numeric: Option<Option<i64>> = None;
    let mut fp_post = FlagParser::new(&after_pre[1..]);
    while let Some((_, c)) = fp_post.next_flag() {
        match c {
            b'f' => {
                if let Some(flag_val) = fp_post.take_arg()
                    && flag_val == b"nolast"
                {
                    nolast = true;
                }
            }
            b'n' => {
                let Some(num_raw) = fp_post.take_arg() else {
                    write_builtin_stderr(state, world, "zle", "not enough arguments for -n");
                    return None;
                };
                let Some(n) = parse_int_arg(num_raw) else {
                    write_builtin_stderr(
                        state,
                        world,
                        "zle",
                        &format!("number expected: {}", String::from_utf8_lossy(num_raw)),
                    );
                    return None;
                };
                numeric = Some(Some(n));
            }
            b'N' => numeric = Some(None),
            b'K' => {
                let _ = fp_post.take_arg();
            }
            b'w' => set_widget_name = true,
            _ => {}
        }
    }
    Some(InvokeArgs {
        widget,
        rest: fp_post.rest(),
        set_widget_name,
        nolast,
        numeric,
    })
}

pub(super) fn apply_invoke_overrides(
    state: &mut ShellState,
    parsed: &InvokeArgs<'_>,
) -> SavedInvokeState {
    let widget = parsed
        .set_widget_name
        .then(|| save_and_set(state, b"WIDGET", Some(Value::Scalar(parsed.widget.clone()))));
    let numeric = parsed
        .numeric
        .map(|opt_n| save_and_set(state, b"NUMERIC", opt_n.map(Value::Integer)));
    let last_widget = if parsed.nolast {
        state.ensure_zle_mut().nolast = true;
        let sym = state.intern(b"LASTWIDGET");
        let prev = state.core.scopes.get(sym).and_then(|s| s.value.clone());
        Some((sym, prev))
    } else {
        None
    };
    SavedInvokeState {
        widget,
        numeric,
        last_widget,
    }
}

pub(super) fn restore_invoke_overrides(state: &mut ShellState, saved: SavedInvokeState) {
    for entry in [saved.last_widget, saved.numeric, saved.widget]
        .into_iter()
        .flatten()
    {
        restore_var(state, entry.0, entry.1);
    }
}

fn save_and_set(
    state: &mut ShellState,
    name: &[u8],
    new_val: Option<Value>,
) -> (osh_core::Symbol, Option<Value>) {
    let sym = state.intern(name);
    let prev = state.core.scopes.get(sym).and_then(|s| s.value.clone());
    restore_var(state, sym, new_val);
    (sym, prev)
}

fn restore_var(state: &mut ShellState, sym: osh_core::Symbol, val: Option<Value>) {
    let policy = state.core.options;
    match val {
        Some(v) => {
            let _ = state
                .core
                .scopes
                .set_var(sym, v, AssignScope::Default, &policy);
        }
        None => {
            let _ = state.core.scopes.unset_var(sym);
        }
    }
}

/// `zle -F [-L | -w] [--] [fd [handler]]`
pub(super) fn zle_fd_handler<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list_as_cmd = false;
    let mut widget_mode = false;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'L' => list_as_cmd = true,
            b'w' => widget_mode = true,
            b'F' => {}
            _ => return Ok(ExitStatus::FAILURE),
        }
    }

    let rest = fp.rest();
    if list_as_cmd || (rest.is_empty() && !widget_mode) {
        return list_fd_handlers(rest, list_as_cmd, state, world);
    }

    let Some(fd_arg) = rest.first() else {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -F");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(fd) = parse_fd_or_err(fd_arg.as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };

    if let Some(handler) = rest.get(1) {
        if handler.is_empty() {
            write_builtin_stderr(state, world, "zle", "empty handler name for -F");
            return Ok(ExitStatus::FAILURE);
        }
        if let Ok(fd_val) = osh_core::Fd::new(fd)
            && !osh_state::check_user_fd(state, fd_val)
        {
            write_builtin_stderr(state, world, "zle", &format!("bad file descriptor: {fd}"));
            return Ok(ExitStatus::FAILURE);
        }
        state
            .ensure_zle_mut()
            .fd_handlers
            .insert(fd, handler.clone());
    } else {
        state.ensure_zle_mut().fd_handlers.remove(&fd);
    }
    Ok(ExitStatus::SUCCESS)
}

fn list_fd_handlers<W: OsWorld>(
    filter: &[SmallBytes],
    as_commands: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut filter_fds = Vec::with_capacity(filter.len());
    for arg in filter {
        let Some(fd) = parse_fd_or_err(arg.as_bytes(), state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        filter_fds.push(fd);
    }

    let mut out = Vec::new();
    let mut fd_buf = String::with_capacity(12);
    for (&fd, handler) in state.zle_ref().into_iter().flat_map(|z| &z.fd_handlers) {
        if !filter_fds.is_empty() && !filter_fds.contains(&fd) {
            continue;
        }
        fd_buf.clear();
        let _ = write!(fd_buf, "{fd}");
        if as_commands {
            out.extend_from_slice(b"zle -F ");
            out.extend_from_slice(fd_buf.as_bytes());
            out.push(b' ');
            out.extend_from_slice(&shell_quote_zsh(handler.as_bytes()));
            out.push(b'\n');
        } else {
            out.extend_from_slice(fd_buf.as_bytes());
            out.push(b' ');
            out.extend_from_slice(handler.as_bytes());
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `zle -I` — invalidates the current ZLE display so external output does not collide
/// with the prompt.
pub(super) fn zle_invalidate<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    if let Some(engine) = state.zle_ref().and_then(|z| z.engine.clone())
        && let Ok(mut guard) = engine.try_lock()
    {
        let bytes_opt = guard.begin_invalidate();
        drop(guard);
        if let Some((fd, bytes)) = bytes_opt {
            write_all_fd(world, fd, &bytes)?;
        }
        state.ensure_zle_mut().display.trashed = true;
    } else {
        state.ensure_zle_mut().display.invalidate = true;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zle -R [-c] [status_msg [list...]]` — requests a display refresh and optional
/// status message update / completion list clear.
pub(super) fn zle_redisplay(
    args: &[SmallBytes],
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let mut clear_list = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        if c == b'c' {
            clear_list = true;
        }
    }

    state.ensure_zle_mut().display.redraw = true;
    if clear_list {
        state.ensure_zle_mut().display.clear_list = true;
    }
    if let Some(msg) = fp.rest().first() {
        if msg.is_empty() {
            state.ensure_zle_mut().status_msg = None;
        } else {
            state.ensure_zle_mut().status_msg = Some(msg.clone());
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zle -M [--] <msg>` — displays `<msg>` below the prompt on the next redraw.
pub(super) fn zle_message<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let rest = strip_double_dash(args);
    let Some(msg) = rest.first() else {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -M");
        return Ok(ExitStatus::FAILURE);
    };
    state.ensure_zle_mut().status_msg = Some(msg.clone());
    state.ensure_zle_mut().display.redraw = true;
    Ok(ExitStatus::SUCCESS)
}

/// `zle -U [--] <string>` — pushes bytes of `<string>` onto the front of the unread
/// key queue in order so the most recent `zle -U` is read first.
pub(super) fn zle_unget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !state.zle_ref().is_some_and(|z| z.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let rest = strip_double_dash(args);
    let Some(keys) = rest.first() else {
        write_builtin_stderr(state, world, "zle", "not enough arguments for -U");
        return Ok(ExitStatus::FAILURE);
    };
    for &b in keys.as_bytes().iter().rev() {
        state.ensure_zle_mut().unread_keys.push_front(b);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zle -T [-L | -r] [tc [func]]` — registers, lists, or removes the termcap output transform.
pub(super) fn zle_transform<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let head = args.first().map_or(b"".as_slice(), SmallBytes::as_bytes);
    let mut remove = head == b"-Tr" || head == b"-rT";
    let mut list_cmd = head == b"-TL" || head == b"-LT";
    let mut rest = &args[1..];
    while let Some(opt) = rest.first() {
        match opt.as_bytes() {
            b"-r" => {
                remove = true;
                rest = &rest[1..];
            }
            b"-L" => {
                list_cmd = true;
                rest = &rest[1..];
            }
            b"--" => {
                rest = &rest[1..];
                break;
            }
            _ => break,
        }
    }

    if remove {
        if rest.len() == 1 && rest[0].as_bytes() == b"tc" {
            state.ensure_zle_mut().tc_transform = None;
            return Ok(ExitStatus::SUCCESS);
        }
        write_builtin_stderr(state, world, "zle", "invalid transformation for -Tr");
        return Ok(ExitStatus::FAILURE);
    }

    if rest.is_empty() {
        if let Some(func) = state.zle_ref().and_then(|z| z.tc_transform.as_ref()) {
            let mut out = Vec::with_capacity(func.len() + 16);
            if list_cmd {
                out.extend_from_slice(b"zle -T tc ");
            } else {
                out.extend_from_slice(b"tc ");
            }
            out.extend_from_slice(func.as_bytes());
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if rest.len() == 2 && rest[0].as_bytes() == b"tc" {
        state.ensure_zle_mut().tc_transform = Some(rest[1].clone());
        return Ok(ExitStatus::SUCCESS);
    }

    write_builtin_stderr(state, world, "zle", "invalid arguments for -T");
    Ok(ExitStatus::FAILURE)
}

fn parse_fd_or_err<W: OsWorld>(bytes: &[u8], state: &ShellState, world: &mut W) -> Option<i32> {
    if !bytes.is_empty()
        && bytes.iter().all(u8::is_ascii_digit)
        && let Ok(text) = std::str::from_utf8(bytes)
        && let Ok(fd) = text.parse::<i32>()
        && fd >= 0
    {
        return Some(fd);
    }
    write_builtin_stderr(
        state,
        world,
        "zle",
        &format!(
            "invalid file descriptor: {}",
            String::from_utf8_lossy(bytes)
        ),
    );
    None
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::{BuiltinDispatcher, NoopEvalHost};

    use crate::BuiltinRegistry;

    fn run_zle(
        reg: &mut BuiltinRegistry,
        args: &[&str],
        state: &mut ShellState,
        world: &mut MockWorld,
    ) -> ExitStatus {
        let sb: Vec<SmallBytes> = args.iter().map(|&s| SmallBytes::from(s)).collect();
        let mut host = NoopEvalHost;
        reg.run_builtin(b"zle", &sb, state, world, &mut host)
            .expect("zle builtin should not error")
    }

    #[test]
    fn zle_f_register_list_quote_remove_and_validate() {
        let mut reg = BuiltinRegistry::new();
        let mut state = ShellState::new(DialectId::Zsh, false);

        // Register two watchers (including `-w` form and one needing quoting).
        let mut w = MockWorld::new();
        assert_eq!(
            run_zle(&mut reg, &["-F", "7", "on_pipe"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            run_zle(
                &mut reg,
                &["-F", "-w", "4", "my handler"],
                &mut state,
                &mut w
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            state.ensure_zle_mut().fd_handlers.get(&7),
            Some(&SmallBytes::from("on_pipe"))
        );
        assert_eq!(
            state.ensure_zle_mut().fd_handlers.get(&4),
            Some(&SmallBytes::from("my handler"))
        );

        // Plain `zle -F` prints `fd handler` lines sorted by fd.
        let mut w_plain = MockWorld::new();
        assert_eq!(
            run_zle(&mut reg, &["-F"], &mut state, &mut w_plain),
            ExitStatus::SUCCESS
        );
        assert_eq!(w_plain.stdout_bytes(), b"4 my handler\n7 on_pipe\n");

        // `zle -F -L` prints `zle -F <fd> <quoted_handler>`.
        let mut w_cmd = MockWorld::new();
        assert_eq!(
            run_zle(&mut reg, &["-F", "-L"], &mut state, &mut w_cmd),
            ExitStatus::SUCCESS
        );
        let cmd_out = String::from_utf8_lossy(w_cmd.stdout_bytes());
        assert!(cmd_out.contains("zle -F 4 my\\ handler\n"), "{cmd_out:?}");
        assert!(cmd_out.contains("zle -F 7 on_pipe\n"), "{cmd_out:?}");

        // Invalid fds fail.
        let mut w_err = MockWorld::new();
        assert_eq!(
            run_zle(&mut reg, &["-F", "-1", "fn"], &mut state, &mut w_err),
            ExitStatus::FAILURE
        );
        assert_eq!(
            run_zle(&mut reg, &["-F", "not_an_fd", "fn"], &mut state, &mut w_err),
            ExitStatus::FAILURE
        );

        // Remove fd 4 and verify only fd 7 remains.
        let mut w_rm = MockWorld::new();
        assert_eq!(
            run_zle(&mut reg, &["-F", "4"], &mut state, &mut w_rm),
            ExitStatus::SUCCESS
        );
        assert!(!state.ensure_zle_mut().fd_handlers.contains_key(&4));
        assert!(state.ensure_zle_mut().fd_handlers.contains_key(&7));
    }

    #[test]
    fn zle_i_r_m_u_require_active_and_update_state() {
        let mut reg = BuiltinRegistry::new();
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut w = MockWorld::new();

        // Inactive ZLE returns failure for -I, -R, -M, -U.
        assert_eq!(
            run_zle(&mut reg, &["-I"], &mut state, &mut w),
            ExitStatus::FAILURE
        );
        assert_eq!(
            run_zle(&mut reg, &["-R"], &mut state, &mut w),
            ExitStatus::FAILURE
        );
        assert_eq!(
            run_zle(&mut reg, &["-M", "hi"], &mut state, &mut w),
            ExitStatus::FAILURE
        );
        assert_eq!(
            run_zle(&mut reg, &["-U", "abc"], &mut state, &mut w),
            ExitStatus::FAILURE
        );

        state.ensure_zle_mut().active = true;

        // `zle -I`
        assert_eq!(
            run_zle(&mut reg, &["-I"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert!(state.ensure_zle_mut().display.invalidate);

        // `zle -M`
        assert_eq!(
            run_zle(&mut reg, &["-M", "status hello"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            state.ensure_zle_mut().status_msg,
            Some(SmallBytes::from("status hello"))
        );
        assert!(state.ensure_zle_mut().display.redraw);

        // `zle -R -c "updated"` and `zle -R ""`
        state.ensure_zle_mut().display.redraw = false;
        assert_eq!(
            run_zle(
                &mut reg,
                &["-R", "-c", "updated", "item1"],
                &mut state,
                &mut w
            ),
            ExitStatus::SUCCESS
        );
        assert!(state.ensure_zle_mut().display.redraw);
        assert!(state.ensure_zle_mut().display.clear_list);
        assert_eq!(
            state.ensure_zle_mut().status_msg,
            Some(SmallBytes::from("updated"))
        );

        assert_eq!(
            run_zle(&mut reg, &["-R", ""], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(state.ensure_zle_mut().status_msg, None);

        // `zle -U` prepends in order so most recent push is read first.
        assert_eq!(
            run_zle(&mut reg, &["-U", "world"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            run_zle(&mut reg, &["-U", "hello "], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        let drained: Vec<u8> = state.ensure_zle_mut().unread_keys.drain(..).collect();
        assert_eq!(drained, b"hello world");
    }
}
