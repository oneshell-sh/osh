//! `comparguments` and `compvalues` builtins (`zsh/computil`).
//!
//! Currently implements positional argument specs (`-i`/`-I`/`-D`); full option/exclusion/state
//! handling will be expanded here in Wave 37 for `Y03arguments.ztst`.

use osh_core::{ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_state::comp_state::{CompArgSpec, CompArgumentsState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::{read_comp_int, set_comp_array};

/// `comparguments -i|-I|-D|-O|-L|-M|-W|-C|-a|-s|-w|-S|-R ...`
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
            // `comparguments -i <autodesc> [singopt flags...] [:] <specs...>`
            let mut spec_start = if mode == b"-I" { 2 } else { 1 };
            while let Some(tok) = rest.get(spec_start).map(SmallBytes::as_bytes) {
                if matches!(tok, b"-s" | b"-S" | b"-w" | b"-W" | b"-C") {
                    spec_start += 1;
                } else if tok == b":" {
                    spec_start += 1;
                    break;
                } else {
                    break;
                }
            }
            let raw_specs = rest.get(spec_start..).unwrap_or(&[]);
            let mut arg_specs = Vec::new();
            let mut next_pos = 1usize;
            for sp in raw_specs {
                let b = sp.as_bytes();
                if b.starts_with(b":")
                    || b.starts_with(b"*:")
                    || b.first().is_some_and(u8::is_ascii_digit)
                {
                    let mut parts = b.splitn(3, |&c| c == b':');
                    let head = parts.next().unwrap_or(b"");
                    let msg = parts.next().unwrap_or(b"");
                    let act = parts.next().unwrap_or(b"");
                    let pos = if head.starts_with(b"*") {
                        None
                    } else if !head.is_empty() {
                        std::str::from_utf8(head).ok().and_then(|s| s.parse().ok())
                    } else {
                        let p = next_pos;
                        next_pos += 1;
                        Some(p)
                    };
                    arg_specs.push(CompArgSpec {
                        pos,
                        message: SmallBytes::from_slice(msg),
                        action: SmallBytes::from_slice(act),
                        rest_mode: 0,
                    });
                }
            }
            let current = read_comp_int(state, b"CURRENT").max(1) as usize;
            let cur_arg_index = current.saturating_sub(1);
            state.comp_mut().session.arguments = Some(CompArgumentsState {
                cur_arg_index,
                specs: arg_specs,
                ..CompArgumentsState::default()
            });
            Ok(ExitStatus::SUCCESS)
        }
        b"-D" => {
            // `comparguments -D <descrs_var> <actions_var> <subcs_var>`
            let (Some(d_var), Some(a_var), Some(s_var)) = (rest.first(), rest.get(1), rest.get(2))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let found = state.comp_mut().session.arguments.as_mut().and_then(|st| {
                if st.done {
                    return None;
                }
                let pos = st.cur_arg_index;
                let spec = st
                    .specs
                    .iter()
                    .find(|s| s.pos == Some(pos) || s.pos.is_none())
                    .cloned()?;
                st.done = true;
                Some(spec)
            });
            if let Some(spec) = found {
                let subc = match spec.pos {
                    Some(p) => SmallBytes::from(format!("argument-{p}")),
                    None => SmallBytes::from("argument-rest"),
                };
                set_comp_array(state, d_var.as_bytes(), vec![spec.message]);
                set_comp_array(state, a_var.as_bytes(), vec![spec.action]);
                set_comp_array(state, s_var.as_bytes(), vec![subc]);
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-O" | b"-L" | b"-M" | b"-W" | b"-C" | b"-a" | b"-s" | b"-w" | b"-S" | b"-R" => {
            Ok(ExitStatus::FAILURE)
        }
        _ => Ok(ExitStatus::FAILURE),
    }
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
