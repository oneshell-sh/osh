//! Typed intermediate plan for Tier-2 Forge OSR loops analyzed from `osh-hir`.

use std::sync::Arc;

use osh_core::{SmallBytes, Span, Symbol};
use osh_hir::{ArithId, HirUnit, TrimSide, WordId};
use osh_mir::{CmpOp, CompiledPattern, LocalSlot};
use smallvec::SmallVec;

use crate::osr::func_plan::FuncPlan;

/// Integer variable slot tracked across an OSR-compiled loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrIntVar {
    pub(super) sym: Symbol,
    pub(super) slot: LocalSlot,
    pub(super) written: bool,
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) written_as_arith: bool,
    pub(super) written_as_scalar: bool,
    pub(super) read_before_write: bool,
    pub(super) is_local: bool,
    /// Read as text (`r=$i`, `"x$i"`); the variable must not carry a display format.
    pub(super) str_read: bool,
    /// The text read may see the value at OSR entry, which must be canonical decimal text.
    pub(super) str_entry: bool,
}

/// Scalar byte-string variable slot tracked across an OSR-compiled loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrBytesVar {
    pub(super) sym: Symbol,
    pub(super) slot: LocalSlot,
    pub(super) init_bytes_idx: usize,
    pub(super) written: bool,
    pub(super) conditionally_written: bool,
    pub(super) dirty_slot: Option<LocalSlot>,
    pub(super) read_before_write: bool,
    pub(super) is_local: bool,
}

/// Indexed array variable referenced via `$arr[$i]` or `arr[$i]=$v` inside an OSR loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrArrayVar {
    pub(super) sym: Symbol,
    pub(super) arr_slot: u16,
    pub(super) written: bool,
}

/// Associative array variable referenced via `$assoc[$k]` or `assoc[$k]=$v` inside an OSR loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrAssocVar {
    pub(super) sym: Symbol,
    pub(super) assoc_slot: u16,
    pub(super) written: bool,
}

/// Loop header shape eligible for Tier-2 Forge OSR compilation.
#[derive(Clone, Debug)]
pub(super) enum OsrLoopKind {
    While(OsrCond),
    Until(OsrCond),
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

/// Integer expression lowered inside an OSR loop.
#[derive(Clone, Debug)]
pub(super) enum OsrIntExpr {
    Const(i64),
    Var(usize),
    Arith(ArithId),
    BytesLen(Box<OsrBytesExpr>),
    /// `${a[i]}` operand of `-lt` and similar; deoptimizes unless the element is an integer.
    Element {
        word: WordId,
        empty_is_zero: bool,
    },
}

/// Byte-string expression lowered inside an OSR loop.
#[derive(Clone, Debug)]
pub(super) enum OsrBytesExpr {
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
        index: Box<OsrIntExpr>,
    },
    AssocGet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: Box<OsrBytesExpr>,
    },
    /// Canonical decimal string of an integer expression (`$((e))` or integer `$i`).
    IntToStr(Box<OsrIntExpr>),
    /// Left-to-right concatenation of 2..=8 word parts in an assignment context.
    Concat(Vec<OsrBytesExpr>),
    /// Unquoted expansion that deoptimizes unless it yields exactly one unchanged field.
    OneField(Box<OsrBytesExpr>),
}

/// Boolean condition eligible for `while`, `until`, `if`/`elif`, or standalone `[[ ... ]]`.
#[derive(Clone, Debug)]
pub(super) enum OsrCond {
    Arith(ArithId),
    Not(Box<OsrCond>),
    And(Box<OsrCond>, Box<OsrCond>),
    Or(Box<OsrCond>, Box<OsrCond>),
    IntCmp {
        op: CmpOp,
        lhs: OsrIntExpr,
        rhs: OsrIntExpr,
    },
    BytesNonEmpty(OsrBytesExpr),
    BytesEmpty(OsrBytesExpr),
    BytesEq {
        lhs: OsrBytesExpr,
        rhs: OsrBytesExpr,
        negated: bool,
    },
    PatternMatch {
        src: OsrBytesExpr,
        pattern: CompiledPattern,
        raw_pattern: SmallBytes,
        negated: bool,
    },
}

/// Analyzed argument expression for an inlined shell function call, evaluated in source order.
#[derive(Clone, Debug)]
pub(super) enum OsrInlineArg {
    /// Unused pure argument proven free of arithmetic side effects and fallible ops.
    PureUnused,
    /// Byte-string argument (bound to `$k` when `bind`, or evaluated for subscript side effects).
    /// `guard` deoptimizes when an unquoted expansion would be dropped, split, or globbed.
    Bytes {
        expr: OsrBytesExpr,
        bind: bool,
        guard: bool,
    },
    /// Integer argument (bound to `$k` when `bind`, or evaluated for arithmetic side effects/traps).
    Int { expr: OsrIntExpr, bind: bool },
    /// Pure argument bound to both `$k` (byte string) and `$k` (integer).
    Both {
        bytes: OsrBytesExpr,
        int: OsrIntExpr,
    },
}

/// Monomorphically inlined shell function call inside an OSR loop body.
#[derive(Clone, Debug)]
pub(super) struct OsrInlineCall {
    pub(super) callee_unit: Arc<HirUnit>,
    pub(super) callee_plan: FuncPlan,
    pub(super) args: Vec<OsrInlineArg>,
    pub(super) global_int_map: Vec<Option<usize>>,
    pub(super) bytes_map: Vec<Option<usize>>,
}

/// Structured statement tree eligible for Tier-2 Forge OSR lowering.
#[derive(Clone, Debug)]
pub(super) enum OsrStmt {
    Empty,
    Seq(Vec<OsrStmt>),
    Arith(ArithId),
    Cond(OsrCond),
    IntAssign {
        dst: usize,
        expr: OsrIntExpr,
    },
    BytesAssign {
        dst: usize,
        expr: OsrBytesExpr,
    },
    AssocSet {
        assoc_slot: u16,
        var_sym: Symbol,
        key: OsrBytesExpr,
        val: OsrBytesExpr,
    },
    ArraySet {
        arr_slot: u16,
        index: OsrIntExpr,
        val: OsrBytesExpr,
    },
    If {
        branches: Vec<(OsrCond, OsrStmt)>,
        else_body: Option<Box<OsrStmt>>,
    },
    And {
        first: Box<OsrStmt>,
        second: Box<OsrStmt>,
    },
    Or {
        first: Box<OsrStmt>,
        second: Box<OsrStmt>,
    },
    Not(Box<OsrStmt>),
    Break,
    Continue,
    InlineCall(Box<OsrInlineCall>),
}

/// Fully analyzed OSR-eligible loop ready for SSA MIR lowering.
#[derive(Clone, Debug)]
pub(super) struct OsrLoopPlan {
    pub(super) kind: OsrLoopKind,
    pub(super) body: OsrStmt,
    pub(super) int_vars: Vec<OsrIntVar>,
    pub(super) bytes_vars: Vec<OsrBytesVar>,
    pub(super) array_vars: Vec<OsrArrayVar>,
    pub(super) assoc_vars: Vec<OsrAssocVar>,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_fallible_arith: bool,
    pub(super) has_arg_guard: bool,
    pub(super) has_local_decl: bool,
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    pub(super) inlined_funcs: Vec<(Symbol, u64)>,
    /// `Some(splits)` when an inlined call takes unquoted expansions; `splits` records whether
    /// those undergo field splitting or globbing (`sh_word_split` / `glob_subst`).
    pub(super) unquoted_args: Option<bool>,
    pub(super) span: Span,
}
