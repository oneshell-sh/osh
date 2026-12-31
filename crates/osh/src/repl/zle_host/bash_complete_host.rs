//! Bash programmable Tab completion driver (`complete -F`/`-C`/`-W`/`-G`/`-A`/`-o`/`compopt`).

use std::collections::BTreeSet;

use osh_core::{DialectId, NulFreeBytes, SmallBytes};
use osh_state::{BashCompletionSpec, ScopeFrame, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_zle::completion::extract_word_at_cursor;
use osh_zle::{CompletionItem, default_complete_word};

use crate::zle_host::{SessionZleHost, is_callable_function};

/// `FNM_PATHNAME` / `FNM_PERIOD` flags matching `osh_builtins::bash_strmatch`.
const FNM_PATHNAME: i32 = 1 << 0;
const FNM_PERIOD: i32 = 1 << 2;

/// Maximum retry count when a completion function returns `124` (lazy spec reload).
const MAX_RETRY_ATTEMPTS: usize = 2;

/// Internal variable name passed to `compgen -V` inside an isolated lexical frame.
const COMPGEN_TMP_VAR: &[u8] = b"__osh_bash_compgen_out";

#[derive(Clone, Debug)]
struct BashCompContext {
    is_empty_line: bool,
    is_cmd_pos: bool,
    word_start: usize,
    cur: SmallBytes,
    prev: SmallBytes,
    cmd: Option<SmallBytes>,
    words: Vec<SmallBytes>,
    cword: usize,
    line: SmallBytes,
    point: usize,
}

#[derive(Clone, Debug)]
enum SpecSlot {
    Empty,
    Initial,
    Command(SmallBytes),
    Default,
}

/// Dispatches Tab completion for the Bash dialect using `state.completion.bash`.
pub(super) fn complete_bash_word<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    line: &[u8],
    cursor: usize,
) -> Vec<CompletionItem> {
    let cursor = cursor.min(line.len());
    let ctx = build_context(line, cursor);
    if ctx.is_cmd_pos
        && ctx.cur.is_empty()
        && state.get_bash_shopt("no_empty_cmd_completion") == Some(true)
    {
        return Vec::new();
    }
    if state.get_bash_shopt("progcomp") == Some(false) {
        return fallback_complete(host, state, world, &ctx, line, cursor);
    }

    let has_explicit_cmd_spec = ctx
        .cmd
        .as_ref()
        .is_some_and(|cmd| lookup_command_slot(state, cmd.as_bytes()).is_some());

    if ctx.cur.as_bytes().starts_with(b"$") && !has_explicit_cmd_spec {
        return default_complete_word(state, world, line, cursor);
    }

    let Some((slot, mut spec)) = lookup_spec(state, &ctx) else {
        return fallback_complete(host, state, world, &ctx, line, cursor);
    };

    let saved_status = state.core.last_status;
    let mut active_slot = slot;
    let mut items = Vec::new();

    for attempt in 0..MAX_RETRY_ATTEMPTS {
        let mut effective_opts = spec.options.clone();
        let mut raw_candidates: Vec<SmallBytes> = Vec::new();
        let mut invoke_rc = 0i32;

        if let Some(fn_name) = spec.function.clone() {
            let prev_active = state
                .ensure_completion_mut()
                .bash
                .active_compopt
                .replace(effective_opts.clone());
            invoke_rc =
                invoke_bash_comp_fn(host, state, world, &fn_name, &ctx, &mut raw_candidates);
            let updated_active = std::mem::replace(
                &mut state.ensure_completion_mut().bash.active_compopt,
                prev_active,
            );
            if let Some(opts) = updated_active {
                effective_opts = opts;
            }
            if host.exit_requested().is_some() {
                return Vec::new();
            }
            if invoke_rc == 124 && attempt + 1 < MAX_RETRY_ATTEMPTS {
                if let Some((next_slot, next_spec)) = lookup_spec(state, &ctx) {
                    active_slot = next_slot;
                    spec = next_spec;
                    continue;
                }
                state.core.last_status = saved_status;
                return fallback_complete(host, state, world, &ctx, line, cursor);
            }
        }

        // Re-read the active spec so named `compopt` updates performed by the handler take effect
        // without clobbering per-invocation bare `compopt` updates from `active_compopt`.
        if let Some(refreshed) = read_spec_slot(state, &active_slot) {
            if spec.function.is_none() {
                effective_opts = refreshed.options.clone();
            } else if refreshed.options != spec.options {
                for added in refreshed.options.difference(&spec.options) {
                    effective_opts.insert(added.clone());
                }
                for removed in spec.options.difference(&refreshed.options) {
                    effective_opts.remove(removed);
                }
            }
            spec = refreshed;
        }

        let mut gen_candidates: Vec<SmallBytes> = Vec::new();
        if let Some(cmd_str) = spec.command.clone() {
            collect_command(host, state, world, &cmd_str, &ctx, &mut gen_candidates);
        }
        if let Some(wl) = spec.wordlist.clone() {
            collect_wordlist(
                host,
                state,
                world,
                &wl,
                ctx.cur.as_bytes(),
                &mut gen_candidates,
            );
        }
        if let Some(globpat) = spec.globpat.clone() {
            collect_globpat(world, &globpat, ctx.cur.as_bytes(), &mut gen_candidates);
        }
        if !spec.flags.is_empty() || !spec.actions.is_empty() {
            collect_compgen_actions(
                host,
                state,
                world,
                &spec,
                ctx.cur.as_bytes(),
                &mut gen_candidates,
            );
        }
        if let Some(filterpat) = spec.filterpat.clone() {
            apply_filterpat(&mut gen_candidates, filterpat.as_bytes());
        }
        raw_candidates.extend(gen_candidates);

        let nospace = effective_opts.iter().any(|o| o.as_bytes() == b"nospace");
        let nosort = effective_opts.iter().any(|o| o.as_bytes() == b"nosort");
        let use_default = effective_opts.iter().any(|o| o.as_bytes() == b"default");
        let use_dirnames = effective_opts.iter().any(|o| o.as_bytes() == b"dirnames");
        let use_plusdirs = effective_opts.iter().any(|o| o.as_bytes() == b"plusdirs");

        let prefix = spec
            .prefix
            .as_ref()
            .map_or(b"".as_slice(), SmallBytes::as_bytes);
        let suffix = spec
            .suffix
            .as_ref()
            .map_or(b"".as_slice(), SmallBytes::as_bytes);

        let mut seen: BTreeSet<SmallBytes> = BTreeSet::new();
        let mut built: Vec<CompletionItem> = Vec::new();
        for cand in raw_candidates {
            let mut full = Vec::with_capacity(prefix.len() + cand.len() + suffix.len());
            full.extend_from_slice(prefix);
            full.extend_from_slice(cand.as_bytes());
            full.extend_from_slice(suffix);
            let value = SmallBytes::from(full);
            if seen.insert(value.clone()) {
                built.push(CompletionItem::new(value).with_no_space(nospace));
            }
        }

        if built.is_empty() {
            if use_default {
                built = default_complete_word(state, world, line, cursor);
                if nospace {
                    for item in &mut built {
                        item.no_space = true;
                    }
                }
            } else if use_dirnames {
                built = collect_dir_completions(state, world, line, cursor);
            }
        } else if use_plusdirs {
            for dir in collect_dir_completions(state, world, line, cursor) {
                if seen.insert(dir.insertion.clone()) {
                    built.push(dir);
                }
            }
        }

        if !nosort {
            built.sort_by(|a, b| a.insertion.cmp(&b.insertion));
        }

        // Suppress unused-warning when non-124 status is returned.
        let _ = invoke_rc;
        items = built;
        break;
    }

    state.core.last_status = saved_status;
    items
}

