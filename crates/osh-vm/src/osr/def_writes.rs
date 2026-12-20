//! Finds variables that every committing path through native code writes.
//!
//! Other written variables get a dirty flag at run time, so that branches that never ran leave
//! their variables alone.

use osh_core::Symbol;
use osh_hir::{ArithBinOp, ArithExpr, ArithId, HirUnit};
use rustc_hash::FxHashMap;

use crate::osr::plan::{BytesExpr, Cond, Footprint, InnerLoopKind, IntExpr, LoopKind, NativeStmt};

/// Slots that a piece of code always writes.
#[derive(Clone)]
pub(super) struct DefWrites {
    pub(super) ints: Vec<bool>,
    pub(super) bytes: Vec<bool>,
    /// Some path commits before the end (`continue`, `return`), so later writes are not certain.
    may_leave: bool,
    falls_through: bool,
}

impl DefWrites {
    fn union(&mut self, other: &Self) {
        for (d, &s) in self.ints.iter_mut().zip(&other.ints) {
            *d |= s;
        }
        for (d, &s) in self.bytes.iter_mut().zip(&other.bytes) {
            *d |= s;
        }
    }

    fn intersect(&mut self, other: &Self) {
        for (d, &s) in self.ints.iter_mut().zip(&other.ints) {
            *d &= s;
        }
        for (d, &s) in self.bytes.iter_mut().zip(&other.bytes) {
            *d &= s;
        }
    }
}

struct Scan<'a> {
    unit: &'a HirUnit,
    int_index: &'a FxHashMap<Symbol, usize>,
    empty: DefWrites,
}

impl<'a> Scan<'a> {
    fn new(
        unit: &'a HirUnit,
        int_index: &'a FxHashMap<Symbol, usize>,
        footprint: &Footprint,
    ) -> Self {
        Self {
            unit,
            int_index,
            empty: DefWrites {
                ints: vec![false; footprint.int_vars.len()],
                bytes: vec![false; footprint.bytes_vars.len()],
                may_leave: false,
                falls_through: true,
            },
        }
    }
}

/// Returns the writes of one whole iteration of a loop.
pub(super) fn loop_def_writes(
    unit: &HirUnit,
    kind: &LoopKind,
    body: &NativeStmt,
    int_index: &FxHashMap<Symbol, usize>,
    footprint: &Footprint,
) -> DefWrites {
    let scan = Scan::new(unit, int_index, footprint);
    let mut out = scan.stmt(body);
    match kind {
        LoopKind::While(cond) | LoopKind::Until(cond) => scan.cond(cond, &mut out.ints),
        LoopKind::CFor { cond, step } => {
            for id in [cond, step].into_iter().flatten() {
                scan.arith(*id, &mut out.ints);
            }
        }
        LoopKind::ForIn { var, .. } => out.bytes[*var] = true,
        LoopKind::Repeat => {}
    }
    out
}

/// Returns the writes of a function body.
pub(super) fn stmt_def_writes(
    unit: &HirUnit,
    body: &NativeStmt,
    int_index: &FxHashMap<Symbol, usize>,
    footprint: &Footprint,
) -> DefWrites {
    Scan::new(unit, int_index, footprint).stmt(body)
}

