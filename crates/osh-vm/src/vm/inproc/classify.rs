//! Builtin effect classification and worst-case output-byte bounds for zero-fork
//! in-process subshells, command substitutions, and `lastpipe` pipeline producers.

use osh_core::{DialectId, Interner, SmallBytes, Symbol};
use osh_state::ShellState;
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

/// Upper bound on worst-case output bytes for in-process builtin pipe capture so writes
/// always fit inside any POSIX/BSD/Linux OS pipe buffer without deadlocking on one thread.
pub(crate) const MAX_INPROC_BUILTIN_ARG_BYTES: usize = 4096;

/// Side-effect and output-bound classification of an already-resolved builtin invocation.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum BuiltinEffect {
    /// Does not mutate shell state. `Some(n)` gives a conservative upper bound on stdout bytes;
    /// `None` means read-only but unbounded (allowed in non-piped subshells, rejected for pipes).
    ReadOnly { max_output_bytes: Option<usize> },
    /// Mutates only logical shell state (no external I/O or user-code callbacks).
    StateOnly,
    /// May perform arbitrary I/O, invoke user code, or exceed safe in-process assumptions.
    Impure,
}

/// Classifies the effect and conservative stdout upper bound of a resolved builtin invocation.
pub(crate) fn classify_builtin(
    state: &ShellState,
    world: &dyn OsWorld,
    cmd: &[u8],
    args: &[SmallBytes],
) -> BuiltinEffect {
    match cmd {
        b":" | b"true" | b"false" => BuiltinEffect::ReadOnly {
            max_output_bytes: Some(0),
        },
        b"echo" => BuiltinEffect::ReadOnly {
            max_output_bytes: Some(estimate_args_bytes(args)),
        },
        b"pwd" => BuiltinEffect::ReadOnly {
            max_output_bytes: world
                .getcwd()
                .ok()
                .map(|p| p.as_bytes().len().saturating_add(1)),
        },
        b"print" => classify_print(state, args),
        b"printf" => classify_printf(state, args),
        b"alias" => classify_zsh_alias(state, args),
        b"type" | b"whence" | b"which" => {
            let has_fm = args
                .iter()
                .take_while(|a| a.as_bytes() != b"--" && a.as_bytes().starts_with(b"-"))
                .any(|a| a.as_bytes()[1..].iter().any(|&f| matches!(f, b'f' | b'm')));
            let bounded = lookup_args_bounded(state, args) && !has_fm;
            BuiltinEffect::ReadOnly {
                max_output_bytes: bounded.then_some(MAX_INPROC_BUILTIN_ARG_BYTES),
            }
        }
        b"command" => match args.first().map(SmallBytes::as_bytes) {
            Some(b"-v" | b"-V") => BuiltinEffect::ReadOnly {
                max_output_bytes: lookup_args_bounded(state, &args[1..])
                    .then_some(MAX_INPROC_BUILTIN_ARG_BYTES),
            },
            _ => BuiltinEffect::Impure,
        },
        b"zstat" | b"stat" if is_safe_zstat_inproc(args) => BuiltinEffect::ReadOnly {
            max_output_bytes: Some(MAX_INPROC_BUILTIN_ARG_BYTES),
        },
        b"test" | b"[" | b"setopt" | b"unsetopt" | b"typeset" | b"local" | b"export" | b"unset"
        | b"set" | b"shift" => BuiltinEffect::StateOnly,
        b"let" if state.session.math_funcs.is_empty() => BuiltinEffect::StateOnly,
        _ => BuiltinEffect::Impure,
    }
}

fn estimate_args_bytes(args: &[SmallBytes]) -> usize {
    args.iter()
        .map(|a| a.as_bytes().len())
        .sum::<usize>()
        .saturating_add(args.len())
}

fn classify_print(state: &ShellState, args: &[SmallBytes]) -> BuiltinEffect {
    const SAFE: &[u8] = b"rRnlNoOimDcaP";
    let mut prompt_expand = false;
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        let b = arg.as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-" || b.len() < 2 || b[0] != b'-' || b[1].is_ascii_digit() {
            break;
        }
        if !b[1..].iter().all(|f| SAFE.contains(f)) {
            return BuiltinEffect::Impure;
        }
        prompt_expand |= b[1..].contains(&b'P');
        idx += 1;
    }
    if !prompt_expand {
        return BuiltinEffect::ReadOnly {
            max_output_bytes: Some(estimate_args_bytes(args)),
        };
    }
    let has_dyn_dir = state
        .core
        .interner
        .lookup(b"zsh_directory_name")
        .is_some_and(|s| state.core.functions.get(s).is_some())
        || state
            .core
            .interner
            .lookup(b"zsh_directory_name_functions")
            .is_some_and(|s| state.core.scopes.get(s).is_some());
    if has_dyn_dir {
        return BuiltinEffect::Impure;
    }
    let rest = &args[idx..];
    if state.core.options.prompt_subst()
        && rest
            .iter()
            .any(|a| a.as_bytes().iter().any(|&c| c == b'$' || c == b'`'))
    {
        return BuiltinEffect::Impure;
    }
    let total: usize = rest.iter().map(|a| a.as_bytes().len()).sum();
    BuiltinEffect::ReadOnly {
        max_output_bytes: (total <= 512).then_some(total.saturating_mul(8)),
    }
}