fn fallback_complete<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    ctx: &BashCompContext,
    line: &[u8],
    cursor: usize,
) -> Vec<CompletionItem> {
    let _ = ctx.word_start;
    if (ctx.is_empty_line || ctx.is_cmd_pos) && !ctx.cur.as_bytes().contains(&b'/') {
        return host.complete_command_with_builtins(state, world, line, cursor, ctx.cur.as_bytes());
    }
    default_complete_word(state, world, line, cursor)
}

fn collect_dir_completions<W: OsWorld>(
    state: &ShellState,
    world: &W,
    line: &[u8],
    cursor: usize,
) -> Vec<CompletionItem> {
    default_complete_word(state, world, line, cursor)
        .into_iter()
        .filter(|item| item.is_dir)
        .collect()
}

fn build_context(line: &[u8], cursor: usize) -> BashCompContext {
    let (word_start, cur_slice) = extract_word_at_cursor(line, cursor);
    let (seg_start, seg_end) = find_active_segment(line, cursor);
    let seg = &line[seg_start..seg_end];

    if seg.iter().all(u8::is_ascii_whitespace) {
        return BashCompContext {
            is_empty_line: true,
            is_cmd_pos: true,
            word_start,
            cur: SmallBytes::empty(),
            prev: SmallBytes::empty(),
            cmd: None,
            words: Vec::new(),
            cword: 0,
            line: SmallBytes::from_slice(line),
            point: cursor,
        };
    }

    let tokens = split_segment_tokens(seg, seg_start);
    let mut words: Vec<SmallBytes> = Vec::with_capacity(tokens.len() + 1);
    let mut cword: Option<usize> = None;

    for (start, end, bytes) in tokens {
        if cword.is_none() && cursor < start {
            cword = Some(words.len());
            words.push(SmallBytes::empty());
        }
        if cword.is_none() && cursor <= end {
            cword = Some(words.len());
        }
        words.push(bytes);
    }

    let cword = cword.unwrap_or_else(|| {
        let idx = words.len();
        words.push(SmallBytes::empty());
        idx
    });

    let is_cmd_pos = cword == 0;
    let cmd = (!is_cmd_pos).then(|| words[0].clone());
    let prev = if cword > 0 {
        words[cword - 1].clone()
    } else {
        SmallBytes::empty()
    };

    BashCompContext {
        is_empty_line: false,
        is_cmd_pos,
        word_start,
        cur: SmallBytes::from_slice(cur_slice),
        prev,
        cmd,
        words,
        cword,
        line: SmallBytes::from_slice(line),
        point: cursor,
    }
}

