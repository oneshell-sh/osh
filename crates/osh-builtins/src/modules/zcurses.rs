//! Zsh `zsh/curses` module builtin (`zcurses`).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::zcurses::{ZcursesCell, ZcursesState, ZcursesWindow, active_attr_names, attr_bit};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, write_all_fd, write_builtin_stderr};

fn parse_usize(arg: &[u8]) -> Option<usize> {
    std::str::from_utf8(arg).ok()?.parse::<usize>().ok()
}

fn ensure_init<'a, W: OsWorld>(
    state: &'a mut ShellState,
    world: &mut W,
) -> Option<&'a mut ZcursesState> {
    let ok = state
        .session
        .zcurses
        .as_deref()
        .is_some_and(|z| z.initialized);
    if !ok {
        write_builtin_stderr(state, world, "zcurses", "not initialized");
        return None;
    }
    state.session.zcurses.as_deref_mut()
}

fn set_array_var(
    state: &mut ShellState,
    name: &[u8],
    elems: Vec<SmallBytes>,
) -> Result<(), VmError> {
    if !is_valid_ident(name) {
        return Ok(());
    }
    let sym = state.intern(name);
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, Value::DenseArray(elems), AssignScope::Default, &policy)?;
    Ok(())
}

fn set_scalar_var(state: &mut ShellState, name: &[u8], val: SmallBytes) -> Result<(), VmError> {
    if !is_valid_ident(name) {
        return Ok(());
    }
    let sym = state.intern(name);
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, Value::Scalar(val), AssignScope::Default, &policy)?;
    Ok(())
}

fn apply_attr_specs(win: &mut ZcursesWindow, specs: &[SmallBytes]) {
    for spec in specs {
        let raw = spec.as_bytes();
        if let Some(slash) = raw.iter().position(|&b| b == b'/') {
            let fg = &raw[..slash];
            let bg = &raw[slash + 1..];
            if !fg.is_empty() {
                win.fg = SmallBytes::from_slice(fg);
            }
            if !bg.is_empty() {
                win.bg = SmallBytes::from_slice(bg);
            }
            continue;
        }
        let (enable, name) = match raw.first() {
            Some(b'+') => (true, &raw[1..]),
            Some(b'-') => (false, &raw[1..]),
            _ => (true, raw),
        };
        if let Some(bit) = attr_bit(name) {
            if enable {
                win.attrs |= bit;
            } else {
                win.attrs &= !bit;
            }
        }
    }
}

fn render_window_ansi(win: &ZcursesWindow) -> String {
    let mut out = String::new();
    for y in 0..win.nlines {
        let row = win.begin_y + y + 1;
        let col = win.begin_x + 1;
        out.push_str(&format!("\x1b[{row};{col}H"));
        for x in 0..win.ncols {
            let cell = &win.cells[y * win.ncols + x];
            out.push(cell.ch);
        }
    }
    out
}

fn decode_key_bytes(buf: &[u8]) -> (SmallBytes, SmallBytes) {
    match buf {
        b"\x1b[A" | b"\x1bOA" => (SmallBytes::empty(), SmallBytes::from("UP")),
        b"\x1b[B" | b"\x1bOB" => (SmallBytes::empty(), SmallBytes::from("DOWN")),
        b"\x1b[C" | b"\x1bOC" => (SmallBytes::empty(), SmallBytes::from("RIGHT")),
        b"\x1b[D" | b"\x1bOD" => (SmallBytes::empty(), SmallBytes::from("LEFT")),
        b"\x1b[H" | b"\x1b[1~" => (SmallBytes::empty(), SmallBytes::from("HOME")),
        b"\x1b[F" | b"\x1b[4~" => (SmallBytes::empty(), SmallBytes::from("END")),
        b"\x1b[5~" => (SmallBytes::empty(), SmallBytes::from("PPAGE")),
        b"\x1b[6~" => (SmallBytes::empty(), SmallBytes::from("NPAGE")),
        b"\x1b[2~" => (SmallBytes::empty(), SmallBytes::from("IC")),
        b"\x1b[3~" => (SmallBytes::empty(), SmallBytes::from("DC")),
        b"\x1b[Z" => (SmallBytes::empty(), SmallBytes::from("BTAB")),
        b"\x7f" | b"\x08" => (SmallBytes::empty(), SmallBytes::from("BACKSPACE")),
        b"\r" | b"\n" => (SmallBytes::from("\n"), SmallBytes::empty()),
        other => (SmallBytes::from_slice(other), SmallBytes::empty()),
    }
}

