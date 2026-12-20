//! Extended Bash 5.x builtins: `caller` and `compgen`.

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{JobState, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::bash_complete::validate_compopt;
use crate::flags::FlagParser;
use crate::registry::BuiltinRegistry;
use crate::usage::report_usage;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};

const BASH_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "case", "esac", "for", "select", "while", "until", "do",
    "done", "in", "function", "time", "{", "}", "!", "[[", "]]", "coproc",
];

pub(crate) fn is_valid_compgen_action(action: &[u8]) -> bool {
    matches!(
        action,
        b"alias"
            | b"arrayvar"
            | b"binding"
            | b"builtin"
            | b"command"
            | b"directory"
            | b"disabled"
            | b"enabled"
            | b"export"
            | b"file"
            | b"function"
            | b"group"
            | b"helptopic"
            | b"hostname"
            | b"job"
            | b"keyword"
            | b"running"
            | b"service"
            | b"setopt"
            | b"shopt"
            | b"signal"
            | b"stopped"
            | b"user"
            | b"variable"
    )
}

/// `caller [expr]`
pub(crate) fn builtin_caller<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = FlagParser::new(args);
    if let Some((_, flag)) = flags.next_flag() {
        return Ok(flags.bad_option(state, world, "caller", flag));
    }
    let calls = state.bash_calls();
    let file = |index: usize| {
        calls
            .files
            .get(index)
            .map_or(b"NULL".as_slice(), SmallBytes::as_bytes)
    };
    let mut out = Vec::new();
    if let Some(number) = flags.rest().first() {
        let Some(index) = parse_int_arg(number.as_bytes()) else {
            let number = String::from_utf8_lossy(number.as_bytes());
            let message = format!("{number}: invalid number");
            write_builtin_stderr(state, world, "caller", &message);
            return Ok(report_usage("caller", state, world));
        };
        let Some((line, name)) = usize::try_from(index)
            .ok()
            .and_then(|index| Some((calls.lines.get(index)?, calls.names.get(index + 1)?)))
        else {
            return Ok(ExitStatus::FAILURE);
        };
        out.extend_from_slice(format!("{line} ").as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(b' ');
        out.extend_from_slice(file(index as usize + 1));
    } else {
        let Some(line) = calls.lines.first() else {
            return Ok(ExitStatus::FAILURE);
        };
        out.extend_from_slice(format!("{line} ").as_bytes());
        out.extend_from_slice(file(1));
    }
    out.push(b'\n');
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

#[derive(Default)]
struct CompgenSpec {
    builtins: bool,
    enabled_builtins: bool,
    disabled_builtins: bool,
    commands: bool,
    files: bool,
    dirs: bool,
    vars: bool,
    exports: bool,
    aliases: bool,
    functions: bool,
    keywords: bool,
    helptopics: bool,
    setopts: bool,
    shopts: bool,
    jobs: bool,
    running_jobs: bool,
    stopped_jobs: bool,
    signals: bool,
    var_target: Option<SmallBytes>,
    wordlist: Option<SmallBytes>,
    prefix: SmallBytes,
    suffix: SmallBytes,
    filter_pat: Option<SmallBytes>,
}

/// `compgen [-V varname] [-abcdefgjksuv] [-o opt] [-A action] [-W wordlist] [-P prefix] [-S suffix] [-X filter] [-- word]`
pub(crate) fn builtin_compgen<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut spec = CompgenSpec::default();
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => spec.aliases = true,
            b'b' => spec.builtins = true,
            b'c' => spec.commands = true,
            b'd' => spec.dirs = true,
            b'e' => spec.exports = true,
            b'f' => spec.files = true,
            b'j' => spec.jobs = true,
            b'k' => spec.keywords = true,
            b'v' => spec.vars = true,
            b'V' => match fp.take_arg_or_err(state, world, "compgen", b'V') {
                Ok(v) => {
                    if !is_valid_ident(v) {
                        write_builtin_stderr(
                            state,
                            world,
                            "compgen",
                            &format!("`{}': not a valid identifier", String::from_utf8_lossy(v)),
                        );
                        return Ok(ExitStatus::MISUSE);
                    }
                    spec.var_target = Some(SmallBytes::from_slice(v));
                }
                Err(st) => return Ok(st),
            },
            b'A' => {
                let action = match fp.take_arg_or_err(state, world, "compgen", b'A') {
                    Ok(a) => a,
                    Err(st) => return Ok(st),
                };
                match action {
                    b"alias" => spec.aliases = true,
                    b"builtin" => spec.builtins = true,
                    b"command" => spec.commands = true,
                    b"directory" => spec.dirs = true,
                    b"disabled" => spec.disabled_builtins = true,
                    b"enabled" => spec.enabled_builtins = true,
                    b"export" => spec.exports = true,
                    b"file" => spec.files = true,
                    b"function" => spec.functions = true,
                    b"helptopic" => spec.helptopics = true,
                    b"job" => spec.jobs = true,
                    b"keyword" => spec.keywords = true,
                    b"running" => spec.running_jobs = true,
                    b"setopt" => spec.setopts = true,
                    b"shopt" => spec.shopts = true,
                    b"signal" => spec.signals = true,
                    b"stopped" => spec.stopped_jobs = true,
                    b"variable" => spec.vars = true,
                    a if is_valid_compgen_action(a) => {}
                    _ => {
                        write_builtin_stderr(
                            state,
                            world,
                            "compgen",
                            &format!("{}: invalid action name", String::from_utf8_lossy(action)),
                        );
                        return Ok(ExitStatus::MISUSE);
                    }
                }
            }
            b'W' => match fp.take_arg_or_err(state, world, "compgen", b'W') {
                Ok(w) => spec.wordlist = Some(SmallBytes::from_slice(w)),
                Err(st) => return Ok(st),
            },
            b'P' => match fp.take_arg_or_err(state, world, "compgen", b'P') {
                Ok(p) => spec.prefix = SmallBytes::from_slice(p),
                Err(st) => return Ok(st),
            },
            b'S' => match fp.take_arg_or_err(state, world, "compgen", b'S') {
                Ok(s) => spec.suffix = SmallBytes::from_slice(s),
                Err(st) => return Ok(st),
            },
            b'X' => match fp.take_arg_or_err(state, world, "compgen", b'X') {
                Ok(x) => spec.filter_pat = Some(SmallBytes::from_slice(x)),
                Err(st) => return Ok(st),
            },
            b'o' => {
                let opt = match fp.take_arg_or_err(state, world, "compgen", b'o') {
                    Ok(o) => o,
                    Err(st) => return Ok(st),
                };
                if !validate_compopt("compgen", opt, state, world) {
                    return Ok(ExitStatus::MISUSE);
                }
            }
            b'G' | b'F' | b'C' => {
                if let Err(st) = fp.take_arg_or_err(state, world, "compgen", c) {
                    return Ok(st);
                }
            }
            b'g' | b's' | b'u' => {}
            _ => return Ok(fp.bad_option(state, world, "compgen", c)),
        }
    }

    let word = fp
        .rest()
        .first()
        .map_or(b"".as_slice(), SmallBytes::as_bytes);
    let mut candidates: Vec<SmallBytes> = Vec::new();

    if let Some(ref wl) = spec.wordlist {
        let ifs = state
            .core
            .interner
            .lookup(b"IFS")
            .and_then(|s| state.core.scopes.get(s))
            .and_then(|slot| slot.value.as_ref())
            .map_or_else(|| SmallBytes::from(" \t\n"), |v| v.to_scalar_bytes(b' '));
        let ifs_b = ifs.as_bytes();
        for tok in wl.as_bytes().split(|b| ifs_b.contains(b)) {
            if !tok.is_empty() {
                candidates.push(SmallBytes::from_slice(tok));
            }
        }
    }
    if spec.builtins || spec.commands || spec.enabled_builtins {
        for name in BuiltinRegistry::builtin_names_for_dialect(DialectId::Bash) {
            if !state.core.disabled_builtins.contains(name) {
                candidates.push(SmallBytes::from_slice(name));
            }
        }
    }
    if spec.disabled_builtins {
        for name in BuiltinRegistry::builtin_names_for_dialect(DialectId::Bash) {
            if state.core.disabled_builtins.contains(name) {
                candidates.push(SmallBytes::from_slice(name));
            }
        }
    }
    if spec.keywords || spec.commands {
        for kw in BASH_KEYWORDS {
            candidates.push(SmallBytes::from(*kw));
        }
    }
    if spec.helptopics {
        for topic in crate::bash_help::help_topic_names() {
            candidates.push(SmallBytes::from(topic));
        }
    }
    if spec.setopts {
        for opt in ShellState::list_bash_option_names() {
            candidates.push(SmallBytes::from(opt));
        }
    }
    if spec.shopts {
        for opt in ShellState::list_bash_shopt_names() {
            candidates.push(SmallBytes::from(opt));
        }
    }
    if spec.jobs || spec.running_jobs || spec.stopped_jobs {
        for (_, entry) in state.session.jobs.iter() {
            let include = spec.jobs
                || (spec.running_jobs && matches!(entry.state, JobState::Running))
                || (spec.stopped_jobs && matches!(entry.state, JobState::Stopped(_)));
            if include && !entry.command.is_empty() {
                candidates.push(entry.command.clone());
            }
        }
    }
    if spec.signals {
        for sig in [
            "SIGHUP",
            "SIGINT",
            "SIGQUIT",
            "SIGILL",
            "SIGTRAP",
            "SIGABRT",
            "SIGBUS",
            "SIGFPE",
            "SIGKILL",
            "SIGUSR1",
            "SIGSEGV",
            "SIGUSR2",
            "SIGPIPE",
            "SIGALRM",
            "SIGTERM",
            "SIGCHLD",
            "SIGCONT",
            "SIGSTOP",
            "SIGTSTP",
            "SIGTTIN",
            "SIGTTOU",
            "SIGURG",
            "SIGXCPU",
            "SIGXFSZ",
            "SIGVTALRM",
            "SIGPROF",
            "SIGWINCH",
            "SIGIO",
            "SIGPWR",
            "SIGSYS",
        ] {
            candidates.push(SmallBytes::from(sig));
        }
    }
    if spec.aliases || spec.commands {
        let mut aliases: Vec<SmallBytes> = state
            .core
            .aliases
            .normal
            .keys()
            .filter_map(|&sym| {
                state
                    .core
                    .interner
                    .try_resolve(sym)
                    .map(SmallBytes::from_slice)
            })
            .collect();
        aliases.sort_unstable();
        candidates.extend(aliases);
    }
    if spec.functions || spec.commands {
        for (&sym, _) in state.core.functions.iter() {
            if let Some(n) = state.core.interner.try_resolve(sym) {
                candidates.push(SmallBytes::from_slice(n));
            }
        }
    }
    if spec.vars || spec.exports {
        for frame in &state.core.scopes.frames {
            for cell in &frame.slots {
                if let ScopeCell::Slot(slot) = cell
                    && (!spec.exports || slot.flags.contains(VarFlags::EXPORT))
                    && let Some(n) = state.core.interner.try_resolve(slot.name)
                {
                    candidates.push(SmallBytes::from_slice(n));
                }
            }
        }
    }
    if spec.files || spec.dirs {
        collect_fs_candidates(world, word, spec.dirs && !spec.files, &mut candidates);
    }

    let filter = spec.filter_pat.as_ref().map(|fp_bytes| {
        let raw = fp_bytes.as_bytes();
        let (invert, pat_b) = if let Some(r) = raw.strip_prefix(b"!") {
            (true, r)
        } else {
            (false, raw)
        };
        let compiled = compile_pattern_bytes(pat_b, PatternOpts::of(&state.syntax_view(), false));
        (invert, compiled)
    });

    let mut matches: Vec<SmallBytes> = Vec::new();
    for cand in candidates {
        if !cand.as_bytes().starts_with(word) {
            continue;
        }
        if let Some((invert, ref pat)) = filter {
            let m = pat.is_match(cand.as_bytes());
            if (!invert && m) || (invert && !m) {
                continue;
            }
        }
        let mut formatted = Vec::with_capacity(spec.prefix.len() + cand.len() + spec.suffix.len());
        formatted.extend_from_slice(spec.prefix.as_bytes());
        formatted.extend_from_slice(cand.as_bytes());
        formatted.extend_from_slice(spec.suffix.as_bytes());
        matches.push(SmallBytes::from(formatted));
    }

    let matched_any = !matches.is_empty();
    if let Some(ref target) = spec.var_target {
        let sym = state.intern(target.as_bytes());
        let policy = state.core.options;
        state.core.scopes.set_var(
            sym,
            Value::indexed(matches, true),
            AssignScope::Default,
            &policy,
        )?;
    } else if matched_any {
        let mut out = Vec::new();
        for m in matches {
            out.extend_from_slice(m.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(if matched_any {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn collect_fs_candidates<W: OsWorld>(
    world: &W,
    word: &[u8],
    dirs_only: bool,
    out: &mut Vec<SmallBytes>,
) {
    let (dir_prefix, dir_path, base_prefix) = match word.iter().rposition(|&b| b == b'/') {
        Some(pos) => {
            let dp = if pos == 0 {
                b"/".as_slice()
            } else {
                &word[..pos]
            };
            (&word[..=pos], dp, &word[pos + 1..])
        }
        None => (b"".as_slice(), b".".as_slice(), word),
    };
    let Ok(nfb) = NulFreeBytes::new(dir_path) else {
        return;
    };
    let Ok(entries) = world.read_dir(&nfb) else {
        return;
    };
    let show_dot = base_prefix.starts_with(b".");
    for entry in entries {
        let name = entry.name.as_bytes();
        if name == b"." || name == b".." || (!show_dot && name.starts_with(b".")) {
            continue;
        }
        if !name.starts_with(base_prefix) {
            continue;
        }
        let mut full = Vec::with_capacity(dir_prefix.len() + name.len());
        full.extend_from_slice(dir_prefix);
        full.extend_from_slice(name);
        if dirs_only {
            let Ok(check) = NulFreeBytes::new(full.as_slice()) else {
                continue;
            };
            if !world.stat(&check).is_ok_and(|m| m.is_dir) {
                continue;
            }
        }
        out.push(SmallBytes::from(full));
    }
}

/// Bash `bind [-lpsvPSVX] [-m keymap] [-f filename] [-q name] [-u name] [-r keyseq] [keyseq:readline-function | readline-command]`
pub(crate) fn builtin_bind<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' | b'p' | b's' | b'v' | b'P' | b'S' | b'V' | b'X' => {}
            b'm' | b'f' | b'q' | b'u' | b'r' | b'x' => {
                if let Err(st) = fp.take_arg_or_err(state, world, "bind", c) {
                    return Ok(st);
                }
            }
            _ => return Ok(fp.bad_option(state, world, "bind", c)),
        }
    }
    Ok(ExitStatus::SUCCESS)
}
