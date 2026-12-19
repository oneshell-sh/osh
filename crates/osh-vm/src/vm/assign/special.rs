//! Special parameter assignment handlers (`aliases`, `functions`, `UID`, `RESTRICTED`, `WARN_NESTED_VAR`).

use osh_core::{Fd, SmallBytes, Symbol};
use osh_hir::{HirUnit, WordId, WordPart};
use osh_state::{
    HotOptions, ScopeCell, ScopeKind, ShellState, Value, VarFlags, check_dense_subscript,
};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Assigns a loop iteration value (`for`/`select`) to `var`, handling numeric positional targets.
pub(crate) fn assign_for_var(
    state: &mut ShellState,
    var: Symbol,
    val: SmallBytes,
    policy: &osh_core::SemanticsPolicy,
) -> Result<(), VmError> {
    if let Some(name) = state.interner.try_resolve(var)
        && !name.is_empty()
        && name.iter().all(u8::is_ascii_digit)
        && let Ok(s) = std::str::from_utf8(name)
        && let Ok(n) = s.parse::<usize>()
    {
        if n == 0 {
            state.arg0 = val;
        } else {
            let mut params = state.scopes.positional_params().to_vec();
            if params.len() < n {
                check_dense_subscript(i64::try_from(n).unwrap_or(i64::MAX))?;
                params.resize(n, SmallBytes::empty());
            }
            params[n - 1] = val;
            state.scopes.set_positional_params(params);
        }
        return Ok(());
    }
    state.scopes.set_var(
        var,
        Value::Scalar(val),
        osh_hir::AssignScope::Default,
        policy,
    )?;
    Ok(())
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

/// Formats a Zsh `select` menu in column-major layout respecting `$COLUMNS`, `$LINES`,
/// and multibyte display widths (`Src/loop.c::selectlist`).
pub(crate) fn format_select_menu(state: &ShellState, items: &[SmallBytes]) -> Vec<u8> {
    let read_dim = |name: &[u8], default: usize| -> usize {
        state
            .interner
            .lookup(name)
            .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
            .and_then(|slot| slot.value.as_ref())
            .and_then(|val| {
                std::str::from_utf8(val.to_scalar_bytes(b' ').as_bytes())
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
            })
            .filter(|&n| n > 0)
            .unwrap_or(default)
    };
    let cols = read_dim(b"COLUMNS", 80);
    let lines = read_dim(b"LINES", 24);
    let utf8 =
        state.hot_opt(HotOptions::MULTIBYTE) && crate::expand::locale::is_utf8_locale_state(state);

    let ndigits = items.len().max(1).to_string().len();
    let longest = items
        .iter()
        .map(|it| select_display_width(it.as_bytes(), utf8))
        .max()
        .unwrap_or(0);
    let fw = ndigits + 2 + longest + 2;
    let avail = cols.saturating_sub(1);
    let ncols = avail / fw.max(1);
    let mut out = Vec::new();
    if ncols == 0 {
        let max_rows = if lines > 2 {
            (lines - 2).min(items.len())
        } else {
            items.len()
        };
        for (i, item) in items.iter().take(max_rows).enumerate() {
            out.extend_from_slice(format!("{}) ", i + 1).as_bytes());
            out.extend_from_slice(item.as_bytes());
            out.push(b'\n');
        }
        return out;
    }
    let colw = avail / ncols;
    let nrows = items.len().div_ceil(ncols);
    let page_rows = if lines > 2 {
        (lines - 2).min(nrows)
    } else {
        nrows
    };
    for row in 0..page_rows {
        for col in 0..ncols {
            let idx = col * nrows + row;
            if idx >= items.len() {
                break;
            }
            let num = format!("{}) ", idx + 1);
            let item = items[idx].as_bytes();
            let used = num.len() + select_display_width(item, utf8);
            out.extend_from_slice(num.as_bytes());
            out.extend_from_slice(item);
            let pad = colw.saturating_sub(used);
            out.resize(out.len() + pad, b' ');
        }
        out.push(b'\n');
    }
    out
}

fn select_display_width(bytes: &[u8], utf8: bool) -> usize {
    if !utf8 {
        return bytes.len();
    }
    let mut width = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] < 0x80 {
            if bytes[i] >= 0x20 && bytes[i] != 0x7f {
                width += 1;
            }
            i += 1;
        } else if let Some(ch) = crate::expand::locale::decode_first_utf8_char(&bytes[i..]) {
            width += unicode_char_display_width(ch);
            i += ch.len_utf8();
        } else {
            width += 1;
            i += 1;
        }
    }
    width
}

fn unicode_char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
            | 0xFEFF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Returns `true` when the `builtin` precommand modifier is neither disabled nor shadowed by a
/// user function or autoload.
#[inline]
pub(crate) fn is_unshadowed_builtin_cmd(state: &ShellState) -> bool {
    !state.disabled_builtins.contains(b"builtin".as_slice())
        && state
            .interner
            .lookup(b"builtin")
            .is_none_or(|s| !state.functions.contains(s) && !state.autoloads.contains(s))
}

