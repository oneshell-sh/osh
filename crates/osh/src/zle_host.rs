//! [`osh_zle::ZleHost`] bridge connecting `osh-zle` to `ShellVm`, `BuiltinRegistry`,
//! `ZshFrontend`, and [`SessionHost`].

use osh_zle::completion::{extract_word_at_cursor, is_command_position};
use std::collections::BTreeMap;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_hir::HirUnit;
use osh_parse::zsh::ZshFrontend;
use osh_parse::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::{ScopeCell, ScopeFrame, ScopeKind, ShellState, Value, VarFlags, WidgetKind};
use osh_sys::OsWorld;
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError, expand_prompt as vm_expand_prompt};
use osh_zle::{CompletionItem, ZleHost, default_complete_word};

use crate::session_host::SessionHost;

#[path = "bash_complete_host.rs"]
mod bash_complete_host;

/// Borrowed host adapter implementing [`ZleHost`] over a live [`crate::ShellSession`].
#[derive(Debug)]
pub(crate) struct SessionZleHost<'a> {
    vm: &'a mut ShellVm,
    builtins: &'a mut BuiltinRegistry,
    host: &'a mut SessionHost,
    exit_requested: Option<ExitStatus>,
}

impl<'a> SessionZleHost<'a> {
    #[inline]
    pub(crate) fn new(
        vm: &'a mut ShellVm,
        builtins: &'a mut BuiltinRegistry,
        host: &'a mut SessionHost,
    ) -> Self {
        Self {
            vm,
            builtins,
            host,
            exit_requested: None,
        }
    }

    #[inline]
    pub(crate) const fn exit_requested(&self) -> Option<ExitStatus> {
        self.exit_requested
    }

    /// Invokes a shell function (or autoloadable function) directly via a 1-statement HIR unit,
    /// avoiding shell re-parsing, alias expansion, and quoting hazards.
    fn invoke_shell_function<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        fn_name: &[u8],
        args: &[SmallBytes],
    ) -> i32 {
        if fn_name.is_empty() || !is_callable_function(state, fn_name) {
            return 1;
        }
        let words = std::iter::once(fn_name).chain(args.iter().map(SmallBytes::as_bytes));
        let unit = HirUnit::command(state.core.options.dialect, words);
        match self
            .vm
            .exec_hir_arc(state, world, self.builtins, self.host, Arc::new(unit))
        {
            Ok(status) | Err(VmError::Control(ControlFlow::Return(status))) => status.code(),
            Err(VmError::Exit(status)) => {
                state.core.last_status = status;
                self.exit_requested = Some(status);
                status.code()
            }
            Err(_) => 1,
        }
    }

    /// Executes any `zsh/sched` events whose timestamp has passed, keeping future ones queued.
    pub(crate) fn run_due_sched_events<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
    ) {
        if state.session.sched_events.is_empty() {
            return;
        }
        let now = world.realtime_now().0;
        let mut due = Vec::new();
        let mut pending = Vec::with_capacity(state.session.sched_events.len());
        for ev in state.session.sched_events.drain(..) {
            if ev.timestamp <= now {
                due.push(ev);
            } else {
                pending.push(ev);
            }
        }
        state.session.sched_events = pending;
        if due.is_empty() {
            return;
        }
        let saved_status = state.core.last_status;
        for ev in due {
            match self
                .host
                .eval_bytes(state, world, DialectId::Zsh, ev.command.as_bytes())
            {
                Ok(_) => {}
                Err(VmError::Exit(status)) => {
                    state.core.last_status = status;
                    self.exit_requested = Some(status);
                    return;
                }
                Err(_) => {}
            }
            if self.exit_requested.is_some() {
                return;
            }
        }
        state.core.last_status = saved_status;
    }
}

