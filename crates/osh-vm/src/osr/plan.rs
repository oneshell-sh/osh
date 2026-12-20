//! Typed plans for native code: what a hot loop or a shell function does, analyzed from `osh-hir`.
//!
//! Loops and functions share one set of expressions, conditions, statements, and variables. They
//! differ in how native code is entered and left, which [`LoopPlan`] and [`FuncPlan`] describe.

use std::sync::Arc;

use osh_core::{SmallBytes, Span, Symbol};
use osh_hir::{ArithId, CaseTerminator, HirUnit, TrimSide, WordId};
use osh_mir::{CmpOp, CompiledPattern, LocalSlot};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::int_slot::IntUse;

/// Scratch results that code may hold at once, kept below the 32-entry ring of the runtime.
pub(super) const MAX_SCRATCH: usize = 24;

/// Maximum nesting depth of speculatively inlined function calls (`outer -> mid -> leaf`).
pub(super) const MAX_INLINE_DEPTH: u8 = 2;

/// Where the initial value of an integer slot comes from.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub(super) enum IntOrigin {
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
pub(super) enum BytesOrigin {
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
pub(super) struct IntVar {
    pub(super) origin: IntOrigin,
    pub(super) slot: LocalSlot,
    /// Some path commits without writing the variable, so a dirty flag decides about writeback.
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) uses: IntUse,
}

impl IntVar {
    pub(super) fn new(origin: IntOrigin) -> Self {
        Self {
            origin,
            slot: LocalSlot(0),
            conditionally_written: false,
            dirty_slot: None,
            uses: IntUse::default(),
        }
    }

    /// Returns the shell variable behind the slot.
    pub(super) const fn global(&self) -> Option<Symbol> {
        match self.origin {
            IntOrigin::Global(sym) => Some(sym),
            IntOrigin::Local(_) | IntOrigin::ArgCount | IntOrigin::Positional(_) => None,
        }
    }

