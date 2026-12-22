//! Declarative metadata table and builders for lazy Zsh special parameters.

use osh_core::{ArrayBase, DialectId, NoMatchPolicy, Pid, SmallBytes, Symbol};
use osh_hir::SpecialParam;
use osh_state::{
    AutoloadSpec, ModuleState, OptId, ScopeKind, ShellState, Value, VarFlags, WidgetKind,
};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::expand::zsh_flags::{ParamVal, describe_param_type, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Value category of a lazy Zsh special parameter.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum LazyKind {
    Scalar,
    Integer,
    Array,
    Assoc,
}

impl LazyKind {
    pub(super) const fn type_label(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Integer => "integer",
            Self::Array => "array",
            Self::Assoc => "association",
        }
    }
}

/// Single declarative specification entry for a lazy Zsh special parameter.
#[derive(Copy, Clone)]
pub(super) struct LazySpec {
    pub(super) name: &'static [u8],
    pub(super) kind: LazyKind,
    pub(super) module_gated: bool,
}

macro_rules! lazy_specs {
    ($(($name:literal, $kind:ident, $gated:expr)),* $(,)?) => {
        &[$(LazySpec { name: $name, kind: LazyKind::$kind, module_gated: $gated }),*]
    };
}

/// Sorted declarative registry of all lazy Zsh special parameters.
#[rustfmt::skip]
const LAZY_SPECS: &[LazySpec] = lazy_specs![
    (b"0", Scalar, false), (b"CPUTYPE", Scalar, false), (b"EGID", Integer, false),
    (b"EPOCHREALTIME", Scalar, true), (b"EPOCHSECONDS", Integer, true), (b"EUID", Integer, false),
    (b"FPATH", Scalar, false), (b"GID", Integer, false), (b"HISTCMD", Integer, false),
    (b"HOST", Scalar, false),
    (b"IFS", Scalar, false), (b"LINENO", Integer, false), (b"MACHTYPE", Scalar, false),
    (b"OPTIND", Integer, false), (b"OSTYPE", Scalar, false), (b"PATH", Scalar, false),
    (b"PPID", Integer, false), (b"PWD", Scalar, false), (b"RANDOM", Integer, false),
    (b"SECONDS", Integer, false), (b"TTY", Scalar, false), (b"UID", Integer, false),
    (b"USERNAME", Scalar, false), (b"VENDOR", Scalar, false),
    (b"ZCURSES_COLORS", Integer, true), (b"ZCURSES_COLOR_PAIRS", Integer, true),
    (b"ZSH_ARGZERO", Scalar, false),
    (b"ZSH_EVAL_CONTEXT", Scalar, false), (b"ZSH_NAME", Scalar, false),
    (b"ZSH_PATCHLEVEL", Scalar, false), (b"ZSH_SUBSHELL", Integer, false),
    (b"ZSH_VERSION", Scalar, false), (b"aliases", Assoc, false), (b"argv", Array, false),
    (b"builtins", Assoc, false), (b"commands", Assoc, false), (b"dirstack", Array, false),
    (b"dis_aliases", Assoc, false), (b"dis_builtins", Assoc, false), (b"dis_functions", Assoc, false),
    (b"dis_galiases", Assoc, false), (b"dis_reswords", Array, false),
    (b"dis_saliases", Assoc, false), (b"epochtime", Array, true), (b"fpath", Array, false),
    (b"funcfiletrace", Array, false), (b"funcsourcetrace", Array, false),
    (b"funcstack", Array, false), (b"functions", Assoc, false),
    (b"functions_source", Assoc, false), (b"functrace", Array, false),
    (b"galiases", Assoc, false), (b"history", Assoc, false), (b"historywords", Array, false),
    (b"jobdirs", Assoc, false), (b"jobstates", Assoc, false),
    (b"jobtexts", Assoc, false), (b"langinfo", Assoc, true), (b"mapfile", Assoc, true), (b"modules", Assoc, false),
    (b"nameddirs", Assoc, false), (b"options", Assoc, false), (b"parameters", Assoc, false),
    (b"path", Array, false), (b"pipestatus", Array, false), (b"reswords", Array, false),
    (b"saliases", Assoc, false), (b"termcap", Assoc, true), (b"terminfo", Assoc, true),
    (b"usergroups", Assoc, false), (b"widgets", Assoc, false),
    (b"zcurses_attrs", Array, true), (b"zcurses_colors", Array, true),
    (b"zcurses_keycodes", Array, true), (b"zcurses_windows", Array, true),
    (b"zgdbm_tied", Array, true),
    (b"zsh_eval_context", Array, false),
    (b"zsh_scheduled_events", Array, true),
];

