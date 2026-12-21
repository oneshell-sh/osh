//! Line-buffered stdin reader, non-ZLE interactive loop, `PRINT_EXIT_VALUE`, and `RM_STAR_SILENT`.

use osh_core::{ExitStatus, Fd, Interner, NulFreeBytes, SmallBytes, SourceId};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_parse::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_zle::ZleHost;

use crate::bc_cache::write_stderr_all;
use crate::session::ShellSession;
use crate::session_host::{ParseOrigin, SessionHost};
use crate::zle_host::SessionZleHost;

const DEFAULT_PS1: &[u8] = b"%m%# ";

impl<W: OsWorld> ShellSession<W> {
    /// Reads commands from standard input (FD 0) line-by-line and executes each complete
    /// top-level unit without over-reading past line boundaries.
    ///
    /// Handles non-interactive line buffering (so child processes inherit unread stdin),
    /// interactive non-ZLE (`+Z` or non-TTY `-is`) prompt rendering, history recording,
    /// top-level error recovery (`${...?...}`), and `PRINT_EXIT_VALUE`.
    pub fn run_stdin(&mut self) -> ExitStatus {
        let pushed_toplevel = self.state.core.eval_context.is_empty();
        if pushed_toplevel {
            self.state
                .core
                .eval_context
                .push(SmallBytes::from("toplevel"));
        }
        if self.state.core.interactive {
            crate::interactive::install_interactive_signals(&self.state, &mut self.world);
            let is_tty = self.world.isatty(Fd::STDIN);
            let _ = crate::interactive::capture_shell_pgid(&mut self.world, is_tty);
            if self.state.core.options.dialect == osh_core::DialectId::Bash {
                osh_builtins::modules::load_bash_histfile_on_startup(
                    &mut self.state,
                    &mut self.world,
                );
            }
        }
        let status = self.run_stdin_loop();
        if self.state.core.interactive {
            if !self.should_exit() {
                let _ =
                    osh_state::check_interactive_exit_jobs(&mut self.state, &mut self.world, false);
            }
            if self.state.core.options.dialect == osh_core::DialectId::Bash {
                osh_builtins::modules::save_bash_histfile_on_exit(&self.state, &mut self.world);
            } else {
                self.state.session.histfile.on_exit(
                    &self.state.core,
                    &mut self.state.session.history,
                    &mut self.world,
                );
            }
        }
        if pushed_toplevel {
            self.state.core.eval_context.pop();
        }
        status
    }

    fn run_stdin_loop(&mut self) -> ExitStatus {
        let mut pending = Vec::new();
        let mut line = Vec::new();
        let mut lines_read = 0;
        let mut operate_next_id: Option<u64> = None;

        loop {
            if self.state.core.interactive
                && pending.is_empty()
                && self.world.isatty(Fd::STDIN)
                && self.state.get_zsh_option("zle") == Some(true)
            {
                return self.run_interactive_zle();
            }
            if self.state.core.interactive {
                osh_state::reap_and_notify_bg_jobs(&mut self.state, &mut self.world);
                if pending.is_empty()
                    && let Some(status) = self.run_bash_prompt_commands()
                {
                    return status;
                }
                self.write_stdin_prompt(pending.is_empty());
            }

            let echo_bash_stdin = self.state.core.options.dialect == osh_core::DialectId::Bash
                && self.state.core.interactive
                && !self.world.isatty(Fd::STDIN);
            line.clear();
            let read_res = if echo_bash_stdin {
                read_bash_nontty_readline(
                    &mut self.state,
                    &mut self.world,
                    &mut line,
                    &mut operate_next_id,
                )
            } else {
                read_stdin_line(&mut self.state, &mut self.world, &mut line)
            };
            match read_res {
                Ok(0) => {
                    if !pending.is_empty() {
                        let _ = self.exec_stdin_unit(&pending);
                    }
                    if echo_bash_stdin {
                        write_stderr_all(&mut self.world, b"exit\n");
                    }
                    break;
                }
                Ok(_) => {
                    if echo_bash_stdin {
                        write_stderr_all(&mut self.world, &line);
                    }
                }
                Err(err) if self.state.core.interactive && err.is_io_error() => {
                    if !pending.is_empty() {
                        let _ = self.exec_stdin_unit(&pending);
                    }
                    break;
                }
                Err(err) => {
                    let msg = format!("{}: stdin read error: {err}\n", self.prog_basename());
                    write_stderr_all(&mut self.world, msg.as_bytes());
                    self.state.core.last_status = ExitStatus::FAILURE;
                    return ExitStatus::FAILURE;
                }
            }

            if pending.is_empty() {
                self.state.core.text_line_base = lines_read;
            }
            lines_read += 1;
            if pending.is_empty() && is_blank_line(&line) {
                continue;
            }
            pending.extend_from_slice(&line);

            if !is_stdin_unit_complete(&pending, &self.state, &mut self.host) {
                continue;
            }

            let cmd_bytes = std::mem::take(&mut pending);
            let status = self.exec_stdin_unit(&cmd_bytes);
            self.state.session.jobs.finish_command_turn();
            if self.state.core.interactive && self.state.core.options.get(osh_core::OptId::Notify) {
                osh_state::reap_and_notify_bg_jobs(&mut self.state, &mut self.world);
            }

            if self.should_exit() || (self.host.stdin_rejected && !self.state.core.interactive) {
                break;
            }
            if !self.state.core.interactive
                && status != ExitStatus::SUCCESS
                && self.state.core.options.get(osh_core::OptId::ErrExit)
            {
                // `errexit` is handled inside the VM; stop only on explicit exit.
            }
        }

        self.state.core.last_status
    }

