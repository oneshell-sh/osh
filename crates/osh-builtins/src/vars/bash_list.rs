//! Variable listings of the Bash dialect: `declare -p`, `export`, `readonly`, `local` and `set`.

use std::collections::BTreeMap;
use std::sync::Arc;

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_state::{Message, ScopeCell, ScopeFrame, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

use super::TypesetOpts;
use super::bash_format::{
    format_bash_assignment, format_bash_declare_p_nameref, format_bash_declare_p_slot,
    format_bash_declare_p_slot_buckets, is_assoc_slot, is_indexed_slot,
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
    posix_cmd: Option<&'static str>,
}

impl Selection {
    pub(super) fn from_options(cmd_name: &str, opts: &TypesetOpts, state: &ShellState) -> Self {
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
        let posix_cmd = if state.core.options.get(osh_core::OptId::BashPosix) {
            match cmd_name {
                "readonly" => Some("readonly"),
                "export" => Some("export"),
                _ => None,
            }
        } else {
            None
        };
        if cmd_name == "local" {
            // `local` lists every local variable, whatever its options are.
            return Self {
                attributes: VarFlags::empty(),
                indexed_only: false,
                assoc_only: false,
                namerefs: false,
                locals_only: true,
                posix_cmd,
            };
        }
        Self {
            attributes,
            indexed_only: opts.array,
            assoc_only: opts.assoc,
            namerefs: opts.nameref,
            locals_only: false,
            posix_cmd,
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
            ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => false,
        }
    }
}

/// Lists the selected variables as `declare` commands.
pub(super) fn list_declarations<W: OsWorld>(
    selection: &Selection,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let frames = &state.core.scopes.frames;
    let frames = if selection.locals_only {
        let local = state.core.scopes.active_local_frame_idx();
        &frames[local..=local]
    } else {
        &frames[..]
    };
    let mut owned_dynamic: Vec<(&'static [u8], VarSlot)> = Vec::new();
    let visible = sorted_cells(state, frames);
    if !selection.locals_only && selection.attributes.is_empty() {
        let has_name = |target: &[u8]| visible.binary_search_by_key(&target, |(n, _)| *n).is_ok();
        if selection.indexed_only {
            let calls = state.bash_calls();
            let (argv, argc) = if state.get_bash_shopt("extdebug") == Some(true) {
                state.core.scopes.bash_arg_stack()
            } else {
                (Vec::new(), Vec::new())
            };
            let to_sparse = |elems: Vec<SmallBytes>| {
                let map: BTreeMap<usize, SmallBytes> = elems.into_iter().enumerate().collect();
                Some(Value::SparseArray(Box::new(map)))
            };
            let lines: Vec<SmallBytes> = calls
                .lines
                .iter()
                .map(|l| SmallBytes::from(l.to_string()))
                .collect();
            let specs: [(&'static [u8], Option<Value>); 6] = [
                (b"BASH_ARGC", to_sparse(argc)),
                (b"BASH_ARGV", to_sparse(argv)),
                (b"BASH_LINENO", to_sparse(lines)),
                (b"BASH_SOURCE", to_sparse(calls.files)),
                (b"DIRSTACK", to_sparse(state.session.dir_stack.clone())),
                (
                    b"FUNCNAME",
                    state.in_function().then(|| {
                        let map: BTreeMap<usize, SmallBytes> =
                            calls.names.into_iter().enumerate().collect();
                        Value::SparseArray(Box::new(map))
                    }),
                ),
            ];
            for (name, val) in specs {
                if !has_name(name) {
                    let sym = state.core.interner.lookup(name).unwrap_or(Symbol(0));
                    owned_dynamic.push((name, VarSlot::new(sym, val, VarFlags::ARRAY)));
                }
            }
        }
        if selection.assoc_only {
            if !has_name(b"BASH_ALIASES") {
                let mut map = FxHashMap::default();
                for (&sym, val) in &state.core.aliases.normal {
                    if let Some(k) = state.core.interner.try_resolve(sym) {
                        map.insert(SmallBytes::from_slice(k), val.clone());
                    }
                }
                let sym = state
                    .core
                    .interner
                    .lookup(b"BASH_ALIASES")
                    .unwrap_or(Symbol(0));
                owned_dynamic.push((
                    b"BASH_ALIASES",
                    VarSlot::new(sym, Some(Value::AssocArray(Arc::new(map))), VarFlags::ASSOC),
                ));
            }
            if !has_name(b"BASH_CMDS") {
                let mut map = FxHashMap::default();
                for (&sym, entry) in &state.core.path_table {
                    if let Some(k) = state.core.interner.try_resolve(sym) {
                        map.insert(
                            SmallBytes::from_slice(k),
                            SmallBytes::from_slice(entry.path.as_bytes()),
                        );
                    }
                }
                let sym = state
                    .core
                    .interner
                    .lookup(b"BASH_CMDS")
                    .unwrap_or(Symbol(0));
                owned_dynamic.push((
                    b"BASH_CMDS",
                    VarSlot::new(sym, Some(Value::AssocArray(Arc::new(map))), VarFlags::ASSOC),
                ));
            }
        }
    }
    let mut out = Vec::new();
    if selection.locals_only
        && state.core.options.dialect == osh_core::DialectId::Bash
        && state.core.options.local_options()
    {
        out.extend_from_slice(b"local -\n");
    }
    let mut dyn_idx = 0usize;
    owned_dynamic.sort_unstable_by_key(|(n, _)| *n);
    for (name, cell) in visible {
        while dyn_idx < owned_dynamic.len() && owned_dynamic[dyn_idx].0 < name {
            let (dname, ref dslot) = owned_dynamic[dyn_idx];
            format_bash_declare_p_slot(
                state.bash_quoter(),
                dname,
                dslot,
                selection.posix_cmd,
                &mut out,
            );
            dyn_idx += 1;
        }
        if selection.includes(cell) {
            format_declaration(state, name, cell, selection.posix_cmd, &mut out);
        }
    }
    while dyn_idx < owned_dynamic.len() {
        let (dname, ref dslot) = owned_dynamic[dyn_idx];
        format_bash_declare_p_slot(
            state.bash_quoter(),
            dname,
            dslot,
            selection.posix_cmd,
            &mut out,
        );
        dyn_idx += 1;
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
    for (name, cell) in sorted_cells(state, &state.core.scopes.frames) {
        match cell {
            ScopeCell::Slot(slot) => {
                format_bash_assignment(state.bash_quoter(), name, slot.value.as_ref(), &mut out)
            }
            ScopeCell::Nameref { target, .. } => {
                if let Some(target) = target {
                    let target = state.core.interner.try_resolve(*target).unwrap_or_default();
                    out.extend_from_slice(name);
                    out.push(b'=');
                    out.extend_from_slice(target);
                    out.push(b'\n');
                }
            }
            ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => {}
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
    let cells = if cmd_name == "local" && state.in_function() {
        let local = state.core.scopes.active_local_frame_idx();
        visible_cells(&state.core.scopes.frames[local..=local])
    } else {
        visible_cells(&state.core.scopes.frames)
    };
    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let cell = state
            .core
            .interner
            .lookup(name.as_bytes())
            .and_then(|sym| cells.get(&sym));
        match cell {
            Some(cell) if !matches!(cell, ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone) => {
                let mut out = Vec::new();
                format_declaration(state, name.as_bytes(), cell, None, &mut out);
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

fn format_declaration(
    state: &ShellState,
    name: &[u8],
    cell: &ScopeCell,
    posix_cmd: Option<&str>,
    out: &mut Vec<u8>,
) {
    match cell {
        ScopeCell::Slot(slot) => {
            if state.core.options.dialect == osh_core::DialectId::Bash
                && matches!(name, b"BASHOPTS" | b"SHELLOPTS")
            {
                let live = super::bash_set::live_bash_opt_var_value(state, name);
                let mut cloned = slot.clone();
                cloned.value = Some(Value::Scalar(live));
                format_bash_declare_p_slot(state.bash_quoter(), name, &cloned, posix_cmd, out);
                return;
            }
            let buckets = if state
                .core
                .scopes
                .bash_assoc_default_buckets
                .contains(&slot.name)
            {
                osh_state::DEFAULT_HASH_BUCKETS
            } else {
                osh_state::ASSOC_HASH_BUCKETS
            };
            format_bash_declare_p_slot_buckets(
                state.bash_quoter(),
                name,
                slot,
                posix_cmd,
                buckets,
                out,
            )
        }
        ScopeCell::Nameref {
            target,
            subscript,
            flags,
            ..
        } => format_bash_declare_p_nameref(state, name, *target, subscript.as_ref(), *flags, out),
        ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => {}
    }
}

fn sorted_cells<'a>(
    state: &'a ShellState,
    frames: &'a [ScopeFrame],
) -> Vec<(&'a [u8], &'a ScopeCell)> {
    let mut cells: Vec<_> = visible_cells(frames)
        .into_iter()
        .filter_map(|(sym, cell)| Some((state.core.interner.try_resolve(sym)?, cell)))
        .collect();
    cells.sort_unstable_by_key(|(name, _)| *name);
    cells
}

/// The innermost cell of each name.
fn visible_cells(frames: &[ScopeFrame]) -> FxHashMap<Symbol, &ScopeCell> {
    frames.iter().flat_map(ScopeFrame::cells).collect()
}
