//! `type`, `command -v`, `alias` and `unalias` in the Bash dialect.

use osh_core::{AliasMode, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{Message, ShellState};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::flags::FlagParser;
use crate::registry::{SPECIAL_BUILTINS, is_builtin_for_world};
use crate::usage::report_usage;
use crate::util::{
    compile_execignore, is_execignored, resolve_all_path_execs, resolve_path_exec,
    single_quote_bytes, write_all_fd, write_builtin_stderr,
};
use crate::vars::format::format_function_entry;

/// The reserved words of Bash, sorted.
const KEYWORDS: &[&[u8]] = &[
    b"!",
    b"[[",
    b"]]",
    b"case",
    b"coproc",
    b"do",
    b"done",
    b"elif",
    b"else",
    b"esac",
    b"fi",
    b"for",
    b"function",
    b"if",
    b"in",
    b"select",
    b"then",
    b"time",
    b"until",
    b"while",
    b"{",
    b"}",
];

/// What a command name stands for.
enum Meaning<'a> {
    Alias(&'a [u8]),
    Keyword,
    Function(&'a osh_state::FunctionEntry),
    Builtin,
    Hashed(NulFreeBytes),
    File(NulFreeBytes),
}

/// Which meanings of a name count.
#[derive(Copy, Clone, Default)]
struct Search<'p> {
    all: bool,
    no_functions: bool,
    files_only: bool,
    path: Option<&'p [u8]>,
}

/// How to print a meaning.
#[derive(Copy, Clone, Eq, PartialEq)]
enum Style {
    /// `type`
    Sentence,
    /// `type -t`
    Kind,
    /// `type -p`
    Path,
    /// `command -v`
    Reusable,
}

impl Search<'_> {
    fn run<'a, W: OsWorld>(
        self,
        name: &[u8],
        state: &'a ShellState,
        world: &W,
    ) -> Vec<Meaning<'a>> {
        let mut found = Vec::new();
        let symbol = state.core.interner.lookup(name);
        if !self.files_only {
            if state.core.options.alias_mode() != AliasMode::Disabled
                && let Some(value) = symbol.and_then(|s| state.core.aliases.get_normal(s))
            {
                found.push(Meaning::Alias(value.as_bytes()));
            }
            if KEYWORDS.binary_search(&name).is_ok() {
                found.push(Meaning::Keyword);
            }
            let builtin_ok = is_builtin_for_world(name, state.core.options.dialect, world)
                && !state.core.disabled_builtins.contains(name);
            let posix_special =
                builtin_ok && is_posix(state) && SPECIAL_BUILTINS.binary_search(&name).is_ok();
            if posix_special {
                found.push(Meaning::Builtin);
            }
            if !self.no_functions
                && let Some(entry) = symbol.and_then(|s| state.core.functions.get(s))
            {
                found.push(Meaning::Function(entry));
            }
            if builtin_ok && !posix_special {
                found.push(Meaning::Builtin);
            }
        }
        if self.all {
            let files = resolve_all_path_execs(state, world, name);
            found.extend(files.into_iter().map(Meaning::File));
        } else if found.is_empty() {
            let execignore = compile_execignore(state);
            let hashed = symbol.filter(|_| self.path.is_none());
            found.extend(
                hashed
                    .and_then(|s| state.core.path_table.get(&s).map(|e| e.path.clone()))
                    .filter(|p| !is_execignored(&execignore, p.as_bytes()))
                    .map(Meaning::Hashed)
                    .or_else(|| {
                        resolve_path_exec(state, world, name, self.path).map(Meaning::File)
                    }),
            );
        }
        if !self.all {
            found.truncate(1);
        }
        found
    }
}