    fn write_stdin_prompt(&mut self, primary: bool) {
        let is_bash = self.state.core.options.dialect == osh_core::DialectId::Bash;
        let spec = if is_bash {
            let name: &[u8] = if primary { b"PS1" } else { b"PS2" };
            read_prompt_var(&self.state, name).unwrap_or_default()
        } else if primary {
            read_prompt_var(&self.state, b"PS1")
                .or_else(|| read_prompt_var(&self.state, b"PROMPT"))
                .unwrap_or_else(|| SmallBytes::from_slice(DEFAULT_PS1))
        } else {
            read_prompt_var(&self.state, b"PS2")
                .or_else(|| read_prompt_var(&self.state, b"PROMPT2"))
                .unwrap_or_default()
        };
        if spec.is_empty() {
            return;
        }
        let expanded = {
            let mut zle_host =
                SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
            zle_host.expand_prompt(&mut self.state, &mut self.world, spec.as_bytes())
        };
        if expanded.is_empty() {
            return;
        }
        if is_bash
            && expanded
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, 0x01 | 0x02))
        {
            let stripped: Vec<u8> = expanded
                .as_bytes()
                .iter()
                .copied()
                .filter(|&b| !matches!(b, 0x01 | 0x02))
                .collect();
            if !stripped.is_empty() {
                write_stderr_all(&mut self.world, &stripped);
            }
            return;
        }
        write_stderr_all(&mut self.world, expanded.as_bytes());
    }

    fn exec_stdin_unit(&mut self, source: &[u8]) -> ExitStatus {
        let is_bash = self.state.core.options.dialect == osh_core::DialectId::Bash;
        let (effective_src, did_expand, print_only) = if is_bash {
            if self.state.core.interactive && self.state.get_bash_option("histexpand") == Some(true)
            {
                let cwd = self.world.getcwd().map_or_else(
                    |_| std::path::PathBuf::from("/"),
                    |c| {
                        std::path::PathBuf::from(String::from_utf8_lossy(c.as_bytes()).into_owned())
                    },
                );
                let hc = osh_builtins::modules::bash_histchars(&self.state);
                let posix = self.state.get_bash_option("posix") == Some(true);
                match osh_zle::history_expand::expand_bash_history_line_with_opts_mut(
                    source,
                    &mut self.state.session.history,
                    &cwd,
                    hc,
                    posix,
                ) {
                    Ok(outcome) => (
                        outcome.line.as_bytes().to_vec(),
                        outcome.expanded,
                        outcome.print_only,
                    ),
                    Err(err) => {
                        let line = format!("{}: {}\n", self.prog_basename(), err.message);
                        write_stderr_all(&mut self.world, line.as_bytes());
                        self.state.core.last_status = ExitStatus::FAILURE;
                        return ExitStatus::FAILURE;
                    }
                }
            } else {
                (source.to_vec(), false, false)
            }
        } else if self.state.core.interactive
            && self.state.get_zsh_option("banghist") != Some(false)
        {
            let cwd = self.world.getcwd().map_or_else(
                |_| std::path::PathBuf::from("/"),
                |c| std::path::PathBuf::from(String::from_utf8_lossy(c.as_bytes()).into_owned()),
            );
            match osh_zle::expand_history_line_mut(source, &mut self.state.session.history, &cwd) {
                Ok(outcome) => (outcome.line.as_bytes().to_vec(), outcome.expanded, false),
                Err(err) => {
                    let line = format!("{}: {}\n", self.prog_basename(), err.message);
                    write_stderr_all(&mut self.world, line.as_bytes());
                    self.state.core.last_status = ExitStatus::FAILURE;
                    return ExitStatus::FAILURE;
                }
            }
        } else {
            (source.to_vec(), false, false)
        };
        if did_expand {
            write_stderr_all(&mut self.world, &effective_src);
            if !effective_src.ends_with(b"\n") {
                write_stderr_all(&mut self.world, b"\n");
            }
        }
        if print_only {
            if self.state.get_bash_option("history") == Some(true) {
                let trimmed = trim_trailing_eol(&effective_src);
                let ts = self.world.realtime_now().0;
                osh_builtins::modules::record_bash_history_entry(trimmed, ts, &mut self.state);
            }
            self.state.core.last_status = ExitStatus::SUCCESS;
            return ExitStatus::SUCCESS;
        }
        let res = self.host.eval_incremental_with_origin(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            &effective_src,
            false,
            None,
            ParseOrigin::Stdin,
        );
        let status = self.handle_eval_result(res);
        if self.state.core.interactive {
            let trimmed = trim_trailing_eol(&effective_src);
            if is_bash {
                if self.state.get_bash_option("history") == Some(true) {
                    let ts = self.world.realtime_now().0;
                    osh_builtins::modules::record_bash_history_entry(trimmed, ts, &mut self.state);
                }
            } else {
                let ignore_space = self.state.get_zsh_option("histignorespace") == Some(true)
                    && trimmed.starts_with(b" ");
                if !trimmed.is_empty() && !ignore_space {
                    let ts = self.world.realtime_now().0;
                    self.state
                        .session
                        .history
                        .push(ts, SmallBytes::from_slice(trimmed));
                }
            }
        }
        if !self.should_exit()
            && status.code() != 0
            && self.state.get_zsh_option("printexitvalue") == Some(true)
        {
            let msg = format!("{}: exit {}\n", self.prog_basename(), status.code());
            write_stderr_all(&mut self.world, msg.as_bytes());
        }
        status
    }
}