/// Updates Bash `COLUMNS` and `LINES` from the terminal when `shopt -s checkwinsize` is active.
pub(crate) fn sync_bash_winsize<W: OsWorld>(state: &mut ShellState, world: &W) {
    if state.get_bash_shopt("checkwinsize") != Some(true) {
        return;
    }
    let Some((cols, rows)) = world
        .term_size(Fd::STDERR)
        .or_else(|| world.term_size(Fd::STDIN))
    else {
        return;
    };
    let policy = state.core.options;
    let cols_sym = state.intern_str("COLUMNS");
    let _ = state.core.scopes.set_var(
        cols_sym,
        Value::Scalar(SmallBytes::from(cols.to_string())),
        osh_hir::AssignScope::Global,
        &policy,
    );
    let lines_sym = state.intern_str("LINES");
    let _ = state.core.scopes.set_var(
        lines_sym,
        Value::Scalar(SmallBytes::from(rows.to_string())),
        osh_hir::AssignScope::Global,
        &policy,
    );
}

impl<W: OsWorld> ZleHost<W> for SessionZleHost<'_> {
    fn expand_prompt(&mut self, state: &mut ShellState, world: &mut W, spec: &[u8]) -> SmallBytes {
        let saved_status = state.core.last_status;
        match state.core.options.dialect {
            DialectId::Bash => {
                let escaped = osh_vm::expand_bash_prompt_escapes(state, world, spec);
                if state.get_bash_shopt("promptvars").unwrap_or(true)
                    && escaped
                        .as_bytes()
                        .iter()
                        .any(|&b| matches!(b, b'$' | b'`' | b'\\'))
                {
                    let subst = self.host.expand_text(state, world, escaped.clone());
                    state.core.last_status = saved_status;
                    if state.core.sigint_abort {
                        return SmallBytes::empty();
                    }
                    subst.unwrap_or(escaped)
                } else {
                    state.core.last_status = saved_status;
                    escaped
                }
            }
            DialectId::Posix => {
                if spec.contains(&b'$') || spec.contains(&b'`') {
                    let subst = self
                        .host
                        .expand_text(state, world, SmallBytes::from_slice(spec));
                    state.core.last_status = saved_status;
                    if state.core.sigint_abort {
                        return SmallBytes::empty();
                    }
                    subst.unwrap_or_else(|_| SmallBytes::from_slice(spec))
                } else {
                    state.core.last_status = saved_status;
                    SmallBytes::from_slice(spec)
                }
            }
            DialectId::Zsh => {
                if state.core.options.prompt_subst()
                    && (spec.contains(&b'$') || spec.contains(&b'`'))
                {
                    let subst = self
                        .host
                        .expand_text(state, world, SmallBytes::from_slice(spec));
                    state.core.last_status = saved_status;
                    if state.core.sigint_abort {
                        return SmallBytes::empty();
                    }
                    if let Ok(expanded) = subst {
                        return vm_expand_prompt(expanded.as_bytes(), state, world);
                    }
                }
                let out = vm_expand_prompt(spec, state, world);
                state.core.last_status = saved_status;
                out
            }
        }
    }

    fn run_hook_list(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        hook_name: &[u8],
        args: &[SmallBytes],
    ) {
        let saved_status = state.core.last_status;
        let targets = collect_hook_targets(state, hook_name);
        for target in targets {
            let _ = self.invoke_shell_function(state, world, target.as_bytes(), args);
            if self.exit_requested.is_some() {
                return;
            }
        }
        state.core.last_status = saved_status;
    }

    fn run_zshaddhistory(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        line: &SmallBytes,
    ) -> i32 {
        let targets = collect_hook_targets(state, b"zshaddhistory");
        if targets.is_empty() {
            return 0;
        }
        let saved_status = state.core.last_status;
        let mut arg_bytes = Vec::with_capacity(line.len() + 1);
        arg_bytes.extend_from_slice(line.as_bytes());
        arg_bytes.push(b'\n');
        let args = [SmallBytes::from(arg_bytes)];
        let mut result = 0;
        for target in targets {
            let rc = self.invoke_shell_function(state, world, target.as_bytes(), &args);
            if self.exit_requested.is_some() {
                return rc;
            }
            if rc != 0 {
                result = rc;
                break;
            }
        }
        state.core.last_status = saved_status;
        result
    }

    fn invoke_widget_fn(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        fn_name: &[u8],
        args: &[SmallBytes],
    ) -> i32 {
        self.invoke_shell_function(state, world, fn_name, args)
    }

    fn invoke_completion_widget(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtin: &[u8],
        func_name: &[u8],
        args: &[SmallBytes],
    ) -> i32 {
        let saved_status = state.core.last_status;
        let code = match osh_builtins::invoke_completion_widget(
            builtin, func_name, args, state, world, self.host,
        ) {
            Ok(status) => status.code(),
            Err(VmError::Control(ControlFlow::Return(status))) => status.code(),
            Err(VmError::Exit(status)) => {
                state.core.last_status = status;
                self.exit_requested = Some(status);
                return status.code();
            }
            Err(_) => 1,
        };
        state.core.last_status = saved_status;
        code
    }

    fn invoke_fd_handler(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
    ) -> ExitStatus {
        let saved_status = state.core.last_status;
        let fd_arg = SmallBytes::from(fd.as_raw().to_string());
        let target = if is_callable_function(state, handler) {
            SmallBytes::from_slice(handler)
        } else if let Some(WidgetKind::User(func_name)) =
            state.zle_ref().and_then(|z| z.widgets.get(handler))
        {
            func_name.clone()
        } else {
            SmallBytes::from_slice(handler)
        };
        let code = if is_hup {
            let args = [fd_arg, SmallBytes::from("hup")];
            self.invoke_shell_function(state, world, target.as_bytes(), &args)
        } else {
            let args = [fd_arg];
            self.invoke_shell_function(state, world, target.as_bytes(), &args)
        };
        if self.exit_requested.is_none() {
            state.core.last_status = saved_status;
        }
        ExitStatus(code)
    }

    fn complete_word(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        line: &[u8],
        cursor: usize,
    ) -> Vec<CompletionItem> {
        if state.core.options.dialect == DialectId::Bash {
            return bash_complete_host::complete_bash_word(self, state, world, line, cursor);
        }
        let cursor = cursor.min(line.len());
        let (word_start, word_bytes) = extract_word_at_cursor(line, cursor);

        if word_bytes.starts_with(b"$") {
            return default_complete_word(state, world, line, cursor);
        }

        if is_command_position(line, word_start) && !word_bytes.contains(&b'/') {
            return self.complete_command_with_builtins(state, world, line, cursor, word_bytes);
        }

        // Argument position: check `state.completion.defs` before falling back to path completion.
        if let Some(cmd_name) = extract_command_name(line, word_start)
            && let Some(handler) = state
                .completion_ref()
                .and_then(|c| c.defs.get(cmd_name).cloned())
            && let Some(items) = self.complete_via_compdef(
                state,
                world,
                handler.as_bytes(),
                line,
                cursor,
                word_bytes,
            )
            && !items.is_empty()
        {
            return items;
        }

        default_complete_word(state, world, line, cursor)
    }

    fn is_line_complete(&self, line: &[u8]) -> bool {
        is_zsh_line_complete(line)
    }

    fn eval_bash_x_command(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        command: &[u8],
    ) -> i32 {
        let saved_status = state.core.last_status;
        let code = match self.host.eval_bytes(state, world, DialectId::Bash, command) {
            Ok(status) | Err(VmError::Control(ControlFlow::Return(status))) => status.code(),
            Err(VmError::Exit(status)) => {
                state.core.last_status = status;
                self.exit_requested = Some(status);
                return status.code();
            }
            Err(_) => 1,
        };
        if self.exit_requested.is_none() {
            state.core.last_status = saved_status;
        }
        code
    }

    fn on_prompt_rendered(&mut self, state: &mut ShellState, world: &mut W) {
        if !state.core.options.dialect.caps().bash_ext {
            state.session.histfile.ensure_started_if_interactive(
                &state.core,
                &mut state.session.history,
                world,
            );
        }
    }
}

