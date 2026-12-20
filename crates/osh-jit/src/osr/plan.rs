//! Typed plans for native code: what a hot loop or a shell function does, analyzed from `osh-hir`.
//!
//! Loops and functions share one set of expressions, conditions, statements, and variables. They
//! differ in how native code is entered and left, which [`LoopPlan`] and [`FuncPlan`] describe.

use std::sync::Arc;

use crate::mir::{CmpOp, CompiledPattern, LocalSlot};
use osh_core::{SmallBytes, Span, Symbol};
use osh_hir::{ArithId, CaseTerminator, HirUnit, TrimSide, WordId};
use osh_state::VarFlags;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

/// Attributes that change the text of a value when it is read.
pub const JUSTIFY_FLAGS: VarFlags = VarFlags::LEFT_JUSTIFY
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// What native code does with an integer variable.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct IntUse {
    pub read: bool,
    pub written: bool,
    /// By an arithmetic expression.
    pub written_as_arith: bool,
    /// By `x=text`.
    pub written_as_scalar: bool,
    pub read_before_write: bool,
    /// Read as text (`r=$i`, `"x$i"`); the variable must not carry a display format.
    pub str_read: bool,
    /// The text read may see the value at entry, which must be canonical decimal text.
    pub str_entry: bool,
    /// Written by an expression with a number like `0xff`, whose base a new Zsh integer takes.
    pub literal_base: bool,
}

impl IntUse {
    /// Adds what another part of the code does.
    pub const fn note(&mut self, is_read: bool, write_arith: bool, write_scalar: bool) {
        self.read |= is_read;
        self.read_before_write |= is_read && !self.written;
        self.written |= write_arith || write_scalar;
        self.written_as_arith |= write_arith;
        self.written_as_scalar |= write_scalar;
    }
}

/// Scratch results that code may hold at once, kept below the 32-entry ring of the runtime.
pub const MAX_SCRATCH: usize = 24;

/// Maximum nesting depth of speculatively inlined function calls (`outer -> mid -> leaf`).
pub const MAX_INLINE_DEPTH: u8 = 2;

/// Where the initial value of an integer slot comes from.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum IntOrigin {
    /// A shell variable, read from and written back to `ShellState`.
    Global(Symbol),
    /// A function-local variable (`local`, `typeset`, `integer`) that never reaches `ShellState`.
    Local(Symbol),
    /// Read-only `$#`.
    ArgCount,
    /// Read-only `$n` (`n >= 1`), parsed as an integer at entry.
    Positional(u32),
}

/// Where the initial value of a byte-string slot comes from.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum BytesOrigin {
    /// A shell variable, read from and written back to `ShellState`.
    Global(Symbol),
    /// A function-local variable that never reaches `ShellState`.
    Local(Symbol),
    /// Storage that a loop lends to a local variable of an inlined function.
    Lent(Symbol),
    /// Read-only `$n` (`n >= 1`).
    Positional(u32),
}

/// Integer variable held in a native slot.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct IntVar {
    pub origin: IntOrigin,
    pub slot: LocalSlot,
    /// Some path commits without writing the variable, so a dirty flag decides about writeback.
    pub conditionally_written: bool,
    pub dirty_slot: Option<LocalSlot>,
    pub uses: IntUse,
}

impl IntVar {
    pub fn new(origin: IntOrigin) -> Self {
        Self {
            origin,
            slot: LocalSlot(0),
            conditionally_written: false,
            dirty_slot: None,
            uses: IntUse::default(),
        }
    }

    /// Returns the shell variable behind the slot.
    pub const fn global(&self) -> Option<Symbol> {
        match self.origin {
            IntOrigin::Global(sym) => Some(sym),
            IntOrigin::Local(_) | IntOrigin::ArgCount | IntOrigin::Positional(_) => None,
        }
    }