/// Checks Zsh `RM_STAR_SILENT` before executing an interactive HIR unit.
///
/// Returns `Ok(true)` to execute the unit, or `Ok(false)` when the user declined deletion.
pub(crate) fn confirm_rm_star_if_needed<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    unit: &HirUnit,
) -> bool {
    if !state.core.interactive || state.get_zsh_option("rmstarsilent") == Some(true) {
        return true;
    }
    confirm_stmt_rm_star(state, world, unit, unit.root)
}

fn confirm_stmt_rm_star<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> bool {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return true;
    };
    match stmt {
        Stmt::Simple(sc) => confirm_simple_rm_star(state, world, unit, &sc.args),
        Stmt::List { first, second, .. } => {
            confirm_stmt_rm_star(state, world, unit, *first)
                && confirm_stmt_rm_star(state, world, unit, *second)
        }
        Stmt::Pipeline { stages, .. } => stages
            .iter()
            .all(|&s| confirm_stmt_rm_star(state, world, unit, s)),
        _ => true,
    }
}

fn confirm_simple_rm_star<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    unit: &HirUnit,
    args: &[osh_hir::WordId],
) -> bool {
    let Some(&cmd_w) = args.first() else {
        return true;
    };
    let Some(cmd_raw) = unit.word(cmd_w).and_then(|(_, s)| unit.source_slice(*s)) else {
        return true;
    };
    if cmd_raw != b"rm" && !cmd_raw.ends_with(b"/rm") {
        return true;
    }

    let glob_dots = state.get_zsh_option("globdots") == Some(true);
    let mut end_opts = false;
    for &arg_w in &args[1..] {
        let Some(raw) = unit.word(arg_w).and_then(|(_, s)| unit.source_slice(*s)) else {
            continue;
        };
        if !end_opts && raw == b"--" {
            end_opts = true;
            continue;
        }
        if !end_opts && raw.starts_with(b"-") && raw.len() > 1 {
            continue;
        }
        let target_dir: Option<Vec<u8>> = if raw == b"*" {
            Some(current_dir_bytes(state, world))
        } else if raw == b"/*" {
            Some(b"/".to_vec())
        } else if let Some(prefix) = raw.strip_suffix(b"/*") {
            if prefix.is_empty() {
                Some(b"/".to_vec())
            } else {
                Some(prefix.to_vec())
            }
        } else {
            None
        };
        let Some(dir_bytes) = target_dir else {
            continue;
        };
        let Ok(nfb) = NulFreeBytes::new(dir_bytes.as_slice()) else {
            continue;
        };
        let Ok(entries) = world.read_dir(&nfb) else {
            continue;
        };
        let count = entries
            .iter()
            .filter(|e| glob_dots || !e.name.as_bytes().starts_with(b"."))
            .count();
        if count == 0 {
            continue;
        }
        let count_desc = if count > 100 {
            "more than 100".to_owned()
        } else {
            format!("all {count}")
        };
        let prog = arg0_basename(state.core.arg0.as_bytes());
        let prompt = format!(
            "{prog}: sure you want to delete {count_desc} files in {} [yn]? \x07",
            String::from_utf8_lossy(&dir_bytes)
        );
        write_stderr_all(world, prompt.as_bytes());
        if !read_yes_confirmation(world) {
            return false;
        }
    }
    true
}