/// Binary-searches [`LAZY_SPECS`] for `name`.
#[inline]
pub(super) fn lookup_lazy_spec(name: &[u8]) -> Option<&'static LazySpec> {
    LAZY_SPECS
        .binary_search_by_key(&name, |s| s.name)
        .ok()
        .map(|i| &LAZY_SPECS[i])
}

/// Returns `true` when `name` is a lazy Zsh associative table.
#[inline]
pub(super) fn is_lazy_assoc_table(name: &[u8]) -> bool {
    lookup_lazy_spec(name).is_some_and(|s| s.kind == LazyKind::Assoc)
}

/// Standard Zsh 5.9.2 reserved words exposed via `$reswords`.
#[rustfmt::skip]
pub(super) const ZSH_RESWORDS: &[&str] = &[
    "!", "[[", "{", "}", "case", "coproc", "declare", "do", "done", "elif", "else", "end", "esac",
    "export", "fi", "float", "for", "foreach", "function", "if", "integer", "local", "nocorrect",
    "readonly", "repeat", "select", "then", "time", "typeset", "until", "while",
];

pub(super) fn sorted_assoc(pairs: impl IntoIterator<Item = (SmallBytes, SmallBytes)>) -> ParamVal {
    let mut vec: Vec<(SmallBytes, SmallBytes)> = pairs.into_iter().collect();
    vec.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(vec)
}

pub(super) fn build_modules_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .session
        .modules
        .iter()
        .map(|(k, st)| {
            let v = match st {
                ModuleState::Loaded => "loaded",
                ModuleState::Autoloaded => "autoloaded",
            };
            (k.clone(), SmallBytes::from(v))
        })
        .collect();
    if ctx.state.session.modules.features.is_main_loaded()
        && !pairs.iter().any(|(k, _)| k.as_bytes() == b"zsh/main")
    {
        pairs.push((SmallBytes::from("zsh/main"), SmallBytes::from("loaded")));
    }
    sorted_assoc(pairs)
}

pub(super) fn format_jobstate_value(
    jobs: &osh_state::JobTable,
    id: osh_core::JobId,
    entry: &osh_state::JobEntry,
) -> SmallBytes {
    let top = match entry.state {
        osh_state::JobState::Running => "running",
        osh_state::JobState::Stopped(_) => "suspended",
        osh_state::JobState::Done(_) => "done",
    };
    let cur = if jobs.current() == Some(id) {
        "+"
    } else if jobs.previous() == Some(id) {
        "-"
    } else {
        ""
    };
    let mut s = format!("{top}:{cur}");
    for &pid in &entry.pids {
        s.push(':');
        s.push_str(&pid.0.to_string());
        s.push('=');
        s.push_str(top);
    }
    SmallBytes::from(s)
}

pub(super) fn build_jobstates_assoc(jobs: &osh_state::JobTable) -> ParamVal {
    sorted_assoc(jobs.iter().map(|(&id, e)| {
        (
            SmallBytes::from(id.0.to_string()),
            format_jobstate_value(jobs, id, e),
        )
    }))
}

pub(super) fn build_jobtexts_assoc(jobs: &osh_state::JobTable) -> ParamVal {
    sorted_assoc(
        jobs.iter()
            .map(|(&id, e)| (SmallBytes::from(id.0.to_string()), e.command.clone())),
    )
}

pub(super) fn build_jobdirs_assoc(jobs: &osh_state::JobTable) -> ParamVal {
    sorted_assoc(
        jobs.iter()
            .map(|(&id, e)| (SmallBytes::from(id.0.to_string()), e.cwd.clone())),
    )
}

pub(super) fn lookup_job_assoc_entry(
    jobs: &osh_state::JobTable,
    table: &[u8],
    k: &[u8],
) -> ParamVal {
    let Ok(s) = std::str::from_utf8(k) else {
        return ParamVal::Unset;
    };
    let Ok(n) = s.parse::<u32>() else {
        return ParamVal::Unset;
    };
    let id = osh_core::JobId(n);
    let Some(entry) = jobs.get(id) else {
        return ParamVal::Unset;
    };
    let val = match table {
        b"jobstates" => format_jobstate_value(jobs, id, entry),
        b"jobtexts" => entry.command.clone(),
        b"jobdirs" => entry.cwd.clone(),
        _ => return ParamVal::Unset,
    };
    ParamVal::Scalar(val)
}

