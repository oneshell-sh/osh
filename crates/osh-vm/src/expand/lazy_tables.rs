//! Virtual Zsh associative and array special parameter builders (`$modules`, `$widgets`,
//! `$options`, `$functions_source`, `$funcstack`, `$parameters`, `$galiases`, `$saliases`,
//! `$reswords`, `$nameddirs`, `$dirstack`, `$path`/`$PATH`, `$fpath`/`$FPATH`).

use osh_core::{SmallBytes, Symbol};
use osh_state::{ModuleState, ScopeCell, ScopeKind, Value, VarFlags, VarSlot, WidgetKind};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::expand::zsh_flags::{ParamVal, describe_param_type, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Standard Zsh 5.9.2 reserved words exposed via `$reswords`.
pub(super) const ZSH_RESWORDS: &[&str] = &[
    "!",
    "[[",
    "{",
    "}",
    "case",
    "coproc",
    "declare",
    "do",
    "done",
    "elif",
    "else",
    "end",
    "esac",
    "export",
    "fi",
    "float",
    "for",
    "foreach",
    "function",
    "if",
    "integer",
    "local",
    "nocorrect",
    "readonly",
    "repeat",
    "select",
    "then",
    "time",
    "typeset",
    "until",
    "while",
];

pub(super) fn build_modules_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .modules
        .iter()
        .map(|(k, st)| {
            let v = match st {
                ModuleState::Loaded => SmallBytes::from("loaded"),
                ModuleState::Autoloaded => SmallBytes::from("autoloaded"),
            };
            (k.clone(), v)
        })
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn format_widget_kind(kind: &WidgetKind) -> SmallBytes {
    match kind {
        WidgetKind::Builtin(_) => SmallBytes::from("builtin"),
        WidgetKind::User(func) => {
            let mut buf = Vec::with_capacity(5 + func.len());
            buf.extend_from_slice(b"user:");
            buf.extend_from_slice(func.as_bytes());
            SmallBytes::from(buf)
        }
        WidgetKind::Completion { name, builtin } => {
            let mut buf = Vec::with_capacity(12 + builtin.len() + name.len());
            buf.extend_from_slice(b"completion:");
            buf.extend_from_slice(builtin.as_bytes());
            buf.push(b':');
            buf.extend_from_slice(name.as_bytes());
            SmallBytes::from(buf)
        }
    }
}

pub(super) fn build_widgets_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .widgets
        .iter()
        .map(|(k, kind)| (k.clone(), format_widget_kind(kind)))
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_options_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let pairs = ctx
        .state
        .list_zsh_options()
        .into_iter()
        .map(|(name, on)| (name, SmallBytes::from(if on { "on" } else { "off" })))
        .collect();
    ParamVal::Assoc(pairs)
}

pub(super) fn build_functions_source_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .functions
        .iter()
        .filter_map(|(&k, entry)| {
            let kname = ctx.state.interner.try_resolve(k)?;
            let src = entry.source_file.clone().unwrap_or_default();
            Some((SmallBytes::from_slice(kname), src))
        })
        .collect();
    for (&k, _) in ctx.state.autoloads.iter() {
        if ctx.state.functions.contains(k) {
            continue;
        }
        if let Some(kname) = ctx.state.interner.try_resolve(k) {
            pairs.push((SmallBytes::from_slice(kname), SmallBytes::empty()));
        }
    }
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_funcstack<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let items: Vec<SmallBytes> = ctx
        .state
        .scopes
        .frames
        .iter()
        .rev()
        .filter_map(|frame| match frame.kind {
            ScopeKind::Function { name, .. } => ctx
                .state
                .interner
                .try_resolve(name)
                .map(SmallBytes::from_slice),
            _ => None,
        })
        .collect();
    ParamVal::Array(items)
}