fn read_yes_confirmation<W: OsWorld>(world: &mut W) -> bool {
    let mut byte = [0u8; 1];
    let mut first: Option<u8> = None;
    loop {
        match world.read_fd(Fd::STDIN, &mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if first.is_none() {
                    first = Some(byte[0]);
                }
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    matches!(first, Some(b'y' | b'Y'))
}

fn current_dir_bytes<W: OsWorld>(state: &ShellState, world: &W) -> Vec<u8> {
    if let Some(sym) = state.core.interner.lookup(b"PWD")
        && let Some(slot) = state.core.scopes.get(sym)
        && let Some(val) = slot.value.as_ref()
    {
        let b = val.to_scalar_bytes(b' ');
        if !b.is_empty() {
            return b.as_bytes().to_vec();
        }
    }
    world
        .getcwd()
        .map_or_else(|_| b".".to_vec(), |c| c.as_bytes().to_vec())
}

fn find_rev_history_match(
    entries: &[osh_state::HistoryEntry],
    limit: usize,
    needle: &[u8],
) -> Option<usize> {
    if needle.is_empty() {
        return limit.checked_sub(1);
    }
    for idx in (0..limit.min(entries.len())).rev() {
        let cmd = entries[idx].command.as_bytes();
        if cmd.windows(needle.len()).any(|w| w == needle) {
            return Some(idx);
        }
    }
    None
}

fn read_bash_nontty_readline<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    out: &mut Vec<u8>,
    operate_next_id: &mut Option<u64>,
) -> Result<usize, osh_sys::SysError> {
    let mut buf = Vec::new();
    let mut cur_idx = state.session.history.entries().len();
    let mut cur_id: Option<u64> = None;
    if let Some(next_id) = operate_next_id.take()
        && let Some(pos) = state
            .session
            .history
            .entries()
            .iter()
            .position(|e| e.id == next_id)
    {
        let entry = &state.session.history.entries()[pos];
        buf.extend_from_slice(entry.command.as_bytes());
        cur_idx = pos;
        cur_id = Some(entry.id);
    }
    let mut in_search = false;
    let mut search_query: Vec<u8> = Vec::new();
    let mut search_limit = state.session.history.entries().len();
    let mut saw_any = false;
    let mut byte = [0u8; 1];

    loop {
        match world.read_fd(Fd::STDIN, &mut byte) {
            Ok(0) => {
                if !saw_any && buf.is_empty() {
                    return Ok(0);
                }
                out.extend_from_slice(&buf);
                out.push(b'\n');
                return Ok(out.len());
            }
            Ok(_) => {
                saw_any = true;
                let entries = state.session.history.entries();
                match byte[0] {
                    b'\n' | b'\r' => {
                        out.extend_from_slice(&buf);
                        out.push(b'\n');
                        return Ok(out.len());
                    }
                    0x0f => {
                        if let Some(id) = cur_id {
                            *operate_next_id = Some(id + 1);
                        }
                        out.extend_from_slice(&buf);
                        out.push(b'\n');
                        return Ok(out.len());
                    }
                    0x10 => {
                        in_search = false;
                        if cur_idx > 0 && !entries.is_empty() {
                            cur_idx = cur_idx.min(entries.len()) - 1;
                            buf.clear();
                            buf.extend_from_slice(entries[cur_idx].command.as_bytes());
                            cur_id = Some(entries[cur_idx].id);
                        }
                    }
                    0x0e => {
                        in_search = false;
                        if cur_idx + 1 < entries.len() {
                            cur_idx += 1;
                            buf.clear();
                            buf.extend_from_slice(entries[cur_idx].command.as_bytes());
                            cur_id = Some(entries[cur_idx].id);
                        } else {
                            cur_idx = entries.len();
                            cur_id = None;
                            buf.clear();
                        }
                    }
                    0x12 => {
                        if !in_search {
                            in_search = true;
                            search_query.clear();
                            search_limit = entries.len();
                        } else if cur_idx < search_limit {
                            search_limit = cur_idx;
                            if let Some(pos) =
                                find_rev_history_match(entries, search_limit, &search_query)
                            {
                                cur_idx = pos;
                                cur_id = Some(entries[pos].id);
                                buf.clear();
                                buf.extend_from_slice(entries[pos].command.as_bytes());
                            }
                        }
                    }
                    0x08 | 0x7f => {
                        if in_search {
                            search_query.pop();
                        } else {
                            buf.pop();
                        }
                    }
                    0x15 => {
                        in_search = false;
                        buf.clear();
                        cur_id = None;
                        cur_idx = entries.len();
                    }
                    b if in_search && b >= 0x20 => {
                        search_query.push(b);
                        if let Some(pos) =
                            find_rev_history_match(entries, search_limit, &search_query)
                        {
                            cur_idx = pos;
                            cur_id = Some(entries[pos].id);
                            buf.clear();
                            buf.extend_from_slice(entries[pos].command.as_bytes());
                        }
                    }
                    b if b >= 0x20 || b == b'\t' => {
                        cur_id = None;
                        buf.push(b);
                    }
                    _ => {}
                }
            }
            Err(e) if e.is_interrupted() => {
                if state.core.interactive && state.core.options.get(osh_core::OptId::Notify) {
                    osh_state::reap_and_notify_bg_jobs(state, world);
                }
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

fn read_stdin_line<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    out: &mut Vec<u8>,
) -> Result<usize, osh_sys::SysError> {
    let mut total = 0usize;
    let mut byte = [0u8; 1];
    loop {
        match world.read_fd(Fd::STDIN, &mut byte) {
            Ok(0) => return Ok(total),
            Ok(_) => {
                out.push(byte[0]);
                total += 1;
                if byte[0] == b'\n' {
                    return Ok(total);
                }
            }
            Err(e) if e.is_interrupted() => {
                if state.core.interactive && state.core.options.get(osh_core::OptId::Notify) {
                    osh_state::reap_and_notify_bg_jobs(state, world);
                }
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

fn read_prompt_var(state: &ShellState, name: &[u8]) -> Option<SmallBytes> {
    let sym = state.core.interner.lookup(name)?;
    let slot = state.core.scopes.get(sym)?;
    Some(slot.value.as_ref()?.to_scalar_bytes(b' '))
}

fn is_blank_line(line: &[u8]) -> bool {
    line.iter()
        .all(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

fn trim_trailing_eol(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last == b'\n' || last == b'\r' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn arg0_basename(raw: &[u8]) -> String {
    if raw.is_empty() {
        return "osh".to_owned();
    }
    let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
    let clean = base.strip_prefix(b"-").unwrap_or(base);
    if clean.is_empty() {
        "osh".to_owned()
    } else {
        String::from_utf8_lossy(clean).into_owned()
    }
}

fn is_stdin_unit_complete(buf: &[u8], state: &ShellState, host: &mut SessionHost) -> bool {
    let trimmed = trim_trailing_eol(buf);
    if trimmed.is_empty() {
        return true;
    }
    let trailing_bs = trimmed.iter().rev().take_while(|&&b| b == b'\\').count();
    if trailing_bs % 2 == 1 {
        return false;
    }

    let opts = state.syntax_view();
    let use_aliases = !state.core.aliases.is_empty() || !state.core.disabled_reswords.is_empty();
    if use_aliases {
        host.aliases.sync(&state.core.aliases, &state.core.interner);
        host.aliases
            .sync_disabled_reswords(&state.core.disabled_reswords);
    }
    let view = if use_aliases {
        SyntaxView::new(&opts, &host.aliases)
    } else {
        SyntaxView::with_options(&opts)
    };

    let mut interner = Interner::new();
    let mut cursor = SourceCursor::new(SourceId(0), buf);
    loop {
        match host
            .frontend
            .parse_next_unit(&mut cursor, &view, &mut interner)
        {
            Ok(Some(_)) if cursor.take_open_heredoc().is_some() => return false,
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(diag) => return !diag.needs_more_input(),
        }
    }
}
