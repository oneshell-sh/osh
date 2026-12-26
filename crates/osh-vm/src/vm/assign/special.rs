//! Special parameter assignment handlers (`aliases`, `functions`, `UID`, `RESTRICTED`, `WARN_NESTED_VAR`).

use std::sync::Arc;

use osh_core::{DialectId, Fd, SmallBytes, Symbol};
use osh_hir::{HirUnit, WordId, WordPart};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, check_dense_subscript};
use osh_sys::{OsWorld, write_all_fd};
use rustc_hash::FxHashMap;

use crate::error::VmError;
use crate::store_attr::store_text;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::ExecCtx;

/// Assigns a loop iteration value (`for`/`select`) to `var`, handling numeric positional targets.
pub(crate) fn assign_for_var<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    var: Symbol,
    val: SmallBytes,
) -> Result<(), VmError> {
    if let Some(name) = state.core.interner.try_resolve(var)
        && !name.is_empty()
        && name.iter().all(u8::is_ascii_digit)
        && let Ok(s) = std::str::from_utf8(name)
        && let Ok(n) = s.parse::<usize>()
    {
        if n == 0 {
            state.core.arg0 = val;
        } else {
            let mut params = state.core.scopes.positional_params().to_vec();
            if params.len() < n {
                check_dense_subscript(i64::try_from(n).unwrap_or(i64::MAX))?;
                params.resize(n, SmallBytes::empty());
            }
            params[n - 1] = val;
            state.core.scopes.set_positional_params(params);
        }
        return Ok(());
    }
    store_text(var, val, state, world, host)
}

/// Returns `true` when `wid` starts with a literal `-...a...` attached `exec -a` option word
/// (e.g. `-afoo*`), whose argument must not undergo pathname globbing in Zsh.
pub(crate) fn word_has_attached_exec_a(unit: &HirUnit, wid: WordId) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return false;
    };
    let Some(WordPart::Literal { bytes, .. }) = word.parts.first() else {
        return false;
    };
    let b = bytes.as_bytes();
    if b.len() < 2 || b[0] != b'-' {
        return false;
    }
    for (j, &c) in b[1..].iter().enumerate() {
        match c {
            b'c' | b'l' => {}
            b'a' => return j + 2 < b.len() || word.parts.len() > 1,
            _ => return false,
        }
    }
    false
}

/// Advances the `exec` option scanner over expanded `fields` to suppress globbing on `-a`'s value.
pub(crate) fn advance_exec_opt_scan(
    fields: &[SmallBytes],
    in_opts: &mut bool,
    next_no_glob: &mut bool,
) {
    let mut skip_next = false;
    for f in fields {
        if skip_next {
            skip_next = false;
            continue;
        }
        let b = f.as_bytes();
        if b == b"--" || b == b"-" || b.len() < 2 || b[0] != b'-' {
            *in_opts = false;
            return;
        }
        for (j, &c) in b[1..].iter().enumerate() {
            match c {
                b'c' | b'l' => {}
                b'a' => {
                    if j + 2 >= b.len() {
                        skip_next = true;
                    }
                    break;
                }
                _ => {
                    *in_opts = false;
                    return;
                }
            }
        }
    }
    if skip_next {
        *next_no_glob = true;
    }
}

/// Returns `true` when the `builtin` precommand modifier is neither disabled nor shadowed by a
/// user function or autoload.
#[inline]
pub(crate) fn is_unshadowed_builtin_cmd(state: &ShellState) -> bool {
    !state.core.disabled_builtins.contains(b"builtin".as_slice())
        && state.core.interner.lookup(b"builtin").is_none_or(|s| {
            !state.core.functions.contains(s) && !state.session.autoloads.contains(s)
        })
}

/// Returns `true` when the Zsh `-` precommand modifier is active and unshadowed.
#[inline]
pub(crate) fn is_unshadowed_dash_precommand(state: &ShellState) -> bool {
    state.core.options.dialect == DialectId::Zsh
        && !state.core.disabled_builtins.contains(b"-".as_slice())
        && state
            .core
            .interner
            .lookup(b"-")
            .is_none_or(|s| !state.core.functions.contains(s))
}

/// Outcome of applying simple-command assignments.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum AssignOutcome {
    /// All assignments succeeded.
    Ok,
    /// A non-fatal command-level assignment error occurred (e.g. `UID` setuid denied or
    /// `RESTRICTED` parameter modification): diagnostic was emitted to stderr, the command
    /// must not execute, and `$?` becomes `1` without aborting the enclosing script.
    AbortCommand,
}

