//! Typed intermediate plan for Whole-Function Tier-2 Forge JIT compilation.

use osh_core::{SmallBytes, Span, Symbol};
use osh_hir::{ArithId, CaseTerminator, TrimSide, WordId};
use osh_mir::{CmpOp, CompiledPattern, LocalSlot};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::plan::{OsrArrayVar, OsrAssocVar};

/// Storage origin of an integer slot inside a compiled shell function.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub(super) enum FuncIntOrigin {
    /// Non-local shell variable (read from and/or written back to `ShellState`).
    Global(Symbol),
    /// Function-local variable (`local` / `typeset` / `integer`); never touches `ShellState`.
    Local(Symbol),
    /// Read-only `$#` positional parameter count.
    ArgCount,
    /// Read-only positional parameter `$n` (`n >= 1`) parsed as an integer at entry.
    Positional(u32),
}

/// Storage origin of a byte-string slot inside a compiled shell function.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub(super) enum FuncBytesOrigin {
    /// Non-local scalar variable (read from and/or written back to `ShellState`).
    Global(Symbol),
    /// Function-local scalar variable (`local` / `typeset`); never touches `ShellState`.
    Local(Symbol),
    /// Read-only positional parameter `$n` (`n >= 1`).
    Positional(u32),
}

/// Integer variable slot tracked across a Whole-Function JIT body.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct FuncIntVar {
    pub(super) origin: FuncIntOrigin,
    pub(super) slot: LocalSlot,
    pub(super) written: bool,
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) written_as_arith: bool,
    pub(super) written_as_scalar: bool,
    pub(super) read_before_write: bool,
    /// Read as text (`r=$x`); the variable must not carry a display format.
    pub(super) str_read: bool,
    /// The text read may see the value at function entry, which must be canonical decimal text.
    pub(super) str_entry: bool,
}

impl FuncIntVar {
    pub(super) const fn new(origin: FuncIntOrigin) -> Self {
        Self {
            origin,
            slot: LocalSlot(0),
            written: false,
            conditionally_written: false,
            dirty_slot: None,
            written_as_arith: false,
            written_as_scalar: false,
            read_before_write: false,
            str_read: false,
            str_entry: false,
        }
    }

    #[inline]
    pub(super) const fn is_global(&self) -> bool {
        matches!(self.origin, FuncIntOrigin::Global(_))
    }

    #[inline]
    pub(super) const fn sym_for_mir(&self) -> Symbol {
        match self.origin {
            FuncIntOrigin::Global(s) | FuncIntOrigin::Local(s) => s,
            FuncIntOrigin::ArgCount | FuncIntOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Byte-string variable slot tracked across a Whole-Function JIT body.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct FuncBytesVar {
    pub(super) origin: FuncBytesOrigin,
    pub(super) slot: LocalSlot,
    pub(super) init_bytes_idx: usize,
    pub(super) written: bool,
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) read_before_write: bool,
}

impl FuncBytesVar {
    #[inline]
    pub(super) const fn is_global(&self) -> bool {
        matches!(self.origin, FuncBytesOrigin::Global(_))
    }

    #[inline]
    pub(super) const fn sym_for_mir(&self) -> Symbol {
        match self.origin {
            FuncBytesOrigin::Global(s) | FuncBytesOrigin::Local(s) => s,
            FuncBytesOrigin::Positional(_) => Symbol(0),
        }
    }
}

/// Integer expression lowered inside a Whole-Function JIT body.
#[derive(Clone, Debug)]
pub(super) enum FuncIntExpr {
    Const(i64),
    Var(usize),
    Arith(ArithId),
    BytesLen(Box<FuncBytesExpr>),
    AssocExists {
        assoc_slot: u16,
        var_sym: Symbol,
        key: Box<FuncBytesExpr>,
    },
    Status,
}

/// Byte-string expression lowered inside a Whole-Function JIT body.
#[derive(Clone, Debug)]
pub(super) enum FuncBytesExpr {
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
        index: Box<FuncIntExpr>,
    },
    AssocGet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: Box<FuncBytesExpr>,
    },
    /// Canonical decimal string of an integer expression (`$((e))` or integer `$x`).
    IntToStr(Box<FuncIntExpr>),
}