    pub(super) const fn mir_name(&self) -> Symbol {
        match self.origin {
            IntOrigin::Global(sym) | IntOrigin::Local(sym) => sym,
            IntOrigin::ArgCount | IntOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Byte-string variable held in a native slot.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct BytesVar {
    pub(super) origin: BytesOrigin,
    pub(super) slot: LocalSlot,
    pub(super) init_bytes_idx: usize,
    pub(super) read: bool,
    pub(super) written: bool,
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) read_before_write: bool,
}

impl BytesVar {
    pub(super) const fn new(origin: BytesOrigin, index: usize) -> Self {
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

    pub(super) const fn note(&mut self, is_read: bool, is_write: bool) {
        self.read |= is_read;
        self.read_before_write |= is_read && !self.written;
        self.written |= is_write;
    }

    /// Returns the shell variable behind the slot.
    pub(super) const fn global(&self) -> Option<Symbol> {
        match self.origin {
            BytesOrigin::Global(sym) => Some(sym),
            BytesOrigin::Local(_) | BytesOrigin::Lent(_) | BytesOrigin::Positional(_) => None,
        }
    }

    pub(super) const fn mir_name(&self) -> Symbol {
        match self.origin {
            BytesOrigin::Global(sym) | BytesOrigin::Local(sym) | BytesOrigin::Lent(sym) => sym,
            BytesOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Indexed array read as `${a[i]}` or written as `a[i]=x`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct ArrayVar {
    pub(super) sym: Symbol,
    pub(super) arr_slot: u16,
    pub(super) written: bool,
}

/// Associative array read as `${m[k]}` or written as `m[k]=x`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct AssocVar {
    pub(super) sym: Symbol,
    pub(super) assoc_slot: u16,
    pub(super) written: bool,
}

/// Shell state that native code touches and the settings it depends on.
#[derive(Clone, Default, Debug)]
pub(super) struct Footprint {
    pub(super) int_vars: Vec<IntVar>,
    pub(super) bytes_vars: Vec<BytesVar>,
    pub(super) array_vars: Vec<ArrayVar>,
    pub(super) assoc_vars: Vec<AssocVar>,
    pub(super) max_pos_arg: usize,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_fallible_arith: bool,
    pub(super) has_local_decl: bool,
    /// Builtins whose name must still run the builtin.
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    /// `Some(splits)` when unquoted operands were compiled; `splits` records whether those
    /// undergo field splitting or globbing (`sh_word_split`, `glob_subst`).
    pub(super) unquoted_args: Option<bool>,
}

/// `${+name}` operands inside arithmetic, resolved during analysis.
#[derive(Clone, Default, Debug)]
pub(super) struct ArithExists {
    /// `${+m[key]}` as the array slot, its name, and the key.
    pub(super) elements: FxHashMap<WordId, (u16, Symbol, BytesExpr)>,
    /// `${+m}` of an array known to exist.
    pub(super) always: FxHashSet<WordId>,
}

/// Integer expression.
#[derive(Clone, Debug)]
pub(super) enum IntExpr {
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
pub(super) enum BytesExpr {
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
    pub(super) fn scratch_uses(&self) -> usize {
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
pub(super) enum Cond {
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
pub(super) enum CasePattern {
    Wildcard,
    Literal(SmallBytes),
    Glob {
        pattern: CompiledPattern,
        raw: SmallBytes,
    },
}

#[derive(Clone, Debug)]
pub(super) struct CaseArm {
    pub(super) patterns: Vec<CasePattern>,
    pub(super) body: NativeStmt,
    pub(super) terminator: CaseTerminator,
}

/// Header of a loop that runs from start to end inside a compiled function.
#[derive(Clone, Debug)]
pub(super) enum InnerLoopKind {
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
pub(super) enum InlineArg {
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
    pub(super) fn scratch_uses(&self) -> usize {
        match self {
            Self::PureUnused | Self::Int { .. } => 0,
            Self::IntBoth { .. } => 1,
            Self::Bytes { expr, .. } | Self::Both { bytes: expr, .. } => expr.scratch_uses(),
        }
    }
}

/// Shell function call compiled into the loop that makes it.
#[derive(Clone, Debug)]
pub(super) struct InlineCall {
    pub(super) callee_unit: Arc<HirUnit>,
    pub(super) callee_plan: FuncPlan,
    pub(super) args: Vec<InlineArg>,
    pub(super) global_int_map: Vec<Option<usize>>,
    pub(super) bytes_map: Vec<Option<usize>>,
    /// Array slots of the loop for the array slots of the callee.
    pub(super) array_slots: Vec<u16>,
    pub(super) assoc_slots: Vec<u16>,
}

/// Structured statement tree.
#[derive(Clone, Debug)]
pub(super) enum NativeStmt {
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
    pub(super) fn sequence(items: impl IntoIterator<Item = Self>) -> Self {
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
    pub(super) fn any_child(&self, test: &mut dyn FnMut(&Self) -> bool) -> bool {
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

    pub(super) fn can_return(&self) -> bool {
        matches!(self, Self::Return(_)) || self.any_child(&mut |child| child.can_return())
    }

    /// Returns `true` when a `continue` of the enclosing loop occurs.
    pub(super) fn has_continue(&self) -> bool {
        match self {
            Self::Continue => true,
            Self::Loop { .. } => false,
            _ => self.any_child(&mut |child| child.has_continue()),
        }
    }

    /// Counts statements in this tree, including bodies of any inlined calls.
    pub(super) fn stmt_count(&self) -> usize {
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
    pub(super) fn scratch_uses(&self) -> usize {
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
pub(super) enum LoopKind {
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
pub(super) struct LoopPlan {
    pub(super) kind: LoopKind,
    pub(super) body: NativeStmt,
    pub(super) footprint: Footprint,
    pub(super) exists: ArithExists,
    pub(super) inlined_funcs: Vec<(Symbol, u64)>,
    pub(super) max_inline_depth: u8,
    pub(super) has_arg_guard: bool,
    pub(super) has_loops: bool,
    pub(super) span: Span,
}

/// Shell function ready for lowering.
#[derive(Clone, Debug)]
pub(super) struct FuncPlan {
    pub(super) body: NativeStmt,
    pub(super) footprint: Footprint,
    pub(super) exists: ArithExists,
    pub(super) inlined_funcs: Vec<(Symbol, u64)>,
    pub(super) max_inline_depth: u8,
    pub(super) has_loops: bool,
    pub(super) has_deopt_fallback: bool,
    pub(super) span: Span,
}