#[derive(Copy, Clone)]
pub(crate) enum SpecialAliasTable {
    Normal,
    Global,
    Suffix,
}

pub(crate) fn alias_table_kind(name: &[u8]) -> Option<SpecialAliasTable> {
    match name {
        b"aliases" => Some(SpecialAliasTable::Normal),
        b"galiases" => Some(SpecialAliasTable::Global),
        b"saliases" => Some(SpecialAliasTable::Suffix),
        _ => None,
    }
}

pub(crate) fn get_alias_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    sym: Symbol,
) -> Option<SmallBytes> {
    match kind {
        SpecialAliasTable::Normal => ctx.state.core.aliases.get_normal(sym).cloned(),
        SpecialAliasTable::Global => ctx.state.core.aliases.get_global(sym).cloned(),
        SpecialAliasTable::Suffix => ctx.state.core.aliases.get_suffix(sym).cloned(),
    }
}

pub(crate) fn set_alias_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    sym: Symbol,
    val: SmallBytes,
) {
    let tbl = ctx.state.aliases_mut();
    match kind {
        SpecialAliasTable::Normal => {
            tbl.set_normal(sym, val);
        }
        SpecialAliasTable::Global => {
            tbl.set_global(sym, val);
        }
        SpecialAliasTable::Suffix => {
            tbl.set_suffix(sym, val);
        }
    }
}

pub(crate) fn apply_alias_table_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    pairs: FxHashMap<SmallBytes, SmallBytes>,
    append: bool,
) {
    if !append {
        let tbl = ctx.state.aliases_mut();
        match kind {
            SpecialAliasTable::Normal => tbl.normal.clear(),
            SpecialAliasTable::Global => tbl.global.clear(),
            SpecialAliasTable::Suffix => tbl.suffix.clear(),
        }
        tbl.recompute_fingerprint();
    }
    for (k, v) in pairs {
        let sym = ctx.state.intern(k.as_bytes());
        set_alias_entry(ctx, kind, sym, v);
    }
}

pub(crate) fn apply_options_table_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    pairs: FxHashMap<SmallBytes, SmallBytes>,
) {
    for (k, v) in pairs {
        set_option_entry(ctx.state, ctx.world, k.as_bytes(), v.as_bytes());
    }
}

pub(crate) fn set_option_entry<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    key: &[u8],
    val: &[u8],
) {
    let on = match val {
        b"on" => true,
        b"off" => false,
        _ => {
            let msg = format!("invalid value: {}", String::from_utf8_lossy(val));
            crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
            return;
        }
    };
    let name = String::from_utf8_lossy(key);
    if state.set_zsh_option(&name, on).is_err() {
        let msg = match ShellState::resolve_option(&name) {
            Some(_) => format!("can't change option: {name}"),
            None => format!("no such option: {name}"),
        };
        crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
    }
}

pub(crate) fn apply_functions_table_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    pairs: FxHashMap<SmallBytes, SmallBytes>,
    append: bool,
) {
    if !append {
        let names: Vec<Symbol> = ctx.state.core.functions.iter().map(|(&s, _)| s).collect();
        let funcs = ctx.state.functions_mut();
        for sym in names {
            funcs.remove(sym);
        }
    }
    for (k, v) in pairs {
        if !k.is_empty() {
            define_function_from_body(ctx, k.as_bytes(), v.as_bytes());
        }
    }
}

pub(crate) fn define_function_from_body<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    body: &[u8],
) {
    let dialect = ctx.state.core.options.dialect;
    if let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) {
        let opts = ctx.state.syntax_view();
        let interner = Arc::make_mut(&mut ctx.state.core.interner);
        if let Err(error) = (parser.commands)(interner, &opts, body) {
            for message in [error.as_str(), "invalid function definition"] {
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, message.as_bytes());
            }
            return;
        }
    }
    let mut script = Vec::with_capacity(name.len() + body.len() + 24);
    script.extend_from_slice(b"function -- '");
    for &b in name {
        if b == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(b);
        }
    }
    script.extend_from_slice(b"' {\n");
    script.extend_from_slice(body);
    script.extend_from_slice(b"\n}");
    let _ = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &script);
}

