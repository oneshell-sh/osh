//! Extended Bash 5.x builtins: `caller` and `compgen`.

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind, ShellState, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::registry::BuiltinRegistry;
use crate::util::{parse_int_arg, write_all_fd, write_builtin_stderr};

const BASH_KEYWORDS: &[&str] = &[
    "!", "[[", "]]", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while", "{", "}",
];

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
    if state.call_trace.is_empty() {
        return Ok(ExitStatus::FAILURE);
    }
    if args.is_empty() {
        let (_, lineno) = state.call_trace[state.call_trace.len() - 1];
        let src = state
            .current_source_file
            .as_ref()
            .filter(|s| !s.is_empty())
            .map_or("NULL".to_owned(), |s| {
                String::from_utf8_lossy(s.as_bytes()).into_owned()
            });
        let line = format!("{lineno} {src}\n");
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }
    let Some(expr_n) = parse_int_arg(args[0].as_bytes()) else {
        write_builtin_stderr(
            state,
            world,
            "caller",
            &format!(
                "{}: invalid number",
                String::from_utf8_lossy(args[0].as_bytes())
            ),
        );
        return Ok(ExitStatus(2));
    };
    if expr_n < 0 {
        return Ok(ExitStatus::FAILURE);
    }
    let idx = expr_n as usize;
    let funcnames: Vec<osh_core::Symbol> = state
        .scopes
        .frames
        .iter()
        .rev()
        .filter_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => Some(name),
            _ => None,
        })
        .collect();
    if idx + 1 >= funcnames.len() || idx >= state.call_trace.len() {
        return Ok(ExitStatus::FAILURE);
    }
    let lineno = state.call_trace[state.call_trace.len() - 1 - idx].1;
    let caller_sym = funcnames[idx + 1];
    let sub_name = state
        .interner
        .try_resolve(caller_sym)
        .map_or("main".to_owned(), |b| {
            String::from_utf8_lossy(b).into_owned()
        });
    let src_file = state
        .functions
        .get(caller_sym)
        .and_then(|e| e.source_file.as_ref())
        .or(state.current_source_file.as_ref())
        .filter(|s| !s.is_empty())
        .or_else(|| (!state.arg0.is_empty()).then_some(&state.arg0))
        .map_or("main".to_owned(), |s| {
            String::from_utf8_lossy(s.as_bytes()).into_owned()
        });
    let out = format!("{lineno} {sub_name} {src_file}\n");
    write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

#[derive(Default)]
struct CompgenSpec {
    builtins: bool,
    commands: bool,
    files: bool,
    dirs: bool,
    vars: bool,
    exports: bool,
    aliases: bool,
    functions: bool,
    keywords: bool,
    wordlist: Option<SmallBytes>,
    prefix: SmallBytes,
    suffix: SmallBytes,
    filter_pat: Option<SmallBytes>,
}

/// `compgen [-abcdefgjksuv] [-o opt] [-A action] [-W wordlist] [-P prefix] [-S suffix] [-X filter] [-- word]`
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
            b'k' => spec.keywords = true,
            b'v' => spec.vars = true,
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
                    b"export" => spec.exports = true,
                    b"file" => spec.files = true,
                    b"function" => spec.functions = true,
                    b"keyword" => spec.keywords = true,
                    b"variable" => spec.vars = true,
                    _ => {}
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
            b'o' | b'G' | b'F' | b'C' => {
                if let Err(st) = fp.take_arg_or_err(state, world, "compgen", c) {
                    return Ok(st);
                }
            }
            b'g' | b'j' | b's' | b'u' => {}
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
            .interner
            .lookup(b"IFS")
            .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
            .and_then(|slot| slot.value.as_ref())
            .map_or_else(|| SmallBytes::from(" \t\n"), |v| v.to_scalar_bytes(b' '));
        let ifs_b = ifs.as_bytes();
        for tok in wl.as_bytes().split(|b| ifs_b.contains(b)) {
            if !tok.is_empty() {
                candidates.push(SmallBytes::from_slice(tok));
            }
        }
    }
    if spec.builtins || spec.commands {
        for name in BuiltinRegistry::builtin_names_for_dialect(DialectId::Bash) {
            if !state.disabled_builtins.contains(name) {
                candidates.push(SmallBytes::from_slice(name));
            }
        }
    }
    if spec.keywords || spec.commands {
        for kw in BASH_KEYWORDS {
            candidates.push(SmallBytes::from(*kw));
        }
    }
    if spec.aliases || spec.commands {
        for &sym in state.aliases.normal.keys() {
            if let Some(n) = state.interner.try_resolve(sym) {
                candidates.push(SmallBytes::from_slice(n));
            }
        }
    }
    if spec.functions || spec.commands {
        for (&sym, _) in state.functions.iter() {
            if let Some(n) = state.interner.try_resolve(sym) {
                candidates.push(SmallBytes::from_slice(n));
            }
        }
    }
    if spec.vars || spec.exports {
        for frame in &state.scopes.frames {
            for cell in &frame.slots {
                if let ScopeCell::Slot(slot) = cell
                    && (!spec.exports || slot.flags.contains(VarFlags::EXPORT))
                    && let Some(n) = state.interner.try_resolve(slot.name)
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
        let compiled = compile_pattern_bytes(pat_b, PatternOpts::of(&state.syntax, false));
        (invert, compiled)
    });

    let mut out = Vec::new();
    let mut matched_any = false;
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
        out.extend_from_slice(spec.prefix.as_bytes());
        out.extend_from_slice(cand.as_bytes());
        out.extend_from_slice(spec.suffix.as_bytes());
        out.push(b'\n');
        matched_any = true;
    }
    if !out.is_empty() {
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