impl SessionZleHost<'_> {
    fn complete_command_with_builtins<W: OsWorld>(
        &mut self,
        state: &ShellState,
        world: &W,
        line: &[u8],
        cursor: usize,
        word_bytes: &[u8],
    ) -> Vec<CompletionItem> {
        let mut items = default_complete_word(state, world, line, cursor);
        let mut merged: BTreeMap<SmallBytes, CompletionItem> = BTreeMap::new();
        for item in items.drain(..) {
            merged.entry(item.insertion.clone()).or_insert(item);
        }
        for builtin in BuiltinRegistry::builtin_names_for_dialect(state.core.options.dialect) {
            if builtin.starts_with(word_bytes) && !state.core.disabled_builtins.contains(builtin) {
                let key = SmallBytes::from_slice(builtin);
                merged
                    .entry(key.clone())
                    .or_insert_with(|| CompletionItem::new(key));
            }
        }
        merged.into_values().collect()
    }

    fn complete_via_compdef<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        handler: &[u8],
        line: &[u8],
        cursor: usize,
        word_bytes: &[u8],
    ) -> Option<Vec<CompletionItem>> {
        match handler {
            b"_command_names" => {
                return Some(self.complete_command_with_builtins(
                    state,
                    world,
                    word_bytes,
                    word_bytes.len(),
                    word_bytes,
                ));
            }
            b"_vars" | b"_parameters" => {
                return Some(complete_bare_var_names(state, word_bytes));
            }
            b"_directories" => {
                let dirs: Vec<CompletionItem> = default_complete_word(state, world, line, cursor)
                    .into_iter()
                    .filter(|item| item.is_dir)
                    .collect();
                return Some(dirs);
            }
            _ => {}
        }

        // Only invoke already-defined user functions (avoid triggering slow external compsys autoloads).
        let fn_sym = state.core.interner.lookup(handler)?;
        if !state.core.functions.contains(fn_sym) {
            return None;
        }

        let saved_status = state.core.last_status;
        let prefix_sym = state.intern(b"PREFIX");
        let reply_sym = state.intern(b"reply");
        let compreply_sym = state.intern(b"COMPREPLY");

        state
            .core
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
        let _ = state.core.scopes.declare_local(
            prefix_sym,
            Some(Value::Scalar(SmallBytes::from_slice(word_bytes))),
            VarFlags::LOCAL,
        );
        let _ = state.core.scopes.declare_local(
            reply_sym,
            Some(Value::DenseArray(Vec::new())),
            VarFlags::LOCAL,
        );
        let _ = state.core.scopes.declare_local(
            compreply_sym,
            Some(Value::DenseArray(Vec::new())),
            VarFlags::LOCAL,
        );

        let _ = self.invoke_shell_function(state, world, handler, &[]);

        let mut merged: BTreeMap<SmallBytes, CompletionItem> = BTreeMap::new();
        for sym in [reply_sym, compreply_sym] {
            if let Some(slot) = state.core.scopes.get(sym)
                && let Some(val) = slot.value.as_ref()
            {
                for elem in val.as_slice_elements() {
                    if !elem.is_empty() && elem.as_bytes().starts_with(word_bytes) {
                        merged
                            .entry(elem.clone())
                            .or_insert_with(|| CompletionItem::new(elem));
                    }
                }
            }
        }
        let _ = state.core.scopes.pop_frame();
        state.core.last_status = saved_status;
        Some(merged.into_values().collect())
    }

    pub(super) fn expand_text_raw<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: SmallBytes,
    ) -> Option<SmallBytes> {
        self.host.expand_text(state, world, text).ok()
    }

    pub(super) fn run_builtin_quiet<W: OsWorld>(
        &mut self,
        name: &[u8],
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &mut W,
    ) -> i32 {
        use osh_vm::BuiltinDispatcher;
        match self
            .builtins
            .run_builtin(name, args, state, world, self.host)
        {
            Ok(status) => status.code(),
            Err(_) => 1,
        }
    }
}