/// Returns `true` if `name` is a Zsh restricted parameter that cannot be modified when `RESTRICTED` is on.
#[inline]
pub(crate) fn is_restricted_param(name: &[u8]) -> bool {
    matches!(
        name,
        b"PATH"
            | b"path"
            | b"SHELL"
            | b"ENV"
            | b"FPATH"
            | b"fpath"
            | b"HISTFILE"
            | b"LD_LIBRARY_PATH"
            | b"LD_PRELOAD"
            | b"MODULE_PATH"
            | b"module_path"
            | b"USERNAME"
            | b"IFS"
    )
}

/// Checks whether assigning `val` to `UID`/`EUID` would fail `setuid()` (unprivileged UID change).
///
/// Emits Zsh's diagnostic to stderr and returns `false` when the change is rejected.
pub(crate) fn check_uid_assign<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
    val: &Value,
) -> bool {
    let is_euid = name == b"EUID";
    if state.core.options.dialect != DialectId::Zsh || (name != b"UID" && !is_euid) {
        return true;
    }
    let scalar = val.to_scalar_bytes(b' ');
    let target = std::str::from_utf8(scalar.as_bytes())
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let current = if is_euid { world.euid() } else { world.uid() };
    if target != current && world.euid() != 0 {
        crate::vm::diag::write_diag_stderr(
            state,
            world,
            None,
            b"failed to change user ID: operation not permitted",
        );
        return false;
    }
    true
}

pub(super) fn is_posix_sh_startup_emulation(state: &ShellState) -> bool {
    state.core.options.dialect == DialectId::Posix
        || (!state.in_function()
            && matches!(
                state.core.options.emulation,
                osh_state::EmulationMode::Sh | osh_state::EmulationMode::Ksh
            ))
        || (state.core.options.get(osh_core::OptId::PosixBuiltins)
            && state.core.options.word_split_default()
            && !state.core.options.local_options()
            && !state.in_function())
}

/// Lazily ties built-in Zsh special scalar/array parameter pairs (`PATH`/`path`, etc.) on write.
pub(crate) fn ensure_special_tied_on_assign(state: &mut ShellState, name: &[u8]) {
    if is_posix_sh_startup_emulation(state) {
        return;
    }
    let pair: (&[u8], &[u8]) = match name {
        b"PATH" | b"path" => (b"PATH", b"path"),
        b"MANPATH" | b"manpath" => (b"MANPATH", b"manpath"),
        b"FPATH" | b"fpath" => (b"FPATH", b"fpath"),
        b"CDPATH" | b"cdpath" => (b"CDPATH", b"cdpath"),
        b"MAILPATH" | b"mailpath" => (b"MAILPATH", b"mailpath"),
        b"MODULE_PATH" | b"module_path" => (b"MODULE_PATH", b"module_path"),
        _ => return,
    };
    for side in [pair.0, pair.1] {
        if let Some(sym) = state.core.interner.lookup(side)
            && let Some(slot) = state.core.scopes.get(sym)
            && slot.flags.contains(VarFlags::HIDE_SPECIAL)
        {
            return;
        }
    }
    let scalar_sym = state.intern(pair.0);
    let array_sym = state.intern(pair.1);
    let already_tied = state
        .core
        .scopes
        .global_frame()
        .find_slot(scalar_sym)
        .is_some_and(|i| {
            matches!(
                &state.core.scopes.global_frame().slots[i],
                ScopeCell::Slot(s) if s.tied_peer.is_some_and(|(p, _)| p == array_sym)
            )
        });
    if !already_tied {
        let _ = state
            .core
            .scopes
            .tie_vars(scalar_sym, array_sym, b':', false);
    }
}

pub(crate) fn maybe_warn_nested_var<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    sym: Symbol,
    assigned_val: &Value,
) {
    let kind_label = match assigned_val {
        Value::DenseArray(_) | Value::SparseArray(_) => "array",
        Value::AssocArray(_) => "association",
        Value::Integer(_) | Value::Float(_) => "numeric",
        Value::Scalar(_) => "scalar",
    };
    maybe_warn_nested_var_kind(state, world, sym, kind_label);
}