pub(super) fn format_widget_kind(kind: &WidgetKind) -> SmallBytes {
    match kind {
        WidgetKind::Builtin(_) => SmallBytes::from("builtin"),
        WidgetKind::User(func) => SmallBytes::from([b"user:", func.as_bytes()].concat()),
        WidgetKind::Completion { name, builtin } => {
            SmallBytes::from([b"completion:", builtin.as_bytes(), b":", name.as_bytes()].concat())
        }
    }
}

pub(super) fn build_functions_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    source_only: bool,
) -> Result<ParamVal, crate::error::VmError> {
    let core = &mut ctx.state.core;
    let interner = std::sync::Arc::make_mut(&mut core.interner);
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = Vec::with_capacity(core.functions.len());
    for (&k, entry) in core.functions.iter() {
        let Some(kname) = interner.try_resolve(k) else {
            continue;
        };
        let kname_sb = SmallBytes::from_slice(kname);
        let val = if source_only {
            entry.source_file.clone().unwrap_or_default()
        } else {
            let hir = entry.try_hir_with_interner(interner).map_err(|e| {
                crate::error::VmError::Runtime(format!("corrupt lazy function bytecode: {e}"))
            })?;
            SmallBytes::from(osh_hir::zsh_text::format_zsh_func_body(
                hir, entry.root, interner, b"\t",
            ))
        };
        pairs.push((kname_sb, val));
    }
    for (&k, spec) in ctx.state.session.autoloads.iter() {
        if !core.functions.contains(k)
            && let Some(kname) = interner.try_resolve(k)
        {
            let val = if source_only {
                spec.explicit_path.clone().unwrap_or_default()
            } else {
                format_autoload_body(spec)
            };
            pairs.push((SmallBytes::from_slice(kname), val));
        }
    }
    Ok(sorted_assoc(pairs))
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum TraceMode {
    Call,
    File,
    Source,
}

pub(super) fn build_funcstack<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    ParamVal::Array(
        ctx.state
            .core
            .scopes
            .frames
            .iter()
            .rev()
            .filter_map(|frame| match frame.kind {
                ScopeKind::Function { name, .. } => ctx
                    .state
                    .core
                    .interner
                    .try_resolve(name)
                    .map(SmallBytes::from_slice),
                _ => None,
            })
            .collect(),
    )
}

pub(super) fn build_functrace<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    mode: TraceMode,
) -> ParamVal {
    let fmt_line = |prefix: &[u8], line: u32| {
        let mut buf = Vec::with_capacity(prefix.len() + 12);
        buf.extend_from_slice(prefix);
        buf.push(b':');
        buf.extend_from_slice(line.to_string().as_bytes());
        SmallBytes::from(buf)
    };
    if mode == TraceMode::Call && !ctx.state.core.call_trace.is_empty() {
        return ParamVal::Array(
            ctx.state
                .core
                .call_trace
                .iter()
                .rev()
                .map(|site| fmt_line(site.caller.as_bytes(), site.line))
                .collect(),
        );
    }
    let fallback_file = ctx
        .state
        .core
        .current_source_file
        .clone()
        .or_else(|| (!ctx.state.core.arg0.is_empty()).then(|| ctx.state.core.arg0.clone()))
        .unwrap_or_else(|| SmallBytes::from("osh"));

    if mode == TraceMode::File && !ctx.state.core.call_trace.is_empty() {
        let mut out = Vec::with_capacity(ctx.state.core.call_trace.len());
        let mut prev_resolved: Option<(SmallBytes, u32)> = None;
        for site in &ctx.state.core.call_trace {
            let (label, call_line) = (&site.caller, site.line);
            let (file, abs_line) = if label.as_bytes() == b"(eval)" {
                if let Some((ref outer_file, outer_line)) = prev_resolved {
                    (
                        outer_file.clone(),
                        outer_line.saturating_add(call_line.saturating_sub(1)),
                    )
                } else {
                    (fallback_file.clone(), call_line)
                }
            } else if let Some(sym) = ctx.state.core.interner.lookup(label.as_bytes())
                && let Some(entry) = ctx.state.core.functions.get(sym)
            {
                let file = entry
                    .source_file
                    .clone()
                    .unwrap_or_else(|| fallback_file.clone());
                (file, entry.source_line.saturating_add(call_line))
            } else {
                (label.clone(), call_line)
            };
            prev_resolved = Some((file.clone(), abs_line));
            out.push(fmt_line(file.as_bytes(), abs_line));
        }
        out.reverse();
        return ParamVal::Array(out);
    }

    let mut entries: Vec<SmallBytes> = ctx
        .state
        .core
        .scopes
        .frames
        .iter()
        .rev()
        .filter_map(|frame| match frame.kind {
            ScopeKind::Function { name, .. } => {
                let fn_name = ctx.state.core.interner.try_resolve(name)?;
                let entry = ctx.state.core.functions.get(name);
                let line = match mode {
                    TraceMode::Source => entry.map_or(0, |e| e.source_line),
                    TraceMode::Call | TraceMode::File => {
                        if ctx.state.core.current_lineno > 0 {
                            ctx.state.core.current_lineno
                        } else {
                            entry.map_or(0, |e| e.source_line)
                        }
                    }
                };
                let prefix = match mode {
                    TraceMode::Call => fn_name,
                    TraceMode::File | TraceMode::Source => entry
                        .and_then(|e| e.source_file.as_ref())
                        .map_or(fallback_file.as_bytes(), SmallBytes::as_bytes),
                };
                Some(fmt_line(prefix, line))
            }
            _ => None,
        })
        .collect();
    if mode == TraceMode::Source
        && ctx.state.core.eval_context.last().map(SmallBytes::as_bytes) == Some(b"file")
        && let Some(ref sf) = ctx.state.core.current_source_file
    {
        entries.insert(0, fmt_line(sf.as_bytes(), 0));
    }
    ParamVal::Array(entries)
}

