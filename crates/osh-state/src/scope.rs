use std::error::Error;
use std::fmt;
use std::sync::Arc;

use osh_core::{
    DialectId, NulFreeBytes, NulPolicy, ScopeLookupMode, SemanticsPolicy, SmallBytes, Symbol,
    SyntaxOptions,
};
use osh_hir::AssignScope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::hot_options::HotOptions;
use crate::scope_ops::{apply_scope_flags, prepare_value, split_tied_pair};
use crate::tables::{FunctionEntry, TrapTable};
use crate::value::{Value, VarFlags};

/// Maximum nameref redirection depth before rejecting as a cycle.
pub const MAX_NAMEREF_HOPS: usize = 16;

/// Slot count threshold above which a [`ScopeFrame`] builds its lazy hash index.
const LINEAR_SCAN_LIMIT: usize = 8;

/// Index of the shell-global scope frame.
pub(crate) const GLOBAL_FRAME_IDX: usize = 0;

/// Errors produced by variable, scope, and shell-option operations.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum StateError {
    /// Attempted to assign, modify flags, or unset a `readonly` variable.
    ReadonlyVariable { name: Symbol },
    /// Nameref chain exceeded [`MAX_NAMEREF_HOPS`].
    NamerefCycle { name: Symbol, hops: usize },
    /// Attempted to tie a variable to itself via `typeset -T`.
    InvalidTiedPair { scalar: Symbol, array: Symbol },
    /// Writing this subscript would grow a dense array past [`crate::value::MAX_DENSE_SUBSCRIPT`].
    SubscriptTooLarge { index: i64 },
    /// Unknown Zsh option name passed to `setopt` / `unsetopt`.
    UnknownOption { name: String },
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadonlyVariable { name } => {
                write!(f, "read-only variable: symbol#{}", name.as_u32())
            }
            Self::NamerefCycle { name, hops } => write!(
                f,
                "nameref cycle resolving symbol#{} after {hops} hops",
                name.as_u32()
            ),
            Self::InvalidTiedPair { scalar, array } => write!(
                f,
                "cannot tie variable symbol#{} to symbol#{}",
                scalar.as_u32(),
                array.as_u32()
            ),
            Self::SubscriptTooLarge { index } => write!(f, "array subscript too large: {index}"),
            Self::UnknownOption { name } => write!(f, "unknown shell option: {name}"),
        }
    }
}

impl StateError {
    /// Formats the error resolving interned symbols to their variable names.
    #[must_use]
    pub fn format_with_interner(&self, interner: &osh_core::Interner) -> String {
        let sym = |s: Symbol| match interner.try_resolve(s) {
            Some(b) => String::from_utf8_lossy(b).into_owned(),
            None => format!("symbol#{}", s.as_u32()),
        };
        match self {
            Self::ReadonlyVariable { name } => format!("read-only variable: {}", sym(*name)),
            Self::NamerefCycle { name, hops } => {
                format!("nameref cycle resolving {} after {hops} hops", sym(*name))
            }
            Self::InvalidTiedPair { scalar, array } => {
                format!("cannot tie variable {} to {}", sym(*scalar), sym(*array))
            }
            Self::SubscriptTooLarge { .. } => self.to_string(),
            Self::UnknownOption { name } => format!("unknown shell option: {name}"),
        }
    }
}

impl Error for StateError {}

/// One variable binding stored inside a [`ScopeFrame`].
#[derive(Clone, PartialEq, Debug)]
pub struct VarSlot {
    pub name: Symbol,
    pub value: Option<Value>,
    pub flags: VarFlags,
    /// Optional `(peer_symbol, delimiter_byte)` for Zsh `typeset -T` tied scalar/array pairs.
    pub tied_peer: Option<(Symbol, u8)>,
    /// Justification field width for `typeset -L`/`-R`/`-Z` (`0` = unspecified).
    pub justify_width: u16,
}

impl VarSlot {
    /// Creates a new variable slot with no tied peer.
    #[must_use]
    pub const fn new(name: Symbol, value: Option<Value>, flags: VarFlags) -> Self {
        Self {
            name,
            value,
            flags,
            tied_peer: None,
            justify_width: 0,
        }
    }
}