/// Resolves the first word of a Bash normal alias when `progcomp_alias` and `expand_aliases` are on.
pub(super) fn resolve_bash_comp_alias_target<'a>(
    state: &'a ShellState,
    cmd: &[u8],
) -> Option<&'a [u8]> {
    if state.get_bash_shopt("progcomp_alias") != Some(true)
        || state.get_bash_shopt("expand_aliases") != Some(true)
    {
        return None;
    }
    let val = state
        .core
        .interner
        .lookup(cmd)
        .and_then(|s| state.core.aliases.get_normal(s))?;
    let tok = val
        .as_bytes()
        .trim_ascii_start()
        .split(u8::is_ascii_whitespace)
        .next()?;
    (!tok.is_empty()).then_some(tok)
}

fn complete_bare_var_names(state: &ShellState, prefix: &[u8]) -> Vec<CompletionItem> {
    let mut merged: BTreeMap<SmallBytes, CompletionItem> = BTreeMap::new();
    for frame in &state.core.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.value.is_some()
                && let Some(raw) = state.core.interner.try_resolve(slot.name)
                && raw.starts_with(prefix)
            {
                let key = SmallBytes::from_slice(raw);
                merged
                    .entry(key.clone())
                    .or_insert_with(|| CompletionItem::new(key));
            }
        }
    }
    merged.into_values().collect()
}