pub(super) fn build_parameters_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let visible = ctx.state.core.scopes.visible_slots();
    sorted_assoc(visible.into_values().flatten().filter_map(|slot| {
        let val = slot.value.as_ref()?;
        let name = ctx.state.core.interner.try_resolve(slot.name)?;
        Some((
            SmallBytes::from_slice(name),
            describe_slot_param_type(ctx.state, name, val, slot.flags, slot.tied_peer.is_some()),
        ))
    }))
}

pub(super) fn describe_slot_param_type(
    state: &ShellState,
    name: &[u8],
    val: &Value,
    flags: VarFlags,
    tied: bool,
) -> SmallBytes {
    let mut mflags = flags;
    let mut is_tied = tied;
    if !mflags.contains(VarFlags::LOCAL)
        && let Some((_, sf, st)) = lazy_special_type_meta(state, name)
    {
        mflags |= sf & VarFlags::SPECIAL;
        is_tied |= st;
    }
    describe_param_type(val, mflags, is_tied)
}

pub(super) fn build_alias_assoc(
    interner: &osh_core::Interner,
    map: &FxHashMap<Symbol, SmallBytes>,
) -> ParamVal {
    sorted_assoc(
        map.iter().filter_map(|(&k, v)| {
            Some((SmallBytes::from_slice(interner.try_resolve(k)?), v.clone()))
        }),
    )
}

pub(super) fn build_colon_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    scalar_name: &[u8],
) -> Option<Vec<SmallBytes>> {
    let raw = lookup_scope_scalar_sep(ctx, scalar_name, b':')?;
    Some(
        raw.as_bytes()
            .split(|&b| b == b':')
            .filter(|s| !s.is_empty())
            .map(SmallBytes::from_slice)
            .collect(),
    )
}

pub(super) fn build_fpath_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> ParamVal {
    if let Some(elems) = build_colon_array(ctx, b"FPATH") {
        return ParamVal::Array(elems);
    }
    if ctx.state.core.fpath.is_empty() {
        ctx.state.init_default_fpath();
    }
    ParamVal::Array(ctx.state.core.fpath.clone())
}

pub(super) fn build_fpath_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> ParamVal {
    if let Some(val) = lookup_scope_scalar_sep(ctx, b"fpath", b':') {
        return ParamVal::Scalar(val);
    }
    if ctx.state.core.fpath.is_empty() {
        ctx.state.init_default_fpath();
    }
    ParamVal::Scalar(join_with_bytes(&ctx.state.core.fpath, b":"))
}

pub(super) fn lookup_scope_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    name: &[u8],
) -> Option<SmallBytes> {
    lookup_scope_scalar_sep(ctx, name, b' ')
}