impl Meaning<'_> {
    fn print(
        &self,
        name: &[u8],
        style: Style,
        state: &ShellState,
        out: &mut Vec<u8>,
    ) -> Option<osh_state::FunctionEntry> {
        let path = match self {
            Self::Hashed(path) | Self::File(path) => Some(path.as_bytes()),
            _ => None,
        };
        let parts: &[&[u8]] = match style {
            Style::Path => &[path?],
            Style::Kind => match self {
                Self::Alias(_) => &[b"alias"],
                Self::Keyword => &[b"keyword"],
                Self::Function(_) => &[b"function"],
                Self::Builtin => &[b"builtin"],
                Self::Hashed(_) | Self::File(_) => &[b"file"],
            },
            Style::Reusable => match self {
                Self::Alias(value) => {
                    print_alias(name, value, out);
                    return None;
                }
                _ => &[path.unwrap_or(name)],
            },
            Style::Sentence => match self {
                Self::Alias(value) => &[name, b" is aliased to `", value, b"'"],
                Self::Keyword => &[name, b" is a shell keyword"],
                Self::Function(_) => &[name, b" is a function"],
                Self::Builtin if is_posix(state) && SPECIAL_BUILTINS.contains(&name) => {
                    &[name, b" is a special shell builtin"]
                }
                Self::Builtin => &[name, b" is a shell builtin"],
                Self::Hashed(path) => &[name, b" is hashed (", path.as_bytes(), b")"],
                Self::File(path) => &[name, b" is ", path.as_bytes()],
            },
        };
        out.extend(parts.iter().copied().flatten());
        out.push(b'\n');
        if let (Style::Sentence, Self::Function(entry)) = (style, self) {
            Some((**entry).clone())
        } else {
            None
        }
    }
}

fn is_posix(state: &ShellState) -> bool {
    state.core.options.posix_mode()
}

/// Prints an alias as the command that defines it.
fn print_alias(name: &[u8], value: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b"alias ");
    if name.starts_with(b"-") {
        out.extend_from_slice(b"-- ");
    }
    out.extend_from_slice(name);
    out.push(b'=');
    out.extend_from_slice(&single_quote_bytes(value));
    out.push(b'\n');
}

fn report_not_found<W: OsWorld>(builtin: &str, name: &[u8], state: &ShellState, world: &mut W) {
    let name = String::from_utf8_lossy(name);
    let message = state.message(Message::NotFound { name: &name });
    write_builtin_stderr(state, world, builtin, &message);
}

/// `type [-afptP] name [name ...]`
pub(crate) fn builtin_bash_type<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut search = Search::default();
    let mut style = Style::Sentence;
    let mut flags = FlagParser::new(args);
    while let Some((_, letter)) = flags.next_flag() {
        match letter {
            b'a' => search.all = true,
            b'f' => search.no_functions = true,
            b't' => style = Style::Kind,
            b'p' => style = Style::Path,
            b'P' => (style, search.files_only) = (Style::Path, true),
            _ => return Ok(flags.bad_option(state, world, "type", letter)),
        }
    }
    describe("type", flags.rest(), search, style, state, world)
}

/// `command [-p] -v|-V name [name ...]`
pub(crate) fn describe_commands<W: OsWorld>(
    names: &[SmallBytes],
    is_verbose: bool,
    path: Option<&[u8]>,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let search = Search {
        path,
        ..Search::default()
    };
    let style = if is_verbose {
        Style::Sentence
    } else {
        Style::Reusable
    };
    describe("command", names, search, style, state, world)
}

