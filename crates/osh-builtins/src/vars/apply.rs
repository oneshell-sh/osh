//! Helpers for `typeset` option parsing, subscript assignment, and slot flag updates.

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ShellState, Value, VarFlags, VarSlot, adopt_text_base};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, StoreAttr, VmError};

pub(super) use super::slot_ops::{
    find_slot_location, local_frame_idx, report_var_state_err, report_var_state_err_opts,
    report_var_vm_err, update_slot_flags,
};

use super::format::format_var_assign_only;
use super::subscript::{
    apply_typeset_subscript, exec_quoted_compound_array, split_bash_subscript, split_name_val_bash,
};
use super::tied::{
    check_local_special_decl, ensure_special_tied_initialized, materialize_unhidden_lazy_special,
    special_tied_peer,
};
use crate::util::{is_valid_ident, write_all_fd, write_builtin_stderr, write_shell_stderr};

#[derive(Default, Clone)]
pub(super) struct TypesetOpts {
    pub(super) add_flags: VarFlags,
    pub(super) remove_flags: VarFlags,
    pub(super) int_base: Option<u8>,
    pub(super) float_fixed: Option<bool>,
    pub(super) float_prec: Option<u8>,
    pub(super) justify_width: Option<u16>,
    pub(super) global_flag: Option<bool>,
    pub(super) force_local: bool,
    pub(super) inherit: bool,
    pub(super) has_attr_flags: bool,
    pub(super) array: bool,
    pub(super) assoc: bool,
    pub(super) tied: bool,
    pub(super) untie_error: bool,
    pub(super) nameref: bool,
    pub(super) remove_nameref: bool,
    pub(super) print_mode: bool,
    pub(super) print_one_per_line: bool,
    pub(super) functions: bool,
    pub(super) functions_names_only: bool,
    pub(super) func_tab_spaces: Option<usize>,
    pub(super) func_trace: Option<bool>,
    pub(super) func_trace_local: Option<bool>,
    pub(super) func_warn_nested: Option<bool>,
    pub(super) func_autoload_zsh: Option<bool>,
    pub(super) func_autoload_ksh: Option<bool>,
    pub(super) pattern_mode: bool,
    pub(super) pattern_plus: bool,
    pub(super) unexport: bool,
}

impl TypesetOpts {
    /// The attributes of a variable that had `old` once these options apply.
    pub(super) const fn applied_to(&self, old: VarFlags) -> VarFlags {
        old.union(self.add_flags).difference(self.remove_flags)
    }

    /// Why Bash refuses these options for a variable that is an array already.
    pub(super) const fn array_conflict(&self, indexed: bool, assoc: bool) -> Option<&'static str> {
        if self.assoc && indexed && !assoc {
            Some("cannot convert indexed to associative array")
        } else if self.array && assoc {
            Some("cannot convert associative to indexed array")
        } else if (indexed && self.remove_flags.contains(VarFlags::ARRAY))
            || (assoc && self.remove_flags.contains(VarFlags::ASSOC))
        {
            Some("cannot destroy array variables in this way")
        } else {
            None
        }
    }

    pub(super) fn format_flag_masks(&self) -> (VarFlags, VarFlags) {
        let mut add = self
            .int_base
            .map_or(VarFlags::empty(), VarFlags::of_int_base);
        if let Some(fixed) = self.float_fixed {
            add |= VarFlags::of_float_format(fixed, self.float_prec);
        }
        let mut clear = self.remove_flags;
        if self.int_base.is_some() {
            clear |= VarFlags::INT_BASE | VarFlags::FIXED;
        }
        if self.float_fixed.is_some() {
            clear |= VarFlags::FIXED;
        }
        if self.float_prec.is_some() {
            clear |= VarFlags::PRECISION;
        }
        (add, clear)
    }
}

/// Global frame index inside `ScopeStack::frames`.
pub(super) const GLOBAL_FRAME_IDX: usize = 0;

