//! [`osh_zle::ZleHost`] bridge connecting `osh-zle` to `ShellVm`, `BuiltinRegistry`,
//! `ZshFrontend`, and [`SessionHost`].

use std::collections::BTreeMap;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{HirUnit, SimpleCmd, Stmt, WordExpr};
use osh_parse_zsh::ZshFrontend;
use osh_state::{ScopeCell, ScopeFrame, ScopeKind, ShellState, Value, VarFlags, WidgetKind};
use osh_sys::OsWorld;
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError, expand_prompt as vm_expand_prompt};
use osh_zle::{CompletionItem, ZleHost, default_complete_word};

use crate::histfile::HistFileTracker;
use crate::session_host::SessionHost;

/// Borrowed host adapter implementing [`ZleHost`] over a live [`crate::ShellSession`].
#[derive(Debug)]
pub(crate) struct SessionZleHost<'a> {
    vm: &'a mut ShellVm,
    builtins: &'a mut BuiltinRegistry,
    host: &'a mut SessionHost,
    hist_tracker: Option<&'a mut HistFileTracker>,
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
            hist_tracker: None,
        }
    }

    #[inline]
    pub(crate) fn with_hist_tracker(mut self, tracker: &'a mut HistFileTracker) -> Self {
        self.hist_tracker = Some(tracker);
        self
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
        let span = Span::new(SourceId(0), 0, 0);
        let mut unit = HirUnit::new(state.policy.dialect);
        let words = std::iter::once(fn_name)
            .chain(args.iter().map(SmallBytes::as_bytes))
            .map(|raw| unit.alloc_word(WordExpr::literal(SmallBytes::from_slice(raw), true), span))
            .collect();
        let root = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: Default::default(),
                args: words,
                redirs: Default::default(),
            }),
            span,
        );
        unit.set_root(root);

        match self
            .vm
            .exec_hir_arc(state, world, self.builtins, self.host, Arc::new(unit))
        {
            Ok(status) | Err(VmError::Control(ControlFlow::Return(status))) => status.code(),
            Err(_) => 1,
        }
    }

    fn eval_prompt_subst<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        spec: &[u8],
    ) -> Option<SmallBytes> {
        let tmp_name = b"__osh_prompt_subst_tmp__";
        let tmp_sym = state.intern(tmp_name);
        state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
        let _ = state.scopes.declare_local(
            tmp_sym,
            Some(Value::Scalar(SmallBytes::empty())),
            VarFlags::LOCAL,
        );

        let script = build_prompt_subst_script(tmp_name, spec);
        let dialect = state.policy.dialect;
        let eval_res = self.host.eval_bytes(state, world, dialect, &script);
        let captured = state
            .scopes
            .get(tmp_sym, state.policy.scope_mode)
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '));
        let _ = state.scopes.pop_frame();

        eval_res.ok().and(captured)
    }
}

