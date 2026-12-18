//! `comparguments` and `compvalues` builtins (`zsh/computil`).
//!
//! Bridges Zsh's `_arguments` completion function to the [`spec::CaDef`] parser
//! and [`walk::evaluate_comparguments`] command-line evaluator.

mod excl;
mod opts;
mod spec;
mod walk;

use std::sync::Arc;

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use super::{read_comp_array, read_comp_int, read_comp_scalar, set_comp_array, set_comp_scalar};
use spec::parse_cadef;
use walk::evaluate_comparguments;

/// `comparguments -i|-I|-D|-O|-s|-L|-W|-M|-a|-n ...`
pub(crate) fn builtin_comparguments<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.comp.as_deref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let Some(mode) = args.first().map(SmallBytes::as_bytes) else {
        return Ok(ExitStatus::FAILURE);
    };
    let rest = &args[1..];

    match mode {
        b"-i" | b"-I" => {
            let def = parse_cadef(rest, mode == b"-I");
            let words = read_comp_array(state, b"words");
            let current = read_comp_int(state, b"CURRENT").max(1) as usize;
            let prefix = read_comp_scalar(state, b"PREFIX");
            // `_arguments` sets local `alwopt=arg` when `-W` was given on `_arguments`.
            let allow_opt_with_arg = read_comp_scalar(state, b"alwopt").as_bytes() == b"arg";
            let computed = evaluate_comparguments(
                &def,
                &words,
                current,
                prefix.as_bytes(),
                allow_opt_with_arg,
            );
            if computed.init_failed {
                state.comp_mut().session.arguments = None;
                return Ok(ExitStatus::FAILURE);
            }
            state.comp_mut().session.arguments = Some(computed);
            Ok(ExitStatus::SUCCESS)
        }
        b"-D" => {
            let (Some(d_var), Some(a_var), Some(s_var)) = (rest.first(), rest.get(1), rest.get(2))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(st) = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.clone())
            else {
                return Ok(ExitStatus::FAILURE);
            };
            if st.descrs.is_empty() {
                return Ok(ExitStatus::FAILURE);
            }
            if st.prefix_strip_len > 0 {
                let prefix = read_comp_scalar(state, b"PREFIX");
                let iprefix = read_comp_scalar(state, b"IPREFIX");
                let cut = st.prefix_strip_len.min(prefix.len());
                let mut new_ipre = Vec::with_capacity(iprefix.len() + cut);
                new_ipre.extend_from_slice(iprefix.as_bytes());
                new_ipre.extend_from_slice(&prefix.as_bytes()[..cut]);
                set_comp_scalar(state, b"IPREFIX", SmallBytes::from(new_ipre));
                set_comp_scalar(
                    state,
                    b"PREFIX",
                    SmallBytes::from_slice(&prefix.as_bytes()[cut..]),
                );
            }
            if let Some((start, end)) = st.words_slice {
                let words = read_comp_array(state, b"words");
                let current = read_comp_int(state, b"CURRENT").max(1) as usize;
                let s = start.min(words.len());
                let e = end.min(words.len()).max(s);
                let sliced = words[s..e].to_vec();
                let new_cur = current.saturating_sub(s).max(1);
                set_comp_array(state, b"words", sliced);
                let cur_sym = state.intern(b"CURRENT");
                let policy = Arc::clone(&state.policy);
                let _ = state.scopes.set_var(
                    cur_sym,
                    Value::Integer(new_cur as i64),
                    AssignScope::Default,
                    &policy,
                );
            }
            set_comp_array(state, d_var.as_bytes(), st.descrs);
            set_comp_array(state, a_var.as_bytes(), st.actions);
            set_comp_array(state, s_var.as_bytes(), st.subcs);
            Ok(ExitStatus::SUCCESS)
        }
        b"-O" => {
            let (Some(n_var), Some(d_var), Some(od_var), Some(e_var)) =
                (rest.first(), rest.get(1), rest.get(2), rest.get(3))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(st) = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.clone())
            else {
                return Ok(ExitStatus::FAILURE);
            };
            if st.exact_opt_only {
                return Ok(ExitStatus(2));
            }
            if !st.allow_opts {
                return Ok(ExitStatus::FAILURE);
            }
            set_comp_array(state, n_var.as_bytes(), st.opt_next);
            set_comp_array(state, d_var.as_bytes(), st.opt_direct);
            set_comp_array(state, od_var.as_bytes(), st.opt_odirect);
            set_comp_array(state, e_var.as_bytes(), st.opt_equal);
            Ok(ExitStatus::SUCCESS)
        }
        b"-s" => {
            let Some(var) = rest.first() else {
                return Ok(ExitStatus::FAILURE);
            };
            let mode_val = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.as_ref())
                .and_then(|st| st.single_mode.clone());
            if let Some(m) = mode_val {
                set_comp_scalar(state, var.as_bytes(), m);
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-L" => {
            let (Some(opt_name), Some(d_var), Some(a_var), Some(s_var)) =
                (rest.first(), rest.get(1), rest.get(2), rest.get(3))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let found = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.as_ref())
                .and_then(|st| st.opt_first_arg.get(opt_name).cloned());
            if let Some((msg, act, subc)) = found {
                set_comp_array(state, d_var.as_bytes(), vec![msg]);
                set_comp_array(state, a_var.as_bytes(), vec![act]);
                set_comp_array(state, s_var.as_bytes(), vec![subc]);
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-W" => {
            let (Some(line_var), Some(opt_args_var)) = (rest.first(), rest.get(1)) else {
                return Ok(ExitStatus::FAILURE);
            };
            let use_nul = rest.get(2).is_some_and(|a| a.as_bytes() == b"1");
            let Some(st) = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.clone())
            else {
                return Ok(ExitStatus::FAILURE);
            };
            set_comp_array(state, line_var.as_bytes(), st.line_args);
            let mut assoc: FxHashMap<SmallBytes, SmallBytes> = FxHashMap::default();
            for (k, vals) in st.opt_args {
                let joined = join_opt_args(&vals, use_nul);
                assoc.insert(k, joined);
            }
            let sym = state.intern(opt_args_var.as_bytes());
            let policy = Arc::clone(&state.policy);
            let _ = state.scopes.set_var(
                sym,
                Value::AssocArray(Box::new(assoc)),
                AssignScope::Default,
                &policy,
            );
            Ok(ExitStatus::SUCCESS)
        }
        b"-M" => {
            if let Some(var) = rest.first() {
                let m = state
                    .comp
                    .as_deref()
                    .and_then(|c| c.session.arguments.as_ref())
                    .map_or_else(SmallBytes::empty, |st| st.matcher.clone());
                set_comp_scalar(state, var.as_bytes(), m);
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"-a" => {
            let has_normal = state
                .comp
                .as_deref()
                .and_then(|c| c.session.arguments.as_ref())
                .is_some_and(|st| st.has_normal_args);
            Ok(if has_normal {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        b"-n" => {
            if let Some(var) = rest.first() {
                let idx = state
                    .comp
                    .as_deref()
                    .and_then(|c| c.session.arguments.as_ref())
                    .and_then(|st| st.normarg_idx)
                    .map_or(-1i64, |i| i as i64);
                let sym = state.intern(var.as_bytes());
                let policy = Arc::clone(&state.policy);
                let _ =
                    state
                        .scopes
                        .set_var(sym, Value::Integer(idx), AssignScope::Default, &policy);
            }
            Ok(ExitStatus::SUCCESS)
        }
        _ => Ok(ExitStatus::FAILURE),
    }
}

/// Joins option arguments for `$opt_args[opt]`:
/// - `use_nul == false`: escapes `\` -> `\\` and `:` -> `\:`, joined by `:`.
/// - `use_nul == true` (`_arguments -0`): raw bytes joined by `\0`.
fn join_opt_args(vals: &[SmallBytes], use_nul: bool) -> SmallBytes {
    if vals.is_empty() {
        return SmallBytes::empty();
    }
    let mut out = Vec::new();
    for (idx, v) in vals.iter().enumerate() {
        if idx > 0 {
            out.push(if use_nul { 0 } else { b':' });
        }
        if use_nul {
            out.extend_from_slice(v.as_bytes());
        } else {
            for &b in v.as_bytes() {
                if b == b':' || b == b'\\' {
                    out.push(b'\\');
                }
                out.push(b);
            }
        }
    }
    SmallBytes::from(out)
}

/// `compvalues` placeholder returning failure outside active values state.
pub(crate) fn builtin_compvalues<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::FAILURE)
}
