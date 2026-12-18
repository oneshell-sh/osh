//! Zsh sticky emulation (`emulate <mode> [-R] [-o opt] -c`) runtime save/apply/restore.

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, SemanticsPolicy, SmallBytes, SyntaxOptions};
use osh_state::{EmulationMode, HotOptions, ScopeKind, ShellState, StickyEmulation};
use rustc_hash::FxHashMap;

/// Appends a single-quoted shell word to `out` (escaping embedded `'`).
pub(crate) fn append_shell_quoted(out: &mut Vec<u8>, raw: &[u8]) {
    out.push(b'\'');
    for &b in raw {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
}

pub(crate) fn is_zsh_decl_builtin(name: &[u8]) -> bool {
    matches!(
        name,
        b"export"
            | b"typeset"
            | b"local"
            | b"declare"
            | b"readonly"
            | b"integer"
            | b"float"
            | b"private"
    )
}

/// Computes the caller label for `$functrace` (active sourced file, enclosing function, or script/arg0).
pub(crate) fn current_caller_label(state: &ShellState) -> SmallBytes {
    if let Some(last_ctx) = state.eval_context.last().map(SmallBytes::as_bytes) {
        if last_ctx == b"eval" && state.hot_opt(HotOptions::EVAL_LINENO) {
            return SmallBytes::from("(eval)");
        }
        if last_ctx == b"file"
            && let Some(ref sf) = state.current_source_file
        {
            return sf.clone();
        }
    }
    if let Some(fn_sym) = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
        ScopeKind::Function { name, .. } => {
            ((name.0 as usize) < state.interner.len()).then_some(name)
        }
        _ => None,
    }) {
        return state.interner.resolve_small(fn_sym).clone();
    }
    state
        .current_source_file
        .clone()
        .or_else(|| (!state.arg0.is_empty()).then(|| state.arg0.clone()))
        .unwrap_or_else(|| SmallBytes::from("osh"))
}

/// Snapshot of shell options and active sticky emulation restored when leaving a sticky function.
#[derive(Clone, Debug)]
pub(crate) struct SavedStickyState {
    pub(crate) restore_options: bool,
    pub(crate) policy: Arc<SemanticsPolicy>,
    pub(crate) syntax: SyntaxOptions,
    pub(crate) extra_options: Arc<FxHashMap<SmallBytes, bool>>,
    pub(crate) hot_opts: HotOptions,
    pub(crate) prompt_subst: bool,
    pub(crate) no_exec: bool,
    pub(crate) prev_sticky: Option<Box<StickyEmulation>>,
}

/// Parses `emulate [-LR] [-o opt] [mode] -c 'code'` arguments into a [`StickyEmulation`] if `-c`
/// is present.
pub(crate) fn parse_emulate_c_sticky(
    args: &[SmallBytes],
    state: &ShellState,
) -> Option<StickyEmulation> {
    let mut reset_all = false;
    let mut mode: Option<EmulationMode> = None;
    let mut has_c = false;
    let mut overrides: Vec<(SmallBytes, bool)> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            if mode.is_none() && idx < args.len() {
                mode = parse_mode(args[idx].as_bytes());
            }
            break;
        }
        if b.len() >= 2 && (b[0] == b'-' || b[0] == b'+') {
            let enable = b[0] == b'-';
            let mut ci = 1usize;
            let mut consumed_next = false;
            while ci < b.len() {
                match b[ci] {
                    b'R' => reset_all = true,
                    b'L' => {}
                    b'o' => {
                        let raw_opt = if ci + 1 < b.len() {
                            SmallBytes::from_slice(&b[ci + 1..])
                        } else {
                            let next = args.get(idx + 1)?;
                            consumed_next = true;
                            next.clone()
                        };
                        let opt_str = String::from_utf8_lossy(raw_opt.as_bytes());
                        let (canon, eff_enable) = canonicalize_override(&opt_str, enable)?;
                        if let Some(slot) = overrides.iter_mut().find(|(k, _)| *k == canon) {
                            slot.1 = eff_enable;
                        } else {
                            overrides.push((canon, eff_enable));
                        }
                        break;
                    }
                    b'c' => {
                        if ci + 1 < b.len() {
                            has_c = true;
                        } else if args.get(idx + 1).is_some() {
                            consumed_next = true;
                            has_c = true;
                        } else {
                            return None;
                        }
                        break;
                    }
                    _ => {}
                }
                ci += 1;
            }
            idx += if consumed_next { 2 } else { 1 };
        } else if mode.is_none() {
            mode = Some(parse_mode(b)?);
            idx += 1;
        } else {
            break;
        }
    }

    if !has_c {
        return None;
    }

    let resolved_mode = mode.unwrap_or_else(|| current_emulation_mode(state));
    overrides.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Some(StickyEmulation {
        mode: resolved_mode,
        dialect: resolved_mode.dialect(),
        reset_all,
        option_overrides: overrides,
    })
}

fn parse_mode(raw: &[u8]) -> Option<EmulationMode> {
    match raw {
        b"zsh" => Some(EmulationMode::Zsh),
        b"sh" => Some(EmulationMode::Sh),
        b"ksh" => Some(EmulationMode::Ksh),
        b"csh" => Some(EmulationMode::Csh),
        _ => None,
    }
}

fn current_emulation_mode(state: &ShellState) -> EmulationMode {
    if state.syntax.csh_junkie_quotes {
        return EmulationMode::Csh;
    }
    if state.policy.dialect == DialectId::Posix {
        if state.syntax.ksh_glob {
            return EmulationMode::Ksh;
        }
        return EmulationMode::Sh;
    }
    EmulationMode::Zsh
}