fn find_active_segment(line: &[u8], cursor: usize) -> (usize, usize) {
    let mut seg_start = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;

    for (i, &b) in line[..cursor].iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            continue;
        }
        if b == b'\\' {
            esc = true;
            continue;
        }
        if b == b'\'' && !in_dq {
            in_sq = true;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_dq && matches!(b, b';' | b'|' | b'&' | b'(' | b'\n') {
            seg_start = i + 1;
        }
    }

    let mut seg_end = line.len();
    for (offset, &b) in line[cursor..].iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            continue;
        }
        if b == b'\\' {
            esc = true;
            continue;
        }
        if b == b'\'' && !in_dq {
            in_sq = true;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_dq && matches!(b, b';' | b'|' | b'&' | b')' | b'\n') {
            seg_end = cursor + offset;
            break;
        }
    }

    (seg_start, seg_end)
}

fn split_segment_tokens(seg: &[u8], base_offset: usize) -> Vec<(usize, usize, SmallBytes)> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < seg.len() {
        while i < seg.len() && matches!(seg[i], b' ' | b'\t' | b'\n') {
            i += 1;
        }
        if i >= seg.len() {
            break;
        }
        let start = i;
        let mut in_sq = false;
        let mut in_dq = false;
        let mut esc = false;
        while i < seg.len() {
            let b = seg[i];
            if esc {
                esc = false;
                i += 1;
                continue;
            }
            if in_sq {
                if b == b'\'' {
                    in_sq = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                esc = true;
                i += 1;
                continue;
            }
            if b == b'\'' && !in_dq {
                in_sq = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_dq = !in_dq;
                i += 1;
                continue;
            }
            if !in_dq && matches!(b, b' ' | b'\t' | b'\n') {
                break;
            }
            i += 1;
        }
        tokens.push((
            base_offset + start,
            base_offset + i,
            SmallBytes::from_slice(&seg[start..i]),
        ));
    }
    tokens
}

fn lookup_command_slot(state: &ShellState, cmd: &[u8]) -> Option<(SpecSlot, BashCompletionSpec)> {
    let bash = &state.completion_ref()?.bash;
    if let Some(spec) = bash.get(cmd) {
        return Some((SpecSlot::Command(SmallBytes::from_slice(cmd)), spec.clone()));
    }
    if let Some(pos) = cmd.iter().rposition(|&b| b == b'/') {
        let base = &cmd[pos + 1..];
        if !base.is_empty()
            && let Some(spec) = bash.get(base)
        {
            return Some((
                SpecSlot::Command(SmallBytes::from_slice(base)),
                spec.clone(),
            ));
        }
    }
    if let Some(tok) = super::resolve_bash_comp_alias_target(state, cmd)
        && let Some(spec) = bash.get(tok)
    {
        return Some((SpecSlot::Command(SmallBytes::from_slice(tok)), spec.clone()));
    }
    None
}

