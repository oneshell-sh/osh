//! Zsh `emulate` builtin (`emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`).

use std::sync::Arc;

use osh_core::{
    ArrayBase, DialectId, ExitStatus, Fd, SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions,
};
use osh_state::{EmulationMode, ShellState, StickyEmulation, ZshOption};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum EmulMode {
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulMode {
    const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Zsh => b"zsh",
            Self::Sh => b"sh",
            Self::Ksh => b"ksh",
            Self::Csh => b"csh",
        }
    }

    const fn dialect(self) -> DialectId {
        match self {
            Self::Zsh | Self::Csh => DialectId::Zsh,
            Self::Sh | Self::Ksh => DialectId::Posix,
        }
    }

    const fn to_state_mode(self) -> EmulationMode {
        match self {
            Self::Zsh => EmulationMode::Zsh,
            Self::Sh => EmulationMode::Sh,
            Self::Ksh => EmulationMode::Ksh,
            Self::Csh => EmulationMode::Csh,
        }
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        match raw {
            b"zsh" => Some(Self::Zsh),
            b"sh" => Some(Self::Sh),
            b"ksh" => Some(Self::Ksh),
            b"csh" => Some(Self::Csh),
            _ => None,
        }
    }
}

fn current_emulation_mode(state: &ShellState) -> EmulMode {
    if state.get_zsh_option("cshjunkiequotes") == Some(true) {
        return EmulMode::Csh;
    }
    if state.policy.dialect == DialectId::Posix
        || (state.policy.word_split_default
            && state.get_zsh_option("shoptionletters") == Some(true))
    {
        if state.syntax.ksh_glob {
            return EmulMode::Ksh;
        }
        return EmulMode::Sh;
    }
    EmulMode::Zsh
}