/// Returns `true` when the Zsh `-` precommand modifier is active and unshadowed.
#[inline]
pub(crate) fn is_unshadowed_dash_precommand(state: &ShellState) -> bool {
    state.policy.dialect == osh_core::DialectId::Zsh
        && !state.disabled_builtins.contains(b"-".as_slice())
        && state
            .interner
            .lookup(b"-")
            .is_none_or(|s| !state.functions.contains(s))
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
        SpecialAliasTable::Normal => ctx.state.aliases.get_normal(sym).cloned(),
        SpecialAliasTable::Global => ctx.state.aliases.get_global(sym).cloned(),
        SpecialAliasTable::Suffix => ctx.state.aliases.get_suffix(sym).cloned(),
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
            crate::vm::xtrace::write_diag_stderr(state, world, None, msg.as_bytes());
            return;
        }
    };
    let ok = std::str::from_utf8(key)
        .ok()
        .is_some_and(|name| state.set_zsh_option(name, on).is_ok());
    if !ok {
        let msg = format!("can't change option: {}", String::from_utf8_lossy(key));
        crate::vm::xtrace::write_diag_stderr(state, world, None, msg.as_bytes());
    }
}

pub(crate) fn apply_functions_table_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    pairs: FxHashMap<SmallBytes, SmallBytes>,
    append: bool,
) {
    if !append {
        let names: Vec<Symbol> = ctx.state.functions.iter().map(|(&s, _)| s).collect();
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
    let dialect = ctx.state.policy.dialect;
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
    if name != b"UID" && !is_euid {
        return true;
    }
    let scalar = val.to_scalar_bytes(b' ');
    let target = std::str::from_utf8(scalar.as_bytes())
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let current = if is_euid { world.euid() } else { world.uid() };
    if target != current && world.euid() != 0 {
        crate::vm::xtrace::write_diag_stderr(
            state,
            world,
            None,
            b"failed to change user ID: operation not permitted",
        );
        return false;
    }
    true
}

/// Emits a `WARN_NESTED_VAR` or `WARN_CREATE_GLOBAL` warning when assigning inside a function
/// to a parameter not local to the current function frame.
pub(crate) fn ensure_special_tied_on_assign(state: &mut ShellState, name: &[u8]) {
    let pair: (&[u8], &[u8]) = match name {
        b"PATH" | b"path" => (b"PATH", b"path"),
        b"MANPATH" | b"manpath" => (b"MANPATH", b"manpath"),
        b"FPATH" | b"fpath" => (b"FPATH", b"fpath"),
        b"CDPATH" | b"cdpath" => (b"CDPATH", b"cdpath"),
        b"MAILPATH" | b"mailpath" => (b"MAILPATH", b"mailpath"),
        b"MODULE_PATH" | b"module_path" => (b"MODULE_PATH", b"module_path"),
        _ => return,
    };
    let mode = state.policy.scope_mode;
    for side in [pair.0, pair.1] {
        if let Some(sym) = state.interner.lookup(side)
            && let Some(slot) = state.scopes.get(sym, mode)
            && slot.flags.contains(VarFlags::HIDE_SPECIAL)
        {
            return;
        }
    }
    let scalar_sym = state.intern(pair.0);
    let array_sym = state.intern(pair.1);
    let already_tied = state
        .scopes
        .global_frame()
        .find_slot(scalar_sym)
        .is_some_and(|i| {
            matches!(
                &state.scopes.global_frame().slots[i],
                ScopeCell::Slot(s) if s.tied_peer.is_some_and(|(p, _)| p == array_sym)
            )
        });
    if !already_tied {
        let _ = state.scopes.tie_vars(scalar_sym, array_sym, b':', false);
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
    let warn_nested_opt = state.hot_opt(osh_state::HotOptions::WARN_NESTED_VAR);
    let warn_global = state.hot_opt(osh_state::HotOptions::WARN_CREATE_GLOBAL);
    if !warn_nested_opt && !warn_global && !state.functions.has_warn_nested() {
        return;
    }
    let Some((fn_frame_idx, fn_sym)) =
        state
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
            .functions
            .get(fn_sym)
            .is_some_and(|e| e.warn_nested_var);
    if !warn_nested && !warn_global {
        return;
    }
    // If the current function frame has a slot OR UnsetShadow for `sym`, it's local.
    if state.scopes.frames[fn_frame_idx].find_slot(sym).is_some() {
        return;
    }
    // Check whether an enclosing frame holds an active slot (or an unset local slot in a
    // function frame, matching Zsh where `local x; unset x; callee sets x` stays local).
    let exists_in_enclosing = state.scopes.frames[..fn_frame_idx]
        .iter()
        .enumerate()
        .rev()
        .any(|(fi, frame)| {
            frame
                .find_slot(sym)
                .is_some_and(|si| match &frame.slots[si] {
                    ScopeCell::Slot(slot) => !slot.flags.contains(VarFlags::PRIVATE),
                    ScopeCell::UnsetShadow => fi > 1,
                    ScopeCell::Nameref { .. } => false,
                })
        });
    let var_name = state
        .interner
        .try_resolve(sym)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let fn_name = state
        .interner
        .try_resolve(fn_sym)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_else(|| "(anon)".to_owned());
    let lineno = state.current_lineno;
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
        || state.policy.dialect != osh_core::DialectId::Zsh
        || !state.hot_opt(osh_state::HotOptions::MULTIBYTE)
    {
        return;
    }
    let scalar = val.to_scalar_bytes(b' ');
    let bytes = scalar.as_bytes();
    let valid = if crate::expand::locale::is_utf8_locale_state(state) {
        std::str::from_utf8(bytes).is_ok()
    } else {
        bytes.iter().all(u8::is_ascii)
    };
    if !valid {
        crate::vm::xtrace::write_diag_stderr(
            state,
            world,
            None,
            b"IFS has an invalid character; resetting IFS to default",
        );
        *val = Value::Scalar(SmallBytes::from_slice(ZSH_DEFAULT_IFS));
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
        let policy = state.policy.clone();
        state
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