fn describe<W: OsWorld>(
    builtin: &str,
    names: &[SmallBytes],
    search: Search<'_>,
    style: Style,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut any_found = false;
    let mut all_found = true;
    let mut any_error = false;
    for name in names {
        let name = name.as_bytes();
        let mut out = Vec::new();
        let (is_empty, hit_hashed, segments) = {
            let found = search.run(name, state, world);
            let hit_hashed = found.iter().any(|m| matches!(m, Meaning::Hashed(_)));
            let mut segments = Vec::with_capacity(found.len());
            for meaning in &found {
                let mut line = Vec::new();
                let deferred_fn = meaning.print(name, style, state, &mut line);
                segments.push((line, deferred_fn));
            }
            (found.is_empty(), hit_hashed, segments)
        };
        for (line, deferred_fn) in segments {
            out.extend_from_slice(&line);
            if let Some(entry) = deferred_fn
                && let Err(err) = format_function_entry(name, &entry, None, state, &mut out)
            {
                write_builtin_stderr(
                    state,
                    world,
                    builtin,
                    &format!("{}: {err}", String::from_utf8_lossy(name)),
                );
                any_error = true;
            }
        }
        if hit_hashed
            && let Some(sym) = state.core.interner.lookup(name)
            && let Some(entry) = state.core.path_table.get_mut(&sym)
        {
            entry.hits = entry.hits.saturating_add(1);
        }
        if !is_empty {
            any_found = true;
            write_all_fd(world, Fd::STDOUT, &out)?;
            continue;
        }
        all_found = false;
        if style == Style::Sentence {
            report_not_found(builtin, name, state, world);
        }
    }
    // `command` is content with one name that it finds.
    Ok(
        if !any_error && (all_found || (any_found && builtin == "command")) {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        },
    )
}

/// `alias [-p] [name[=value] ...]`
pub(crate) fn builtin_bash_alias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut lists = args.is_empty();
    let mut flags = FlagParser::new(args);
    while let Some((_, letter)) = flags.next_flag() {
        match letter {
            b'p' => lists = true,
            _ => return Ok(flags.bad_option(state, world, "alias", letter)),
        }
    }
    let mut out = Vec::new();
    if lists {
        let mut aliases: Vec<_> = state
            .core
            .aliases
            .normal
            .iter()
            .filter_map(|(&symbol, value)| Some((state.core.interner.try_resolve(symbol)?, value)))
            .collect();
        aliases.sort_unstable_by_key(|(name, _)| *name);
        for (name, value) in aliases {
            print_alias(name, value.as_bytes(), &mut out);
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in flags.rest() {
        let text = arg.as_bytes();
        if let Some(at) = text.iter().skip(1).position(|&b| b == b'=') {
            let (name, value) = (&text[..=at], &text[at + 2..]);
            if name.iter().any(|b| b"/$`\\\"' \t\n|&;()<>".contains(b)) {
                let message = format!("`{}': invalid alias name", String::from_utf8_lossy(name));
                write_builtin_stderr(state, world, "alias", &message);
                status = ExitStatus::FAILURE;
                continue;
            }
            let symbol = state.intern(name);
            let value = SmallBytes::from_slice(value);
            state.aliases_mut().set_normal(symbol, value);
            continue;
        }
        let symbol = state.core.interner.lookup(text);
        match symbol.and_then(|symbol| state.core.aliases.get_normal(symbol)) {
            Some(value) => print_alias(text, value.as_bytes(), &mut out),
            None => {
                write_all_fd(world, Fd::STDOUT, &std::mem::take(&mut out))?;
                report_not_found("alias", text, state, world);
                status = ExitStatus::FAILURE;
            }
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(status)
}

/// `unalias [-a] name [name ...]`
pub(crate) fn builtin_bash_unalias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut flags = FlagParser::new(args);
    match flags.next_flag() {
        None => {}
        Some((_, b'a')) => {
            state.aliases_mut().clear_normal();
            return Ok(ExitStatus::SUCCESS);
        }
        Some((_, letter)) => return Ok(flags.bad_option(state, world, "unalias", letter)),
    }
    if flags.rest().is_empty() {
        return Ok(report_usage("unalias", state, world));
    }
    let mut status = ExitStatus::SUCCESS;
    for name in flags.rest() {
        let symbol = state.core.interner.lookup(name.as_bytes());
        if symbol.is_none_or(|symbol| state.aliases_mut().remove_normal(symbol).is_none()) {
            report_not_found("unalias", name.as_bytes(), state, world);
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}
