//! Variable declaration builtins (`export`, `readonly`, `local`, `typeset`, `declare`,
//! `integer`, `float`) plus option and emulation re-exports.

mod opts;

pub(crate) use opts::{
    builtin_emulate, builtin_set, builtin_setopt, builtin_shift, builtin_unfunction, builtin_unset,
    builtin_unsetopt,
};

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{is_valid_ident, single_quote_bytes, write_all_fd, write_stderr};

/// Global frame index inside `ScopeStack::frames` (`Universal = 0`, `Global = 1`).
const GLOBAL_FRAME_IDX: usize = 1;

#[derive(Default)]
struct TypesetOpts {
    add_flags: VarFlags,
    remove_flags: VarFlags,
    force_global: bool,
    force_local: bool,
    array: bool,
    assoc: bool,
    tied: bool,
    nameref: bool,
    print_mode: bool,
    functions: bool,
    functions_names_only: bool,
    pattern_mode: bool,
}

/// `export [-pn] [name[=value] ...]`
pub(crate) fn builtin_export<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut print_mode = false;
    let mut unexport = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'p' => print_mode = true,
                b'n' => unexport = true,
                b'f' => {}
                _ => {
                    write_stderr(
                        world,
                        "export",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    if idx >= args.len() || (print_mode && idx == args.len()) {
        return print_vars_matching(state, world, VarFlags::EXPORT, None, "export ");
    }

    let mut opts = TypesetOpts {
        force_global: true,
        print_mode,
        ..TypesetOpts::default()
    };
    if unexport {
        opts.remove_flags |= VarFlags::EXPORT;
    } else {
        opts.add_flags |= VarFlags::EXPORT;
    }
    apply_typeset_args("export", &args[idx..], &opts, state, world)
}

/// `readonly [-p] [name[=value] ...]`
pub(crate) fn builtin_readonly<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut print_mode = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-p" {
            print_mode = true;
            idx += 1;
            continue;
        }
        break;
    }
    if idx >= args.len() {
        return print_vars_matching(state, world, VarFlags::READONLY, None, "readonly ");
    }
    let opts = TypesetOpts {
        add_flags: VarFlags::READONLY,
        force_global: true,
        print_mode,
        ..TypesetOpts::default()
    };
    apply_typeset_args("readonly", &args[idx..], &opts, state, world)
}

/// `local [opts] [name[=value] ...]`
pub(crate) fn builtin_local<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("local", args, VarFlags::empty(), true, state, world)
}

/// `typeset` / `declare`
pub(crate) fn builtin_typeset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("typeset", args, VarFlags::empty(), false, state, world)
}

/// `integer [opts] [name[=value] ...]`
pub(crate) fn builtin_integer<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("integer", args, VarFlags::INTEGER, false, state, world)
}

/// `float [opts] [name[=value] ...]`
pub(crate) fn builtin_float<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("float", args, VarFlags::FLOAT, false, state, world)
}

