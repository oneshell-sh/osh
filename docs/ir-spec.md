# Unified Shell (`osh`) multi-layer IR, bytecode, and Forge JIT specification

This reference defines the exact Rust data shapes across all four compiler layers (`osh-hir`, `osh-mir`, `osh-vm`, and `osh-jit-forge`) plus `osh-core`, `osh-state`, and `osh-sys`. Every crate except `osh-sys` and `osh-jit-forge` enables `#![forbid(unsafe_code)]`.

## 1. Zero-copy primitives and dialect policy (`osh-core`)

`SmallBytes` keeps strings up to 22 bytes inline on the stack (24 bytes total) and spills longer strings to an `ArcSlice`, making Zsh prefix/suffix trims (`${s#foo}`, `${x%_baz}`) and substring slices (`${s[2,5]}`) O(1) zero-copy operations with zero heap allocation.

```rust
use std::sync::Arc;

/// 24-byte binary-safe byte string: inline up to 22 bytes, or O(1) copy-on-write slice of `Arc<[u8]>`.
/// Preserves embedded NUL bytes for Zsh scalars and arbitrary Unix filenames.
#[derive(Clone, Debug)]
pub enum SmallBytes {
    Inline { len: u8, buf: [u8; 22] },
    Slice { arc: Arc<[u8]>, start: u32, len: u32 },
}

impl SmallBytes {
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Slice { arc, start, len } => {
                let s = *start as usize;
                &arc[s..s + *len as usize]
            }
        }
    }

    /// Zero-copy prefix strip: O(1) pointer/offset adjustment for heap slices, register copy for inline.
    #[inline]
    pub fn strip_prefix_bytes(&self, prefix: &[u8]) -> Option<Self> {
        if !self.as_bytes().starts_with(prefix) {
            return None;
        }
        let n = prefix.len();
        match self {
            Self::Inline { len, buf } => {
                let new_len = (*len as usize) - n;
                let mut out = [0u8; 22];
                out[..new_len].copy_from_slice(&buf[n..*len as usize]);
                Some(Self::Inline { len: new_len as u8, buf: out })
            }
            Self::Slice { arc, start, len } => Some(Self::Slice {
                arc: Arc::clone(arc),
                start: *start + n as u32,
                len: *len - n as u32,
            }),
        }
    }
}

/// Interned identifier valid within one `ShellState::interner`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct Symbol(pub u32);

/// Validated non-empty NUL-free bytes safe for POSIX `open`, `execve`, and `envp`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct NulFreeBytes(Vec<u8>);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct Fd(u32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct ExitStatus(pub i32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct Pid(pub i32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct Pgid(pub i32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct JobId(pub u32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct Signal(pub i32);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct SourceId(pub u32);

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Span {
    pub source: SourceId,
    pub start: u32,
    pub end: u32,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum DialectId {
    Zsh,   // Primary target
    Posix, // Exercised from Day 1 via Zsh `emulate -L sh`
    Bash,  // Future additive frontend
    Fish,  // Future additive frontend
}

/// Parse-time grammar switches projected into `SyntaxView` between top-level commands.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct SyntaxOptions {
    pub dialect: DialectId,
    pub alias_mode: AliasMode,
    pub extended_glob: bool,        // Zsh `EXTENDED_GLOB` (`#`, `^`, `~`)
    pub ksh_glob: bool,             // Zsh `KSH_GLOB` / Bash `extglob`
    pub rc_quotes: bool,            // Zsh `RC_QUOTES` (`''` inside `'...'`)
    pub short_loops: bool,          // Zsh `SHORT_LOOPS`
    pub interactive_comments: bool, // `#` in interactive mode
    pub ignore_braces: bool,
    pub process_subst: bool,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum AliasMode {
    Disabled,
    CommandPosition,
    GlobalAndSuffix, // Zsh `alias -g` and `alias -s`
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ArrayBase {
    ZeroBased, // `KSH_ARRAYS` / Bash
    OneBased,  // Zsh default / Fish
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ConcatMode {
    Splice,
    Cartesian { empty_annihilates: bool }, // Zsh `RC_EXPAND_PARAM` (false), Fish (true)
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ScopeLookupMode {
    Dynamic, // Zsh, POSIX, Bash
    Lexical, // Fish
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum NoMatchPolicy {
    KeepLiteral, // `NO_NOMATCH`, POSIX, Bash default
    NullGlob,    // `NULL_GLOB`
    Error,       // Zsh `NOMATCH` default, Fish
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum NulPolicy {
    Allow,       // Zsh binary scalars
    StripSilent, // POSIX / Bash
}

/// Immutable per-frame runtime semantics. Zero process-global `AtomicBool` flags exist.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SemanticsPolicy {
    pub dialect: DialectId,
    pub array_base: ArrayBase,
    pub sparse_arrays: bool,
    pub word_split_default: bool,  // false in Zsh unless `SH_WORD_SPLIT`
    pub glob_on_expansion: bool,   // false in Zsh unless `GLOB_SUBST`
    pub concat_mode: ConcatMode,
    pub scope_mode: ScopeLookupMode,
    pub glob_nomatch: NoMatchPolicy,
    pub glob_dot: bool,
    pub glob_star: bool,
    pub glob_nocase: bool,
    pub multios: bool,             // true by default in Zsh
    pub errexit: bool,
    pub nounset: bool,
    pub pipefail: bool,
    pub noclobber: bool,
    pub lastpipe: bool,            // true by default in Zsh
    pub local_options: bool,       // Zsh `LOCAL_OPTIONS`
    pub local_traps: bool,         // Zsh `LOCAL_TRAPS`
    pub nul_in_scalar: NulPolicy,
    pub sh_nullcmd: bool,
}
```

## 2. Layer 1: Shell HIR (`osh-hir`)

Arena-backed semantic tree with branded `u32` IDs and zero PUA byte markers.

```rust
use smallvec::SmallVec;
use osh_core::{ConcatMode, DialectId, Fd, SmallBytes, Span, Symbol};

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct StmtId(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WordId(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct RedirId(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ArithId(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct CondId(pub u32);

#[derive(Clone, Debug)]
pub struct HirUnit {
    pub dialect: DialectId,
    pub root: StmtId,
    pub stmts: Vec<(Stmt, Span)>,
    pub words: Vec<(WordExpr, Span)>,
    pub redirs: Vec<(Redir, Span)>,
    pub ariths: Vec<(ArithExpr, Span)>,
    pub conds: Vec<(CondExpr, Span)>,
}

#[derive(Clone, Debug)]
pub struct WordExpr {
    pub parts: SmallVec<[WordPart; 4]>,
    pub concat_override: Option<ConcatMode>,
}

#[derive(Clone, Debug)]
pub enum WordPart {
    Literal { bytes: SmallBytes, quoted: bool },
    DoubleQuoted(SmallVec<[WordPart; 4]>),
    Tilde(TildePrefix),
    Brace(BraceExpr),
    Param(Box<ParamExpand>),
    CmdSubst { body: StmtId, mode: CmdSubstMode },
    Arith(ArithId),
    ProcSubst { dir: ProcSubstDir, body: StmtId }, // `<(...)`, `>(...)`, Zsh `=(...)`
    Glob(GlobPart),
}

#[derive(Clone, Debug)]
pub struct ParamExpand {
    pub target: ParamTarget,
    pub subscript: Option<Subscript>,
    pub op: ParamOp,
    pub zsh_flags: SmallVec<[ZshParamFlag; 2]>,
    pub modifiers: SmallVec<[ZshModifier; 2]>,
    pub split_override: Option<bool>,     // `${=var}`
    pub glob_override: Option<bool>,      // `${~var}`
    pub rc_expand_override: Option<bool>, // `${^var}`
    pub exists_test: bool,                // Zsh `${+var}`
}

#[derive(Clone, Debug)]
pub enum ParamTarget {
    Named(Symbol),
    Positional(u32),
    Special(SpecialParam),
    Nested(Box<ParamExpand>), // Zsh `${${(f)x}[1]}`
}

#[derive(Clone, Debug)]
pub enum ParamOp {
    None,
    Length,
    Keys { splice: bool },
    Indirect,
    Default { colon_null: bool, word: WordId },
    AssignDefault { colon_null: bool, word: WordId },
    ErrorIfUnset { colon_null: bool, msg: Option<WordId> },
    Alternate { colon_null: bool, word: WordId },
    Trim { side: TrimSide, longest: bool, pattern: WordId },
    Replace { mode: ReplaceMode, pattern: WordId, replacement: WordId },
    CaseMod { mode: CaseMode, pattern: Option<WordId> },
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Empty,
    Simple(SimpleCmd),
    Pipeline {
        stages: SmallVec<[StmtId; 4]>,
        pipe_stderr: SmallVec<[bool; 4]>,
        negated: bool,
        timed: bool,
    },
    List { first: StmtId, op: ListOp, second: StmtId },
    Subshell { body: StmtId, redirs: SmallVec<[RedirId; 2]> },
    Block { body: StmtId, scope: BlockScopeKind, redirs: SmallVec<[RedirId; 2]> },
    If {
        branches: SmallVec<[(StmtId, StmtId); 2]>,
        else_body: Option<StmtId>,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Loop(LoopStmt), // While, Until, ForIn, CFor, Repeat, Select
    Case {
        scrutinee: WordId,
        arms: SmallVec<[CaseArm; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
    },
    FuncDef {
        names: SmallVec<[WordId; 1]>, // Zsh allows multi-name `f g () { ... }`
        body: StmtId,
        attrs: FuncDefAttrs,
    },
    AnonFunc { body: StmtId, args: SmallVec<[WordId; 4]>, redirs: SmallVec<[RedirId; 2]> },
    ArithCmd { expr: ArithId, redirs: SmallVec<[RedirId; 2]> },
    CondCmd { expr: CondId, redirs: SmallVec<[RedirId; 2]> },
    TryAlways { try_body: StmtId, always_body: StmtId },
    Coproc { name: Option<Symbol>, body: StmtId },
    Flow(FlowControl),
}
```

## 3. Layer 2: Typed SSA Shell MIR (`osh-mir`)

Shell MIR is a target-independent SSA Control-Flow Graph with block parameters (directly isomorphic to `forge-ir`) designed for shell-level optimization passes before lowering to either Tier-1 bytecode or Tier-2 Forge JIT.

```rust
use smallvec::SmallVec;
use osh_core::{DialectId, SmallBytes, Span, Symbol};
use osh_pattern::CompiledPattern;

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct MirBlockId(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct MirVal(pub u32);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct LocalSlot(pub u16);
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct MirFuncId(pub u32);

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MirTy {
    Int64,       // Unboxed scalar integer (promotes directly to Forge Type::I64)
    Float64,     // Unboxed Zsh float (promotes directly to Forge Type::F64)
    Bool,        // Condition bit
    Status,      // i32 exit status
    Bytes,       // SmallBytes handle
    Fields,      // Expanded argv list handle
    RedirPlan,   // Open/dup redirection plan handle
    DynVal,      // Boxed Value handle (when type is not statically specialized)
}

#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct EffectSummary {
    pub pure_arith: bool,           // Eligible for Forge pure-register loop JIT
    pub pure_inprocess: bool,       // Eligible for zero-fork in-process `$(...)`
    pub spawns_external: bool,
    pub mutates_process_state: bool, // `cd`, `umask`, `exec`, `ulimit`
    pub dynamic_eval: bool,
    pub jit_eligible: bool,         // Can lower cleanly to `forge-ir` (with leaf helpers)
}

#[derive(Clone, Debug)]
pub struct MirFunction {
    pub name: Option<Symbol>,
    pub dialect: DialectId,
    pub effects: EffectSummary,
    /// Statically promoted `local`/`typeset` slots (zero HashMap alloc on call).
    pub local_slots: Vec<LocalSlotMeta>,
    pub blocks: Vec<MirBlock>,
    pub val_types: Vec<MirTy>,
    pub unwind_regions: Vec<MirUnwindRegion>,
    pub patterns: Vec<CompiledPattern>,
    pub literals: Vec<SmallBytes>,
    pub sub_funcs: Vec<MirFunction>,
}

#[derive(Clone, Debug)]
pub struct LocalSlotMeta {
    pub name: Symbol,
    pub speculated_ty: MirTy,
    pub escapes_to_dynamic: bool, // True if `eval` or a callee may read it dynamically
}

#[derive(Clone, Debug)]
pub struct MirBlock {
    pub params: SmallVec<[(MirVal, MirTy); 4]>,
    pub insts: Vec<(MirInst, Span)>,
    pub term: MirTerm,
    pub is_loop_header: bool,
}

#[derive(Clone, Debug)]
pub enum MirInst {
    // Unboxed scalar arithmetic (1:1 lowering to forge-ir)
    ConstInt { dst: MirVal, val: i64 },
    ConstFloat { dst: MirVal, val: f64 },
    ConstBytes { dst: MirVal, lit: u32 },
    IAdd { dst: MirVal, lhs: MirVal, rhs: MirVal },
    ISub { dst: MirVal, lhs: MirVal, rhs: MirVal },
    IMul { dst: MirVal, lhs: MirVal, rhs: MirVal },
    IDiv { dst: MirVal, lhs: MirVal, rhs: MirVal },
    ICmp { dst: MirVal, op: CmpOp, lhs: MirVal, rhs: MirVal },
    IntToStatus { dst: MirVal, src: MirVal },

    // Promoted local slots vs dynamic variables with explicit speculation guards
    LoadLocalInt { dst: MirVal, slot: LocalSlot },
    StoreLocalInt { slot: LocalSlot, val: MirVal },
    LoadLocalBytes { dst: MirVal, slot: LocalSlot },
    StoreLocalBytes { slot: LocalSlot, val: MirVal },
    LoadDynVar { dst: MirVal, name: Symbol, cache_slot: u16 },
    StoreDynVar { name: Symbol, val: MirVal, cache_slot: u16 },
    GuardEpoch { expected_epoch_val: MirVal, deopt: DeoptPointId },
    GuardInt { val: MirVal, dst_int: MirVal, deopt: DeoptPointId },

    // Specialized string, pattern, and assoc-array fast paths (also JIT-callable as leaf helpers)
    TrimFast {
        dst: MirVal,
        src: MirVal,
        pat: u32, // Index into `MirFunction::patterns` (`CompiledPattern`)
        side: TrimSide,
        longest: bool,
    },
    ReplaceFast {
        dst: MirVal,
        src: MirVal,
        pat: u32,
        rep: MirVal,
        all: bool,
    },
    AssocGet { dst: MirVal, var: Symbol, key: MirVal, cache_slot: u16 },
    AssocExists { dst: MirVal, var: Symbol, key: MirVal, cache_slot: u16 },
    ParamExpandGeneral { dst: MirVal, spec: u32, quoted: bool },

    // Fast-path direct builtin / command / pipeline / subshell ops
    WordBuild { dst: MirVal, plan: u32 },
    ExecBuiltinFast { dst: MirVal, builtin: BuiltinId, argv: MirVal },
    ExecSimple { dst: MirVal, assigns: Option<MirVal>, argv: MirVal, redirs: Option<MirVal> },
    ExecPipeline { dst: MirVal, stages: u32, negated: bool },
    ExecSubshell { dst: MirVal, sub: u32, inprocess_pure: bool, redirs: Option<MirVal> },
    CallShellFunc { dst: MirVal, target: Symbol, argv: MirVal },

    // Safepoints and loop profiling hooks (OSR entry point)
    Safepoint { deopt: DeoptPointId },
    LoopBackedgeTick { loop_id: u16, deopt: DeoptPointId },
}

#[derive(Clone, Debug)]
pub enum MirTerm {
    Jump { target: MirBlockId, args: SmallVec<[MirVal; 4]> },
    Branch { cond: MirVal, then_bb: MirBlockId, then_args: SmallVec<[MirVal; 4]>, else_bb: MirBlockId, else_args: SmallVec<[MirVal; 4]> },
    /// Literal-folded `case` dispatch (lowers to perfect hash / length-bucketed jump table).
    SwitchBytes { scrutinee: MirVal, table: u32, default_bb: MirBlockId },
    Return { status: MirVal },
}

/// Captures how to reconstruct Tier-1 VM registers if Tier-2 Forge JIT deoptimizes.
#[derive(Clone, Debug)]
pub struct DeoptPoint {
    pub tier1_pc: u32,
    pub live_mappings: SmallVec<[(u16, MirVal); 8]>, // (vm_reg, mir_val)
}
```

## 4. Layer 3A & 3B: Tier-1 Register VM (`osh-vm`) and Tier-2 Forge JIT (`osh-jit-forge`)

`osh-vm` runs cold commands and deopt continuations on a contiguous reusable register window. Hot loops (OSR) and hot functions invoke `JitBackend`, implemented by `osh-jit-forge` over `forge-ir`, `forge-opt`, `forge-codegen`, and `forge-x86_64` / `forge-aarch64`.

```rust
use std::sync::Arc;
use osh_core::{ExitStatus, Signal};
use osh_mir::{MirFunction, MirFuncId};

/// Explicit reason a Tier-2 Forge JIT region returned control to Tier-1 `osh-vm`.
#[repr(i32)]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JitExitCode {
    Completed = 0,
    DeoptSignalPending = 1,
    DeoptScopeEpochChanged = 2,
    DeoptTypeMismatch = 3,
    DeoptIntOverflow = 4,
    DeoptRuntimeError = 5,
}

/// ABI-stable context pointer passed in `rdi` (x86-64) / `x0` (AArch64) to every Forge JIT function.
#[repr(C)]
pub struct JitExecCtx {
    /// Raw pointer to active `ShellState` (borrowed exclusively for the JIT invocation).
    pub state_ptr: *mut std::ffi::c_void,
    /// Raw pointer to active `OsWorld` implementation.
    pub world_ptr: *mut std::ffi::c_void,
    /// Pointer to `osh-sys` async-signal-safe `AtomicU64` pending-signal mask.
    /// Read via `MemFlags::VOLATILE` at every loop backedge safepoint.
    pub pending_signals_ptr: *const u64,
    /// Pointer to `ShellState::scopes.scope_epoch` for O(1) guard checks.
    pub scope_epoch_ptr: *const u64,
    /// Contiguous pointer to current function's `LocalSlot` array (`*mut VmVal` / unboxed slots).
    pub local_slots_ptr: *mut u64,
    /// Out-parameter populated on non-zero `JitExitCode` with `DeoptPointId` and live register spill.
    pub deopt_id: u32,
    pub last_status: i32,
}

/// Compiled native code handle owned by `JitBackend`; freed on `Drop` via `munmap`.
pub trait CompiledJitEntry: Send + Sync {
    /// Safety: caller ensures `ctx` pointers are valid and uniquely borrowed for the call duration.
    fn invoke(&self, ctx: &mut JitExecCtx) -> JitExitCode;
    fn code_bytes(&self) -> usize;
}

/// Tiering seam defined in `osh-vm` and implemented in `osh-jit-forge`.
/// Isolates the entire shell from `0xtlt/forge` internal API changes.
pub trait JitBackend: Send + Sync {
    fn compile_function(
        &mut self,
        id: MirFuncId,
        mir: &MirFunction,
        opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError>;

    fn compile_osr_loop(
        &mut self,
        id: MirFuncId,
        loop_id: u16,
        mir: &MirFunction,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError>;
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JitOptTier {
    /// `OptLevel::O0` + `CodegenContext::fast = true` (~170 us compile latency for fast OSR).
    FastOsr,
    /// `OptLevel::O2` (~210 us+ compile latency for hot functions and long loops).
    Optimizing,
}
```

### Forge JIT lowering and `JitSlab` invariants (`osh-jit-forge`)

1. **Direct SSA mapping.** Each `MirBlock` maps 1:1 to a `forge_ir::Block`, each `MirTy::Int64`/`Float64`/`Status` maps to `forge_ir::Type::{I64, F64, I32}`, and each `MirInst::IAdd`/`ISub`/`IMul`/`ICmp` emits the exact `forge-ir` instruction via `FunctionBuilder`.
2. **Volatile safepoints.** Every `MirInst::Safepoint` / `LoopBackedgeTick` emits `b.load(Type::I64, MemFlags::VOLATILE, pending_signals_ptr, 0)` followed by a cold branch (`b.set_cold(deopt_bb)`) returning `JitExitCode::DeoptSignalPending`, guaranteeing `forge-opt` never hoists or eliminates Ctrl-C interruption checks while keeping the hot loop straight-line.
3. **Leaf runtime helpers.** Non-scalar operations (`TrimFast` on complex globs, `AssocGet`, `ParamExpandGeneral`, `ExecBuiltinFast`, `CallShellFunc`) declare `Linkage::Import` symbols in `forge_ir::Module` resolved by `JitSlab` to `extern "C"` Rust leaf functions (`rt_trim_fast`, `rt_assoc_get`, `rt_param_expand`, `rt_exec_builtin`, `rt_call_func`).
4. **W^X `JitSlab` memory safety.** `JitSlab` allocates anonymous pages via `mmap(PROT_READ | PROT_WRITE)`, copies `CompiledFunction::code`, lays out 8-byte GOT slots (`X86GotPcRel32` / `Arm64GotPage21`) and 14-byte indirect jump veneers (`X86CallPc32` / `Arm64Call26`) inside the same slab so every PC-relative displacement stays within range, flips protection to `PROT_READ | PROT_EXEC` via `mprotect` (plus instruction cache flush on AArch64), and unmaps on `Drop`. Pages are never writable and executable simultaneously.

## 5. Instantiable state, dense slots, and OS boundary (`osh-state`, `osh-sys`)

```rust
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use rustc_hash::FxHashMap;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Pid, SemanticsPolicy, Signal, SmallBytes, Span, Symbol, SyntaxOptions};
use osh_hir::HirUnit;
use osh_mir::MirFunction;

#[derive(Clone, Debug)]
pub enum Value {
    Scalar(SmallBytes),
    Integer(i64),
    Float(f64),
    DenseArray(Vec<SmallBytes>),                  // Zsh 1-based arrays, dense Bash arrays, Fish lists
    SparseArray(BTreeMap<usize, SmallBytes>),     // Bash sparse arrays
    AssocArray(FxHashMap<SmallBytes, SmallBytes>),// Zsh `typeset -A`, Bash `declare -A`
}

#[derive(Clone, Debug)]
pub struct ScopeFrame {
    pub kind: ScopeKind,
    /// Dense slot storage: O(1) indexed by `LocalSlot` (for static locals) or epoch-cached `slot_idx`.
    pub slots: Vec<ScopeCell>,
    /// Lazy symbol-to-slot map populated only when a frame has dynamic lookup or `eval`.
    pub index: Option<FxHashMap<Symbol, u32>>,
}

#[derive(Clone, Debug)]
pub struct ScopeStack {
    pub frames: Vec<ScopeFrame>,
    /// Incremented only on frame push/pop or slot creation/unset; value writes keep epoch stable.
    pub scope_epoch: u64,
}

#[derive(Clone, Debug)]
pub struct FunctionEntry {
    pub id: u64,
    pub name: Symbol,
    pub dialect: DialectId,
    pub hir: Arc<HirUnit>,
    pub mir: Option<Arc<MirFunction>>, // Lazily lowered on first call
    pub call_count: u32,               // Triggers Tier-2 Forge JIT at threshold (16)
    pub defined_at: Span,
    pub source_text: Option<Arc<str>>,
}

/// Complete, instantiable shell state. Zero global mutable state.
pub struct ShellState {
    pub interner: Arc<Interner>,
    pub scopes: ScopeStack,
    pub syntax: SyntaxOptions,
    pub policy: Arc<SemanticsPolicy>,
    pub aliases: Arc<AliasTable>,
    pub functions: Arc<FxHashMap<Symbol, Arc<FunctionEntry>>>,
    pub path_cache: FxHashMap<Symbol, NulFreeBytes>, // O(1) `$commands` + external exec lookup
    pub traps: TrapTable,
    pub hooks: ZshHookTable,                         // precmd, preexec, chpwd, periodic, zshexit
    pub jobs: JobTable,
    pub dir_stack: Vec<SmallBytes>,
    pub fpath: Vec<SmallBytes>,
    pub last_status: ExitStatus,
    pub pipestatus: Vec<ExitStatus>,
    pub last_bg_pid: Option<Pid>,
    pub subshell_depth: u32,
    pub max_call_depth: u32,
    pub interactive: bool,
}
```

`OsWorld` (`osh-sys`) retains the exact single-threaded POSIX contract (`spawn_external` via `posix_spawn`/`vfork`, `fork_subshell`, `dup_high_cloexec`, `spawn_multio_tee`, `spawn_multio_cat`, self-pipe `SignalBridge` exposing `pending_signals_ptr() -> *const u64` for zero-cost JIT safepoint reads, and in-memory `MockWorld` for parallel unit and Miri testing).