fn lookup_spec(
    state: &ShellState,
    ctx: &BashCompContext,
) -> Option<(SpecSlot, BashCompletionSpec)> {
    let bash = &state.completion_ref()?.bash;
    if ctx.is_empty_line {
        return bash.empty_spec.clone().map(|s| (SpecSlot::Empty, s));
    }
    if ctx.is_cmd_pos {
        return bash.initial_spec.clone().map(|s| (SpecSlot::Initial, s));
    }
    if let Some(cmd) = ctx.cmd.as_ref()
        && let Some(found) = lookup_command_slot(state, cmd.as_bytes())
    {
        return Some(found);
    }
    bash.default_spec.clone().map(|s| (SpecSlot::Default, s))
}

fn read_spec_slot(state: &ShellState, slot: &SpecSlot) -> Option<BashCompletionSpec> {
    let bash = &state.completion_ref()?.bash;
    match slot {
        SpecSlot::Empty => bash.empty_spec.clone(),
        SpecSlot::Initial => bash.initial_spec.clone(),
        SpecSlot::Command(name) => bash.get(name.as_bytes()).cloned(),
        SpecSlot::Default => bash.default_spec.clone(),
    }
}

fn declare_comp_vars(state: &mut ShellState, ctx: &BashCompContext, flags: VarFlags) {
    let vars = [
        (b"COMP_LINE".as_slice(), ctx.line.clone()),
        (
            b"COMP_POINT".as_slice(),
            SmallBytes::from(ctx.point.to_string()),
        ),
        (b"COMP_TYPE".as_slice(), SmallBytes::from("9")),
        (b"COMP_KEY".as_slice(), SmallBytes::from("9")),
    ];
    for (name, val) in vars {
        let sym = state.intern(name);
        let _ = state
            .core
            .scopes
            .declare_local(sym, Some(Value::Scalar(val)), flags);
    }
}

fn invoke_bash_comp_fn<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    fn_name: &SmallBytes,
    ctx: &BashCompContext,
    out: &mut Vec<SmallBytes>,
) -> i32 {
    if fn_name.is_empty() || !is_callable_function(state, fn_name.as_bytes()) {
        return 0;
    }

    let comp_words_sym = state.intern(b"COMP_WORDS");
    let comp_cword_sym = state.intern(b"COMP_CWORD");
    let compreply_sym = state.intern(b"COMPREPLY");

    state
        .core
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    let _ = state.core.scopes.declare_local(
        comp_words_sym,
        Some(Value::DenseArray(ctx.words.clone())),
        VarFlags::LOCAL | VarFlags::ARRAY,
    );
    let _ = state.core.scopes.declare_local(
        comp_cword_sym,
        Some(Value::Scalar(SmallBytes::from(ctx.cword.to_string()))),
        VarFlags::LOCAL,
    );
    declare_comp_vars(state, ctx, VarFlags::LOCAL);
    let _ = state.core.scopes.declare_local(
        compreply_sym,
        Some(Value::DenseArray(Vec::new())),
        VarFlags::LOCAL | VarFlags::ARRAY,
    );

    let cmd_arg = ctx.cmd.clone().unwrap_or_default();
    let args = [cmd_arg, ctx.cur.clone(), ctx.prev.clone()];
    let rc = host.invoke_shell_function(state, world, fn_name.as_bytes(), &args);

    if rc != 124
        && let Some(slot) = state.core.scopes.get(compreply_sym)
        && let Some(val) = slot.value.as_ref()
    {
        out.extend(val.as_slice_elements());
    }

    let _ = state.core.scopes.pop_frame();
    rc
}

fn collect_command<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    command: &SmallBytes,
    ctx: &BashCompContext,
    out: &mut Vec<SmallBytes>,
) {
    if command.is_empty() {
        return;
    }
    let cmd_arg = ctx.cmd.clone().unwrap_or_default();
    let var_cmd = state.intern(b"__osh_cc_cmd");
    let var_cur = state.intern(b"__osh_cc_cur");
    let var_prev = state.intern(b"__osh_cc_prev");

    state
        .core
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    for (sym, val) in [
        (var_cmd, cmd_arg),
        (var_cur, ctx.cur.clone()),
        (var_prev, ctx.prev.clone()),
    ] {
        let _ = state
            .core
            .scopes
            .declare_local(sym, Some(Value::Scalar(val)), VarFlags::LOCAL);
    }
    declare_comp_vars(state, ctx, VarFlags::LOCAL | VarFlags::EXPORT);

    let mut expr = Vec::with_capacity(command.len() + 48);
    expr.extend_from_slice(b"$(");
    expr.extend_from_slice(command.as_bytes());
    expr.extend_from_slice(b" \"$__osh_cc_cmd\" \"$__osh_cc_cur\" \"$__osh_cc_prev\")");
    let captured = host.expand_text_raw(state, world, SmallBytes::from(expr));
    let _ = state.core.scopes.pop_frame();

    if let Some(output) = captured {
        for raw_line in output.as_bytes().split(|&b| b == b'\n') {
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if !trimmed.is_empty() {
                out.push(SmallBytes::from_slice(trimmed));
            }
        }
    }
}