fn run_typeset<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    base_flags: VarFlags,
    force_local: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut opts = TypesetOpts {
        add_flags: base_flags,
        force_local,
        ..TypesetOpts::default()
    };
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            break;
        }
        let adding = b[0] == b'-';
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'g' => opts.force_global = adding,
                b'x' => set_flag(&mut opts, VarFlags::EXPORT, adding),
                b'r' => set_flag(&mut opts, VarFlags::READONLY, adding),
                b'i' => {
                    set_flag(&mut opts, VarFlags::INTEGER, adding);
                    if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                        break;
                    }
                    if ci + 1 == b.len()
                        && let Some(next) = args.get(idx + 1)
                        && next.as_bytes().iter().all(u8::is_ascii_digit)
                        && !next.is_empty()
                    {
                        consumed_next = true;
                    }
                }
                b'F' | b'E' => {
                    set_flag(&mut opts, VarFlags::FLOAT, adding);
                    if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                        break;
                    }
                    if ci + 1 == b.len()
                        && let Some(next) = args.get(idx + 1)
                        && next.as_bytes().iter().all(u8::is_ascii_digit)
                        && !next.is_empty()
                    {
                        consumed_next = true;
                    }
                }
                b'a' => opts.array = adding,
                b'A' => opts.assoc = adding,
                b'U' => set_flag(&mut opts, VarFlags::UNIQUE, adding),
                b'l' => set_flag(&mut opts, VarFlags::LOWERCASE, adding),
                b'u' => set_flag(&mut opts, VarFlags::UPPERCASE, adding),
                b'H' => set_flag(&mut opts, VarFlags::HIDE, adding),
                b'T' => opts.tied = adding,
                b'n' => opts.nameref = adding,
                b'p' => opts.print_mode = adding,
                b'f' => {
                    opts.functions = true;
                    if !adding {
                        opts.functions_names_only = true;
                    }
                }
                b'm' => opts.pattern_mode = true,
                b'L' | b'R' | b'Z' | b'h' | b't' => {}
                _ => {
                    write_stderr(
                        world,
                        cmd_name,
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let rest = &args[idx..];
    if opts.functions {
        return list_functions(
            rest,
            opts.functions_names_only,
            opts.pattern_mode,
            state,
            world,
        );
    }
    if opts.tied {
        return handle_tied_typeset(cmd_name, rest, &opts, state, world);
    }
    if rest.is_empty() {
        return print_vars_matching(state, world, opts.add_flags, None, "typeset ");
    }
    if opts.print_mode {
        let names: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        return print_vars_matching(state, world, VarFlags::empty(), Some(&names), "typeset ");
    }

    apply_typeset_args(cmd_name, rest, &opts, state, world)
}

fn set_flag(opts: &mut TypesetOpts, flag: VarFlags, adding: bool) {
    if adding {
        opts.add_flags |= flag;
        opts.remove_flags.remove(flag);
    } else {
        opts.remove_flags |= flag;
        opts.add_flags.remove(flag);
    }
}

fn is_in_function(state: &ShellState) -> bool {
    state
        .scopes
        .frames
        .iter()
        .skip(GLOBAL_FRAME_IDX + 1)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }))
}

