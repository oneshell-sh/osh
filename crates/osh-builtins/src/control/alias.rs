//! Zsh/POSIX `alias` and `unalias` builtins (`-L`, `-m`, `-g`, `-s`, `-r`, `-a`, `--`).

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, Symbol};
use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::bash_lookup::{builtin_bash_alias, builtin_bash_unalias};
use crate::flags::FlagParser;
use crate::util::{single_quote_bytes, write_all_fd, write_builtin_stderr, write_shell_stderr};

#[derive(Copy, Clone, Eq, PartialEq)]
enum AliasKind {
    Normal,
    Global,
    Suffix,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum AliasScope {
    Default,
    Normal,
    Global,
    Suffix,
}

/// `alias [-gsrLm] [--] [name[=value] ...]`
pub(crate) fn builtin_alias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect != DialectId::Zsh {
        return builtin_bash_alias(args, state, world);
    }
    let mut scope = AliasScope::Default;
    let mut reusable = false;
    let mut pattern_mode = false;
    let mut names_only = false;
    let mut fp = FlagParser::new(args).with_plus();
    while let Some((is_plus, c)) = fp.next_flag() {
        match c {
            b'g' => {
                scope = AliasScope::Global;
                if is_plus {
                    names_only = true;
                }
            }
            b's' => {
                scope = AliasScope::Suffix;
                if is_plus {
                    names_only = true;
                }
            }
            b'r' => {
                scope = AliasScope::Normal;
                if is_plus {
                    names_only = true;
                }
            }
            b'L' => reusable = true,
            b'm' => {
                pattern_mode = true;
                if is_plus {
                    names_only = true;
                }
            }
            _ => return Ok(fp.bad_option(state, world, "alias", c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        return print_aliases(state, world, scope, None, reusable, names_only);
    }

    if pattern_mode {
        let opts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());
        let mut out = Vec::new();
        for arg in rest {
            let pat = compile_pattern_bytes(arg.as_bytes(), opts);
            collect_aliases_formatted(
                state,
                world,
                scope,
                Some(&pat),
                reusable,
                names_only,
                &mut out,
            );
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    for arg in rest {
        let b = arg.as_bytes();
        if let Some(eq) = b.iter().position(|&c| c == b'=') {
            let name = &b[..eq];
            let val = SmallBytes::from_slice(&b[eq + 1..]);
            let sym = state.intern(name);
            let tbl = state.aliases_mut();
            match scope {
                AliasScope::Default | AliasScope::Normal => {
                    let _ = tbl.remove_global(sym);
                    tbl.set_normal(sym, val);
                }
                AliasScope::Global => {
                    let _ = tbl.remove_normal(sym);
                    tbl.set_global(sym, val);
                }
                AliasScope::Suffix => {
                    tbl.set_suffix(sym, val);
                }
            }
        } else {
            let found = state.core.interner.lookup(b).and_then(|sym| match scope {
                AliasScope::Default => state
                    .core
                    .aliases
                    .get_normal(sym)
                    .map(|v| (AliasKind::Normal, v))
                    .or_else(|| {
                        state
                            .core
                            .aliases
                            .get_global(sym)
                            .map(|v| (AliasKind::Global, v))
                    }),
                AliasScope::Normal => state
                    .core
                    .aliases
                    .get_normal(sym)
                    .map(|v| (AliasKind::Normal, v)),
                AliasScope::Global => state
                    .core
                    .aliases
                    .get_global(sym)
                    .map(|v| (AliasKind::Global, v)),
                AliasScope::Suffix => state
                    .core
                    .aliases
                    .get_suffix(sym)
                    .map(|v| (AliasKind::Suffix, v)),
            });
            if let Some((kind, val)) = found {
                if b.contains(&b'=') {
                    write_shell_stderr(
                        state,
                        world,
                        &format!(
                            "invalid alias '{}' encountered while printing aliases",
                            String::from_utf8_lossy(b)
                        ),
                    );
                } else {
                    let mut line = Vec::new();
                    format_alias_line(b, val.as_bytes(), kind, reusable, names_only, &mut line);
                    write_all_fd(world, Fd::STDOUT, &line)?;
                }
            } else {
                status = ExitStatus::FAILURE;
            }
        }
    }
    Ok(status)
}

fn print_aliases<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    scope: AliasScope,
    pat: Option<&Pattern>,
    reusable: bool,
    names_only: bool,
) -> Result<ExitStatus, VmError> {
    let mut out = Vec::new();
    collect_aliases_formatted(state, world, scope, pat, reusable, names_only, &mut out);
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn collect_aliases_formatted<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    scope: AliasScope,
    pat: Option<&Pattern>,
    reusable: bool,
    names_only: bool,
    out: &mut Vec<u8>,
) {
    let mut items: Vec<(&[u8], &[u8], AliasKind)> = Vec::new();
    let include_normal = matches!(scope, AliasScope::Default | AliasScope::Normal);
    let include_global = matches!(scope, AliasScope::Default | AliasScope::Global);
    let include_suffix = matches!(scope, AliasScope::Suffix);

    if include_normal {
        push_alias_map(
            state,
            &state.core.aliases.normal,
            AliasKind::Normal,
            pat,
            &mut items,
        );
    }
    if include_global {
        push_alias_map(
            state,
            &state.core.aliases.global,
            AliasKind::Global,
            pat,
            &mut items,
        );
    }
    if include_suffix {
        push_alias_map(
            state,
            &state.core.aliases.suffix,
            AliasKind::Suffix,
            pat,
            &mut items,
        );
    }
    items.sort_unstable_by_key(|(k, _, _)| *k);

    for (k, v, kind) in items {
        if k.contains(&b'=') {
            write_shell_stderr(
                state,
                world,
                &format!(
                    "invalid alias '{}' encountered while printing aliases",
                    String::from_utf8_lossy(k)
                ),
            );
            continue;
        }
        format_alias_line(k, v, kind, reusable, names_only, out);
    }
}

fn push_alias_map<'a>(
    state: &'a ShellState,
    map: &'a FxHashMap<Symbol, SmallBytes>,
    kind: AliasKind,
    pat: Option<&Pattern>,
    items: &mut Vec<(&'a [u8], &'a [u8], AliasKind)>,
) {
    for (&sym, val) in map {
        let Some(name) = state.core.interner.try_resolve(sym) else {
            continue;
        };
        if pat.is_none_or(|p| p.is_match(name)) {
            items.push((name, val.as_bytes(), kind));
        }
    }
}

fn is_safe_unquoted_alias_token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.iter().all(|&b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'+' | b'.' | b'/' | b':' | b'@' | b'%' | b','
                )
        })
}