pub(crate) fn maybe_warn_nested_var_kind<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    sym: Symbol,
    kind_label: &str,
) {
    let warn_nested_opt = state.core.options.get(osh_core::OptId::WarnNestedVar);
    let warn_global = state.core.options.get(osh_core::OptId::WarnCreateGlobal);
    if !warn_nested_opt && !warn_global && !state.core.functions.has_warn_nested() {
        return;
    }
    let Some((fn_frame_idx, fn_sym)) =
        state
            .core
            .scopes
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, f)| match f.kind {
                ScopeKind::Function { name, .. } => Some((i, name)),
                _ => None,
            })
    else {
        return;
    };
    let warn_nested = warn_nested_opt
        || state
            .core
            .functions
            .get(fn_sym)
            .is_some_and(|e| e.warn_nested_var);
    if !warn_nested && !warn_global {
        return;
    }
    // If the current function frame has a slot OR UnsetShadow for `sym`, it's local.
    if state.core.scopes.frames[fn_frame_idx]
        .find_slot(sym)
        .is_some()
    {
        return;
    }
    // Check whether an enclosing frame holds an active slot (or an unset local slot in a
    // function frame, matching Zsh where `local x; unset x; callee sets x` stays local).
    let exists_in_enclosing = state.core.scopes.frames[..fn_frame_idx]
        .iter()
        .enumerate()
        .rev()
        .any(|(fi, frame)| {
            frame
                .find_slot(sym)
                .is_some_and(|si| match &frame.slots[si] {
                    ScopeCell::Slot(slot) => !slot.flags.contains(VarFlags::PRIVATE),
                    ScopeCell::UnsetShadow { .. } => fi > 1,
                    ScopeCell::Nameref { .. } | ScopeCell::Tombstone => false,
                })
        });
    let var_name = state
        .core
        .interner
        .try_resolve(sym)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let fn_name = state
        .core
        .interner
        .try_resolve(fn_sym)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_else(|| "(anon)".to_owned());
    let lineno = state.core.current_lineno;
    if exists_in_enclosing {
        if warn_nested {
            let msg = if lineno > 0 {
                format!(
                    "{fn_name}:{lineno}: {kind_label} parameter {var_name} set in enclosing scope in function {fn_name}\n"
                )
            } else {
                format!(
                    "{fn_name}: {kind_label} parameter {var_name} set in enclosing scope in function {fn_name}\n"
                )
            };
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
        }
    } else if warn_global {
        let msg = if lineno > 0 {
            format!(
                "{fn_name}:{lineno}: {kind_label} parameter {var_name} created globally in function {fn_name}\n"
            )
        } else {
            format!(
                "{fn_name}: {kind_label} parameter {var_name} created globally in function {fn_name}\n"
            )
        };
        let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
    }
}

/// Default Zsh `IFS` value (`$' \t\n\0'`) restored when assigning an invalid multibyte sequence.
pub(crate) const ZSH_DEFAULT_IFS: &[u8] = b" \t\n\0";

/// Validates an assignment to `IFS` under Zsh `MULTIBYTE` semantics.
///
/// When `MULTIBYTE` is enabled and `val` contains a byte sequence invalid in the active
/// `LC_ALL`/`LC_CTYPE`/`LANG` locale (invalid UTF-8 under UTF-8 locales, or non-ASCII byte
/// `>= 0x80` under `C`/`POSIX` matching glibc `mbrtowc`), emits Zsh's diagnostic to stderr
/// and resets `val` to [`ZSH_DEFAULT_IFS`].
pub(crate) fn normalize_ifs_assign<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
    val: &mut Value,
) {
    if name != b"IFS"
        || state.core.options.dialect != DialectId::Zsh
        || !state.core.options.get(osh_core::OptId::Multibyte)
    {
        return;
    }
    let scalar = val.to_scalar_bytes(b' ');
    let bytes = scalar.as_bytes();
    if bytes.is_ascii() {
        return;
    }
    let valid = if state.is_utf8_locale() {
        std::str::from_utf8(bytes).is_ok()
    } else {
        bytes.iter().all(u8::is_ascii)
    };
    if !valid {
        crate::vm::diag::write_diag_stderr(
            state,
            world,
            None,
            b"IFS has an invalid character; resetting IFS to default",
        );
        *val = Value::Scalar(SmallBytes::from_slice(ZSH_DEFAULT_IFS));
    }
}

/// Normalizes Zsh `$region_highlight` array entries on write while ZLE is active, matching
/// Zsh `Src/Zle/zle_refresh.c` (`X04zlehighlight.ztst` Tests 3–6): truncate from the first
/// NUL byte, keep at most the first 4 whitespace-separated fields, and strip from the first
/// `,` onward inside a 4th `memo=...` field.
pub(super) fn normalize_region_highlight_if_zle(state: &mut ShellState, sym: Symbol) {
    if state.core.options.dialect != DialectId::Zsh || !state.zle_ref().is_some_and(|z| z.active) {
        return;
    }
    state.sync_zle_line_var(sym);
    if state.core.interner.try_resolve(sym) != Some(b"region_highlight") {
        return;
    }
    for frame in state.core.scopes.frames.iter_mut().rev() {
        if let Some(si) = frame.find_slot(sym)
            && let ScopeCell::Slot(ref mut slot) = frame.slots[si]
        {
            if let Some(Value::DenseArray(elems)) = slot.value.as_mut() {
                for elem in elems.iter_mut() {
                    normalize_region_highlight_entry(elem);
                }
            }
            break;
        }
    }
}

