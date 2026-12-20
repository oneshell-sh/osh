use std::error::Error;
use std::fmt;
use std::sync::Arc;

use osh_core::{
    ArrayBase, DialectId, NulPolicy, ScopeLookupMode, SemanticsPolicy, SmallBytes, Symbol,
};
use osh_hir::AssignScope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::option_snapshot::OptionSnapshot;
use crate::scope_frame::CachedEnvp;
pub use crate::scope_frame::ScopeFrame;
use crate::scope_ops::{apply_scope_flags, prepare_value, split_tied_pair};
use crate::tables::{FunctionEntry, TrapTable};
use crate::value::{Value, VarFlags};

/// Maximum nameref redirection depth before rejecting as a cycle.
pub const MAX_NAMEREF_HOPS: usize = 8;

/// Index of the shell-global scope frame.
pub const GLOBAL_FRAME_IDX: usize = 0;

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
    /// A negative subscript reaches before the first element of a sparse array.
    BadSubscript,
    /// Unknown Zsh option name passed to `setopt` / `unsetopt`.
    UnknownOption { name: String },
    /// The option cannot take this value in the running shell.
    FixedOption { name: &'static str },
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
            Self::BadSubscript => f.write_str("bad array subscript"),
            Self::UnknownOption { name } => write!(f, "unknown shell option: {name}"),
            Self::FixedOption { name } => write!(f, "can't change option: {name}"),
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
            Self::SubscriptTooLarge { .. } | Self::BadSubscript | Self::FixedOption { .. } => {
                self.to_string()
            }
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
        saved_options: OptionSnapshot,
        saved_traps: Option<Box<TrapTable>>,
        saved_trap_fns: Option<Box<SavedTrapFnSnapshot>>,
        saved_func_exit_trap: Option<Box<FuncExitTrap>>,
        saved_noerrreturn: u32,
        saved_disabled_patterns: Option<Box<FxHashSet<SmallBytes>>>,
        saved_arg0: Option<SmallBytes>,
        saved_script_name: Option<SmallBytes>,
        lexical_barrier: bool,
    },
    LexicalBlock,
    TempEnv,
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
    func_frame_depth: u32,
    global_positional: Vec<SmallBytes>,
    pub(crate) export_epoch: u64,
    pub(crate) cached_envp: Option<CachedEnvp>,
    pub(crate) frame_storage_pool: Vec<RecycledFrameStorage>,
    /// Mirrors Zsh `ALL_EXPORT` (`set -a` / `setopt allexport`) for O(1) assignment checks.
    pub allexport: bool,
    /// Sticky guard set once any `VarFlags::PRIVATE` variable is declared so variable lookup
    /// skips active-local-frame scans in 1 predicted branch on scripts without private vars.
    pub has_private_vars: bool,
    /// Sticky guard set once any subscripted nameref (`declare -n r='a[1]'`) is declared so
    /// per-read/per-write subscript-nameref resolution is a single predicted branch otherwise.
    pub(crate) has_sub_namerefs: bool,
    /// Cached `OPTIND` symbol so writes/unsets clear that frame's `getopts_cursor`.
    pub(crate) optind_sym: Option<Symbol>,
    /// Cached empty symbol used as placeholder target for uninitialized namerefs (`declare -n r`).
    pub empty_nameref_sym: Option<Symbol>,
    /// Bash 5.3 Park-Miller LCRNG state for `$RANDOM`.
    pub bash_rng: crate::bash_hash::BashRandom,
    /// Ephemeral associative-array keys referenced by `__oshk_<idx>` during Bash dynamic
    /// arithmetic evaluation.
    pub bash_arith_keys: Vec<SmallBytes>,
    /// Exported Bash functions (`export -f`) emitted as `BASH_FUNC_<name>%%=<body>`.
    pub bash_exported_funcs: Vec<(Symbol, SmallBytes)>,
    /// Readonly Bash functions (`readonly -f` / `declare -rf`).
    pub bash_readonly_funcs: Vec<Symbol>,
    /// Argument indices (relative to `unset`) with unquoted outer brackets `ident[...]`.
    pub bash_unset_no_reexpand: Vec<usize>,
    /// Argument indices (relative to `read`/`printf`) with an unquoted literal `[` in source.
    pub bash_unquoted_array_refs: Vec<usize>,
    /// Bash associative arrays converted from scalars (use `DEFAULT_HASH_BUCKETS = 128`).
    pub bash_assoc_default_buckets: Vec<Symbol>,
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
            func_frame_depth: 0,
            global_positional: Vec::new(),
            export_epoch: 0,
            cached_envp: None,
            frame_storage_pool: Vec::new(),
            allexport: false,
            has_private_vars: false,
            has_sub_namerefs: false,
            optind_sym: None,
            empty_nameref_sym: None,
            bash_rng: crate::bash_hash::BashRandom::new(),
            bash_arith_keys: Vec::new(),
            bash_exported_funcs: Vec::new(),
            bash_readonly_funcs: Vec::new(),
            bash_unset_no_reexpand: Vec::new(),
            bash_unquoted_array_refs: Vec::new(),
            bash_assoc_default_buckets: Vec::new(),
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

    /// Returns the number of active [`ScopeKind::Function`] frames in O(1).
    #[inline]
    #[must_use]
    pub const fn func_frame_depth(&self) -> u32 {
        self.func_frame_depth
    }

    /// Pushes a new scope frame and increments `scope_epoch`.
    pub fn push_frame(&mut self, frame: ScopeFrame) {
        let non_empty = !frame.slots.is_empty();
        let is_temp = matches!(frame.kind, ScopeKind::TempEnv);
        if matches!(frame.kind, ScopeKind::Function { .. }) {
            self.func_frame_depth = self.func_frame_depth.saturating_add(1);
        }
        self.frames.push(frame);
        if !is_temp || non_empty {
            self.bump_epoch();
        }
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
        let popped = self.frames.pop()?;
        if matches!(popped.kind, ScopeKind::Function { .. }) {
            self.func_frame_depth = self.func_frame_depth.saturating_sub(1);
        }
        self.bump_epoch();
        if popped.touched_export {
            self.invalidate_env_cache();
        }
        Some(popped)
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
        // Zsh arrays do not hold numbers.
        if val.is_array() && policy.dialect == DialectId::Zsh {
            flags.remove(VarFlags::INTEGER | VarFlags::FLOAT);
        }
        let is_scalar = !val.is_array() && scope != AssignScope::Array;
        let kept_array = existing_slot
            .filter(|_| is_scalar && policy.array_base == ArrayBase::ZeroBased)
            .and_then(|idx| self.take_array_for_scalar(target_frame, idx, policy.dialect));
        if is_scalar && kept_array.is_none() {
            flags.remove(VarFlags::ARRAY | VarFlags::ASSOC);
        }
        let tied_peer = existing_meta.and_then(|(_, peer, _)| peer);
        let mut val = prepare_value(val, scope, flags, policy.nul_in_scalar);
        if let Some(mut array) = kept_array {
            array.set_first(val.to_scalar_bytes(b' '));
            val = array;
        }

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

        let mut slot = VarSlot::new(name, next_val, merged_flags);
        (slot.tied_peer, slot.justify_width) = (tied_peer, justify_width);
        self.write_slot_in_frame(frame_idx, existing_slot, slot);
        Ok(())
    }

    /// Declares a nameref (`typeset -n` / `declare -n`) in the current frame.
    pub fn declare_nameref(&mut self, name: Symbol, target: Symbol, flags: VarFlags) {
        self.declare_nameref_sub(name, target, None, flags);
    }

    /// Unsets `name` in the nearest visible scope, rejecting `readonly` variables.
    pub fn unset_var(&mut self, name: Symbol, mode: ScopeLookupMode) -> Result<bool, StateError> {
        let (resolved, hit) = self.resolve_symbol(name, mode)?;
        let LookupHit::Slot { frame, slot } = hit else {
            return Ok(false);
        };
        let ScopeCell::Slot(var_slot) = &self.frames[frame].slots[slot] else {
            return Ok(false);
        };
        let (is_readonly, tied_peer) = (
            var_slot.flags.contains(VarFlags::READONLY),
            var_slot.tied_peer,
        );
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
        if self.frames[frame].getopts_cursor.is_some() && Some(resolved) == self.optind_sym {
            self.frames[frame].getopts_cursor = None;
        }
        if let Some((peer_sym, _)) = tied_peer
            && let Some(peer_slot) = self.frames[frame].find_slot(peer_sym)
        {
            self.frames[frame].slots[peer_slot] = ScopeCell::UnsetShadow;
        }
        self.bump_epoch();
        self.mark_export_change(frame);
        Ok(true)
    }

    /// Returns the active positional parameters (`$1`, `$2`, ...) for the innermost function/top frame.
    #[must_use]
    pub fn positional_params(&self) -> &[SmallBytes] {
        self.frames
            .iter()
            .rev()
            .find_map(|f| match &f.kind {
                ScopeKind::Function { positional, .. } => Some(positional.as_slice()),
                _ => None,
            })
            .unwrap_or(&self.global_positional)
    }

    /// Replaces the active positional parameters (`set -- ...`) in the innermost function/top frame.
    pub fn set_positional_params(&mut self, params: Vec<SmallBytes>) {
        for frame in self.frames.iter_mut().rev() {
            if let ScopeKind::Function { positional, .. } = &mut frame.kind {
                *positional = params;
                return;
            }
        }
        self.global_positional = params;
    }

    /// Returns `(BASH_ARGV, BASH_ARGC)` from innermost function frame outward to top-level args.
    #[must_use]
    pub fn bash_arg_stack(&self) -> (Vec<SmallBytes>, Vec<SmallBytes>) {
        let mut argv = Vec::new();
        let mut argc = Vec::new();
        for frame in self.frames.iter().rev() {
            if let ScopeKind::Function { ref positional, .. } = frame.kind {
                argv.extend(positional.iter().rev().cloned());
                argc.push(SmallBytes::from(positional.len().to_string()));
            }
        }
        argv.extend(self.global_positional.iter().rev().cloned());
        argc.push(SmallBytes::from(self.global_positional.len().to_string()));
        (argv, argc)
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
        if self.frames[frame_idx].getopts_cursor.is_some() && Some(sym) == self.optind_sym {
            self.frames[frame_idx].getopts_cursor = None;
        }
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

    pub fn bump_epoch_pub(&mut self) {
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
            AssignScope::Local | AssignScope::Global => {
                let is_global = scope == AssignScope::Global;
                let frame = if is_global {
                    GLOBAL_FRAME_IDX
                } else {
                    self.local_target_frame_idx()
                };
                if let Some(slot) = self.frames[frame].find_slot(name)
                    && let ScopeCell::Nameref { target, .. } = self.frames[frame].slots[slot]
                    && !self.is_empty_nameref_target(target)
                    && let Ok((resolved, _, false, _)) =
                        self.resolve_nameref_for_declare(name, mode, !is_global, is_global)
                {
                    return Ok((resolved, frame, self.frames[frame].find_slot(resolved)));
                }
                (name, frame, self.frames[frame].find_slot(name))
            }
            AssignScope::EnvPrefix => {
                let resolved = self.resolve_nameref_for_tempenv(name, mode);
                let frame = self.env_prefix_target_frame_idx();
                (resolved, frame, self.frames[frame].find_slot(resolved))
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
        if !self.has_private_vars && self.frames.len() <= 2 {
            let mut idx = self.frames.len();
            while idx > 0 {
                idx -= 1;
                if let Some(slot) = self.frames[idx].find_slot(name) {
                    match &self.frames[idx].slots[slot] {
                        ScopeCell::Slot(_) => {
                            return Ok((name, LookupHit::Slot { frame: idx, slot }));
                        }
                        ScopeCell::UnsetShadow => {
                            return Ok((name, LookupHit::UnsetShadow { frame: idx, slot }));
                        }
                        ScopeCell::Nameref { .. } => return self.resolve_symbol_slow(name, mode),
                    }
                }
            }
            return Ok((name, LookupHit::Missing));
        }
        self.resolve_symbol_slow(name, mode)
    }
}

impl crate::ShellState {
    /// Returns `true` and removes `arg_idx` if that Bash `read`/`printf` arg had unquoted `[`.
    pub fn take_bash_unquoted_array_ref(&mut self, arg_idx: usize) -> bool {
        let refs = &mut self.scopes.bash_unquoted_array_refs;
        let Some(pos) = refs.iter().position(|&i| i == arg_idx) else {
            return false;
        };
        refs.swap_remove(pos);
        true
    }

    /// Checks whether Bash `read`/`printf` argument `arg_idx` had an unquoted literal `[`.
    #[must_use]
    pub fn is_bash_unquoted_array_ref(&self, arg_idx: usize) -> bool {
        self.scopes.bash_unquoted_array_refs.contains(&arg_idx)
    }
}