/// Boolean condition lowered inside a Whole-Function JIT body.
#[derive(Clone, Debug)]
pub(super) enum FuncCond {
    Const(bool),
    Arith(ArithId),
    Not(Box<FuncCond>),
    And(Box<FuncCond>, Box<FuncCond>),
    Or(Box<FuncCond>, Box<FuncCond>),
    IntCmp {
        op: CmpOp,
        lhs: FuncIntExpr,
        rhs: FuncIntExpr,
    },
    BytesNonEmpty(FuncBytesExpr),
    BytesEmpty(FuncBytesExpr),
    BytesEq {
        lhs: FuncBytesExpr,
        rhs: FuncBytesExpr,
        negated: bool,
    },
    PatternMatch {
        src: FuncBytesExpr,
        pattern: CompiledPattern,
        raw_pattern: SmallBytes,
        negated: bool,
    },
}

/// Case-arm pattern compiled for native `case` dispatch.
#[derive(Clone, Debug)]
pub(super) enum FuncCasePattern {
    Wildcard,
    Literal(SmallBytes),
    Glob {
        pattern: CompiledPattern,
        raw: SmallBytes,
    },
}

/// Single arm inside a JIT-compiled `case` statement.
#[derive(Clone, Debug)]
pub(super) struct FuncCaseArm {
    pub(super) patterns: Vec<FuncCasePattern>,
    pub(super) body: FuncStmt,
    pub(super) terminator: CaseTerminator,
}

/// Loop header shape supported inside a Whole-Function JIT body.
#[derive(Clone, Debug)]
pub(super) enum FuncLoopKind {
    While(FuncCond),
    Until(FuncCond),
    CFor {
        init: Option<ArithId>,
        cond: Option<ArithId>,
        step: Option<ArithId>,
    },
}

/// Structured statement tree eligible for Whole-Function Tier-2 Forge JIT lowering.
#[derive(Clone, Debug)]
pub(super) enum FuncStmt {
    Empty,
    Seq(Vec<FuncStmt>),
    Arith(ArithId),
    Cond(FuncCond),
    IntAssign {
        dst: usize,
        expr: FuncIntExpr,
    },
    BytesAssign {
        dst: usize,
        expr: FuncBytesExpr,
    },
    AssocSet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: FuncBytesExpr,
        val: FuncBytesExpr,
    },
    If {
        branches: Vec<(FuncCond, FuncStmt)>,
        else_body: Option<Box<FuncStmt>>,
    },
    Case {
        scrutinee: FuncBytesExpr,
        arms: Vec<FuncCaseArm>,
    },
    Loop {
        kind: FuncLoopKind,
        body: Box<FuncStmt>,
    },
    And {
        first: Box<FuncStmt>,
        second: Box<FuncStmt>,
    },
    Or {
        first: Box<FuncStmt>,
        second: Box<FuncStmt>,
    },
    Not(Box<FuncStmt>),
    SetStatus(i64),
    Return(Option<FuncIntExpr>),
    Break,
    Continue,
    /// Cold fallback path: deopts cleanly before any `ShellState` mutation so Tier-1 runs.
    DeoptFallback,
}

/// Fully analyzed shell function ready for Whole-Function SSA MIR lowering.
#[derive(Clone, Debug)]
pub(super) struct FuncPlan {
    pub(super) body: FuncStmt,
    pub(super) int_vars: Vec<FuncIntVar>,
    pub(super) bytes_vars: Vec<FuncBytesVar>,
    pub(super) array_vars: Vec<OsrArrayVar>,
    pub(super) assoc_vars: Vec<OsrAssocVar>,
    pub(super) max_pos_arg: usize,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_loops: bool,
    pub(super) has_fallible_arith: bool,
    pub(super) has_deopt_fallback: bool,
    pub(super) has_local_decl: bool,
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    /// `Some(splits)` when unquoted operands were compiled under that field-splitting mode.
    pub(super) unquoted_args: Option<bool>,
    pub(super) arith_word_assoc_exists: FxHashMap<WordId, (u16, Symbol, FuncBytesExpr)>,
    pub(super) arith_word_always_one: FxHashSet<WordId>,
    pub(super) span: Span,
}