    pub const fn mir_name(&self) -> Symbol {
        match self.origin {
            IntOrigin::Global(sym) | IntOrigin::Local(sym) => sym,
            IntOrigin::ArgCount | IntOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Byte-string variable held in a native slot.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct BytesVar {
    pub origin: BytesOrigin,
    pub slot: LocalSlot,
    pub init_bytes_idx: usize,
    pub read: bool,
    pub written: bool,
    pub conditionally_written: bool,
    pub dirty_slot: Option<LocalSlot>,
    pub read_before_write: bool,
}

impl BytesVar {
    pub const fn new(origin: BytesOrigin, index: usize) -> Self {
        Self {
            origin,
            slot: LocalSlot(0),
            init_bytes_idx: index,
            read: false,
            written: matches!(origin, BytesOrigin::Local(_) | BytesOrigin::Lent(_)),
            conditionally_written: false,
            dirty_slot: None,
            read_before_write: false,
        }
    }

    pub const fn note(&mut self, is_read: bool, is_write: bool) {
        self.read |= is_read;
        self.read_before_write |= is_read && !self.written;
        self.written |= is_write;
    }

    /// Returns the shell variable behind the slot.
    pub const fn global(&self) -> Option<Symbol> {
        match self.origin {
            BytesOrigin::Global(sym) => Some(sym),
            BytesOrigin::Local(_) | BytesOrigin::Lent(_) | BytesOrigin::Positional(_) => None,
        }
    }

    pub const fn mir_name(&self) -> Symbol {
        match self.origin {
            BytesOrigin::Global(sym) | BytesOrigin::Local(sym) | BytesOrigin::Lent(sym) => sym,
            BytesOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Indexed array read as `${a[i]}` or written as `a[i]=x`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ArrayVar {
    pub sym: Symbol,
    pub arr_slot: u16,
    pub written: bool,
}

/// Associative array read as `${m[k]}` or written as `m[k]=x`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct AssocVar {
    pub sym: Symbol,
    pub assoc_slot: u16,
    pub written: bool,
}

/// Shell state that native code touches and the settings it depends on.
#[derive(Clone, Default, Debug)]
pub struct Footprint {
    pub int_vars: Vec<IntVar>,
    pub bytes_vars: Vec<BytesVar>,
    pub array_vars: Vec<ArrayVar>,
    pub assoc_vars: Vec<AssocVar>,
    pub max_pos_arg: usize,
    pub has_bytes_len: bool,
    pub has_array_index_get: bool,
    pub has_assoc_get: bool,
    pub has_assoc_set: bool,
    pub has_fallible_arith: bool,
    pub has_local_decl: bool,
    /// Builtins whose name must still run the builtin.
    pub checked_builtins: SmallVec<[&'static [u8]; 6]>,
    /// `Some(splits)` when unquoted operands were compiled; `splits` records whether those
    /// undergo field splitting or globbing (`sh_word_split`, `glob_subst`).
    pub unquoted_args: Option<bool>,
}

/// `${+name}` operands inside arithmetic, resolved during analysis.
#[derive(Clone, Default, Debug)]
pub struct ArithExists {
    /// `${+m[key]}` as the array slot, its name, and the key.
    pub elements: FxHashMap<WordId, (u16, Symbol, BytesExpr)>,
    /// `${+m}` of an array known to exist.
    pub always: FxHashSet<WordId>,
}

/// Integer expression.
#[derive(Clone, Debug)]
pub enum IntExpr {
    Const(i64),
    Var(usize),
    Arith(ArithId),
    BytesLen(Box<BytesExpr>),
    /// `${a[i]}` operand of `-lt` and similar; deoptimizes unless the element is an integer.
    Element {
        word: WordId,
        empty_is_zero: bool,
    },
    AssocExists {
        assoc_slot: u16,
        var_sym: Symbol,
        key: Box<BytesExpr>,
    },
    /// `$?`
    Status,
}

/// Byte-string expression.
#[derive(Clone, Debug)]
pub enum BytesExpr {
    Literal(SmallBytes),
    Var(usize),
    Trim {
        src: usize,
        side: TrimSide,
        longest: bool,
        pattern: CompiledPattern,
    },
    ArrayGet {
        arr_slot: u16,
        index: Box<IntExpr>,
    },
    AssocGet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: Box<BytesExpr>,
    },
    /// Canonical decimal string of an integer expression (`$((e))` or integer `$i`).
    IntToStr(Box<IntExpr>),
    /// Left-to-right concatenation of 2..=8 word parts in an assignment context.
    Concat(Vec<BytesExpr>),
    /// Unquoted expansion that deoptimizes unless it yields exactly one unchanged field.
    OneField(Box<BytesExpr>),
}

impl BytesExpr {
    /// Counts the recycled scratch results the expression needs.
    pub fn scratch_uses(&self) -> usize {
        match self {
            Self::Literal(_) | Self::Var(_) | Self::Trim { .. } => 0,
            Self::ArrayGet { .. } | Self::IntToStr(_) => 1,
            Self::AssocGet { key, .. } => 1 + key.scratch_uses(),
            Self::Concat(parts) => {
                parts.len() + parts.iter().map(Self::scratch_uses).sum::<usize>()
            }
            Self::OneField(inner) => inner.scratch_uses(),
        }
    }
}

/// Condition of `while`, `until`, `if`, `[[ ... ]]`, `(( ... ))`, or a test command.
#[derive(Clone, Debug)]
pub enum Cond {
    Const(bool),
    Arith(ArithId),
    Not(Box<Cond>),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    IntCmp {
        op: CmpOp,
        lhs: IntExpr,
        rhs: IntExpr,
    },
    BytesNonEmpty(BytesExpr),
    BytesEmpty(BytesExpr),
    BytesEq {
        lhs: BytesExpr,
        rhs: BytesExpr,
        negated: bool,
    },
    PatternMatch {
        src: BytesExpr,
        pattern: CompiledPattern,
        raw_pattern: SmallBytes,
        negated: bool,
    },
}

impl Cond {
    fn scratch_uses(&self) -> usize {
        match self {
            Self::BytesNonEmpty(b) | Self::BytesEmpty(b) | Self::PatternMatch { src: b, .. } => {
                b.scratch_uses()
            }
            Self::BytesEq { lhs, rhs, .. } => lhs.scratch_uses() + rhs.scratch_uses(),
            Self::Not(inner) => inner.scratch_uses(),
            Self::And(a, b) | Self::Or(a, b) => a.scratch_uses() + b.scratch_uses(),
            Self::Const(_) | Self::Arith(_) | Self::IntCmp { .. } => 0,
        }
    }
}

/// Pattern of a `case` arm.
#[derive(Clone, Debug)]
pub enum CasePattern {
    Wildcard,
    Literal(SmallBytes),
    Glob {
        pattern: CompiledPattern,
        raw: SmallBytes,
    },
}

#[derive(Clone, Debug)]
pub struct CaseArm {
    pub patterns: Vec<CasePattern>,
    pub body: NativeStmt,
    pub terminator: CaseTerminator,
}

/// Header of a loop that runs from start to end inside a compiled function.
#[derive(Clone, Debug)]
pub enum InnerLoopKind {
    While(Cond),
    Until(Cond),
    CFor {
        init: Option<ArithId>,
        cond: Option<ArithId>,
        step: Option<ArithId>,
    },
}

/// Argument of an inlined shell function call, evaluated in source order.
#[derive(Clone, Debug)]
pub enum InlineArg {
    /// Unused pure argument proven free of arithmetic side effects and fallible ops.
    PureUnused,
    /// Byte-string argument (bound to `$k` when `bind`, or evaluated for subscript side effects).
    /// `guard` deoptimizes when an unquoted expansion would be dropped, split, or globbed.
    Bytes {
        expr: BytesExpr,
        bind: bool,
        guard: bool,
    },
    /// Integer argument (bound to `$k` when `bind`, or evaluated for arithmetic side effects/traps).
    Int { expr: IntExpr, bind: bool },
    /// Pure argument bound to both `$k` (byte string) and `$k` (integer).
    Both { bytes: BytesExpr, int: IntExpr },
    /// Integer argument bound to both `$k` (integer) and `$k` (decimal byte string via
    /// `int_to_bytes`), evaluated once.
    IntBoth { expr: IntExpr },
}

impl InlineArg {
    pub fn scratch_uses(&self) -> usize {
        match self {
            Self::PureUnused | Self::Int { .. } => 0,
            Self::IntBoth { .. } => 1,
            Self::Bytes { expr, .. } | Self::Both { bytes: expr, .. } => expr.scratch_uses(),
        }
    }
}

/// Shell function call compiled into the loop that makes it.
#[derive(Clone, Debug)]
pub struct InlineCall {
    pub callee_unit: Arc<HirUnit>,
    pub callee_plan: FuncPlan,
    pub args: Vec<InlineArg>,
    pub global_int_map: Vec<Option<usize>>,
    pub bytes_map: Vec<Option<usize>>,
    /// Array slots of the loop for the array slots of the callee.
    pub array_slots: Vec<u16>,
    pub assoc_slots: Vec<u16>,
}

/// Structured statement tree.
#[derive(Clone, Debug)]
pub enum NativeStmt {
    Empty,
    Seq(Vec<NativeStmt>),
    Arith(ArithId),
    Cond(Cond),
    IntAssign {
        dst: usize,
        expr: IntExpr,
    },
    BytesAssign {
        dst: usize,
        expr: BytesExpr,
    },
    AssocSet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: BytesExpr,
        val: BytesExpr,
    },
    ArraySet {
        arr_slot: u16,
        index: IntExpr,
        val: BytesExpr,
    },
    If {
        branches: Vec<(Cond, NativeStmt)>,
        else_body: Option<Box<NativeStmt>>,
    },
    Case {
        scrutinee: BytesExpr,
        arms: Vec<CaseArm>,
    },
    Loop {
        kind: InnerLoopKind,
        body: Box<NativeStmt>,
    },
    And {
        first: Box<NativeStmt>,
        second: Box<NativeStmt>,
    },
    Or {
        first: Box<NativeStmt>,
        second: Box<NativeStmt>,
    },
    Not(Box<NativeStmt>),
    SetStatus(i64),
    Return(Option<IntExpr>),
    Break,
    Continue,
    InlineCall(Box<InlineCall>),
    /// Cold path that deoptimizes before any `ShellState` mutation, so Tier-1 runs the call.
    DeoptFallback,
}

impl NativeStmt {
    /// Joins statements, flattening nested sequences.
    pub fn sequence(items: impl IntoIterator<Item = Self>) -> Self {
        let mut flat = Vec::new();
        for item in items {
            match item {
                Self::Empty => {}
                Self::Seq(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        match flat.len() {
            0 => Self::Empty,
            1 => flat.pop().expect("len 1"),
            _ => Self::Seq(flat),
        }
    }

    /// Returns `true` when `test` holds for a statement directly inside this one.
    pub fn any_child(&self, test: &mut dyn FnMut(&Self) -> bool) -> bool {
        match self {
            Self::Seq(items) => items.iter().any(test),
            Self::If {
                branches,
                else_body,
            } => {
                branches.iter().any(|(_, body)| test(body))
                    || else_body.as_deref().is_some_and(test)
            }
            Self::Case { arms, .. } => arms.iter().any(|arm| test(&arm.body)),
            Self::And { first, second } | Self::Or { first, second } => test(first) || test(second),
            Self::Loop { body: inner, .. } | Self::Not(inner) => test(inner),
            Self::Empty
            | Self::Arith(_)
            | Self::Cond(_)
            | Self::IntAssign { .. }
            | Self::BytesAssign { .. }
            | Self::AssocSet { .. }
            | Self::ArraySet { .. }
            | Self::SetStatus(_)
            | Self::Return(_)
            | Self::Break
            | Self::Continue
            | Self::InlineCall(_)
            | Self::DeoptFallback => false,
        }
    }

    pub fn can_return(&self) -> bool {
        matches!(self, Self::Return(_)) || self.any_child(&mut |child| child.can_return())
    }

    /// Returns `true` when a `continue` of the enclosing loop occurs.
    pub fn has_continue(&self) -> bool {
        match self {
            Self::Continue => true,
            Self::Loop { .. } => false,
            _ => self.any_child(&mut |child| child.has_continue()),
        }
    }

    /// Counts statements in this tree, including bodies of any inlined calls.
    pub fn stmt_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Seq(items) => items.iter().map(Self::stmt_count).sum(),
            Self::InlineCall(call) => 1 + call.callee_plan.body.stmt_count(),
            _ => {
                let mut total = 1;
                self.any_child(&mut |child| {
                    total += child.stmt_count();
                    false
                });
                total
            }
        }
    }

    /// Counts the recycled scratch results the statement may hold at once.
    pub fn scratch_uses(&self) -> usize {
        let own = match self {
            Self::BytesAssign { expr, .. } => expr.scratch_uses(),
            Self::AssocSet { key, val, .. } => key.scratch_uses() + val.scratch_uses(),
            Self::ArraySet { val, .. } => val.scratch_uses(),
            Self::Cond(cond) => cond.scratch_uses(),
            Self::If { branches, .. } => branches.iter().map(|(c, _)| c.scratch_uses()).sum(),
            Self::Case { scrutinee, .. } => scrutinee.scratch_uses(),
            Self::InlineCall(call) => {
                call.args.iter().map(InlineArg::scratch_uses).sum::<usize>()
                    + call.callee_plan.body.scratch_uses()
            }
            Self::Loop { .. } => 32,
            _ => 0,
        };
        let mut total = own;
        self.any_child(&mut |child| {
            total += child.scratch_uses();
            false
        });
        total
    }
}

/// Header of a loop that native code enters at a back edge.
#[derive(Clone, Debug)]
pub enum LoopKind {
    While(Cond),
    Until(Cond),
    CFor {
        cond: Option<ArithId>,
        step: Option<ArithId>,
    },
    /// `repeat N` driven by the active `IterState::Repeat { remaining }` counter.
    Repeat,
    /// `for var in ...` driven by the active `IterState::ForIn { items, idx }` snapshot.
    ForIn {
        var: usize,
        iter_arr_slot: u16,
    },
}

/// Loop ready for lowering.
#[derive(Clone, Debug)]
pub struct LoopPlan {
    pub kind: LoopKind,
    pub body: NativeStmt,
    pub footprint: Footprint,
    pub exists: ArithExists,
    pub inlined_funcs: Vec<(Symbol, u64)>,
    pub max_inline_depth: u8,
    pub has_arg_guard: bool,
    pub has_loops: bool,
    pub span: Span,
}

/// Shell function ready for lowering.
#[derive(Clone, Debug)]
pub struct FuncPlan {
    pub body: NativeStmt,
    pub footprint: Footprint,
    pub exists: ArithExists,
    pub inlined_funcs: Vec<(Symbol, u64)>,
    pub max_inline_depth: u8,
    pub has_loops: bool,
    pub has_deopt_fallback: bool,
    pub span: Span,
}
