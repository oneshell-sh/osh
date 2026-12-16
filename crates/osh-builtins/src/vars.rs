//! Variable declaration builtins (`export`, `readonly`, `local`, `typeset`, `declare`,
//! `integer`, `float`) plus option and emulation re-exports.

mod apply;
mod emulate;
pub(crate) mod format;
mod opts;

pub(crate) use emulate::builtin_emulate;
pub(crate) use opts::{
    builtin_set, builtin_setopt, builtin_shift, builtin_unfunction, builtin_unset, builtin_unsetopt,
};

use apply::{
    GLOBAL_FRAME_IDX, apply_typeset_subscript, local_frame_idx, parse_opt_num, split_name_val,
    update_slot_flags,
};
pub(super) use format::print_vars_matching;
use format::{
    FLOAT_FIXED_BIT, FLOAT_PREC_MASK, INT_BASE_MASK, PrintVarMode, encode_float_fmt,
    encode_int_base, list_functions, print_vars_with_mode,
};
use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{is_valid_ident, write_stderr};

#[derive(Default)]
struct TypesetOpts {
    add_flags: VarFlags,
    remove_flags: VarFlags,
    int_base: Option<u8>,
    float_fixed: Option<bool>,
    float_prec: Option<u8>,
    justify_width: Option<u16>,
    force_global: bool,
    force_local: bool,
    array: bool,
    assoc: bool,
    tied: bool,
    untie_error: bool,
    nameref: bool,
    print_mode: bool,
    functions: bool,
    functions_names_only: bool,
    func_trace: Option<bool>,
    func_trace_local: Option<bool>,
    pattern_mode: bool,
    pattern_plus: bool,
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
        let prefix = if state.get_zsh_option("posixbuiltins").unwrap_or(false) {
            "readonly "
        } else {
            "typeset "
        };
        return print_vars_matching(state, world, VarFlags::READONLY, None, prefix);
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
        if b == b"+" {
            opts.pattern_plus = true;
            idx += 1;
            continue;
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
                    if adding {
                        opts.remove_flags |= VarFlags::FLOAT;
                    }
                    if let Some(base) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 2, 36) {
                        if adding {
                            opts.int_base = Some(base as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'F' | b'E' => {
                    let is_fixed = b[ci] == b'F';
                    set_flag(&mut opts, VarFlags::FLOAT, adding);
                    if adding {
                        opts.remove_flags |= VarFlags::INTEGER;
                        opts.float_fixed = Some(is_fixed);
                    }
                    if let Some(p) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 63) {
                        if adding {
                            opts.float_prec = Some(p as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'a' => opts.array = adding,
                b'A' => opts.assoc = adding,
                b'U' => set_flag(&mut opts, VarFlags::UNIQUE, adding),
                b'l' => set_flag(&mut opts, VarFlags::LOWERCASE, adding),
                b'u' => set_flag(&mut opts, VarFlags::UPPERCASE, adding),
                b'H' => set_flag(&mut opts, VarFlags::HIDE, adding),
                b'T' => {
                    if opts.functions {
                        opts.func_trace_local = Some(adding);
                    } else if adding {
                        opts.tied = true;
                    } else {
                        opts.untie_error = true;
                    }
                }
                b'n' => opts.nameref = adding,
                b'p' => opts.print_mode = adding,
                b'f' => {
                    opts.functions = true;
                    if !adding {
                        opts.functions_names_only = true;
                    }
                }
                b'm' => {
                    opts.pattern_mode = true;
                    if !adding {
                        opts.pattern_plus = true;
                    }
                }
                b't' if opts.functions => {
                    opts.func_trace = Some(adding);
                }
                b't' => set_flag(&mut opts, VarFlags::TAGGED, adding),
                b'L' | b'R' | b'Z' => {
                    let flag = match b[ci] {
                        b'L' => VarFlags::LEFT_JUSTIFY,
                        b'R' => VarFlags::RIGHT_JUSTIFY,
                        _ => VarFlags::ZERO_FILL,
                    };
                    set_flag(&mut opts, flag, adding);
                    if adding && flag == VarFlags::LEFT_JUSTIFY {
                        opts.remove_flags |= VarFlags::RIGHT_JUSTIFY;
                    } else if adding && flag == VarFlags::RIGHT_JUSTIFY {
                        opts.remove_flags |= VarFlags::LEFT_JUSTIFY;
                    }
                    if let Some(w) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 65535) {
                        if adding {
                            opts.justify_width = Some(w as u16);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'h' => {}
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
        if (opts.func_trace.is_some() || opts.func_trace_local.is_some())
            && !rest.is_empty()
            && !opts.pattern_mode
        {
            return format::apply_function_trace_flags(
                rest,
                opts.func_trace,
                opts.func_trace_local,
                state,
            );
        }
        return list_functions(
            rest,
            opts.functions_names_only,
            opts.pattern_mode,
            state,
            world,
        );
    }
    if opts.untie_error {
        write_stderr(world, cmd_name, "use unset to remove tied variables");
        return Ok(ExitStatus::FAILURE);
    }
    if opts.tied {
        return handle_tied_typeset(cmd_name, rest, &opts, state, world);
    }
    if opts.pattern_mode && !rest.is_empty() {
        let pats: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        let mode = if opts.print_mode {
            PrintVarMode::PatternPrintP
        } else if opts.pattern_plus {
            PrintVarMode::PatternTypes
        } else {
            PrintVarMode::PatternAssign
        };
        return print_vars_with_mode(state, world, opts.add_flags, Some(&pats), "typeset ", mode);
    }
    if rest.is_empty() {
        let mode = if opts.pattern_plus {
            PrintVarMode::PatternTypes
        } else {
            PrintVarMode::Normal
        };
        return print_vars_with_mode(state, world, opts.add_flags, None, "typeset ", mode);
    }
    if opts.print_mode {
        let names: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        return print_vars_with_mode(
            state,
            world,
            VarFlags::empty(),
            Some(&names),
            "typeset ",
            PrintVarMode::ExplicitPrintP,
        );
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
    if rest.len() > 3 {
        write_stderr(world, cmd_name, "too many arguments for -T");
        return Ok(ExitStatus::FAILURE);
    }
    let (scalar_name, init_val) = split_name_val(rest[0].as_bytes());
    let (array_name, _) = split_name_val(rest[1].as_bytes());
    if !is_valid_ident(scalar_name) || !is_valid_ident(array_name) {
        write_stderr(world, cmd_name, "not valid in this context");
        return Ok(ExitStatus::FAILURE);
    }
    let sep = match rest.get(2) {
        Some(s) => s.as_bytes().first().copied().unwrap_or(0),
        None => b':',
    };
    let local = opts.force_local || (!opts.force_global && is_in_function(state));
    let scalar_sym = state.intern(scalar_name);
    let array_sym = state.intern(array_name);

    state.scopes.tie_vars(scalar_sym, array_sym, sep, local)?;

    if !opts.add_flags.is_empty() {
        update_slot_flags(
            state,
            scalar_sym,
            opts.add_flags,
            opts.remove_flags,
            opts.justify_width,
            local,
        )?;
        update_slot_flags(
            state,
            array_sym,
            opts.add_flags,
            opts.remove_flags,
            opts.justify_width,
            local,
        )?;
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
        if let Some(lb) = name_b.iter().position(|&b| b == b'[')
            && name_b.ends_with(b"]")
            && is_valid_ident(&name_b[..lb])
        {
            if !apply_typeset_subscript(
                cmd_name,
                &name_b[..lb],
                &name_b[lb + 1..name_b.len() - 1],
                val_opt.unwrap_or(b""),
                make_local,
                state,
                world,
            )? {
                status = ExitStatus::FAILURE;
            }
            continue;
        }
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
            } else if opts.add_flags.contains(VarFlags::INTEGER) {
                Value::Integer(Value::Scalar(SmallBytes::from_slice(v)).to_int())
            } else if opts.add_flags.contains(VarFlags::FLOAT) {
                Value::Float(Value::Scalar(SmallBytes::from_slice(v)).to_float())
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
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            if let Err(err) = state.scopes.declare_local(sym, val_to_set, effective_add) {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
            if opts.int_base.is_some()
                || opts.float_fixed.is_some()
                || opts.justify_width.is_some()
                || !opts.remove_flags.is_empty()
                || opts.add_flags.contains(VarFlags::UNIQUE)
            {
                let mut clear = opts.remove_flags;
                if opts.int_base.is_some() {
                    clear |= VarFlags::from_bits_retain(INT_BASE_MASK);
                }
                if opts.float_fixed.is_some() {
                    clear |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
                }
                if opts.float_prec.is_some() {
                    clear |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
                }
                let mut add_b = opts.int_base.map_or(VarFlags::empty(), encode_int_base);
                if let Some(fixed) = opts.float_fixed {
                    add_b |= encode_float_fmt(fixed, opts.float_prec);
                }
                let _ = update_slot_flags(state, sym, add_b, clear, opts.justify_width, true);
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
                } else if opts.add_flags.contains(VarFlags::READONLY)
                    && !state.get_zsh_option("posixbuiltins").unwrap_or(false)
                {
                    Some(Value::Scalar(SmallBytes::empty()))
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
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            let mut effective_remove = opts.remove_flags;
            if opts.int_base.is_some() {
                effective_remove |= VarFlags::from_bits_retain(INT_BASE_MASK);
            }
            if opts.float_fixed.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
            }
            if opts.float_prec.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
            }
            if (!effective_add.is_empty()
                || !effective_remove.is_empty()
                || opts.justify_width.is_some())
                && let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    effective_remove,
                    opts.justify_width,
                    false,
                )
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