/// Entry in a [`ScopeFrame`]'s dense slot vector.
#[derive(Clone, PartialEq, Debug)]
pub enum ScopeCell {
    Slot(VarSlot),
    Nameref {
        target: Symbol,
        subscript: Option<SmallBytes>,
        flags: VarFlags,
    },
    UnsetShadow,
}

/// Snapshot of `TRAP*` function entries saved across a `LOCAL_TRAPS` function call.
pub type SavedTrapFnSnapshot = Vec<(Symbol, Option<Arc<FunctionEntry>>)>;

/// Function-local Zsh `EXIT` trap entry (native Zsh mode when `POSIX_TRAPS` is off).
#[derive(Clone, Debug)]
pub enum FuncExitTrap {
    Cmd {
        source: SmallBytes,
        dialect: DialectId,
    },
    Fn(Arc<FunctionEntry>),
}

/// Kind of lexical or dynamic scope frame on [`ScopeStack`].
#[derive(Clone, Debug)]
pub enum ScopeKind {
    Global,
    Function {
        name: Symbol,
        dialect: DialectId,
        positional: Vec<SmallBytes>,
        saved_policy: Option<Arc<SemanticsPolicy>>,
        saved_syntax: Option<SyntaxOptions>,
        saved_traps: Option<Box<TrapTable>>,
        saved_trap_fns: Option<Box<SavedTrapFnSnapshot>>,
        saved_func_exit_trap: Option<Box<FuncExitTrap>>,
        saved_noerrreturn: u32,
        saved_prompt_subst: bool,
        saved_no_exec: bool,
        saved_extra_options: Option<Arc<FxHashMap<SmallBytes, bool>>>,
        saved_hot_opts: HotOptions,
        saved_disabled_patterns: Option<Box<FxHashSet<SmallBytes>>>,
        saved_arg0: Option<SmallBytes>,
        saved_script_name: Option<SmallBytes>,
        lexical_barrier: bool,
    },
    LexicalBlock,
    TempEnv,
}

/// Single scope frame holding dense variable slots and a lazy symbol-to-slot index.
#[derive(Clone, Debug)]
pub struct ScopeFrame {
    pub kind: ScopeKind,
    pub slots: Vec<ScopeCell>,
    pub index: Option<FxHashMap<Symbol, u32>>,
    pub(crate) touched_export: bool,
}

impl ScopeFrame {
    /// Creates an empty scope frame with zero heap allocations.
    #[must_use]
    pub const fn new(kind: ScopeKind) -> Self {
        Self {
            kind,
            slots: Vec::new(),
            index: None,
            touched_export: false,
        }
    }

    /// Finds the dense slot index for `name` within this frame.
    #[must_use]
    pub fn find_slot(&self, name: Symbol) -> Option<usize> {
        if let Some(ref map) = self.index {
            map.get(&name).map(|&idx| idx as usize)
        } else {
            self.slots
                .iter()
                .position(|cell| matches!(cell, ScopeCell::Slot(slot) if slot.name == name))
        }
    }

    /// Materializes `self.index` if not already populated.
    pub fn ensure_index(&mut self) -> &mut FxHashMap<Symbol, u32> {
        if self.index.is_none() {
            let mut map = FxHashMap::with_capacity_and_hasher(self.slots.len(), Default::default());
            for (idx, cell) in self.slots.iter().enumerate() {
                if let ScopeCell::Slot(slot) = cell {
                    let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
                    map.insert(slot.name, idx_u32);
                }
            }
            self.index = Some(map);
        }
        self.index.as_mut().expect("index just initialized")
    }

    pub(super) fn push_slot(&mut self, slot: VarSlot) -> usize {
        let name = slot.name;
        let idx = self.slots.len();
        self.slots.push(ScopeCell::Slot(slot));
        if let Some(ref mut map) = self.index {
            let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
            map.insert(name, idx_u32);
        } else if self.slots.len() > LINEAR_SCAN_LIMIT {
            self.ensure_index();
        }
        idx
    }