fn classify_printf(state: &ShellState, args: &[SmallBytes]) -> BuiltinEffect {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut i = 0usize;
    if let Some(arg) = args.first() {
        let b = arg.as_bytes();
        if b == b"--" {
            i = 1;
        } else if is_bash {
            if b != b"-" && b.len() >= 2 && b[0] == b'-' {
                return if b[1..].contains(&b'v') {
                    BuiltinEffect::StateOnly
                } else {
                    BuiltinEffect::Impure
                };
            }
        } else if b.starts_with(b"-v") {
            return BuiltinEffect::StateOnly;
        }
    }
    let Some((fmt, val_args)) = args[i..].split_first() else {
        return BuiltinEffect::ReadOnly {
            max_output_bytes: Some(64),
        };
    };
    let fmt_bytes = fmt.as_bytes();
    if val_args.is_empty() {
        return BuiltinEffect::ReadOnly {
            max_output_bytes: scan_printf_bound(fmt_bytes, &[]),
        };
    }
    if printf_has_n_directive(fmt_bytes) {
        return BuiltinEffect::StateOnly;
    }
    BuiltinEffect::ReadOnly {
        max_output_bytes: scan_printf_bound(fmt_bytes, val_args),
    }
}

fn printf_has_n_directive(fmt: &[u8]) -> bool {
    let mut j = 0usize;
    while j < fmt.len() {
        if fmt[j] != b'%' {
            j += 1;
            continue;
        }
        j += 1;
        if fmt.get(j) == Some(&b'%') {
            j += 1;
            continue;
        }
        while j < fmt.len()
            && matches!(
                fmt[j],
                b'0'..=b'9'
                    | b'$'
                    | b'-'
                    | b'+'
                    | b' '
                    | b'#'
                    | b'\''
                    | b'*'
                    | b'.'
                    | b'l'
                    | b'h'
                    | b'z'
                    | b'j'
                    | b't'
            )
        {
            j += 1;
        }
        let Some(&conv) = fmt.get(j) else {
            return false;
        };
        if conv == b'(' {
            let Some(end_off) = fmt[j + 1..].iter().position(|&b| b == b')') else {
                return false;
            };
            j += end_off + 2;
            if fmt.get(j) != Some(&b'T') {
                return false;
            }
            j += 1;
            continue;
        }
        if conv == b'n' {
            return true;
        }
        j += 1;
    }
    false
}

fn take_printf_num(fmt: &[u8], i: &mut usize) -> Option<usize> {
    if fmt.get(*i) == Some(&b'*') {
        return None;
    }
    let mut val = 0usize;
    while let Some(&b) = fmt.get(*i).filter(|b| b.is_ascii_digit()) {
        val = val.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
        if val > MAX_INPROC_BUILTIN_ARG_BYTES {
            return None;
        }
        *i += 1;
    }
    Some(val)
}

fn scan_printf_spec(fmt: &[u8], i: &mut usize, max_arg: usize) -> Option<(usize, bool)> {
    let skip_while = |i: &mut usize, pred: fn(u8) -> bool| {
        while fmt.get(*i).is_some_and(|&b| pred(b)) {
            *i += 1;
        }
    };
    let pos_start = *i;
    skip_while(i, |b| b.is_ascii_digit());
    let has_pos = if *i > pos_start && fmt.get(*i) == Some(&b'$') {
        if fmt[pos_start..*i].iter().all(|&d| d == b'0') {
            return None;
        }
        *i += 1;
        true
    } else {
        *i = pos_start;
        false
    };
    skip_while(i, |b| matches!(b, b'-' | b'+' | b' ' | b'#' | b'0' | b'\''));
    let width = take_printf_num(fmt, i)?;
    let prec = if fmt.get(*i) == Some(&b'.') {
        *i += 1;
        take_printf_num(fmt, i)?
    } else {
        0
    };
    skip_while(i, |b| matches!(b, b'l' | b'h' | b'z' | b'j' | b't'));
    let &conv = fmt.get(*i)?;
    *i += 1;
    // Strict allowlist of pure output conversions; rejects `%n`, `%T`, and unknown directives.
    let bound = match conv {
        b's' | b'b' => width.max(max_arg),
        b'q' => width.max(max_arg.saturating_mul(6)),
        b'c' => width.max(1),
        b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => width.max(prec.saturating_add(2)).max(24),
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
            width.max(prec.saturating_add(320))
        }
        _ => return None,
    };
    Some((bound, has_pos))
}