fn format_alias_line(
    name: &[u8],
    val: &[u8],
    kind: AliasKind,
    reusable: bool,
    names_only: bool,
    out: &mut Vec<u8>,
) {
    if names_only && !reusable {
        out.extend_from_slice(name);
        out.push(b'\n');
        return;
    }
    if reusable {
        out.extend_from_slice(b"alias ");
        match kind {
            AliasKind::Global => out.extend_from_slice(b"-g "),
            AliasKind::Suffix => out.extend_from_slice(b"-s "),
            AliasKind::Normal => {}
        }
        if name.starts_with(b"-") || name.starts_with(b"+") {
            out.extend_from_slice(b"-- ");
        }
    }
    if is_safe_unquoted_alias_token(name) {
        out.extend_from_slice(name);
    } else {
        out.extend_from_slice(&single_quote_bytes(name));
    }
    out.push(b'=');
    if is_safe_unquoted_alias_token(val) {
        out.extend_from_slice(val);
    } else {
        out.extend_from_slice(&single_quote_bytes(val));
    }
    out.push(b'\n');
}

/// `unalias [-ams] [--] [name ...]`
pub(crate) fn builtin_unalias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect != DialectId::Zsh {
        return builtin_bash_unalias(args, state, world);
    }
    let mut all = false;
    let mut pattern_mode = false;
    let mut suffix_only = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => all = true,
            b'm' => pattern_mode = true,
            b's' => suffix_only = true,
            _ => return Ok(fp.bad_option(state, world, "unalias", c)),
        }
    }
    let rest = fp.rest();
    if all {
        if !rest.is_empty() {
            write_builtin_stderr(state, world, "unalias", "-a: too many arguments");
            return Ok(ExitStatus::FAILURE);
        }
        let syms: Vec<Symbol> = if suffix_only {
            state.core.aliases.suffix.keys().copied().collect()
        } else {
            state
                .core
                .aliases
                .normal
                .keys()
                .chain(state.core.aliases.global.keys())
                .copied()
                .collect()
        };
        let tbl = state.aliases_mut();
        for sym in syms {
            if suffix_only {
                let _ = tbl.remove_suffix(sym);
            } else {
                let _ = tbl.remove_normal(sym);
                let _ = tbl.remove_global(sym);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let opts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());

    let mut status = ExitStatus::SUCCESS;
    for arg in rest {
        let raw = arg.as_bytes();
        if pattern_mode {
            let pat = compile_pattern_bytes(raw, opts);
            let matched = remove_matching_aliases(state, &pat, suffix_only);
            if !matched {
                status = ExitStatus::FAILURE;
            }
        } else if let Some(sym) = state.core.interner.lookup(raw) {
            let tbl = state.aliases_mut();
            let removed = if suffix_only {
                tbl.remove_suffix(sym).is_some()
            } else {
                tbl.remove_normal(sym).is_some() || tbl.remove_global(sym).is_some()
            };
            if !removed {
                write_builtin_stderr(
                    state,
                    world,
                    "unalias",
                    &format!(
                        "no such hash table element: {}",
                        String::from_utf8_lossy(raw)
                    ),
                );
                status = ExitStatus::FAILURE;
            }
        } else {
            write_builtin_stderr(
                state,
                world,
                "unalias",
                &format!(
                    "no such hash table element: {}",
                    String::from_utf8_lossy(raw)
                ),
            );
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

fn remove_matching_aliases(state: &mut ShellState, pat: &Pattern, suffix_only: bool) -> bool {
    if suffix_only {
        let syms: Vec<Symbol> = state
            .core
            .aliases
            .suffix
            .keys()
            .copied()
            .filter(|&sym| {
                state
                    .core
                    .interner
                    .try_resolve(sym)
                    .is_some_and(|n| pat.is_match(n))
            })
            .collect();
        let matched = !syms.is_empty();
        let tbl = state.aliases_mut();
        for sym in syms {
            let _ = tbl.remove_suffix(sym);
        }
        return matched;
    }

    let normal_syms: Vec<Symbol> = state
        .core
        .aliases
        .normal
        .keys()
        .copied()
        .filter(|&sym| {
            state
                .core
                .interner
                .try_resolve(sym)
                .is_some_and(|n| pat.is_match(n))
        })
        .collect();
    let global_syms: Vec<Symbol> = state
        .core
        .aliases
        .global
        .keys()
        .copied()
        .filter(|&sym| {
            state
                .core
                .interner
                .try_resolve(sym)
                .is_some_and(|n| pat.is_match(n))
        })
        .collect();
    let matched = !normal_syms.is_empty() || !global_syms.is_empty();
    let tbl = state.aliases_mut();
    for sym in normal_syms {
        let _ = tbl.remove_normal(sym);
    }
    for sym in global_syms {
        let _ = tbl.remove_global(sym);
    }
    matched
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::{BuiltinDispatcher, NoopEvalHost};

    use crate::BuiltinRegistry;

    fn run(
        reg: &mut BuiltinRegistry,
        name: &[u8],
        args: &[&str],
        state: &mut ShellState,
        world: &mut MockWorld,
        host: &mut NoopEvalHost,
    ) -> ExitStatus {
        let argv: Vec<SmallBytes> = args.iter().map(|s| SmallBytes::from(*s)).collect();
        reg.run_builtin(name, &argv, state, world, host)
            .expect("builtin execution")
    }

    #[test]
    fn alias_and_unalias_zsh_flags() {
        let mut reg = BuiltinRegistry;
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;

        assert_eq!(
            run(
                &mut reg,
                b"alias",
                &["--", "g=git", "-=cd -", "+x=echo plus"],
                &mut state,
                &mut world,
                &mut host
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            run(
                &mut reg,
                b"alias",
                &["-g", "L=| less"],
                &mut state,
                &mut world,
                &mut host
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            run(
                &mut reg,
                b"alias",
                &["-s", "txt=vim"],
                &mut state,
                &mut world,
                &mut host
            ),
            ExitStatus::SUCCESS
        );

        let mut w1 = MockWorld::new();
        assert_eq!(
            run(
                &mut reg,
                b"alias",
                &["-Lm", "[^+]*"],
                &mut state,
                &mut w1,
                &mut host
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            String::from_utf8_lossy(w1.stdout_bytes()),
            "alias -- -='cd -'\nalias -g L='| less'\nalias g=git\n"
        );

        let mut w2 = MockWorld::new();
        assert_eq!(
            run(
                &mut reg,
                b"alias",
                &["-sLm", "*"],
                &mut state,
                &mut w2,
                &mut host
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            String::from_utf8_lossy(w2.stdout_bytes()),
            "alias -s txt=vim\n"
        );

        assert_eq!(
            run(
                &mut reg,
                b"unalias",
                &["-m", "nomatch*"],
                &mut state,
                &mut world,
                &mut host
            ),
            ExitStatus::FAILURE
        );
        assert_eq!(
            run(
                &mut reg,
                b"unalias",
                &["-m", "[^+]*"],
                &mut state,
                &mut world,
                &mut host
            ),
            ExitStatus::SUCCESS
        );
        assert_eq!(state.core.aliases.normal.len(), 1);
        assert!(state.core.aliases.global.is_empty());
        assert_eq!(state.core.aliases.suffix.len(), 1);
    }
}