/// The text that the bare name of a variable stands for, which is element 0 of an array.
fn named_element(value: &Value) -> Option<SmallBytes> {
    match value {
        Value::AssocArray(_) => value.get_assoc(b"0"),
        Value::SparseArray(_) => value.get_indexed(0, ArrayBase::ZeroBased),
        _ => Some(value.to_scalar_bytes(b' ')),
    }
}

pub(super) fn split_name_val(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    match bytes.iter().position(|&b| b == b'=') {
        Some(pos) => (&bytes[..pos], Some(&bytes[pos + 1..])),
        None => (bytes, None),
    }
}

pub(super) fn apply_typeset_args<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let dialect = state.core.options.dialect;
    let is_bash = dialect == DialectId::Bash;
    let assoc_noexpand = is_bash && state.get_bash_shopt("assoc_expand_once") == Some(true);
    let typeset_to_unset = state.core.options.get(osh_core::OptId::TypesetToUnset) || is_bash;
    let typeset_silent = state.core.options.get(osh_core::OptId::TypesetSilent);
    let mut status = ExitStatus::SUCCESS;

    for arg in rest {
        let (mut name_b, val_opt) = if is_bash {
            split_name_val_bash(arg.as_bytes(), assoc_noexpand)
        } else {
            split_name_val(arg.as_bytes())
        };
        let (nb, append) = match name_b.strip_suffix(b"+") {
            Some(name) if is_bash && val_opt.is_some() => (name, true),
            _ => (name_b, false),
        };
        name_b = nb;
        let mut opts_owned;
        let mut opts = opts;
        let sub_match = if is_bash {
            split_bash_subscript(name_b, assoc_noexpand)
        } else {
            osh_core::split_subscript(name_b).filter(|(b, _)| is_valid_ident(b))
        };
        if let Some((base, subscript)) = sub_match
            && !(is_bash && (opts.nameref || matches!(cmd_name, "export" | "readonly")))
        {
            if is_bash && val_opt.is_none() {
                if subscript.is_empty() {
                    write_shell_stderr(
                        state,
                        world,
                        &format!("{}[]: bad array subscript", String::from_utf8_lossy(base)),
                    );
                    status = ExitStatus::FAILURE;
                    continue;
                }
                name_b = base;
                if !opts.assoc {
                    opts_owned = opts.clone();
                    opts_owned.array = true;
                    opts_owned.add_flags |= VarFlags::ARRAY;
                    opts = &opts_owned;
                }
            } else if let Some(v) = val_opt
                && is_bash
                && (opts.array || opts.assoc)
                && v.starts_with(b"(")
                && v.ends_with(b")")
            {
                name_b = base;
            } else {
                if is_bash
                    && let Some(v) = val_opt
                    && !opts.array
                    && !opts.assoc
                    && v.starts_with(b"(")
                    && v.ends_with(b")")
                {
                    let already_arr = state.core.interner.lookup(base).is_some_and(|sym| {
                        find_slot_location(state, sym, make_local).is_some_and(|(fi, si)| {
                            matches!(
                                &state.core.scopes.frames[fi].slots[si],
                                ScopeCell::Slot(s) if s.flags.intersects(VarFlags::ARRAY | VarFlags::ASSOC)
                                    || s.value.as_ref().is_some_and(Value::is_array)
                            )
                        })
                    });
                    if !already_arr {
                        write_shell_stderr(
                            state,
                            world,
                            &format!(
                                "warning: {}: quoted compound array assignment deprecated",
                                String::from_utf8_lossy(arg.as_bytes())
                            ),
                        );
                    }
                }
                if !apply_typeset_subscript(
                    cmd_name,
                    base,
                    subscript,
                    val_opt.unwrap_or(b""),
                    append,
                    opts,
                    make_local,
                    state,
                    world,
                    host,
                )? {
                    status = ExitStatus::FAILURE;
                } else if is_bash {
                    let sym = state.intern(base);
                    let (add, remove) = (opts.add_flags, opts.remove_flags);
                    update_slot_flags(state, sym, add, remove, None, make_local)?;
                }
                continue;
            }
        }
        if !is_valid_ident(name_b) && !(is_bash && opts.nameref) {
            let tb = if is_bash && val_opt.is_none() {
                arg.as_bytes()
            } else {
                name_b
            };
            super::nameref::report_invalid_ident(state, world, cmd_name, tb, name_b);
            if is_bash
                && matches!(cmd_name, "readonly" | "export")
                && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                    || state.core.options.get(osh_core::OptId::BashPosix))
            {
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            status = ExitStatus::FAILURE;
            continue;
        }

        if !make_local && !opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
            ensure_special_tied_initialized(state, name_b);
        }

        if is_bash && !opts.nameref && name_b == b"RANDOM" {
            if let Some(v) = val_opt {
                let n = if opts.add_flags.contains(VarFlags::INTEGER) {
                    host.eval_arith(state, world, v)?.to_int()
                } else {
                    std::str::from_utf8(v.trim_ascii())
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                };
                state.core.rng.bash.seed(n as u32);
            }
            continue;
        }
        if is_bash && !opts.nameref && name_b == b"POSIXLY_CORRECT" && val_opt.is_some() {
            state.set_bash_option("posix", true);
        }

        let sym = state.intern(name_b);
        let resolved_name_buf: SmallBytes;
        if is_bash {
            let Some(next_name) = super::nameref::process_bash_nameref(
                cmd_name,
                name_b,
                val_opt,
                append,
                opts,
                make_local,
                state,
                world,
                host,
                &mut status,
            )?
            else {
                continue;
            };
            if next_name.as_bytes() != name_b {
                resolved_name_buf = next_name;
                name_b = resolved_name_buf.as_bytes();
                if !is_valid_ident(name_b) {
                    super::nameref::report_invalid_ident(state, world, cmd_name, name_b, name_b);
                    if is_bash
                        && matches!(cmd_name, "readonly" | "export")
                        && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                            || state.core.options.get(osh_core::OptId::BashPosix))
                    {
                        return Err(VmError::Exit(ExitStatus::FAILURE));
                    }
                    status = ExitStatus::FAILURE;
                    continue;
                }
            }
        } else if opts.nameref {
            if let Some(target_b) = val_opt {
                super::bash_format::declare_nameref_arg(state, sym, target_b, opts.add_flags);
            }
            continue;
        }
        let sym = state.intern(name_b);

        let existing_in_target = if make_local {
            let tf = local_frame_idx(state);
            state.core.scopes.frames[tf].find_slot(sym).and_then(|si| {
                match &state.core.scopes.frames[tf].slots[si] {
                    ScopeCell::Slot(s) => Some(s),
                    _ => None,
                }
            })
        } else {
            state.core.scopes.get(sym)
        };

        if val_opt.is_none()
            && !opts.has_attr_flags
            && opts.add_flags.is_empty()
            && opts.remove_flags.is_empty()
            && opts.global_flag.is_none()
            && !typeset_silent
            && state.core.options.dialect != osh_core::DialectId::Bash
            && matches!(cmd_name, "typeset" | "declare" | "local")
            && let Some(slot) = existing_in_target
        {
            let mut out = Vec::new();
            format_var_assign_only(state, name_b, slot, &mut out);
            write_all_fd(world, Fd::STDOUT, &out)?;
            continue;
        }
        let mut existing_is_assoc = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ASSOC) || matches!(s.value, Some(Value::AssocArray(_)))
        });
        let mut existing_is_arr = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ARRAY)
                || matches!(s.value, Some(Value::DenseArray(_) | Value::SparseArray(_)))
        });
        if is_bash && make_local && existing_in_target.is_none() {
            if super::inherit::check_local_outer_readonly(cmd_name, name_b, sym, state, world) {
                status = ExitStatus::FAILURE;
                continue;
            }
            match super::inherit::check_outer_inherit_conflict(
                cmd_name, name_b, sym, opts, state, world,
            ) {
                Ok((o_arr, o_assoc)) => {
                    existing_is_arr = o_arr;
                    existing_is_assoc = o_assoc;
                }
                Err(st) => {
                    status = st;
                    continue;
                }
            }
        }
        let existing_is_private =
            existing_in_target.is_some_and(|s| s.flags.contains(VarFlags::PRIVATE));
        let appended_to = existing_in_target
            .filter(|_| append)
            .and_then(|slot| slot.value.as_ref())
            .and_then(named_element);
        let exists_in_target_slot = existing_in_target.is_some();
        let old_flags = existing_in_target.map_or(VarFlags::empty(), |s| s.flags);

        if make_local
            && existing_is_private
            && !opts.add_flags.contains(VarFlags::PRIVATE)
            && (((existing_is_arr || existing_is_assoc)
                && !opts.array
                && !opts.assoc
                && val_opt.is_some())
                || (opts.array && !existing_is_arr)
                || (opts.assoc && !existing_is_assoc))
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{}: inconsistent type for assignment",
                    String::from_utf8_lossy(name_b)
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        }

        if is_bash
            && old_flags.contains(VarFlags::READONLY)
            && (val_opt.is_some()
                || !(opts.remove_flags - VarFlags::EXPORT).is_empty()
                || opts.nameref)
        {
            report_var_state_err_opts(
                state,
                world,
                cmd_name,
                opts.array || opts.assoc,
                &osh_state::StateError::ReadonlyVariable { name: sym },
            );
            if is_bash
                && matches!(cmd_name, "readonly" | "export")
                && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                    || state.core.options.get(osh_core::OptId::BashPosix))
            {
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            status = ExitStatus::FAILURE;
            continue;
        }

        if is_bash && let Some(problem) = opts.array_conflict(existing_is_arr, existing_is_assoc) {
            let name = String::from_utf8_lossy(name_b);
            write_builtin_stderr(state, world, cmd_name, &format!("{name}: {problem}"));
            status = ExitStatus::FAILURE;
            continue;
        }

        if is_bash
            && let Some(v) = val_opt
            && v.starts_with(b"(")
            && v.ends_with(b")")
            && (opts.array
                || opts.assoc
                || (!matches!(cmd_name, "export" | "readonly")
                    && (existing_is_arr || existing_is_assoc)))
        {
            let st = exec_quoted_compound_array(
                cmd_name, name_b, v, append, opts, make_local, state, world, host,
            )?;
            if !st.is_success() {
                status = st;
            }
            continue;
        }

        if is_bash
            && (!make_local || exists_in_target_slot)
            && let Some(v) = val_opt
            && (existing_is_assoc || (existing_is_arr && !opts.assoc))
            && !(v.starts_with(b"(") && v.ends_with(b")"))
        {
            if !apply_typeset_subscript(
                cmd_name, name_b, b"0", v, append, opts, make_local, state, world, host,
            )? {
                status = ExitStatus::FAILURE;
                continue;
            }
            let (fmt_add, effective_remove) = opts.format_flag_masks();
            let effective_add = opts.add_flags | fmt_add;
            if (!effective_add.is_empty()
                || !effective_remove.is_empty()
                || opts.justify_width.is_some())
                && let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    effective_remove,
                    opts.justify_width,
                    make_local,
                )
            {
                report_var_vm_err(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
            continue;
        }

        let is_local_special_arr = make_local
            && !opts.add_flags.contains(VarFlags::HIDE_SPECIAL)
            && !opts.assoc
            && !opts
                .add_flags
                .intersects(VarFlags::INTEGER | VarFlags::FLOAT)
            && matches!(special_tied_peer(state, name_b), Some((_, false)));

        let new_flags = opts.applied_to(old_flags);
        if val_opt.is_some()
            && old_flags.intersects(opts.remove_flags)
            && !old_flags.contains(VarFlags::READONLY)
        {
            // The attributes that go away do not apply to the new value.
            let none = VarFlags::empty();
            update_slot_flags(state, sym, none, opts.remove_flags, None, make_local)?;
        }
        let mut store = |attr: StoreAttr, text: &[u8]| {
            let mut eval = |raw: &[u8]| host.eval_arith(state, world, raw);
            let text = SmallBytes::from_slice(text);
            let joined = match &appended_to {
                Some(old) => attr
                    .element(text, &mut eval)
                    .and_then(|new| attr.join(old.clone(), &new, &mut eval)),
                None => Ok(text),
            };
            joined
                .and_then(|text| attr.scalar(text, eval))
                .map_err(|err| match err {
                    VmError::Arith(msg) if state.core.options.dialect != DialectId::Zsh => {
                        VmError::Arith(format!("{cmd_name}: {msg}"))
                    }
                    err => err,
                })
        };
        let element_attr = StoreAttr::of_elements(new_flags, dialect);
        let initial_val = match val_opt {
            // The value goes to element 0 of an array that exists.
            Some(v) if is_bash && (existing_is_assoc || (existing_is_arr && !opts.assoc)) => {
                Some(store(element_attr, v)?)
            }
            Some(v) if opts.assoc && is_bash => {
                let first = store(element_attr, v)?.to_scalar_bytes(b' ');
                Some(Value::AssocArray(Arc::new(
                    [(SmallBytes::from("0"), first)].into_iter().collect(),
                )))
            }
            Some(_) if opts.assoc => Some(Value::AssocArray(Arc::default())),
            Some(v) if is_local_special_arr && v.is_empty() => Some(Value::DenseArray(Vec::new())),
            Some(v) if opts.array || is_local_special_arr => {
                let first = store(element_attr, v)?.to_scalar_bytes(b' ');
                Some(Value::indexed(vec![first], is_bash))
            }
            Some(v) => Some(store(StoreAttr::of(new_flags, dialect), v)?),
            None if opts.assoc && !existing_is_assoc && !typeset_to_unset => {
                Some(Value::AssocArray(Arc::default()))
            }
            None if opts.array && !existing_is_arr && !typeset_to_unset => {
                Some(Value::DenseArray(Vec::new()))
            }
            None => None,
        };

        if make_local {
            let exists_in_local = exists_in_target_slot;
            if !exists_in_local
                && check_local_special_decl(name_b, sym, val_opt.is_some(), opts, state, world)?
            {
                continue;
            }
            if !exists_in_local
                && is_bash
                && let Some(st) = super::inherit::declare_inherited_local(
                    cmd_name,
                    sym,
                    val_opt,
                    initial_val.clone(),
                    append,
                    opts,
                    is_local_special_arr,
                    state,
                    world,
                )?
            {
                if !st.is_success() {
                    if is_bash
                        && matches!(cmd_name, "readonly" | "export")
                        && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                            || state.core.options.get(osh_core::OptId::BashPosix))
                    {
                        return Err(VmError::Exit(st));
                    }
                    status = st;
                }
                continue;
            }
            let tempenv = if is_bash {
                if !exists_in_local {
                    super::inherit::tempenv_binding_for_local(sym, state)
                } else {
                    super::inherit::own_tempenv_binding(sym, state)
                }
            } else {
                None
            };
            let has_own_tempenv =
                val_opt.is_none() && tempenv.as_ref().is_some_and(|(v, _)| v.is_some());
            let val_to_set = match initial_val {
                Some(v) => Some(v),
                None if has_own_tempenv => tempenv.as_ref().and_then(|(v, _)| v.clone()),
                None if exists_in_local => None,
                None if typeset_to_unset => None,
                None if name_b == b"OPTIND" => Some(Value::Integer(1)),
                None if opts.add_flags.contains(VarFlags::INTEGER) => Some(Value::Integer(0)),
                None if opts.add_flags.contains(VarFlags::FLOAT) => Some(Value::Float(0.0)),
                None if is_local_special_arr => Some(Value::DenseArray(Vec::new())),
                None => Some(Value::Scalar(SmallBytes::empty())),
            };
            let (fmt_add, clear) = opts.format_flag_masks();
            let mut effective_add = opts.add_flags | fmt_add;
            if let Some((_, tflags)) = tempenv {
                effective_add |= tflags;
            }
            if is_local_special_arr {
                effective_add |= VarFlags::ARRAY;
            }
            if exists_in_local && val_to_set.is_none() && (existing_is_assoc || existing_is_arr) {
                if let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    opts.remove_flags,
                    opts.justify_width,
                    true,
                ) {
                    report_var_vm_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else {
                let scopes = &mut state.core.scopes;
                if let Err(err) = scopes.declare_local(sym, val_to_set, effective_add) {
                    report_var_state_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                    continue;
                }
                if !fmt_add.is_empty()
                    || !clear.is_empty()
                    || opts.justify_width.is_some()
                    || opts.add_flags.contains(VarFlags::UNIQUE)
                {
                    let _ = update_slot_flags(state, sym, fmt_add, clear, opts.justify_width, true);
                }
            }
        } else {
            let already_exists = state.core.scopes.get(sym).is_some();
            let is_global_explicit = opts.global_flag == Some(true)
                && state.core.options.dialect == osh_core::DialectId::Bash;
            if is_bash
                && let Some(st) = super::inherit::promote_own_tempenv_for_non_local(
                    cmd_name,
                    sym,
                    val_opt.is_some(),
                    initial_val.clone(),
                    opts,
                    state,
                    world,
                )
            {
                if !st.is_success() {
                    if is_bash
                        && matches!(cmd_name, "readonly" | "export")
                        && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                            || state.core.options.get(osh_core::OptId::BashPosix))
                    {
                        return Err(VmError::Exit(st));
                    }
                    status = st;
                }
                continue;
            }
            let (fmt_add, effective_remove) = opts.format_flag_masks();
            let effective_add = opts.add_flags | fmt_add;
            let mut skip_flag_update = false;
            if let Some(val) = initial_val {
                let policy = state.core.options;
                let scope = if is_global_explicit {
                    AssignScope::Global
                } else {
                    AssignScope::Default
                };
                if let Err(err) = state.core.scopes.set_var(sym, val, scope, &policy) {
                    report_var_state_err(state, world, cmd_name, &err);
                    if is_bash
                        && matches!(cmd_name, "readonly" | "export")
                        && (state.core.options.get(osh_core::OptId::PosixBuiltins)
                            || state.core.options.get(osh_core::OptId::BashPosix))
                    {
                        return Err(VmError::Exit(ExitStatus::FAILURE));
                    }
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else if !already_exists {
                if opts.remove_flags.contains(VarFlags::HIDE_SPECIAL)
                    && materialize_unhidden_lazy_special(name_b, false, state, world)
                {
                    continue;
                }
                let default_val = if typeset_to_unset {
                    None
                } else if opts.add_flags.contains(VarFlags::INTEGER) {
                    Some(Value::Integer(0))
                } else if opts.add_flags.contains(VarFlags::FLOAT) {
                    Some(Value::Float(0.0))
                } else if opts.add_flags.contains(VarFlags::READONLY)
                    && state.core.options.get(osh_core::OptId::PosixBuiltins)
                {
                    None
                } else {
                    Some(Value::Scalar(SmallBytes::empty()))
                };
                if let Some(v) = default_val {
                    let core = &mut state.core;
                    let _ = core
                        .scopes
                        .set_var(sym, v, AssignScope::Global, &core.options);
                } else {
                    let mut slot =
                        VarSlot::new(sym, None, effective_add.difference(effective_remove));
                    slot.justify_width = opts.justify_width.unwrap_or(0);
                    state.core.scopes.frames[GLOBAL_FRAME_IDX].put_slot(slot);
                    skip_flag_update = true;
                }
            }
            if !skip_flag_update
                && (!effective_add.is_empty()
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
                report_var_vm_err(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
                continue;
            }
        }

        if let Some(text) = val_opt {
            adopt_text_base(state, sym, text);
        }
        if name_b == b"PATH" {
            state.core.path_table.clear();
        } else if is_bash && matches!(name_b, b"BASHOPTS" | b"SHELLOPTS") {
            super::bash_set::refresh_exported_bash_opt_var(state, name_b);
        }
        if is_bash
            && opts.assoc
            && !existing_is_assoc
            && exists_in_target_slot
            && !state.core.scopes.bash_assoc_default_buckets.contains(&sym)
        {
            state.core.scopes.bash_assoc_default_buckets.push(sym);
        }
    }

    Ok(status)
}