/// `zcurses subcommand [args...]`
pub(crate) fn builtin_zcurses<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(sub_sb) = args.first() else {
        write_builtin_stderr(state, world, "zcurses", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let sub = sub_sb.as_bytes();
    let rest = &args[1..];

    match sub {
        b"init" => {
            let (cols, rows) = world.term_size(Fd::STDOUT).unwrap_or((80, 24));
            let zc = state.session.zcurses.get_or_insert_with(Default::default);
            zc.init(usize::from(rows), usize::from(cols));
            if world.isatty(Fd::STDOUT) {
                let _ = write_all_fd(world, Fd::STDOUT, b"\x1b[?1049h\x1b[2J\x1b[H");
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"end" => {
            if let Some(zc) = state.session.zcurses.as_deref_mut()
                && zc.initialized
            {
                zc.end();
                if world.isatty(Fd::STDOUT) {
                    let _ = write_all_fd(world, Fd::STDOUT, b"\x1b[0m\x1b[?1049l");
                }
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"addwin" => {
            if rest.len() < 5 {
                write_builtin_stderr(state, world, "zcurses", "addwin: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let (Some(nlines), Some(ncols), Some(by), Some(bx)) = (
                parse_usize(rest[1].as_bytes()),
                parse_usize(rest[2].as_bytes()),
                parse_usize(rest[3].as_bytes()),
                parse_usize(rest[4].as_bytes()),
            ) else {
                write_builtin_stderr(state, world, "zcurses", "addwin: invalid integer argument");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let name = rest[0].clone();
            if !zc.window_order.contains(&name) {
                zc.window_order.push(name.clone());
            }
            zc.windows.insert(
                name.clone(),
                ZcursesWindow::new(name, nlines, ncols, by, bx),
            );
            Ok(ExitStatus::SUCCESS)
        }
        b"delwin" => {
            let Some(name) = rest.first() else {
                write_builtin_stderr(state, world, "zcurses", "delwin: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            if name.as_bytes() == b"stdscr" {
                write_builtin_stderr(state, world, "zcurses", "delwin: cannot delete stdscr");
                return Ok(ExitStatus::FAILURE);
            }
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            if zc.windows.remove(name).is_none() {
                write_builtin_stderr(state, world, "zcurses", "delwin: window not found");
                return Ok(ExitStatus::FAILURE);
            }
            zc.window_order.retain(|w| w != name);
            Ok(ExitStatus::SUCCESS)
        }
        b"move" => {
            if rest.len() < 3 {
                write_builtin_stderr(state, world, "zcurses", "move: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let (Some(y), Some(x)) = (
                parse_usize(rest[1].as_bytes()),
                parse_usize(rest[2].as_bytes()),
            ) else {
                write_builtin_stderr(state, world, "zcurses", "move: invalid coordinates");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(&rest[0]) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            if y >= win.nlines || x >= win.ncols {
                write_builtin_stderr(state, world, "zcurses", "move: coordinates out of bounds");
                return Ok(ExitStatus::FAILURE);
            }
            win.cur_y = y;
            win.cur_x = x;
            Ok(ExitStatus::SUCCESS)
        }
        b"char" | b"string" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(&rest[0]) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            let text = String::from_utf8_lossy(rest[1].as_bytes());
            if sub == b"char" {
                if let Some(ch) = text.chars().next() {
                    win.write_char(ch);
                }
            } else {
                for ch in text.chars() {
                    win.write_char(ch);
                }
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"border" => {
            let Some(target) = rest.first() else {
                write_builtin_stderr(state, world, "zcurses", "border: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(target) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            let ch_at = |i: usize, def: char| {
                rest.get(i)
                    .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
                    .and_then(|s| s.chars().next())
                    .unwrap_or(def)
            };
            let (ls, rs, ts, bs, tl, tr, bl, br) = (
                ch_at(1, '|'),
                ch_at(2, '|'),
                ch_at(3, '-'),
                ch_at(4, '-'),
                ch_at(5, '+'),
                ch_at(6, '+'),
                ch_at(7, '+'),
                ch_at(8, '+'),
            );
            let (h, w) = (win.nlines, win.ncols);
            if h >= 1 && w >= 1 {
                for x in 0..w {
                    if let Some(i) = win.cell_index(0, x) {
                        win.cells[i].ch = ts;
                    }
                    if let Some(i) = win.cell_index(h - 1, x) {
                        win.cells[i].ch = bs;
                    }
                }
                for y in 0..h {
                    if let Some(i) = win.cell_index(y, 0) {
                        win.cells[i].ch = ls;
                    }
                    if let Some(i) = win.cell_index(y, w - 1) {
                        win.cells[i].ch = rs;
                    }
                }
                if let Some(i) = win.cell_index(0, 0) {
                    win.cells[i].ch = tl;
                }
                if let Some(i) = win.cell_index(0, w - 1) {
                    win.cells[i].ch = tr;
                }
                if let Some(i) = win.cell_index(h - 1, 0) {
                    win.cells[i].ch = bl;
                }
                if let Some(i) = win.cell_index(h - 1, w - 1) {
                    win.cells[i].ch = br;
                }
                win.dirty = true;
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"clear" => {
            let Some(target) = rest.first() else {
                write_builtin_stderr(state, world, "zcurses", "clear: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let mode = rest.get(1).map_or(b"".as_slice(), |m| m.as_bytes());
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(target) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            let blank = ZcursesCell {
                ch: win.bg_ch,
                fg: win.fg.clone(),
                bg: win.bg.clone(),
                attrs: win.attrs,
            };
            match mode {
                b"eol" => {
                    for x in win.cur_x..win.ncols {
                        if let Some(i) = win.cell_index(win.cur_y, x) {
                            win.cells[i] = blank.clone();
                        }
                    }
                }
                b"bot" => {
                    if let Some(start) = win.cell_index(win.cur_y, win.cur_x) {
                        for cell in &mut win.cells[start..] {
                            *cell = blank.clone();
                        }
                    }
                }
                _ => {
                    win.cells.fill(blank);
                    win.cur_y = 0;
                    win.cur_x = 0;
                }
            }
            win.dirty = true;
            Ok(ExitStatus::SUCCESS)
        }
        b"position" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "position: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let pos = {
                let Some(zc) = ensure_init(state, world) else {
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(win) = zc.windows.get(&rest[0]) else {
                    write_builtin_stderr(state, world, "zcurses", "window not found");
                    return Ok(ExitStatus::FAILURE);
                };
                vec![
                    SmallBytes::from(win.cur_y.to_string()),
                    SmallBytes::from(win.cur_x.to_string()),
                    SmallBytes::from(win.begin_y.to_string()),
                    SmallBytes::from(win.begin_x.to_string()),
                    SmallBytes::from(win.nlines.to_string()),
                    SmallBytes::from(win.ncols.to_string()),
                ]
            };
            set_array_var(state, rest[1].as_bytes(), pos)?;
            Ok(ExitStatus::SUCCESS)
        }
        b"querychar" => {
            let Some(target) = rest.first() else {
                write_builtin_stderr(state, world, "zcurses", "querychar: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let param = rest.get(1).map_or(b"reply".as_slice(), |p| p.as_bytes());
            let items = {
                let Some(zc) = ensure_init(state, world) else {
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(win) = zc.windows.get(target) else {
                    write_builtin_stderr(state, world, "zcurses", "window not found");
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(idx) = win.cell_index(win.cur_y, win.cur_x) else {
                    return Ok(ExitStatus::FAILURE);
                };
                let cell = &win.cells[idx];
                let mut ch_buf = [0u8; 4];
                let ch_s = cell.ch.encode_utf8(&mut ch_buf);
                let color = format!(
                    "{}/{}",
                    String::from_utf8_lossy(cell.fg.as_bytes()),
                    String::from_utf8_lossy(cell.bg.as_bytes())
                );
                let mut out = vec![SmallBytes::from(&*ch_s), SmallBytes::from(color)];
                out.extend(active_attr_names(cell.attrs));
                out
            };
            set_array_var(state, param, items)?;
            Ok(ExitStatus::SUCCESS)
        }
        b"attr" | b"bg" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(&rest[0]) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            apply_attr_specs(win, &rest[1..]);
            if sub == b"bg" {
                win.dirty = true;
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"touch" => {
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            for target in rest {
                if let Some(win) = zc.windows.get_mut(target) {
                    win.dirty = true;
                }
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"refresh" => {
            let tty = world.isatty(Fd::STDOUT);
            let mut buf = String::new();
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let targets: Vec<SmallBytes> = if rest.is_empty() {
                zc.window_order.clone()
            } else {
                rest.to_vec()
            };
            for name in targets {
                if let Some(win) = zc.windows.get_mut(&name) {
                    if tty && win.dirty {
                        buf.push_str(&render_window_ansi(win));
                    }
                    win.dirty = false;
                }
            }
            if !buf.is_empty() {
                let _ = write_all_fd(world, Fd::STDOUT, buf.as_bytes());
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"scroll" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "scroll: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(&rest[0]) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            match rest[1].as_bytes() {
                b"on" => win.scrollok = true,
                b"off" => win.scrollok = false,
                other => {
                    if let Ok(s) = std::str::from_utf8(other)
                        && let Ok(n) = s.parse::<isize>()
                    {
                        win.scroll_lines(n);
                    }
                }
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"timeout" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "timeout: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let Ok(ms) = std::str::from_utf8(rest[1].as_bytes())
                .unwrap_or("")
                .parse::<i32>()
            else {
                write_builtin_stderr(state, world, "zcurses", "timeout: invalid integer");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(win) = zc.windows.get_mut(&rest[0]) else {
                write_builtin_stderr(state, world, "zcurses", "window not found");
                return Ok(ExitStatus::FAILURE);
            };
            win.timeout_ms = ms;
            Ok(ExitStatus::SUCCESS)
        }
        b"resize" => {
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zcurses", "resize: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let (Some(lines), Some(cols)) = (
                parse_usize(rest[0].as_bytes()),
                parse_usize(rest[1].as_bytes()),
            ) else {
                write_builtin_stderr(state, world, "zcurses", "resize: invalid dimensions");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(zc) = ensure_init(state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            zc.term_lines = lines.max(1);
            zc.term_cols = cols.max(1);
            if let Some(stdscr) = zc.windows.get_mut(b"stdscr".as_slice()) {
                *stdscr = ZcursesWindow::new(
                    SmallBytes::from("stdscr"),
                    zc.term_lines,
                    zc.term_cols,
                    0,
                    0,
                );
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"input" => {
            let Some(target) = rest.first() else {
                write_builtin_stderr(state, world, "zcurses", "input: not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let timeout = {
                let Some(zc) = ensure_init(state, world) else {
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(win) = zc.windows.get(target) else {
                    write_builtin_stderr(state, world, "zcurses", "window not found");
                    return Ok(ExitStatus::FAILURE);
                };
                win.timeout_ms
            };
            if timeout >= 0 {
                let ready = world.poll_readable(&[Fd::STDIN], timeout)?;
                if ready.is_empty() {
                    return Ok(ExitStatus::FAILURE);
                }
            }
            let mut buf = [0u8; 16];
            let n = world.read_fd(Fd::STDIN, &mut buf)?;
            if n == 0 {
                return Ok(ExitStatus::FAILURE);
            }
            let (ch_val, key_val) = decode_key_bytes(&buf[..n]);
            if let Some(p) = rest.get(1) {
                set_scalar_var(state, p.as_bytes(), ch_val)?;
            }
            if let Some(kp) = rest.get(2) {
                set_scalar_var(state, kp.as_bytes(), key_val)?;
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"mouse" => Ok(ExitStatus::SUCCESS),
        _ => {
            write_builtin_stderr(
                state,
                world,
                "zcurses",
                &format!("unknown subcommand: {}", String::from_utf8_lossy(sub)),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}