/// `emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`
pub(crate) fn builtin_emulate<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let mut line = current_emulation_mode(state).as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut local_mode = false;
    let mut reset_all = false;
    let mut mode: Option<&[u8]> = None;
    let mut eval_code: Option<SmallBytes> = None;
    let mut extra_opts: Vec<(SmallBytes, bool)> = Vec::new();
    let mut fp = FlagParser::new(args).with_plus();
    loop {
        if mode.is_none()
            && let Some(m) =
                fp.take_raw_if(|b| b != b"--" && (b.len() < 2 || !matches!(b[0], b'-' | b'+')))
        {
            mode = Some(m);
            continue;
        }
        let Some((is_plus, c)) = fp.next_flag() else {
            if mode.is_none()
                && let Some(first) = fp.rest().first()
            {
                mode = Some(first.as_bytes());
            }
            break;
        };
        let enable = !is_plus;
        match c {
            b'L' => local_mode = true,
            b'R' => reset_all = true,
            b'o' => match fp.take_arg_or_err(state, world, "emulate", b'o') {
                Ok(v) => extra_opts.push((SmallBytes::from_slice(v), enable)),
                Err(st) => return Ok(st),
            },
            b'c' => match fp.take_arg_or_err(state, world, "emulate", b'c') {
                Ok(v) => eval_code = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            _ => {}
        }
    }

    let parsed_mode = match mode {
        Some(raw) => match EmulMode::parse(raw) {
            Some(m) => Some(m),
            None => {
                write_builtin_stderr(
                    state,
                    world,
                    "emulate",
                    &format!("unknown emulation mode: {}", String::from_utf8_lossy(raw)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        },
        None => None,
    };

    for (opt, _) in &extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        if ShellState::resolve_option(&name).is_none() {
            write_builtin_stderr(state, world, "emulate", &format!("no such option: {name}"));
            return Ok(ExitStatus::FAILURE);
        }
    }

    if let Some(code) = eval_code {
        let target = parsed_mode.unwrap_or_else(|| current_emulation_mode(state));
        let host_dialect = state.policy.dialect;
        let sticky = build_sticky_profile(target, host_dialect, reset_all, &extra_opts);
        let before_ids: FxHashMap<Symbol, u64> = state
            .functions
            .iter()
            .map(|(&sym, entry)| (sym, entry.id))
            .collect();
        let saved_policy = Arc::clone(&state.policy);
        let saved_syntax = state.syntax;
        let saved_extra = Arc::clone(&state.extra_options);
        let saved_hot_opts = state.hot_opts;
        let saved_prompt_subst = state.prompt_subst;
        let saved_no_exec = state.no_exec;
        let saved_sticky = state.active_sticky.replace(Box::new(sticky.clone()));
        apply_emulation(state, target, false, reset_all, &extra_opts);
        let res = host.eval_bytes(state, world, host_dialect, code.as_bytes());
        state.active_sticky = saved_sticky;
        state.policy = saved_policy;
        state.syntax = saved_syntax;
        state.extra_options = saved_extra;
        state.hot_opts = saved_hot_opts;
        state.scopes.allexport = state.hot_opt(osh_state::HotOptions::ALL_EXPORT);
        state.prompt_subst = saved_prompt_subst;
        state.no_exec = saved_no_exec;

        // Attach the sticky emulation profile to every function newly defined or redefined
        // during `emulate <mode> -c`.
        let defined_syms: Vec<Symbol> = state
            .functions
            .iter()
            .filter_map(|(&sym, entry)| {
                let prev = before_ids.get(&sym).copied();
                (prev != Some(entry.id) && entry.sticky_emulation.is_none()).then_some(sym)
            })
            .collect();
        for sym in defined_syms {
            let _ = state
                .functions_mut()
                .set_sticky_emulation(sym, Some(sticky.clone()));
        }
        return res;
    }

    match parsed_mode {
        Some(target) => apply_emulation(state, target, local_mode, reset_all, &extra_opts),
        None => {
            if reset_all {
                let target = current_emulation_mode(state);
                apply_emulation(state, target, local_mode, true, &extra_opts);
            } else {
                if local_mode {
                    let policy = state.policy_mut();
                    policy.local_options = true;
                    policy.local_traps = true;
                    let _ = state.set_zsh_option("localpatterns", true);
                }
                for (opt, on) in &extra_opts {
                    let name = String::from_utf8_lossy(opt.as_bytes());
                    let _ = state.set_zsh_option(&name, *on);
                }
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn apply_emulation(
    state: &mut ShellState,
    mode: EmulMode,
    local_mode: bool,
    reset_all: bool,
    extra_opts: &[(SmallBytes, bool)],
) {
    let host_dialect = state.policy.dialect;
    let profile_dialect = mode.dialect();
    let mut policy = SemanticsPolicy::for_dialect(profile_dialect);
    policy.dialect = host_dialect;
    if mode == EmulMode::Ksh {
        policy.array_base = ArrayBase::ZeroBased;
    }
    if mode == EmulMode::Csh {
        policy.glob_on_expansion = true;
        policy.multios = false;
    }
    if local_mode {
        policy.local_options = true;
        policy.local_traps = true;
    }
    let mut syntax = SyntaxOptions::for_dialect(profile_dialect, state.interactive);
    syntax.dialect = host_dialect;
    if mode == EmulMode::Ksh {
        syntax.ksh_glob = true;
        syntax.ignore_braces = false;
    }
    state.policy = Arc::new(policy);
    state.syntax = syntax;
    if reset_all {
        state.reset_extra_options();
    } else {
        state.sync_hot_options();
    }
    match mode {
        EmulMode::Sh | EmulMode::Ksh => {
            let _ = state.set_zsh_option("ksharrays", true);
            let _ = state.set_zsh_option("shfileexpansion", true);
            let _ = state.set_zsh_option("bsdecho", mode == EmulMode::Sh);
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
            if reset_all {
                let _ = state.set_zsh_option("banghist", false);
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
        EmulMode::Csh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
                "shfileexpansion",
                "bsdecho",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
            let _ = state.set_zsh_option("cshjunkiequotes", true);
            let _ = state.set_zsh_option("cshjunkieloops", true);
            let _ = state.set_zsh_option("cshnullglob", true);
        }
        EmulMode::Zsh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
                "shfileexpansion",
                "bsdecho",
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
    if local_mode {
        let _ = state.set_zsh_option("localpatterns", true);
    }
    for (opt, on) in extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        let _ = state.set_zsh_option(&name, *on);
    }
}

fn build_sticky_profile(
    target: EmulMode,
    host_dialect: DialectId,
    reset_all: bool,
    extra_opts: &[(SmallBytes, bool)],
) -> StickyEmulation {
    let mut map: FxHashMap<&'static str, bool> = FxHashMap::default();
    match target {
        EmulMode::Sh | EmulMode::Ksh => {
            for (k, v) in [
                ("shwordsplit", true),
                ("globsubst", true),
                ("nomatch", false),
                ("multios", false),
                ("shnullcmd", true),
                ("shfileexpansion", true),
                ("ksharrays", true),
                ("shortloops", false),
                ("ignorebraces", target == EmulMode::Sh),
                ("bsdecho", target == EmulMode::Sh),
                ("kshglob", target == EmulMode::Ksh),
            ] {
                map.insert(k, v);
            }
            if reset_all {
                map.insert("banghist", false);
            }
        }
        EmulMode::Csh => {
            for (k, v) in [
                ("globsubst", true),
                ("multios", false),
                ("shfileexpansion", false),
                ("bsdecho", false),
            ] {
                map.insert(k, v);
            }
        }
        EmulMode::Zsh => {
            map.insert("shfileexpansion", false);
            map.insert("bsdecho", false);
        }
    }
    for (opt, on) in extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        if let Some(resolved) = ShellState::resolve_option(&name) {
            let canon = canonical_zsh_option_name(resolved.option);
            let effective = if resolved.negated { !*on } else { *on };
            map.insert(canon, effective);
        }
    }
    let mut option_overrides: Vec<(SmallBytes, bool)> = map
        .into_iter()
        .map(|(k, v)| (SmallBytes::from(k), v))
        .collect();
    option_overrides.sort_by(|a, b| a.0.cmp(&b.0));
    StickyEmulation {
        mode: target.to_state_mode(),
        dialect: host_dialect,
        reset_all,
        option_overrides,
    }
}

const fn canonical_zsh_option_name(opt: ZshOption) -> &'static str {
    match opt {
        ZshOption::ShWordSplit => "shwordsplit",
        ZshOption::GlobSubst => "globsubst",
        ZshOption::NoMatch => "nomatch",
        ZshOption::NullGlob => "nullglob",
        ZshOption::GlobDots => "globdots",
        ZshOption::GlobStar => "globstarshort",
        ZshOption::CaseGlob => "caseglob",
        ZshOption::KshArrays => "ksharrays",
        ZshOption::KshGlob => "kshglob",
        ZshOption::LocalOptions => "localoptions",
        ZshOption::LocalTraps => "localtraps",
        ZshOption::Multios => "multios",
        ZshOption::ExtendedGlob => "extendedglob",
        ZshOption::RcQuotes => "rcquotes",
        ZshOption::ShortLoops => "shortloops",
        ZshOption::InteractiveComments => "interactivecomments",
        ZshOption::IgnoreBraces => "ignorebraces",
        ZshOption::ErrExit => "errexit",
        ZshOption::Unset => "unset",
        ZshOption::PipeFail => "pipefail",
        ZshOption::Clobber => "clobber",
        ZshOption::RcExpandParam => "rcexpandparam",
        ZshOption::PromptSubst => "promptsubst",
        ZshOption::ShNullCmd => "shnullcmd",
        ZshOption::Aliases => "aliases",
        ZshOption::ShGlob => "shglob",
        ZshOption::PosixAliases => "posixaliases",
        ZshOption::PosixIdentifiers => "posixidentifiers",
        ZshOption::PosixStrings => "posixstrings",
        ZshOption::AliasFuncDef => "aliasfuncdef",
        ZshOption::IgnoreCloseBraces => "ignoreclosebraces",
        ZshOption::CshJunkieLoops => "cshjunkieloops",
        ZshOption::CshJunkieQuotes => "cshjunkiequotes",
        ZshOption::ShortRepeat => "shortrepeat",
        ZshOption::KshTypeset => "kshtypeset",
        ZshOption::Exec => "exec",
        ZshOption::Extended(s) => s,
    }
}