pub(super) fn build_functrace<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    mode: TraceMode,
) -> ParamVal {
    let fallback_file = ctx
        .state
        .current_source_file
        .clone()
        .or_else(|| (!ctx.state.arg0.is_empty()).then(|| ctx.state.arg0.clone()))
        .unwrap_or_else(|| SmallBytes::from("osh"));

    let items: Vec<SmallBytes> = ctx
        .state
        .scopes
        .frames
        .iter()
        .rev()
        .filter_map(|frame| match frame.kind {
            ScopeKind::Function { name, .. } => {
                let fn_name = ctx.state.interner.try_resolve(name)?;
                let entry = ctx.state.functions.get(name);
                let line = match mode {
                    TraceMode::Source => entry.map_or(0, |e| e.source_line),
                    TraceMode::Call | TraceMode::File => {
                        let cur = ctx.state.current_lineno;
                        if cur > 0 {
                            cur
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
                let line_str = line.to_string();
                let mut buf = Vec::with_capacity(prefix.len() + 1 + line_str.len());
                buf.extend_from_slice(prefix);
                buf.push(b':');
                buf.extend_from_slice(line_str.as_bytes());
                Some(SmallBytes::from(buf))
            }
            _ => None,
        })
        .collect();
    ParamVal::Array(items)
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum TraceMode {
    Call,
    File,
    Source,
}

pub(super) fn build_parameters_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let active_local = ctx.state.scopes.active_local_frame_idx();
    let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
    for (frame_idx, frame) in ctx.state.scopes.frames.iter().enumerate() {
        if let Some(ref index) = frame.index {
            for (&sym, &slot_idx) in index {
                match &frame.slots[slot_idx as usize] {
                    ScopeCell::Slot(slot)
                        if frame_idx == active_local || !slot.flags.contains(VarFlags::PRIVATE) =>
                    {
                        visible.insert(sym, Some(slot));
                    }
                    ScopeCell::Slot(_) => {}
                    ScopeCell::UnsetShadow => {
                        visible.insert(sym, None);
                    }
                    ScopeCell::Nameref { .. } => {}
                }
            }
        } else {
            for cell in &frame.slots {
                if let ScopeCell::Slot(slot) = cell
                    && (frame_idx == active_local || !slot.flags.contains(VarFlags::PRIVATE))
                {
                    visible.insert(slot.name, Some(slot));
                }
            }
        }
    }

    let mut pairs: Vec<(SmallBytes, SmallBytes)> = visible
        .into_values()
        .flatten()
        .filter_map(|slot| {
            let val = slot.value.as_ref()?;
            let name = ctx.state.interner.try_resolve(slot.name)?;
            let ty = describe_param_type(Some((val, slot.flags)));
            Some((SmallBytes::from_slice(name), ty))
        })
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_alias_assoc(
    interner: &osh_core::Interner,
    map: &FxHashMap<Symbol, SmallBytes>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = map
        .iter()
        .filter_map(|(&k, v)| {
            let kname = interner.try_resolve(k)?;
            Some((SmallBytes::from_slice(kname), v.clone()))
        })
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_reswords_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let items: Vec<SmallBytes> = ZSH_RESWORDS
        .iter()
        .filter(|&&rw| !ctx.state.disabled_reswords.contains(rw.as_bytes()))
        .map(|&rw| SmallBytes::from(rw))
        .collect();
    ParamVal::Array(items)
}

pub(super) fn build_disabled_reswords_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut items: Vec<SmallBytes> = ctx.state.disabled_reswords.iter().cloned().collect();
    items.sort_unstable();
    ParamVal::Array(items)
}

pub(super) fn build_disabled_builtins_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .disabled_builtins
        .iter()
        .map(|k| (k.clone(), SmallBytes::from("defined")))
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_nameddirs_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
        .state
        .named_dirs
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ParamVal::Assoc(pairs)
}

pub(super) fn build_path_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mode = ctx.state.policy.scope_mode;
    if let Some(sym) = ctx.state.interner.lookup(b"PATH")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        let raw = val.to_scalar_bytes(b':');
        let elems: Vec<SmallBytes> = raw
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|s| !s.is_empty())
            .map(SmallBytes::from_slice)
            .collect();
        return ParamVal::Array(elems);
    }
    ParamVal::Array(Vec::new())
}