fn handle_tied_typeset<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if rest.len() < 2 {
        write_stderr(world, cmd_name, "-T requires scalar and array names");
        return Ok(ExitStatus::FAILURE);
    }
    let (scalar_name, init_val) = split_name_val(rest[0].as_bytes());
    let array_name = rest[1].as_bytes();
    if !is_valid_ident(scalar_name) || !is_valid_ident(array_name) {
        write_stderr(world, cmd_name, "not valid in this context");
        return Ok(ExitStatus::FAILURE);
    }
    let sep = rest
        .get(2)
        .and_then(|s| s.as_bytes().first().copied())
        .unwrap_or(b':');
    let local = opts.force_local || (!opts.force_global && is_in_function(state));
    let scalar_sym = state.intern(scalar_name);
    let array_sym = state.intern(array_name);

    state.scopes.tie_vars(scalar_sym, array_sym, sep, local)?;

    if !opts.add_flags.is_empty() {
        update_slot_flags(state, scalar_sym, opts.add_flags, opts.remove_flags, local)?;
        update_slot_flags(state, array_sym, opts.add_flags, opts.remove_flags, local)?;
    }

    if let Some(val) = init_val {
        let scope = if local {
            AssignScope::Local
        } else {
            AssignScope::Global
        };
        let policy = state.policy.clone();
        state.scopes.set_var(
            scalar_sym,
            Value::Scalar(SmallBytes::from_slice(val)),
            scope,
            &policy,
        )?;
    } else if opts.add_flags.contains(VarFlags::UNIQUE)
        && let Some(existing) = state
            .scopes
            .get(scalar_sym, state.policy.scope_mode)
            .and_then(|s| s.value.clone())
    {
        let scope = if local {
            AssignScope::Local
        } else {
            AssignScope::Global
        };
        let policy = state.policy.clone();
        state.scopes.set_var(scalar_sym, existing, scope, &policy)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn apply_typeset_args<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let make_local = opts.force_local || (!opts.force_global && is_in_function(state));
    let mut status = ExitStatus::SUCCESS;

    for arg in rest {
        let (name_b, val_opt) = split_name_val(arg.as_bytes());
        if !is_valid_ident(name_b) {
            write_stderr(
                world,
                cmd_name,
                &format!("not valid identifier: {}", String::from_utf8_lossy(name_b)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        let sym = state.intern(name_b);

        if opts.nameref {
            if let Some(target_b) = val_opt {
                let target = state.intern(target_b);
                state.scopes.declare_nameref(sym, target, opts.add_flags);
            }
            continue;
        }

        let initial_val = match val_opt {
            Some(v) => Some(if opts.assoc {
                Value::AssocArray(FxHashMap::default())
            } else if opts.array {
                Value::DenseArray(vec![SmallBytes::from_slice(v)])
            } else {
                Value::Scalar(SmallBytes::from_slice(v))
            }),
            None => {
                if opts.assoc {
                    Some(Value::AssocArray(FxHashMap::default()))
                } else if opts.array {
                    let existing_is_arr = state
                        .scopes
                        .get(sym, state.policy.scope_mode)
                        .and_then(|s| s.value.as_ref())
                        .is_some_and(Value::is_array);
                    if existing_is_arr && !make_local {
                        None
                    } else {
                        Some(Value::DenseArray(Vec::new()))
                    }
                } else {
                    None
                }
            }
        };

        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.scopes.frames[target_frame].find_slot(sym).is_some();
            let val_to_set = match initial_val {
                Some(v) => Some(v),
                None if exists_in_local => None,
                None if name_b == b"OPTIND" => Some(Value::Integer(1)),
                None if opts.add_flags.contains(VarFlags::INTEGER) => Some(Value::Integer(0)),
                None if opts.add_flags.contains(VarFlags::FLOAT) => Some(Value::Float(0.0)),
                None => Some(Value::Scalar(SmallBytes::empty())),
            };
            if let Err(err) = state.scopes.declare_local(sym, val_to_set, opts.add_flags) {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
            if !opts.remove_flags.is_empty() {
                let _ = update_slot_flags(state, sym, VarFlags::empty(), opts.remove_flags, true);
            }
        } else {
            let mode = state.policy.scope_mode;
            let already_exists = state.scopes.get(sym, mode).is_some();
            if let Some(val) = initial_val {
                let policy = state.policy.clone();
                let scope = if opts.force_global {
                    AssignScope::Global
                } else {
                    AssignScope::Default
                };
                if let Err(err) = state.scopes.set_var(sym, val, scope, &policy) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else if !already_exists {
                let default_val = if opts.add_flags.contains(VarFlags::INTEGER) {
                    Some(Value::Integer(0))
                } else if opts.add_flags.contains(VarFlags::FLOAT) {
                    Some(Value::Float(0.0))
                } else {
                    None
                };
                if let Some(v) = default_val {
                    let policy = state.policy.clone();
                    let _ = state.scopes.set_var(sym, v, AssignScope::Global, &policy);
                } else {
                    let slot = VarSlot::new(sym, None, opts.add_flags);
                    state.scopes.frames[GLOBAL_FRAME_IDX]
                        .slots
                        .push(ScopeCell::Slot(slot));
                    state.scopes.frames[GLOBAL_FRAME_IDX].index = None;
                    state.scopes.frames[GLOBAL_FRAME_IDX].ensure_index();
                }
            }
            if (!opts.add_flags.is_empty() || !opts.remove_flags.is_empty())
                && let Err(err) =
                    update_slot_flags(state, sym, opts.add_flags, opts.remove_flags, false)
            {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
        }

        if name_b == b"PATH" {
            state.path_cache.clear();
        }
    }

    Ok(status)
}

fn local_frame_idx(state: &ShellState) -> usize {
    for (idx, frame) in state.scopes.frames.iter().enumerate().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            return idx;
        }
    }
    GLOBAL_FRAME_IDX
}

fn update_slot_flags(
    state: &mut ShellState,
    sym: Symbol,
    add: VarFlags,
    remove: VarFlags,
    local_only: bool,
) -> Result<(), VmError> {
    let target_loc = if local_only {
        let fi = local_frame_idx(state);
        state.scopes.frames[fi].find_slot(sym).map(|si| (fi, si))
    } else {
        let mut found = None;
        for (fi, frame) in state.scopes.frames.iter().enumerate().rev() {
            if let Some(si) = frame.find_slot(sym) {
                found = Some((fi, si));
                break;
            }
        }
        found
    };
    let Some((fi, si)) = target_loc else {
        return Ok(());
    };
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        if slot.flags.contains(VarFlags::READONLY) && !remove.is_empty() {
            return Err(VmError::State(osh_state::StateError::ReadonlyVariable {
                name: sym,
            }));
        }
        slot.flags |= add;
        slot.flags.remove(remove);
        if let Some(ref mut val) = slot.value {
            if slot.flags.contains(VarFlags::INTEGER) {
                *val = Value::Integer(val.to_int());
            } else if slot.flags.contains(VarFlags::FLOAT) {
                *val = Value::Float(val.to_float());
            }
            if slot
                .flags
                .intersects(VarFlags::LOWERCASE | VarFlags::UPPERCASE)
            {
                *val = val.apply_case_flags(slot.flags);
            }
            if slot.flags.contains(VarFlags::UNIQUE) {
                val.apply_unique();
            }
        }
    }
    Ok(())
}

fn split_name_val(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    match bytes.iter().position(|&b| b == b'=') {
        Some(pos) => (&bytes[..pos], Some(&bytes[pos + 1..])),
        None => (bytes, None),
    }
}

pub(super) fn print_vars_matching<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    required: VarFlags,
    filter_names: Option<&[&[u8]]>,
    prefix: &str,
) -> Result<ExitStatus, VmError> {
    let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
    for frame in &state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell {
                visible.insert(slot.name, Some(slot));
            }
        }
    }
    let mut entries: Vec<(&[u8], &VarSlot)> = Vec::new();
    for slot in visible.into_values().flatten() {
        if !slot.flags.contains(required) || slot.flags.contains(VarFlags::HIDE) {
            continue;
        }
        let Some(name) = state.interner.try_resolve(slot.name) else {
            continue;
        };
        if let Some(names) = filter_names
            && !names.contains(&name)
        {
            continue;
        }
        entries.push((name, slot));
    }
    entries.sort_unstable_by_key(|(name, _)| *name);

    let mut out = Vec::new();
    for (name, slot) in entries {
        out.extend_from_slice(prefix.as_bytes());
        out.extend_from_slice(name);
        if let Some(ref val) = slot.value {
            out.push(b'=');
            let scalar = val.to_scalar_bytes(b' ');
            out.extend_from_slice(&single_quote_bytes(scalar.as_bytes()));
        }
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn list_functions<W: OsWorld>(
    names: &[SmallBytes],
    names_only: bool,
    pattern_mode: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list: Vec<&[u8]> = Vec::new();
    if names.is_empty() || pattern_mode {
        let mut all_names: Vec<&[u8]> = Vec::new();
        for (&sym, _) in state.functions.iter() {
            if let Some(n) = state.interner.try_resolve(sym) {
                all_names.push(n);
            }
        }
        for (&sym, _) in state.autoloads.iter() {
            if !state.functions.contains(sym)
                && let Some(n) = state.interner.try_resolve(sym)
            {
                all_names.push(n);
            }
        }
        all_names.sort_unstable();
        if pattern_mode && !names.is_empty() {
            let pat_opts = osh_pattern::PatternOpts {
                extended_glob: state.syntax.extended_glob,
                ksh_glob: state.syntax.ksh_glob,
                nocase: state.policy.glob_nocase,
            };
            for pat_arg in names {
                let pat = osh_pattern::compile_pattern_bytes(pat_arg.as_bytes(), pat_opts);
                for &n in &all_names {
                    if pat.is_match(n) {
                        list.push(n);
                    }
                }
            }
        } else {
            list = all_names;
        }
    } else {
        for n in names {
            if let Some(sym) = state.interner.lookup(n.as_bytes())
                && (state.functions.contains(sym) || state.autoloads.contains(sym))
            {
                list.push(n.as_bytes());
            } else {
                return Ok(ExitStatus::FAILURE);
            }
        }
    }
    let mut out = Vec::new();
    for n in list {
        out.extend_from_slice(n);
        if names_only {
            out.push(b'\n');
        } else {
            out.extend_from_slice(b" () {\n\t# function\n}\n");
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}