fn scan_printf_bound(fmt: &[u8], val_args: &[SmallBytes]) -> Option<usize> {
    let max_arg = val_args
        .iter()
        .map(|a| a.as_bytes().len())
        .max()
        .unwrap_or(0);
    let (mut i, mut lit, mut specs, mut spec_sum, mut has_pos) =
        (0usize, 0usize, 0usize, 0usize, false);
    while i < fmt.len() {
        match fmt[i] {
            b'\\' => {
                i += if i + 1 < fmt.len() { 2 } else { 1 };
                lit = lit.saturating_add(2);
            }
            b'%' => {
                i += 1;
                if fmt.get(i) == Some(&b'%') {
                    i += 1;
                    lit = lit.saturating_add(1);
                    continue;
                }
                let (bound, pos) = scan_printf_spec(fmt, &mut i, max_arg)?;
                has_pos |= pos;
                specs += 1;
                spec_sum = spec_sum.saturating_add(bound);
            }
            _ => {
                i += 1;
                lit = lit.saturating_add(1);
            }
        }
    }
    let passes = if specs == 0 || val_args.is_empty() {
        1
    } else if has_pos {
        val_args.len()
    } else {
        val_args.len().div_ceil(specs)
    };
    Some(passes.saturating_mul(lit.saturating_add(spec_sum)))
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum AliasListScope {
    Default,
    Normal,
    Global,
    Suffix,
}

fn estimate_alias_map_bytes(map: &FxHashMap<Symbol, SmallBytes>, interner: &Interner) -> usize {
    map.iter().fold(0usize, |acc, (&sym, val)| {
        let klen = interner.resolve(sym).len();
        let vlen = val.as_bytes().len().saturating_mul(4);
        acc.saturating_add(klen)
            .saturating_add(vlen)
            .saturating_add(16)
    })
}

fn classify_zsh_alias(state: &ShellState, args: &[SmallBytes]) -> BuiltinEffect {
    if state.core.options.dialect != DialectId::Zsh {
        return BuiltinEffect::Impure;
    }
    let mut scope = AliasListScope::Default;
    for arg in args {
        match arg.as_bytes() {
            b"-g" | b"+g" => scope = AliasListScope::Global,
            b"-s" | b"+s" => scope = AliasListScope::Suffix,
            b"-r" | b"+r" => scope = AliasListScope::Normal,
            b"-L" => {}
            _ => return BuiltinEffect::Impure,
        }
    }
    let aliases = &state.core.aliases;
    let interner = &state.core.interner;
    let est = match scope {
        AliasListScope::Default => estimate_alias_map_bytes(&aliases.normal, interner)
            .saturating_add(estimate_alias_map_bytes(&aliases.global, interner)),
        AliasListScope::Normal => estimate_alias_map_bytes(&aliases.normal, interner),
        AliasListScope::Global => estimate_alias_map_bytes(&aliases.global, interner),
        AliasListScope::Suffix => estimate_alias_map_bytes(&aliases.suffix, interner),
    };
    BuiltinEffect::ReadOnly {
        max_output_bytes: Some(est),
    }
}

fn lookup_args_bounded(state: &ShellState, args: &[SmallBytes]) -> bool {
    args.len() <= 16
        && args.iter().all(|a| {
            let b = a.as_bytes();
            b.starts_with(b"-")
                || state.core.interner.lookup(b).is_none_or(|sym| {
                    state
                        .core
                        .aliases
                        .get_normal(sym)
                        .or_else(|| state.core.aliases.get_global(sym))
                        .is_none_or(|v| v.as_bytes().len() <= 256)
                })
        })
}

fn is_safe_zstat_inproc(args: &[SmallBytes]) -> bool {
    if args.len() > 8 {
        return false;
    }
    let mut i = 0usize;
    while let Some(arg) = args.get(i) {
        let b = arg.as_bytes();
        if !b.starts_with(b"+") {
            if b == b"--" || b.len() < 2 || b[0] != b'-' {
                break;
            }
            for (ci, &f) in b[1..].iter().enumerate() {
                if matches!(f, b'A' | b'H') {
                    return false;
                }
                if f == b'F' {
                    let fmt_len = if ci + 2 < b.len() {
                        b.len() - (ci + 2)
                    } else {
                        i += 1;
                        args.get(i).map_or(usize::MAX, |a| a.as_bytes().len())
                    };
                    if fmt_len > 32 {
                        return false;
                    }
                    break;
                }
            }
        }
        i += 1;
    }
    true
}