    pub(crate) fn set_non_slot_cell(&mut self, name: Symbol, cell: ScopeCell) -> usize {
        let map = self.ensure_index();
        if let Some(&existing) = map.get(&name) {
            let idx = existing as usize;
            self.slots[idx] = cell;
            idx
        } else {
            let idx = self.slots.len();
            let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
            self.slots.push(cell);
            self.index
                .as_mut()
                .expect("index initialized")
                .insert(name, idx_u32);
            idx
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum LookupHit {
    Slot { frame: usize, slot: usize },
    UnsetShadow { frame: usize, slot: usize },
    Missing,
}

pub(crate) type RecycledFrameStorage = (Vec<ScopeCell>, Option<FxHashMap<Symbol, u32>>);

/// Stack of variable scope frames plus a heap-pinned `scope_epoch` counter for JIT guards.
///
/// Storing `scope_epoch` behind `Box<u64>` keeps [`Self::scope_epoch_ptr`] valid across
/// moves of `ScopeStack` or `ShellState`, while cloning allocates an independent counter
/// for logical subshells.
#[derive(Clone, Debug)]
pub struct ScopeStack {
    pub frames: Vec<ScopeFrame>,
    scope_epoch: Box<u64>,
    global_positional: Vec<SmallBytes>,
    pub(crate) export_epoch: u64,
    pub(crate) cached_envp: Option<(u64, Arc<[NulFreeBytes]>)>,
    pub(crate) frame_storage_pool: Vec<RecycledFrameStorage>,
    /// Mirrors Zsh `ALL_EXPORT` (`set -a` / `setopt allexport`) for O(1) assignment checks.
    pub allexport: bool,
    /// Sticky guard set once any `VarFlags::PRIVATE` variable is declared so variable lookup
    /// skips active-local-frame scans in 1 predicted branch on scripts without private vars.
    pub has_private_vars: bool,
    /// Sticky guard set once any subscripted nameref (`declare -n r='a[1]'`) is declared so
    /// per-read/per-write subscript-nameref resolution is a single predicted branch otherwise.
    pub(crate) has_sub_namerefs: bool,
}

impl Default for ScopeStack {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopeStack {
    /// Creates a new scope stack containing the root `Global` frame.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: vec![ScopeFrame::new(ScopeKind::Global)],
            scope_epoch: Box::new(0),
            global_positional: Vec::new(),
            export_epoch: 0,
            cached_envp: None,
            frame_storage_pool: Vec::new(),
            allexport: false,
            has_private_vars: false,
            has_sub_namerefs: false,
        }
    }

    /// Invalidates the cached `envp` snapshot after out-of-band flag mutations.
    #[inline]
    pub fn invalidate_env_cache(&mut self) {
        self.export_epoch = self.export_epoch.wrapping_add(1);
        self.cached_envp = None;
    }

    /// Returns the monotonic export epoch incremented whenever exported env bindings change.
    #[inline]
    #[must_use]
    pub const fn export_epoch(&self) -> u64 {
        self.export_epoch
    }

    /// Returns the current monotonic scope epoch.
    ///
    /// Incremented on frame push/pop, new slot creation, nameref binding, and `unset`.
    /// Overwriting an existing slot's value keeps the epoch unchanged.
    #[inline]
    #[must_use]
    pub fn scope_epoch(&self) -> u64 {
        *self.scope_epoch
    }

    /// Returns a stable read-only pointer to the epoch counter for JIT `GuardEpoch` checks.
    #[inline]
    #[must_use]
    pub fn scope_epoch_ptr(&self) -> *const u64 {
        std::ptr::from_ref(&*self.scope_epoch)
    }

    /// Borrows the shell-global variable frame.
    #[inline]
    #[must_use]
    pub fn global_frame(&self) -> &ScopeFrame {
        &self.frames[GLOBAL_FRAME_IDX]
    }

    /// Pushes a new scope frame and increments `scope_epoch`.
    pub fn push_frame(&mut self, frame: ScopeFrame) {
        let non_empty = !frame.slots.is_empty();
        self.frames.push(frame);
        self.bump_epoch();
        if non_empty {
            self.invalidate_env_cache();
        }
    }

    /// Pops the topmost non-root scope frame and increments `scope_epoch`.
    ///
    /// Returns `None` when only the base `Global` frame remains.
    pub fn pop_frame(&mut self) -> Option<ScopeFrame> {
        if self.frames.len() <= GLOBAL_FRAME_IDX + 1 {
            return None;
        }
        let popped = self.frames.pop();
        if let Some(ref frame) = popped {
            self.bump_epoch();
            if frame.touched_export {
                self.invalidate_env_cache();
            }
        }
        popped
    }

    /// Looks up a variable according to `mode`, following up to [`MAX_NAMEREF_HOPS`] namerefs.
    #[must_use]
    pub fn get(&self, name: Symbol, mode: ScopeLookupMode) -> Option<&VarSlot> {
        self.try_get(name, mode).ok().flatten()
    }

    /// Looks up a variable according to `mode`, reporting nameref cycles as [`StateError`].
    pub fn try_get(
        &self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Result<Option<&VarSlot>, StateError> {
        match self.resolve_symbol(name, mode)?.1 {
            LookupHit::Slot { frame, slot } => match &self.frames[frame].slots[slot] {
                ScopeCell::Slot(var_slot) => Ok(Some(var_slot)),
                _ => Ok(None),
            },
            LookupHit::UnsetShadow { .. } | LookupHit::Missing => Ok(None),
        }
    }

    /// Assigns `val` to `name` according to `scope` and `policy`.
    ///
    /// Enforces `READONLY`, `INTEGER`, `FLOAT`, `LOWERCASE`/`UPPERCASE`, `UNIQUE`,
    /// `NulPolicy`, and bidirectional `tied_peer` synchronization (`typeset -T`).
    pub fn set_var(
        &mut self,
        name: Symbol,
        val: Value,
        scope: AssignScope,
        policy: &SemanticsPolicy,
    ) -> Result<(), StateError> {
        let mode = policy.scope_mode;
        let (target_name, target_frame, existing_slot) =
            self.locate_assign_target(name, scope, mode)?;
        let existing_meta =
            existing_slot.and_then(|idx| match &self.frames[target_frame].slots[idx] {
                ScopeCell::Slot(slot) => Some((slot.flags, slot.tied_peer, slot.justify_width)),
                _ => None,
            });

        if let Some((flags, tied_peer, _)) = existing_meta {
            if flags.contains(VarFlags::READONLY) {
                return Err(StateError::ReadonlyVariable { name: target_name });
            }
            if let Some((peer_sym, _)) = tied_peer
                && self.is_readonly_in_scope(peer_sym, target_frame, mode)
            {
                return Err(StateError::ReadonlyVariable { name: peer_sym });
            }
        }

        let mut flags = existing_meta.map_or(VarFlags::empty(), |(f, _, _)| f);
        let justify_width = existing_meta.map_or(0, |(_, _, w)| w);
        apply_scope_flags(&mut flags, scope, target_frame);
        if self.allexport {
            flags |= VarFlags::EXPORT;
        }
        if matches!(val, Value::Scalar(_) | Value::Integer(_) | Value::Float(_))
            && scope != AssignScope::Array
        {
            flags.remove(VarFlags::ARRAY | VarFlags::ASSOC);
        }
        let tied_peer = existing_meta.and_then(|(_, peer, _)| peer);
        let val = prepare_value(val, scope, flags, policy.nul_in_scalar);

        if let Some((peer_sym, sep)) = tied_peer {
            let peer_unique = self
                .find_peer_flags(peer_sym, target_frame, mode)
                .is_some_and(|f| f.contains(VarFlags::UNIQUE));
            let dedup = flags.contains(VarFlags::UNIQUE) || peer_unique;
            let (primary_val, peer_val) =
                split_tied_pair(val, sep, flags.contains(VarFlags::PATH_SPLIT), dedup);
            self.write_slot_in_frame(
                target_frame,
                existing_slot,
                VarSlot {
                    name: target_name,
                    value: Some(primary_val),
                    flags,
                    tied_peer: Some((peer_sym, sep)),
                    justify_width,
                },
            );
            self.sync_tied_peer(target_frame, peer_sym, peer_val, target_name, sep, mode);
            return Ok(());
        }

        self.write_slot_in_frame(
            target_frame,
            existing_slot,
            VarSlot {
                name: target_name,
                value: Some(val),
                flags,
                tied_peer: None,
                justify_width,
            },
        );
        Ok(())
    }

    /// Declares or updates a variable strictly in the innermost non-`TempEnv` frame.
    pub fn declare_local(
        &mut self,
        name: Symbol,
        value: Option<Value>,
        mut flags: VarFlags,
    ) -> Result<(), StateError> {
        let frame_idx = self.local_target_frame_idx();
        if frame_idx > GLOBAL_FRAME_IDX {
            flags |= VarFlags::LOCAL;
        }
        let existing_slot = self.frames[frame_idx].find_slot(name);
        let (merged_flags, tied_peer, old_val, justify_width) = if let Some(idx) = existing_slot
            && let ScopeCell::Slot(ref mut slot) = self.frames[frame_idx].slots[idx]
        {
            if slot.flags.contains(VarFlags::READONLY) && value.is_some() {
                return Err(StateError::ReadonlyVariable { name });
            }
            let existing_val = if value.is_some() {
                None
            } else {
                slot.value.take()
            };
            (
                slot.flags | flags,
                slot.tied_peer,
                existing_val,
                slot.justify_width,
            )
        } else {
            (flags, None, None, 0)
        };

        let next_val = value
            .or(old_val)
            .map(|v| prepare_value(v, AssignScope::Local, merged_flags, NulPolicy::Allow));

        if let Some((peer_sym, sep)) = tied_peer
            && let Some(val) = next_val
        {
            let dedup = merged_flags.contains(VarFlags::UNIQUE)
                || self
                    .find_peer_flags(peer_sym, frame_idx, ScopeLookupMode::Dynamic)
                    .is_some_and(|f| f.contains(VarFlags::UNIQUE));
            let (primary_val, peer_val) =
                split_tied_pair(val, sep, merged_flags.contains(VarFlags::PATH_SPLIT), dedup);
            self.write_slot_in_frame(
                frame_idx,
                existing_slot,
                VarSlot {
                    name,
                    value: Some(primary_val),
                    flags: merged_flags,
                    tied_peer: Some((peer_sym, sep)),
                    justify_width,
                },
            );
            self.sync_tied_peer(
                frame_idx,
                peer_sym,
                peer_val,
                name,
                sep,
                ScopeLookupMode::Dynamic,
            );
            return Ok(());
        }

        self.write_slot_in_frame(
            frame_idx,
            existing_slot,
            VarSlot {
                name,
                value: next_val,
                flags: merged_flags,
                tied_peer,
                justify_width,
            },
        );
        Ok(())
    }

    /// Declares a nameref (`typeset -n` / `declare -n`) in the current frame.
    pub fn declare_nameref(&mut self, name: Symbol, target: Symbol, flags: VarFlags) {
        self.declare_nameref_sub(name, target, None, flags);
    }

    /// Unsets `name` in the nearest visible scope, rejecting `readonly` variables.
    ///
    /// Marks the slot as [`ScopeCell::UnsetShadow`] and increments `scope_epoch`.
    pub fn unset_var(&mut self, name: Symbol, mode: ScopeLookupMode) -> Result<bool, StateError> {
        let (resolved, hit) = self.resolve_symbol(name, mode)?;
        let LookupHit::Slot { frame, slot } = hit else {
            return Ok(false);
        };
        let (is_readonly, tied_peer) = match &self.frames[frame].slots[slot] {
            ScopeCell::Slot(var_slot) => (
                var_slot.flags.contains(VarFlags::READONLY),
                var_slot.tied_peer,
            ),
            _ => return Ok(false),
        };
        if is_readonly {
            return Err(StateError::ReadonlyVariable { name: resolved });
        }
        if let Some((peer_sym, _)) = tied_peer
            && self.is_readonly_in_scope(peer_sym, frame, mode)
        {
            return Err(StateError::ReadonlyVariable { name: peer_sym });
        }

        self.frames[frame].ensure_index();
        self.clear_unset_cell(frame, slot);
        if let Some((peer_sym, _)) = tied_peer
            && let Some(peer_slot) = self.frames[frame].find_slot(peer_sym)
        {
            self.frames[frame].slots[peer_slot] = ScopeCell::UnsetShadow;
        }
        self.bump_epoch();
        self.mark_export_change(frame);
        Ok(true)
    }

    /// Returns the active positional parameters (`$1`, `$2`, ...) for the innermost function
    /// frame, or the top-level script arguments when outside any function.
    #[must_use]
    pub fn positional_params(&self) -> &[SmallBytes] {
        for frame in self.frames.iter().rev() {
            if let ScopeKind::Function { ref positional, .. } = frame.kind {
                return positional.as_slice();
            }
        }
        &self.global_positional
    }

    /// Replaces the active positional parameters (`set -- ...`) in the innermost function
    /// frame, or the top-level script arguments when outside any function.
    pub fn set_positional_params(&mut self, params: Vec<SmallBytes>) {
        for frame in self.frames.iter_mut().rev() {
            if let ScopeKind::Function {
                ref mut positional, ..
            } = frame.kind
            {
                *positional = params;
                return;
            }
        }
        self.global_positional = params;
    }

    /// Returns the index of the innermost non-`TempEnv` scope frame (the active local frame).
    #[inline]
    #[must_use]
    pub fn active_local_frame_idx(&self) -> usize {
        self.local_target_frame_idx()
    }

    pub(crate) fn local_target_frame_idx(&self) -> usize {
        for (idx, frame) in self.frames.iter().enumerate().rev() {
            if !matches!(frame.kind, ScopeKind::TempEnv) {
                return idx;
            }
        }
        GLOBAL_FRAME_IDX
    }

    pub(crate) fn write_slot_in_frame(
        &mut self,
        frame_idx: usize,
        existing: Option<usize>,
        slot: VarSlot,
    ) {
        let sym = slot.name;
        if slot.flags.contains(VarFlags::PRIVATE) {
            self.has_private_vars = true;
        }
        let new_is_export = slot.flags.contains(VarFlags::EXPORT);
        let old_was_export = match existing {
            Some(idx) => matches!(
                self.frames[frame_idx].slots[idx],
                ScopeCell::Slot(ref s) if s.flags.contains(VarFlags::EXPORT)
            ),
            None => false,
        };
        match existing {
            Some(idx) => {
                let was_slot = matches!(self.frames[frame_idx].slots[idx], ScopeCell::Slot(_));
                self.frames[frame_idx].slots[idx] = ScopeCell::Slot(slot);
                if !was_slot {
                    self.bump_epoch();
                }
            }
            None => {
                self.frames[frame_idx].push_slot(slot);
                self.bump_epoch();
            }
        }
        if new_is_export
            || old_was_export
            || (frame_idx > GLOBAL_FRAME_IDX && self.has_exported_ancestor(frame_idx, sym))
        {
            self.mark_export_change(frame_idx);
        }
    }

    pub(crate) fn bump_epoch_pub(&mut self) {
        self.bump_epoch();
    }

    fn bump_epoch(&mut self) {
        *self.scope_epoch = self.scope_epoch.wrapping_add(1);
    }

    pub(crate) fn locate_assign_target(
        &self,
        name: Symbol,
        scope: AssignScope,
        mode: ScopeLookupMode,
    ) -> Result<(Symbol, usize, Option<usize>), StateError> {
        Ok(match scope {
            AssignScope::Local => {
                let frame = self.local_target_frame_idx();
                (name, frame, self.frames[frame].find_slot(name))
            }
            AssignScope::Global => {
                let frame = GLOBAL_FRAME_IDX;
                (name, frame, self.frames[frame].find_slot(name))
            }
            AssignScope::EnvPrefix => {
                let frame = self.env_prefix_target_frame_idx();
                (name, frame, self.frames[frame].find_slot(name))
            }
            _ => {
                let (resolved, hit) = self.resolve_symbol(name, mode)?;
                match hit {
                    LookupHit::Slot { frame, slot } | LookupHit::UnsetShadow { frame, slot } => {
                        (resolved, frame, Some(slot))
                    }
                    LookupHit::Missing => (resolved, GLOBAL_FRAME_IDX, None),
                }
            }
        })
    }

    pub(crate) fn resolve_symbol(
        &self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Result<(Symbol, LookupHit), StateError> {
        let mut current = name;
        for hops in 0..=MAX_NAMEREF_HOPS {
            match self.find_cell_in_visible_frames(current, mode) {
                Some((frame, slot)) => match &self.frames[frame].slots[slot] {
                    ScopeCell::Slot(_) => {
                        return Ok((current, LookupHit::Slot { frame, slot }));
                    }
                    ScopeCell::UnsetShadow => {
                        return Ok((current, LookupHit::UnsetShadow { frame, slot }));
                    }
                    ScopeCell::Nameref {
                        subscript: Some(_), ..
                    } => {
                        return Ok((current, LookupHit::Missing));
                    }
                    ScopeCell::Nameref { target, .. } => {
                        if hops == MAX_NAMEREF_HOPS {
                            return Err(StateError::NamerefCycle { name, hops });
                        }
                        current = *target;
                    }
                },
                None => return Ok((current, LookupHit::Missing)),
            }
        }
        Err(StateError::NamerefCycle {
            name,
            hops: MAX_NAMEREF_HOPS,
        })
    }
}