impl<W: OsWorld> ZleHost<W> for SessionZleHost<'_> {
    fn expand_prompt(&mut self, state: &mut ShellState, world: &mut W, spec: &[u8]) -> SmallBytes {
        let saved_status = state.last_status;
        if state.prompt_subst && (spec.contains(&b'$') || spec.contains(&b'`')) {
            let subst = self.eval_prompt_subst(state, world, spec);
            state.last_status = saved_status;
            if let Some(expanded) = subst {
                return vm_expand_prompt(expanded.as_bytes(), state, world);
            }
        }
        let out = vm_expand_prompt(spec, state, world);
        state.last_status = saved_status;
        out
    }

    fn run_hook_list(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        hook_name: &[u8],
        args: &[SmallBytes],
    ) {
        let saved_status = state.last_status;
        let targets = collect_hook_targets(state, hook_name);
        for target in targets {
            let _ = self.invoke_shell_function(state, world, target.as_bytes(), args);
        }
        state.last_status = saved_status;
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

    fn invoke_fd_handler(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
    ) -> ExitStatus {
        let saved_status = state.last_status;
        let fd_arg = SmallBytes::from(fd.as_raw().to_string());
        let target = if is_callable_function(state, handler) {
            SmallBytes::from_slice(handler)
        } else if let Some(WidgetKind::User(func_name)) = state.widgets.get(handler) {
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
        state.last_status = saved_status;
        ExitStatus(code)
    }

    fn complete_word(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        line: &[u8],
        cursor: usize,
    ) -> Vec<CompletionItem> {
        let cursor = cursor.min(line.len());
        let (word_start, word_bytes) = extract_word_at_cursor(line, cursor);

        if word_bytes.starts_with(b"$") {
            return default_complete_word(state, world, line, cursor);
        }

        if is_command_position(line, word_start) && !word_bytes.contains(&b'/') {
            return self.complete_command_with_builtins(state, world, line, cursor, word_bytes);
        }

        // Argument position: check `state.compdefs` before falling back to path completion.
        if let Some(cmd_name) = extract_command_name(line, word_start)
            && let Some(handler) = state.compdefs.get(cmd_name).cloned()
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

    fn on_prompt_rendered(&mut self, state: &mut ShellState, world: &mut W) {
        if let Some(tracker) = self.hist_tracker.as_deref_mut() {
            tracker.ensure_started(state, world);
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
        for &builtin in BuiltinRegistry::builtin_names() {
            if builtin.starts_with(word_bytes) && !state.disabled_builtins.contains(builtin) {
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
        let fn_sym = state.interner.lookup(handler)?;
        if !state.functions.contains(fn_sym) {
            return None;
        }

        let saved_status = state.last_status;
        let prefix_sym = state.intern(b"PREFIX");
        let reply_sym = state.intern(b"reply");
        let compreply_sym = state.intern(b"COMPREPLY");

        state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
        let _ = state.scopes.declare_local(
            prefix_sym,
            Some(Value::Scalar(SmallBytes::from_slice(word_bytes))),
            VarFlags::LOCAL,
        );
        let _ = state.scopes.declare_local(
            reply_sym,
            Some(Value::DenseArray(Vec::new())),
            VarFlags::LOCAL,
        );
        let _ = state.scopes.declare_local(
            compreply_sym,
            Some(Value::DenseArray(Vec::new())),
            VarFlags::LOCAL,
        );

        let _ = self.invoke_shell_function(state, world, handler, &[]);

        let mut merged: BTreeMap<SmallBytes, CompletionItem> = BTreeMap::new();
        for sym in [reply_sym, compreply_sym] {
            if let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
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
        let _ = state.scopes.pop_frame();
        state.last_status = saved_status;
        Some(merged.into_values().collect())
    }
}

fn complete_bare_var_names(state: &ShellState, prefix: &[u8]) -> Vec<CompletionItem> {
    let mut merged: BTreeMap<SmallBytes, CompletionItem> = BTreeMap::new();
    for frame in &state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.value.is_some()
                && let Some(raw) = state.interner.try_resolve(slot.name)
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
    let Some(sym) = state.interner.lookup(name) else {
        return false;
    };
    state.functions.contains(sym) || state.autoloads.contains(sym)
}

fn collect_hook_targets(state: &ShellState, hook_name: &[u8]) -> Vec<SmallBytes> {
    let mut targets = Vec::new();
    if is_callable_function(state, hook_name) {
        targets.push(SmallBytes::from_slice(hook_name));
    }

    let mut arr_name = Vec::with_capacity(hook_name.len() + 10);
    arr_name.extend_from_slice(hook_name);
    arr_name.extend_from_slice(b"_functions");
    if let Some(arr_sym) = state.interner.lookup(&arr_name)
        && let Some(slot) = state.scopes.get(arr_sym, state.policy.scope_mode)
        && let Some(val) = slot.value.as_ref()
    {
        for elem in val.as_slice_elements() {
            if !elem.is_empty() && !targets.contains(&elem) {
                targets.push(elem);
            }
        }
    }

    let registered = match hook_name {
        b"precmd" => state.hooks.precmd.as_slice(),
        b"preexec" => state.hooks.preexec.as_slice(),
        b"chpwd" => state.hooks.chpwd.as_slice(),
        b"periodic" => state.hooks.periodic.as_slice(),
        b"zshexit" => state.hooks.zshexit.as_slice(),
        _ => &[],
    };
    for elem in registered {
        if !elem.is_empty() && !targets.contains(elem) {
            targets.push(elem.clone());
        }
    }
    targets
}

fn build_prompt_subst_script(tmp_name: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(tmp_name.len() + raw.len() + 8);
    script.extend_from_slice(tmp_name);
    script.extend_from_slice(b"=\"");
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if depth == 0 && b == b'"' {
            script.push(b'\\');
            script.push(b'"');
            i += 1;
            continue;
        }
        if b == b'$' && matches!(raw.get(i + 1), Some(b'(' | b'{')) {
            depth += 1;
        } else if depth > 0 && matches!(b, b')' | b'}') {
            depth -= 1;
        }
        script.push(b);
        i += 1;
    }
    script.push(b'"');
    script
}

fn extract_word_at_cursor(line: &[u8], cursor: usize) -> (usize, &[u8]) {
    let head = &line[..cursor.min(line.len())];
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < head.len() {
        let b = head[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            i = (i + 2).min(head.len());
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_double && matches!(b, b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b')') {
            start = i + 1;
        }
        i += 1;
    }
    (start, &head[start..])
}

fn is_command_position(line: &[u8], word_start: usize) -> bool {
    let mut prefix = &line[..word_start];
    while let Some(&last) = prefix.last() {
        if last.is_ascii_whitespace() {
            prefix = &prefix[..prefix.len() - 1];
        } else {
            break;
        }
    }
    prefix.is_empty() || matches!(prefix.last(), Some(b';' | b'|' | b'&' | b'(' | b'\n'))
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
            Err(diag) => return !is_incomplete_diagnostic(line, &diag),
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

fn is_incomplete_diagnostic(line: &[u8], diag: &Diagnostic) -> bool {
    let msg = diag.message.as_str();
    if msg.starts_with("unterminated ") {
        return true;
    }
    let at_eof = (diag.span.start as usize) >= line.len();
    at_eof
        && (msg.starts_with("expected keyword '")
            || msg.starts_with("expected '")
            || msg == "expected command"
            || msg.contains("unexpected end"))
}