pub(super) fn build_path_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mode = ctx.state.policy.scope_mode;
    if let Some(sym) = ctx.state.interner.lookup(b"path")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        return ParamVal::Scalar(val.to_scalar_bytes(b':'));
    }
    ParamVal::Unset
}

pub(super) fn build_fpath_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> ParamVal {
    let mode = ctx.state.policy.scope_mode;
    if let Some(sym) = ctx.state.interner.lookup(b"FPATH")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        let raw = val.to_scalar_bytes(b':');
        let elems: Vec<SmallBytes> = raw
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|s| !s.is_empty())
            .map(SmallBytes::from_slice)
            .collect();
        return ParamVal::Array(elems);
    }
    if ctx.state.fpath.is_empty() {
        ctx.state.init_default_fpath();
    }
    ParamVal::Array(ctx.state.fpath.clone())
}

pub(super) fn build_fpath_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> ParamVal {
    let mode = ctx.state.policy.scope_mode;
    if let Some(sym) = ctx.state.interner.lookup(b"fpath")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        return ParamVal::Scalar(val.to_scalar_bytes(b':'));
    }
    if ctx.state.fpath.is_empty() {
        ctx.state.init_default_fpath();
    }
    ParamVal::Scalar(join_with_bytes(&ctx.state.fpath, b":"))
}

pub(super) fn lookup_scope_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    name: &[u8],
) -> Option<SmallBytes> {
    let sym = ctx.state.interner.lookup(name)?;
    let slot = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)?;
    slot.value.as_ref().map(|v| v.to_scalar_bytes(b' '))
}

pub(super) fn default_ostype() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "linux-gnu"
    }
    #[cfg(target_os = "macos")]
    {
        "darwin"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::env::consts::OS
    }
}

pub(super) fn default_vendor() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "apple"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "pc"
    }
}

pub(super) fn default_arch() -> &'static str {
    std::env::consts::ARCH
}

pub(super) fn check_indexed_exists(len: usize, key: &[u8], base: osh_core::ArrayBase) -> bool {
    let Ok(idx) = std::str::from_utf8(key)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(())
    else {
        return false;
    };
    let arr = Value::DenseArray(vec![SmallBytes::empty(); len]);
    arr.get_indexed(idx, base).is_some()
}

/// Formats Zsh single-letter active option flags for `$-` using direct `policy` / `extra_option` reads.
pub(super) fn format_shell_flags(state: &osh_state::ShellState) -> SmallBytes {
    let mut flags = String::with_capacity(12);
    if state.extra_option("notify", true) {
        flags.push('5');
    }
    if state.extra_option("bgnice", true) {
        flags.push('6');
    }
    if state.extra_option("globalrcs", true) {
        flags.push('9');
    }
    if !state.extra_option("clobber", true) {
        flags.push('C');
    }
    if !state.extra_option("glob", true) {
        flags.push('F');
    }
    if state.policy.glob_nomatch == osh_core::NoMatchPolicy::NullGlob {
        flags.push('G');
    }
    if state.extra_option("allexport", false) {
        flags.push('a');
    }
    if state.policy.errexit {
        flags.push('e');
    }
    if !state.extra_option("rcs", true) {
        flags.push('f');
    }
    if state.interactive {
        flags.push('i');
    }
    if state.extra_option("monitor", state.interactive) {
        flags.push('m');
    }
    if state.policy.nounset {
        flags.push('u');
    }
    if state.extra_option("verbose", false) {
        flags.push('v');
    }
    if state.extra_option("xtrace", false) {
        flags.push('x');
    }
    if state.policy.word_split_default {
        flags.push('y');
    }
    SmallBytes::from(flags)
}