fn extract_command_name(line: &[u8], word_start: usize) -> Option<&[u8]> {
    let before = &line[..word_start.min(line.len())];
    let seg_start = before
        .iter()
        .rposition(|&b| matches!(b, b';' | b'|' | b'&' | b'(' | b'\n'))
        .map_or(0, |idx| idx + 1);
    let seg = &before[seg_start..];
    let start = seg.iter().position(|b| !b.is_ascii_whitespace())?;
    let rest = &seg[start..];
    let end = rest
        .iter()
        .position(|b| b.is_ascii_whitespace())
        .unwrap_or(rest.len());
    (end > 0).then_some(&rest[..end])
}

fn is_callable_function(state: &ShellState, name: &[u8]) -> bool {
    let Some(sym) = state.core.interner.lookup(name) else {
        return false;
    };
    state.core.functions.contains(sym) || state.session.autoloads.contains(sym)
}

fn collect_hook_targets(state: &ShellState, hook_name: &[u8]) -> Vec<SmallBytes> {
    let mut targets = Vec::new();
    if is_callable_function(state, hook_name) {
        targets.push(SmallBytes::from_slice(hook_name));
    }

    let mut arr_name = Vec::with_capacity(hook_name.len() + 10);
    arr_name.extend_from_slice(hook_name);
    arr_name.extend_from_slice(b"_functions");
    if let Some(arr_sym) = state.core.interner.lookup(&arr_name)
        && let Some(slot) = state.core.scopes.get(arr_sym)
        && let Some(val) = slot.value.as_ref()
    {
        for elem in val.as_slice_elements() {
            if !elem.is_empty() && !targets.contains(&elem) {
                targets.push(elem);
            }
        }
    }

    let registered = match hook_name {
        b"precmd" => state.session.hooks.precmd.as_slice(),
        b"preexec" => state.session.hooks.preexec.as_slice(),
        b"chpwd" => state.session.hooks.chpwd.as_slice(),
        b"periodic" => state.session.hooks.periodic.as_slice(),
        b"zshexit" => state.session.hooks.zshexit.as_slice(),
        _ => &[],
    };
    for elem in registered {
        if !elem.is_empty() && !targets.contains(elem) {
            targets.push(elem.clone());
        }
    }
    targets
}

/// Returns `false` when `line` ends with an incomplete multiline shell construct
/// (trailing `\`, unterminated quote/substitution, or unclosed compound/pipeline clause).
pub(crate) fn is_zsh_line_complete(line: &[u8]) -> bool {
    let trimmed_end = trim_trailing_horiz_ws(line);
    if trimmed_end.is_empty() {
        return true;
    }
    if ends_with_unescaped_backslash(trimmed_end) {
        return false;
    }

    let frontend = ZshFrontend::new();
    let opts = SyntaxOptions::for_dialect(DialectId::Zsh, true);
    let view = SyntaxView::with_options(&opts);
    let mut interner = Interner::new();
    let mut cursor = SourceCursor::new(SourceId(0), line);

    loop {
        match frontend.parse_next_unit(&mut cursor, &view, &mut interner) {
            Ok(Some(_)) => continue,
            Ok(None) => return true,
            Err(diag) => return !diag.needs_more_input(),
        }
    }
}

fn trim_trailing_horiz_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn ends_with_unescaped_backslash(bytes: &[u8]) -> bool {
    let mut count = 0usize;
    for &b in bytes.iter().rev() {
        if b == b'\\' {
            count += 1;
        } else {
            break;
        }
    }
    count % 2 == 1
}