pub(super) fn lookup_scope_scalar_sep<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    name: &[u8],
    sep: u8,
) -> Option<SmallBytes> {
    let sym = ctx.state.core.interner.lookup(name)?;
    let slot = ctx.state.core.scopes.get(sym)?;
    slot.value.as_ref().map(|v| v.to_scalar_bytes(sep))
}

pub(super) fn default_vendor() -> &'static str {
    if cfg!(target_os = "macos") {
        "apple"
    } else {
        "pc"
    }
}

/// O(1) zero-allocation bounds check for indexed array existence (`${+arr[idx]}`).
pub(super) fn check_indexed_exists(len: usize, key: &[u8], base: ArrayBase) -> bool {
    let Ok(idx) = std::str::from_utf8(key)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(())
    else {
        return false;
    };
    if len == 0 {
        return false;
    }
    if idx < 0 {
        usize::try_from(idx.unsigned_abs()).is_ok_and(|d| d <= len)
    } else {
        let pos = match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok(),
            ArrayBase::OneBased => (idx > 0).then(|| usize::try_from(idx - 1).ok()).flatten(),
        };
        pos.is_some_and(|p| p < len)
    }
}

/// `$$`: the process that the shell was started as, also in a subshell.
pub(super) fn shell_pid<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> Pid {
    ctx.state.core.shell_pid.unwrap_or_else(|| ctx.world.pid())
}

/// The value of `$-`: the letters of the options that are on.
pub(super) fn format_shell_flags(state: &ShellState) -> SmallBytes {
    if state.core.options.dialect == DialectId::Posix
        || state.core.options.emulation == osh_state::EmulationMode::Sh
    {
        let opts = &state.core.options;
        let table: [(char, bool); 11] = [
            ('C', !opts.get(OptId::Clobber)),
            ('a', opts.get(OptId::AllExport)),
            ('e', opts.get(OptId::ErrExit)),
            ('f', !opts.get(OptId::Glob)),
            ('i', state.core.interactive),
            ('m', opts.get(OptId::Monitor)),
            ('n', opts.no_exec()),
            (
                's',
                state.core.command_source == osh_state::CommandSource::Stdin,
            ),
            ('u', opts.nounset()),
            ('v', opts.get(OptId::Verbose)),
            ('x', opts.get(OptId::Xtrace)),
        ];
        let mut flags = String::with_capacity(11);
        for (ch, on) in table {
            if on {
                flags.push(ch);
            }
        }
        return SmallBytes::from(flags);
    }
    if state.core.options.dialect != DialectId::Zsh {
        return state.bash_flag_letters();
    }
    let table: [(char, bool); 15] = [
        ('5', state.core.options.get(OptId::Notify)),
        ('6', state.core.options.get(OptId::BgNice)),
        ('9', state.core.options.get(OptId::GlobalRcs)),
        ('C', !state.core.options.get(OptId::Clobber)),
        ('F', !state.core.options.get(OptId::Glob)),
        (
            'G',
            state.core.options.glob_nomatch() == NoMatchPolicy::NullGlob,
        ),
        ('a', state.core.options.get(OptId::AllExport)),
        ('e', state.core.options.get(OptId::ErrExit)),
        ('f', !state.core.options.get(OptId::Rcs)),
        ('i', state.core.interactive),
        ('m', state.core.options.get(OptId::Monitor)),
        ('u', state.core.options.nounset()),
        ('v', state.core.options.get(OptId::Verbose)),
        ('x', state.core.options.get(OptId::Xtrace)),
        ('y', state.core.options.word_split_default()),
    ];
    let mut flags = String::with_capacity(12);
    for (ch, on) in table {
        if on {
            flags.push(ch);
        }
    }
    SmallBytes::from(flags)
}