fn canonicalize_override(raw: &str, enable: bool) -> Option<(SmallBytes, bool)> {
    let resolved = ShellState::resolve_option(raw)?;
    let canon: String = raw
        .bytes()
        .filter(|&b| b != b'_')
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    let (base, eff) = if resolved.negated {
        (canon.strip_prefix("no").unwrap_or(&canon), !enable)
    } else {
        (canon.as_str(), enable)
    };
    Some((SmallBytes::from(base), eff))
}

/// Applies `sticky` to `state` when entering a function call or autoload, returning a snapshot
/// to restore upon return (or `None` if no save/restore is needed).
pub(crate) fn enter_sticky_emulation(
    state: &mut ShellState,
    callee_sticky: Option<&StickyEmulation>,
) -> Option<Box<SavedStickyState>> {
    match (state.active_sticky.as_deref(), callee_sticky) {
        (None, None) => None,
        (Some(cur), Some(target)) if cur == target => {
            // Identical sticky emulation: do not reset or save options; changes propagate (`B07 #8, #13`).
            None
        }
        (_, Some(target)) => {
            let saved = Box::new(SavedStickyState {
                restore_options: true,
                policy: Arc::clone(&state.policy),
                syntax: state.syntax,
                extra_options: Arc::clone(&state.extra_options),
                hot_opts: state.hot_opts,
                prompt_subst: state.prompt_subst,
                no_exec: state.no_exec,
                prev_sticky: state.active_sticky.take(),
            });
            apply_sticky_profile(state, target);
            state.active_sticky = Some(Box::new(target.clone()));
            Some(saved)
        }
        (Some(_), None) => {
            // Leaving sticky context into a non-sticky function: inherit current options,
            // clear `active_sticky` during call, and restore `active_sticky` on return.
            let saved = Box::new(SavedStickyState {
                restore_options: false,
                policy: Arc::clone(&state.policy),
                syntax: state.syntax,
                extra_options: Arc::clone(&state.extra_options),
                hot_opts: state.hot_opts,
                prompt_subst: state.prompt_subst,
                no_exec: state.no_exec,
                prev_sticky: state.active_sticky.take(),
            });
            Some(saved)
        }
    }
}

/// Enters sticky emulation if either caller or callee has a sticky profile, otherwise applies
/// dialect-switching semantics when `func_dialect` differs from `state.policy.dialect`.
pub(crate) fn apply_func_emulation(
    state: &mut ShellState,
    func_dialect: DialectId,
    callee_sticky: Option<&StickyEmulation>,
) -> Option<Box<SavedStickyState>> {
    if callee_sticky.is_some() || state.active_sticky.is_some() {
        return enter_sticky_emulation(state, callee_sticky);
    }
    if func_dialect != state.policy.dialect {
        let mut policy = SemanticsPolicy::for_dialect(func_dialect);
        policy.local_options = true;
        state.policy = Arc::new(policy);
        state.syntax = SyntaxOptions::for_dialect(func_dialect, state.interactive);
        state.sync_hot_options();
        if func_dialect == DialectId::Posix {
            let _ = state.set_zsh_option("posixtraps", true);
            let _ = state.set_zsh_option("posixbuiltins", true);
            let _ = state.set_zsh_option("shwordsplit", true);
        }
    }
    None
}

/// Restores shell state saved by [`enter_sticky_emulation`].
pub(crate) fn leave_sticky_emulation(state: &mut ShellState, saved: SavedStickyState) {
    if saved.restore_options {
        state.policy = saved.policy;
        state.syntax = saved.syntax;
        state.extra_options = saved.extra_options;
        state.hot_opts = saved.hot_opts;
        state.prompt_subst = saved.prompt_subst;
        state.no_exec = saved.no_exec;
        state.scopes.allexport = state.hot_opt(HotOptions::ALL_EXPORT);
    }
    state.active_sticky = saved.prev_sticky;
}

/// Applies the emulation mode and explicit `-o`/`+o` overrides from `sticky` onto `state`.
pub(crate) fn apply_sticky_profile(state: &mut ShellState, sticky: &StickyEmulation) {
    let dialect = sticky.dialect;
    let mut policy = SemanticsPolicy::for_dialect(dialect);
    if sticky.mode == EmulationMode::Ksh {
        policy.array_base = ArrayBase::ZeroBased;
    }
    let mut syntax = SyntaxOptions::for_dialect(dialect, state.interactive);
    if sticky.mode == EmulationMode::Ksh {
        syntax.ksh_glob = true;
    }
    state.policy = Arc::new(policy);
    state.syntax = syntax;
    if sticky.reset_all {
        state.reset_extra_options();
    } else {
        state.sync_hot_options();
    }
    match sticky.mode {
        EmulationMode::Sh | EmulationMode::Ksh => {
            if sticky.mode == EmulationMode::Sh {
                let _ = state.set_zsh_option("ksharrays", true);
            }
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
            ] {
                let _ = state.set_zsh_option(opt, true);
            }
            for opt in [
                "cshjunkiequotes",
                "cshjunkieloops",
                "cshnullglob",
                "badpattern",
                "bareglobqual",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
        }
        EmulationMode::Csh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
            for opt in ["cshjunkiequotes", "cshjunkieloops", "cshnullglob"] {
                let _ = state.set_zsh_option(opt, true);
            }
        }
        EmulationMode::Zsh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
                "cshjunkiequotes",
                "cshjunkieloops",
                "cshnullglob",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
            let _ = state.set_zsh_option("badpattern", true);
            let _ = state.set_zsh_option("bareglobqual", true);
        }
    }
    for (opt, on) in &sticky.option_overrides {
        let name = String::from_utf8_lossy(opt.as_bytes());
        let _ = state.set_zsh_option(&name, *on);
    }
}
