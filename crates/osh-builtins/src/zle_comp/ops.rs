//! Runtime ZLE control operations: `zle -F`, `zle -I`, `zle -R`, `zle -M`, and `zle -U`.

use std::fmt::Write as _;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::util::{shell_quote_zsh, write_all_fd, write_stderr};

/// `zle -F [-L | -w] [--] [fd [handler]]`
pub(super) fn zle_fd_handler<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list_as_cmd = false;
    let mut widget_mode = false;
    if let Some(first) = args.first() {
        for &b in &first.as_bytes()[1..] {
            match b {
                b'L' => list_as_cmd = true,
                b'w' => widget_mode = true,
                b'F' => {}
                _ => return Ok(ExitStatus::FAILURE),
            }
        }
    }

    let mut idx = 1usize;
    while let Some(arg) = args.get(idx) {
        let b = arg.as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() >= 2 && b[0] == b'-' && b[1..].iter().all(|&c| c == b'L' || c == b'w') {
            if b[1..].contains(&b'L') {
                list_as_cmd = true;
            }
            if b[1..].contains(&b'w') {
                widget_mode = true;
            }
            idx += 1;
            continue;
        }
        break;
    }

    let rest = &args[idx..];
    if list_as_cmd || (rest.is_empty() && !widget_mode) {
        return list_fd_handlers(rest, list_as_cmd, state, world);
    }

    let Some(fd_arg) = rest.first() else {
        write_stderr(world, "zle", "not enough arguments for -F");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(fd) = parse_non_negative_fd(fd_arg.as_bytes()) else {
        write_stderr(
            world,
            "zle",
            &format!(
                "invalid file descriptor: {}",
                String::from_utf8_lossy(fd_arg.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };

    if let Some(handler) = rest.get(1) {
        if handler.is_empty() {
            write_stderr(world, "zle", "empty handler name for -F");
            return Ok(ExitStatus::FAILURE);
        }
        state.zle_fd_handlers.insert(fd, handler.clone());
    } else {
        state.zle_fd_handlers.remove(&fd);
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
        let Some(fd) = parse_non_negative_fd(arg.as_bytes()) else {
            write_stderr(
                world,
                "zle",
                &format!(
                    "invalid file descriptor: {}",
                    String::from_utf8_lossy(arg.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        filter_fds.push(fd);
    }

    let mut out = Vec::new();
    let mut fd_buf = String::with_capacity(12);
    for (&fd, handler) in &state.zle_fd_handlers {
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
pub(super) fn zle_invalidate(state: &mut ShellState) -> Result<ExitStatus, VmError> {
    if !state.zle_active {
        return Ok(ExitStatus::FAILURE);
    }
    state.zle_invalidate_requested = true;
    Ok(ExitStatus::SUCCESS)
}

/// `zle -R [-c] [status_msg [list...]]` — requests a display refresh and optional
/// status message update / completion list clear.
pub(super) fn zle_redisplay(
    args: &[SmallBytes],
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    if !state.zle_active {
        return Ok(ExitStatus::FAILURE);
    }
    let mut clear_list = args
        .first()
        .is_some_and(|a| a.as_bytes()[1..].contains(&b'c'));
    let mut idx = 1usize;
    while let Some(arg) = args.get(idx) {
        let b = arg.as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-c" {
            clear_list = true;
            idx += 1;
            continue;
        }
        break;
    }

    state.zle_redraw_requested = true;
    if clear_list {
        state.zle_clear_list_requested = true;
    }
    if let Some(msg) = args.get(idx) {
        if msg.is_empty() {
            state.zle_status_msg = None;
        } else {
            state.zle_status_msg = Some(msg.clone());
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
    if !state.zle_active {
        return Ok(ExitStatus::FAILURE);
    }
    let rest = strip_double_dash(args);
    let Some(msg) = rest.first() else {
        write_stderr(world, "zle", "not enough arguments for -M");
        return Ok(ExitStatus::FAILURE);
    };
    state.zle_status_msg = Some(msg.clone());
    state.zle_redraw_requested = true;
    Ok(ExitStatus::SUCCESS)
}

/// `zle -U [--] <string>` — pushes bytes of `<string>` onto the front of the unread
/// key queue in order so the most recent `zle -U` is read first.
pub(super) fn zle_unget<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !state.zle_active {
        return Ok(ExitStatus::FAILURE);
    }
    let rest = strip_double_dash(args);
    let Some(keys) = rest.first() else {
        write_stderr(world, "zle", "not enough arguments for -U");
        return Ok(ExitStatus::FAILURE);
    };
    for &b in keys.as_bytes().iter().rev() {
        state.zle_unread_keys.push_front(b);
    }
    Ok(ExitStatus::SUCCESS)
}

fn strip_double_dash(args: &[SmallBytes]) -> &[SmallBytes] {
    if args.first().is_some_and(|a| a.as_bytes() == b"--") {
        &args[1..]
    } else {
        args
    }
}

fn parse_non_negative_fd(bytes: &[u8]) -> Option<i32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let fd = text.parse::<i32>().ok()?;
    (fd >= 0).then_some(fd)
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
            state.zle_fd_handlers.get(&7),
            Some(&SmallBytes::from("on_pipe"))
        );
        assert_eq!(
            state.zle_fd_handlers.get(&4),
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
        assert!(!state.zle_fd_handlers.contains_key(&4));
        assert!(state.zle_fd_handlers.contains_key(&7));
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

        state.zle_active = true;

        // `zle -I`
        assert_eq!(
            run_zle(&mut reg, &["-I"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert!(state.zle_invalidate_requested);

        // `zle -M`
        assert_eq!(
            run_zle(&mut reg, &["-M", "status hello"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(state.zle_status_msg, Some(SmallBytes::from("status hello")));
        assert!(state.zle_redraw_requested);

        // `zle -R -c "updated"` and `zle -R ""`
        state.zle_redraw_requested = false;
        assert_eq!(
            run_zle(
                &mut reg,
                &["-R", "-c", "updated", "item1"],
                &mut state,
                &mut w
            ),
            ExitStatus::SUCCESS
        );
        assert!(state.zle_redraw_requested);
        assert!(state.zle_clear_list_requested);
        assert_eq!(state.zle_status_msg, Some(SmallBytes::from("updated")));

        assert_eq!(
            run_zle(&mut reg, &["-R", ""], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(state.zle_status_msg, None);

        // `zle -U` prepends in order so most recent push is read first.
        assert_eq!(
            run_zle(&mut reg, &["-U", "world"], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            run_zle(&mut reg, &["-U", "hello "], &mut state, &mut w),
            ExitStatus::SUCCESS
        );
        let drained: Vec<u8> = state.zle_unread_keys.drain(..).collect();
        assert_eq!(drained, b"hello world");
    }
}