fn normalize_region_highlight_entry(elem: &mut SmallBytes) {
    let raw = elem.as_bytes();
    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(&[]);
    let mut tokens = [(0usize, 0usize); 4];
    let mut count = 0usize;
    let mut i = 0usize;
    let len = trimmed.len();
    while i < len && count < 4 {
        while i < len && trimmed[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len && !trimmed[i].is_ascii_whitespace() {
            i += 1;
        }
        tokens[count] = (start, i);
        count += 1;
    }
    let end = if count == 4 {
        let (s4, e4) = tokens[3];
        let fourth = &trimmed[s4..e4];
        if fourth.starts_with(b"memo=")
            && let Some(comma) = fourth.iter().position(|&b| b == b',')
        {
            s4 + comma
        } else {
            e4
        }
    } else {
        len
    };
    if end < raw.len() {
        *elem = SmallBytes::from_slice(&trimmed[..end]);
    }
}

#[cfg(test)]
mod ifs_tests {
    use osh_core::{DialectId, SmallBytes};
    use osh_hir::AssignScope;
    use osh_state::{ShellState, Value};
    use osh_sys::MockWorld;

    use super::{ZSH_DEFAULT_IFS, normalize_ifs_assign};

    fn set_locale(state: &mut ShellState, name: &str, val: &str) {
        let sym = state.intern_str(name);
        let policy = state.core.options;
        state
            .core
            .scopes
            .set_var(
                sym,
                Value::Scalar(SmallBytes::from(val)),
                AssignScope::Default,
                &policy,
            )
            .expect("set locale");
    }

    #[test]
    fn invalid_utf8_ifs_resets_to_default_and_warns() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        set_locale(&mut state, "LC_ALL", "C.UTF-8");
        let mut world = MockWorld::new();
        let mut val = Value::Scalar(SmallBytes::from_slice(b"\x80"));
        normalize_ifs_assign(&state, &mut world, b"IFS", &mut val);
        assert_eq!(val, Value::Scalar(SmallBytes::from_slice(ZSH_DEFAULT_IFS)));
        assert!(
            String::from_utf8_lossy(world.stderr_bytes())
                .contains("IFS has an invalid character; resetting IFS to default")
        );
    }

    #[test]
    fn c_locale_multibyte_rejects_high_byte_and_nomultibyte_allows_it() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        set_locale(&mut state, "LC_ALL", "C");
        let mut world = MockWorld::new();
        let mut val = Value::Scalar(SmallBytes::from_slice(b"\x80"));
        normalize_ifs_assign(&state, &mut world, b"IFS", &mut val);
        assert_eq!(val, Value::Scalar(SmallBytes::from_slice(ZSH_DEFAULT_IFS)));

        state
            .set_zsh_option("multibyte", false)
            .expect("disable multibyte");
        let mut world2 = MockWorld::new();
        let mut raw = Value::Scalar(SmallBytes::from_slice(b"\x80"));
        normalize_ifs_assign(&state, &mut world2, b"IFS", &mut raw);
        assert_eq!(raw, Value::Scalar(SmallBytes::from_slice(b"\x80")));
        assert!(world2.stderr_bytes().is_empty());
    }

    #[test]
    fn valid_utf8_and_non_ifs_are_untouched() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        set_locale(&mut state, "LC_ALL", "C.UTF-8");
        let mut world = MockWorld::new();
        let mut utf8_val = Value::Scalar(SmallBytes::from("é:"));
        normalize_ifs_assign(&state, &mut world, b"IFS", &mut utf8_val);
        assert_eq!(utf8_val, Value::Scalar(SmallBytes::from("é:")));
        assert!(world.stderr_bytes().is_empty());

        let mut other = Value::Scalar(SmallBytes::from_slice(b"\x80"));
        normalize_ifs_assign(&state, &mut world, b"FOO", &mut other);
        assert_eq!(other, Value::Scalar(SmallBytes::from_slice(b"\x80")));
    }
}