fn collect_wordlist<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    wordlist: &SmallBytes,
    cur: &[u8],
    out: &mut Vec<SmallBytes>,
) {
    let expanded = if wordlist
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'$' | b'`' | b'\\'))
    {
        host.expand_text_raw(state, world, wordlist.clone())
            .unwrap_or_else(|| wordlist.clone())
    } else {
        wordlist.clone()
    };

    let ifs = state
        .core
        .interner
        .lookup(b"IFS")
        .and_then(|s| state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map_or_else(|| SmallBytes::from(" \t\n"), |v| v.to_scalar_bytes(b' '));
    let ifs_bytes = ifs.as_bytes();
    for tok in expanded.as_bytes().split(|b| ifs_bytes.contains(b)) {
        if !tok.is_empty() && tok.starts_with(cur) {
            out.push(SmallBytes::from_slice(tok));
        }
    }
}

fn collect_globpat<W: OsWorld>(
    world: &W,
    globpat: &SmallBytes,
    cur: &[u8],
    out: &mut Vec<SmallBytes>,
) {
    let pat = globpat.as_bytes();
    if pat.is_empty() {
        return;
    }
    let (dir_prefix, dir_path) = match pat.iter().rposition(|&b| b == b'/') {
        Some(pos) => {
            let dp = if pos == 0 {
                b"/".as_slice()
            } else {
                &pat[..pos]
            };
            (&pat[..=pos], dp)
        }
        None => (b"".as_slice(), b".".as_slice()),
    };
    let Ok(dir_nfb) = NulFreeBytes::new(dir_path) else {
        return;
    };
    let Ok(mut entries) = world.read_dir(&dir_nfb) else {
        return;
    };
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let flags = FNM_PATHNAME | FNM_PERIOD;
    for entry in entries {
        let name = entry.name.as_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let mut full = Vec::with_capacity(dir_prefix.len() + name.len());
        full.extend_from_slice(dir_prefix);
        full.extend_from_slice(name);
        if osh_builtins::bash_strmatch(pat, &full, flags) == 0 && full.starts_with(cur) {
            out.push(SmallBytes::from(full));
        }
    }
}

fn collect_compgen_actions<W: OsWorld>(
    host: &mut SessionZleHost<'_>,
    state: &mut ShellState,
    world: &mut W,
    spec: &BashCompletionSpec,
    cur: &[u8],
    out: &mut Vec<SmallBytes>,
) {
    let mut args: Vec<SmallBytes> =
        Vec::with_capacity(spec.flags.len() + spec.actions.len() * 2 + 4);
    for &flag in &spec.flags {
        args.push(SmallBytes::from_slice(&[b'-', flag]));
    }
    for action in &spec.actions {
        args.push(SmallBytes::from("-A"));
        args.push(action.clone());
    }
    args.push(SmallBytes::from("-V"));
    args.push(SmallBytes::from_slice(COMPGEN_TMP_VAR));
    args.push(SmallBytes::from("--"));
    args.push(SmallBytes::from_slice(cur));

    let tmp_sym = state.intern(COMPGEN_TMP_VAR);
    state
        .core
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    let _ = state.core.scopes.declare_local(
        tmp_sym,
        Some(Value::DenseArray(Vec::new())),
        VarFlags::LOCAL | VarFlags::ARRAY,
    );

    if state.core.options.dialect == DialectId::Bash {
        let _ = host.run_builtin_quiet(b"compgen", &args, state, world);
    }

    if let Some(slot) = state.core.scopes.get(tmp_sym)
        && let Some(val) = slot.value.as_ref()
    {
        for elem in val.as_slice_elements() {
            out.push(elem);
        }
    }
    let _ = state.core.scopes.pop_frame();
}

fn apply_filterpat(candidates: &mut Vec<SmallBytes>, raw: &[u8]) {
    let (invert, pat) = match raw.strip_prefix(b"!") {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    candidates.retain(|cand| {
        let matched = osh_builtins::bash_strmatch(pat, cand.as_bytes(), 0) == 0;
        if invert { matched } else { !matched }
    });
}
