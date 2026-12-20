//! Variable listings of the Bash dialect: `declare -p`, `export`, `readonly`, `local` and `set`.

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_state::{Message, ScopeCell, ScopeFrame, ShellState, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

use super::TypesetOpts;
use super::bash_format::{
    format_bash_assignment, format_bash_declare_p_nameref, format_bash_declare_p_slot,
    is_assoc_slot, is_indexed_slot,
};
use crate::util::{write_all_fd, write_builtin_stderr};

/// Which variables `declare -p` and its relatives list without names.
pub(super) struct Selection {
    /// Any one of these attributes is enough. With none of them, every variable is listed.
    attributes: VarFlags,
    indexed_only: bool,
    assoc_only: bool,
    namerefs: bool,
    locals_only: bool,
}

impl Selection {
    pub(super) fn from_options(cmd_name: &str, opts: &TypesetOpts) -> Self {
        let mut attributes = opts.add_flags
            & (VarFlags::EXPORT
                | VarFlags::READONLY
                | VarFlags::INTEGER
                | VarFlags::LOWERCASE
                | VarFlags::UPPERCASE
                | VarFlags::TAGGED);
        match cmd_name {
            "export" => attributes |= VarFlags::EXPORT,
            "readonly" => attributes |= VarFlags::READONLY,
            _ => {}
        }
        if cmd_name == "local" {
            // `local` lists every local variable, whatever its options are.
            return Self {
                attributes: VarFlags::empty(),
                indexed_only: false,
                assoc_only: false,
                namerefs: false,
                locals_only: true,
            };
        }
        Self {
            attributes,
            indexed_only: opts.array,
            assoc_only: opts.assoc,
            namerefs: opts.nameref,
            locals_only: false,
        }
    }

    pub(super) fn is_everything(&self) -> bool {
        self.has_no_filter() && !self.locals_only
    }

    fn has_no_filter(&self) -> bool {
        self.attributes.is_empty() && !self.indexed_only && !self.assoc_only && !self.namerefs
    }

    fn includes(&self, cell: &ScopeCell) -> bool {
        match cell {
            ScopeCell::Slot(slot) => {
                (self.attributes.is_empty() && !self.namerefs
                    || slot.flags.intersects(self.attributes))
                    && (!self.indexed_only || is_indexed_slot(slot))
                    && (!self.assoc_only || is_assoc_slot(slot))
            }
            ScopeCell::Nameref { flags, .. } => {
                self.has_no_filter() || self.namerefs || flags.intersects(self.attributes)
            }
            ScopeCell::UnsetShadow => false,
        }
    }
}

/// Lists the selected variables as `declare` commands.
pub(super) fn list_declarations<W: OsWorld>(
    selection: &Selection,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let frames = &state.scopes.frames;
    let frames = if selection.locals_only {
        let local = state.scopes.active_local_frame_idx();
        &frames[local..=local]
    } else {
        &frames[..]
    };
    let mut out = Vec::new();
    for (name, cell) in sorted_cells(state, frames) {
        if selection.includes(cell) {
            format_declaration(state, name, cell, &mut out);
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// Lists the variables that have a value as assignments, as `set` does.
pub(crate) fn list_assignments<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut out = Vec::new();
    for (name, cell) in sorted_cells(state, &state.scopes.frames) {
        match cell {
            ScopeCell::Slot(slot) => {
                format_bash_assignment(state.bash_quoter(), name, slot.value.as_ref(), &mut out)
            }
            ScopeCell::Nameref { target, .. } => {
                let target = state.interner.try_resolve(*target).unwrap_or_default();
                out.extend_from_slice(name);
                out.push(b'=');
                out.extend_from_slice(target);
                out.push(b'\n');
            }
            ScopeCell::UnsetShadow => {}
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `declare -p name …`
pub(super) fn print_declarations<W: OsWorld>(
    cmd_name: &str,
    names: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let cells = visible_cells(&state.scopes.frames);
    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let cell = state
            .interner
            .lookup(name.as_bytes())
            .and_then(|sym| cells.get(&sym));
        match cell {
            Some(cell) if !matches!(cell, ScopeCell::UnsetShadow) => {
                let mut out = Vec::new();
                format_declaration(state, name.as_bytes(), cell, &mut out);
                write_all_fd(world, Fd::STDOUT, &out)?;
            }
            _ => {
                let name = String::from_utf8_lossy(name.as_bytes());
                let message = state.message(Message::NotFound { name: &name });
                write_builtin_stderr(state, world, cmd_name, &message);
                status = ExitStatus::FAILURE;
            }
        }
    }
    Ok(status)
}

fn format_declaration(state: &ShellState, name: &[u8], cell: &ScopeCell, out: &mut Vec<u8>) {
    match cell {
        ScopeCell::Slot(slot) => format_bash_declare_p_slot(state.bash_quoter(), name, slot, out),
        ScopeCell::Nameref {
            target,
            subscript,
            flags,
        } => format_bash_declare_p_nameref(state, name, *target, subscript.as_ref(), *flags, out),
        ScopeCell::UnsetShadow => {}
    }
}

fn sorted_cells<'a>(
    state: &'a ShellState,
    frames: &'a [ScopeFrame],
) -> Vec<(&'a [u8], &'a ScopeCell)> {
    let mut cells: Vec<_> = visible_cells(frames)
        .into_iter()
        .filter_map(|(sym, cell)| Some((state.interner.try_resolve(sym)?, cell)))
        .collect();
    cells.sort_unstable_by_key(|(name, _)| *name);
    cells
}

/// The innermost cell of each name.
fn visible_cells(frames: &[ScopeFrame]) -> FxHashMap<Symbol, &ScopeCell> {
    frames.iter().flat_map(ScopeFrame::cells).collect()
}