/// Returns type metadata `(sample_value, flags, is_tied)` for lazy/special Zsh parameters.
pub(super) fn lazy_special_type_meta(
    state: &ShellState,
    name: &[u8],
) -> Option<(Value, VarFlags, bool)> {
    const RO_HIDE_SPECIAL: VarFlags = VarFlags::READONLY
        .union(VarFlags::HIDE_SPECIAL)
        .union(VarFlags::HIDE)
        .union(VarFlags::SPECIAL);
    match name {
        b"path" | b"manpath" | b"fpath" | b"cdpath" | b"mailpath" | b"module_path" => {
            Some((Value::DenseArray(Vec::new()), VarFlags::SPECIAL, true))
        }
        b"PATH" | b"MANPATH" | b"FPATH" | b"CDPATH" | b"MAILPATH" | b"MODULE_PATH" => Some((
            Value::Scalar(SmallBytes::empty()),
            VarFlags::EXPORT | VarFlags::SPECIAL,
            true,
        )),
        b"zsh_eval_context" => Some((
            Value::DenseArray(Vec::new()),
            VarFlags::READONLY | VarFlags::SPECIAL,
            true,
        )),
        b"ZSH_EVAL_CONTEXT" => Some((
            Value::Scalar(SmallBytes::empty()),
            VarFlags::READONLY | VarFlags::SPECIAL,
            true,
        )),
        b"EPOCHSECONDS" if state.session.modules.is_param_feature_enabled(name) => {
            Some((Value::Integer(0), RO_HIDE_SPECIAL, false))
        }
        b"EPOCHREALTIME" if state.session.modules.is_param_feature_enabled(name) => {
            Some((Value::Scalar(SmallBytes::empty()), RO_HIDE_SPECIAL, false))
        }
        b"epochtime" if state.session.modules.is_param_feature_enabled(name) => {
            Some((Value::DenseArray(Vec::new()), RO_HIDE_SPECIAL, false))
        }
        _ => None,
    }
}

/// Returns `true` if `sym` is shadowed in a local (non-global) scope frame.
pub(super) fn is_locally_shadowed(state: &ShellState, sym: Symbol) -> bool {
    state
        .core
        .scopes
        .frames
        .iter()
        .skip(1)
        .rev()
        .any(|f| f.find_slot(sym).is_some())
}

pub(super) fn format_autoload_body(spec: &AutoloadSpec) -> SmallBytes {
    SmallBytes::from(if spec.unaliased {
        "builtin autoload -XU"
    } else {
        "builtin autoload -X"
    })
}

pub(super) fn resolve_single_parameter_type<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
) -> ParamVal {
    if let Some(sym) = ctx.state.core.interner.lookup(name)
        && let Some(slot) = ctx.state.core.scopes.get(sym)
        && let Some(ref val) = slot.value
    {
        return ParamVal::Scalar(describe_slot_param_type(
            ctx.state,
            name,
            val,
            slot.flags,
            slot.tied_peer.is_some(),
        ));
    }
    let Some(spec) = lookup_lazy_spec(name) else {
        return ParamVal::Unset;
    };
    if name == b"PATH" && lookup_scope_scalar(ctx, b"path").is_none() {
        return ParamVal::Unset;
    }
    if (spec.kind == LazyKind::Assoc || spec.module_gated)
        && !ctx.state.session.modules.is_param_feature_enabled(name)
    {
        return ParamVal::Unset;
    }
    ParamVal::Scalar(SmallBytes::from(spec.kind.type_label()))
}

pub(super) fn resolve_arg0<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> SmallBytes {
    if !ctx.state.core.arg0.is_empty() || ctx.state.core.arg0_explicit {
        ctx.state.core.arg0.clone()
    } else {
        SmallBytes::from("osh")
    }
}

pub(super) fn resolve_special<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sp: SpecialParam,
) -> ParamVal {
    match sp {
        SpecialParam::AllAt | SpecialParam::AllStar => {
            ParamVal::Array(ctx.state.core.scopes.positional_params().to_vec())
        }
        SpecialParam::ArgCount => ParamVal::Scalar(SmallBytes::from(
            ctx.state.core.scopes.positional_params().len().to_string(),
        )),
        SpecialParam::Status => ParamVal::Scalar(SmallBytes::from(
            ctx.state.core.last_status.code().to_string(),
        )),
        SpecialParam::Pid => ParamVal::Scalar(SmallBytes::from(shell_pid(ctx).0.to_string())),
        SpecialParam::LastBgPid => match ctx.state.core.last_bg_pid {
            Some(pid) => ParamVal::Scalar(SmallBytes::from(pid.0.to_string())),
            None if ctx.state.core.options.dialect != DialectId::Zsh
                || ctx.state.core.options.emulation == osh_state::EmulationMode::Sh =>
            {
                ParamVal::Unset
            }
            None => ParamVal::Scalar(SmallBytes::empty()),
        },
        SpecialParam::Flags => ParamVal::Scalar(format_shell_flags(ctx.state)),
        SpecialParam::Arg0 => ParamVal::Scalar(resolve_arg0(ctx)),
        SpecialParam::LastArg => {
            ParamVal::Scalar(lookup_scope_scalar(ctx, b"_").unwrap_or_default())
        }
    }
}