impl Scan<'_> {
    fn arith(&self, id: ArithId, ints: &mut [bool]) {
        let Some((expr, _)) = self.unit.native_arith(id) else {
            return;
        };
        let mut mark = |sym: &Symbol| {
            if let Some(&idx) = self.int_index.get(sym) {
                ints[idx] = true;
            }
        };
        match expr {
            ArithExpr::Assign { target, value, .. } => {
                mark(target);
                self.arith(*value, ints);
            }
            ArithExpr::PreInc { var, .. }
            | ArithExpr::PreDec { var, .. }
            | ArithExpr::PostInc { var, .. }
            | ArithExpr::PostDec { var, .. } => mark(var),
            ArithExpr::Unary { expr, .. } => self.arith(*expr, ints),
            ArithExpr::Binary {
                op: ArithBinOp::LogAnd | ArithBinOp::LogOr,
                lhs,
                ..
            } => self.arith(*lhs, ints),
            ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
                self.arith(*lhs, ints);
                self.arith(*rhs, ints);
            }
            ArithExpr::Word(wid) => {
                if let Some(inner) = crate::osr::analyze_helpers::unwrap_arith_word(self.unit, *wid)
                {
                    self.arith(inner, ints);
                }
            }
            _ => {}
        }
    }

    fn int(&self, expr: &IntExpr, ints: &mut [bool]) {
        match expr {
            IntExpr::Arith(id) => self.arith(*id, ints),
            IntExpr::BytesLen(inner) | IntExpr::AssocExists { key: inner, .. } => {
                self.bytes(inner, ints);
            }
            IntExpr::Const(_) | IntExpr::Var(_) | IntExpr::Element { .. } | IntExpr::Status => {}
        }
    }

    fn bytes(&self, expr: &BytesExpr, ints: &mut [bool]) {
        match expr {
            BytesExpr::ArrayGet { index, .. } => self.int(index, ints),
            BytesExpr::AssocGet { key, .. } | BytesExpr::OneField(key) => self.bytes(key, ints),
            BytesExpr::IntToStr(inner) => self.int(inner, ints),
            BytesExpr::Concat(parts) => parts.iter().for_each(|part| self.bytes(part, ints)),
            BytesExpr::Literal(_) | BytesExpr::Var(_) | BytesExpr::Trim { .. } => {}
        }
    }

    fn cond(&self, cond: &Cond, ints: &mut [bool]) {
        match cond {
            Cond::Const(_) => {}
            Cond::Arith(id) => self.arith(*id, ints),
            Cond::Not(first) | Cond::And(first, _) | Cond::Or(first, _) => self.cond(first, ints),
            Cond::IntCmp { lhs, rhs, .. } => {
                self.int(lhs, ints);
                self.int(rhs, ints);
            }
            Cond::BytesNonEmpty(expr)
            | Cond::BytesEmpty(expr)
            | Cond::PatternMatch { src: expr, .. } => self.bytes(expr, ints),
            Cond::BytesEq { lhs, rhs, .. } => {
                self.bytes(lhs, ints);
                self.bytes(rhs, ints);
            }
        }
    }

    /// Joins alternatives of which exactly one runs.
    fn alternatives(&self, out: &mut DefWrites, bodies: &[DefWrites]) {
        out.may_leave = bodies.iter().any(|b| b.may_leave);
        let mut common: Option<DefWrites> = None;
        for body in bodies.iter().filter(|b| b.falls_through) {
            match &mut common {
                None => common = Some(body.clone()),
                Some(common) => common.intersect(body),
            }
        }
        match common {
            None => out.falls_through = false,
            Some(common) if !out.may_leave => out.union(&common),
            Some(_) => {}
        }
    }

    fn stmt(&self, stmt: &NativeStmt) -> DefWrites {
        let mut out = self.empty.clone();
        match stmt {
            NativeStmt::Empty | NativeStmt::SetStatus(_) | NativeStmt::InlineCall(_) => {}
            NativeStmt::Break | NativeStmt::DeoptFallback => out.falls_through = false,
            NativeStmt::Continue | NativeStmt::Return(_) => {
                out.may_leave = true;
                out.falls_through = false;
            }
            NativeStmt::Arith(id) => self.arith(*id, &mut out.ints),
            NativeStmt::Cond(cond) => self.cond(cond, &mut out.ints),
            NativeStmt::IntAssign { dst, expr } => {
                self.int(expr, &mut out.ints);
                out.ints[*dst] = true;
            }
            NativeStmt::BytesAssign { dst, expr } => {
                self.bytes(expr, &mut out.ints);
                out.bytes[*dst] = true;
            }
            NativeStmt::AssocSet { key, val, .. } => {
                self.bytes(key, &mut out.ints);
                self.bytes(val, &mut out.ints);
            }
            NativeStmt::ArraySet { index, val, .. } => {
                self.bytes(val, &mut out.ints);
                self.int(index, &mut out.ints);
            }
            NativeStmt::Not(inner) => return self.stmt(inner),
            NativeStmt::And { first, second } | NativeStmt::Or { first, second } => {
                out = self.stmt(first);
                out.may_leave |= out.falls_through && self.stmt(second).may_leave;
            }
            NativeStmt::Seq(items) => {
                for item in items {
                    let next = self.stmt(item);
                    if !out.may_leave {
                        out.union(&next);
                    }
                    out.may_leave |= next.may_leave;
                    if !next.falls_through {
                        out.falls_through = false;
                        break;
                    }
                }
            }
            NativeStmt::If {
                branches,
                else_body,
            } => {
                let mut bodies: Vec<_> = branches.iter().map(|(_, b)| self.stmt(b)).collect();
                bodies.push(
                    else_body
                        .as_deref()
                        .map_or_else(|| self.empty.clone(), |body| self.stmt(body)),
                );
                self.alternatives(&mut out, &bodies);
                if let Some((cond, _)) = branches.first() {
                    self.cond(cond, &mut out.ints);
                }
            }
            NativeStmt::Case { scrutinee, arms } => {
                // No arm may match.
                let mut bodies: Vec<_> = arms.iter().map(|arm| self.stmt(&arm.body)).collect();
                bodies.push(self.empty.clone());
                self.alternatives(&mut out, &bodies);
                self.bytes(scrutinee, &mut out.ints);
            }
            NativeStmt::Loop { kind, body } => {
                // `break` and `continue` inside stay inside; only `return` leaves early.
                out.may_leave = body.can_return();
                match kind {
                    InnerLoopKind::While(cond) | InnerLoopKind::Until(cond) => {
                        self.cond(cond, &mut out.ints);
                    }
                    InnerLoopKind::CFor { init, cond, .. } => {
                        for id in [init, cond].into_iter().flatten() {
                            self.arith(*id, &mut out.ints);
                        }
                    }
                }
            }
        }
        out
    }
}
