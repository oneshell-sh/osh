use std::error::Error;
use std::fmt;

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignTarget, Assignment, FlowControl, HereDocBody, HirUnit,
    LoopStmt, RedirKind, Stmt,
};
use crate::word::{
    ArithExpr, BraceExpr, CondExpr, GlobPart, ParamExpand, ParamOp, ParamTarget, Subscript,
    WordPart, ZshModifier,
};

/// Structural invariant error detected by [`verify_hir`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum HirVerifyError {
    InvalidRoot {
        root: StmtId,
        stmt_count: usize,
    },
    InvalidStmtId {
        id: StmtId,
        stmt_count: usize,
    },
    InvalidWordId {
        id: WordId,
        word_count: usize,
    },
    InvalidRedirId {
        id: RedirId,
        redir_count: usize,
    },
    InvalidArithId {
        id: ArithId,
        arith_count: usize,
    },
    InvalidCondId {
        id: CondId,
        cond_count: usize,
    },
    StmtCycle {
        id: StmtId,
    },
    WordCycle {
        id: WordId,
    },
    RedirCycle {
        id: RedirId,
    },
    ArithCycle {
        id: ArithId,
    },
    CondCycle {
        id: CondId,
    },
    PipelineStderrMismatch {
        stmt: StmtId,
        stages: usize,
        pipe_stderr: usize,
    },
}

impl fmt::Display for HirVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoot { root, stmt_count } => {
                write!(f, "invalid root {root}: unit has {stmt_count} statements")
            }
            Self::InvalidStmtId { id, stmt_count } => {
                write!(f, "out-of-bounds {id}: unit has {stmt_count} statements")
            }
            Self::InvalidWordId { id, word_count } => {
                write!(f, "out-of-bounds {id}: unit has {word_count} words")
            }
            Self::InvalidRedirId { id, redir_count } => {
                write!(f, "out-of-bounds {id}: unit has {redir_count} redirs")
            }
            Self::InvalidArithId { id, arith_count } => {
                write!(f, "out-of-bounds {id}: unit has {arith_count} ariths")
            }
            Self::InvalidCondId { id, cond_count } => {
                write!(f, "out-of-bounds {id}: unit has {cond_count} conds")
            }
            Self::StmtCycle { id } => write!(f, "cycle detected involving {id}"),
            Self::WordCycle { id } => write!(f, "cycle detected involving {id}"),
            Self::RedirCycle { id } => write!(f, "cycle detected involving {id}"),
            Self::ArithCycle { id } => write!(f, "cycle detected involving {id}"),
            Self::CondCycle { id } => write!(f, "cycle detected involving {id}"),
            Self::PipelineStderrMismatch {
                stmt,
                stages,
                pipe_stderr,
            } => write!(
                f,
                "pipeline {stmt} has {pipe_stderr} stderr flags for {stages} stages"
            ),
        }
    }
}

impl Error for HirVerifyError {}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum State {
    Unvisited,
    Visiting,
    Visited,
}

/// Reusable arena state buffers for [`verify_hir_with_scratch`].
#[derive(Default, Debug)]
pub struct HirVerifyScratch {
    stmts: Vec<State>,
    words: Vec<State>,
    redirs: Vec<State>,
    ariths: Vec<State>,
    conds: Vec<State>,
}

struct ArenaCheck<'s>(&'s mut Vec<State>);

impl<'s> ArenaCheck<'s> {
    fn reset(buf: &'s mut Vec<State>, len: usize) -> Self {
        buf.clear();
        buf.resize(len, State::Unvisited);
        Self(buf)
    }

    #[inline]
    fn is_unvisited(&self, idx: usize) -> bool {
        self.0.get(idx).copied() == Some(State::Unvisited)
    }

    fn enter<E>(
        &mut self,
        idx: usize,
        on_oob: impl FnOnce(usize) -> E,
        on_cycle: impl FnOnce() -> E,
    ) -> Result<bool, E> {
        match self.0.get(idx).copied() {
            None => Err(on_oob(self.0.len())),
            Some(State::Visited) => Ok(false),
            Some(State::Visiting) => Err(on_cycle()),
            Some(State::Unvisited) => {
                self.0[idx] = State::Visiting;
                Ok(true)
            }
        }
    }

    fn finish(&mut self, idx: usize) {
        self.0[idx] = State::Visited;
    }
}

enum Work<'a> {
    EnterStmt(StmtId),
    FinishStmt(usize),
    EnterWord(WordId),
    FinishWord(usize),
    EnterRedir(RedirId),
    FinishRedir(usize),
    EnterArith(ArithId),
    FinishArith(usize),
    EnterCond(CondId),
    FinishCond(usize),
    WordPart(&'a WordPart),
    Param(&'a ParamExpand),
    Modifier(&'a ZshModifier),
}

struct Verifier<'a, 's> {
    unit: &'a HirUnit,
    stmts: ArenaCheck<'s>,
    words: ArenaCheck<'s>,
    redirs: ArenaCheck<'s>,
    ariths: ArenaCheck<'s>,
    conds: ArenaCheck<'s>,
    stack: smallvec::SmallVec<[Work<'a>; 32]>,
}

/// Verifies all arena handles, root validity, and acyclicity across `unit` using an explicit
/// heap-backed 3-color DFS work stack (zero native Rust recursion, safe on deeply nested
/// untrusted/decoded HIR archives).
///
/// # Errors
///
/// Returns [`HirVerifyError`] if `unit.root` is out of bounds, any arena handle
/// references a missing node, a pipeline has inconsistent stderr flags, or any
/// direct or cross-arena cycle exists.
pub fn verify_hir(unit: &HirUnit) -> Result<(), HirVerifyError> {
    verify_hir_with_scratch(unit, &mut HirVerifyScratch::default())
}

/// Same as [`verify_hir`], reusing pre-allocated visit buffers across multiple units.
///
/// # Errors
///
/// Returns [`HirVerifyError`] on any invalid handle, pipeline mismatch, or cycle.
pub fn verify_hir_with_scratch(
    unit: &HirUnit,
    scratch: &mut HirVerifyScratch,
) -> Result<(), HirVerifyError> {
    if unit.root.index() >= unit.stmts.len() {
        return Err(HirVerifyError::InvalidRoot {
            root: unit.root,
            stmt_count: unit.stmts.len(),
        });
    }
    let mut v = Verifier {
        unit,
        stmts: ArenaCheck::reset(&mut scratch.stmts, unit.stmts.len()),
        words: ArenaCheck::reset(&mut scratch.words, unit.words.len()),
        redirs: ArenaCheck::reset(&mut scratch.redirs, unit.redirs.len()),
        ariths: ArenaCheck::reset(&mut scratch.ariths, unit.ariths.len()),
        conds: ArenaCheck::reset(&mut scratch.conds, unit.conds.len()),
        stack: smallvec::SmallVec::new(),
    };
    v.run(Work::EnterStmt(unit.root))?;
    for i in 0..unit.stmts.len() {
        if v.stmts.is_unvisited(i) {
            v.run(Work::EnterStmt(StmtId(i as u32)))?;
        }
    }
    for i in 0..unit.words.len() {
        if v.words.is_unvisited(i) {
            v.run(Work::EnterWord(WordId(i as u32)))?;
        }
    }
    for i in 0..unit.redirs.len() {
        if v.redirs.is_unvisited(i) {
            v.run(Work::EnterRedir(RedirId(i as u32)))?;
        }
    }
    for i in 0..unit.ariths.len() {
        if v.ariths.is_unvisited(i) {
            v.run(Work::EnterArith(ArithId(i as u32)))?;
        }
    }
    for i in 0..unit.conds.len() {
        if v.conds.is_unvisited(i) {
            v.run(Work::EnterCond(CondId(i as u32)))?;
        }
    }
    Ok(())
}

impl<'a> Verifier<'a, '_> {
    fn push_words(&mut self, ids: &[WordId]) {
        for &w in ids.iter().rev() {
            self.stack.push(Work::EnterWord(w));
        }
    }

    fn push_redirs(&mut self, ids: &[RedirId]) {
        for &r in ids.iter().rev() {
            self.stack.push(Work::EnterRedir(r));
        }
    }

    fn push_opt_word(&mut self, id: Option<WordId>) {
        if let Some(w) = id {
            self.stack.push(Work::EnterWord(w));
        }
    }

    fn push_opt_arith(&mut self, id: Option<ArithId>) {
        if let Some(a) = id {
            self.stack.push(Work::EnterArith(a));
        }
    }

    fn push_assignment(&mut self, assign: &Assignment) {
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.stack.push(Work::EnterWord(*w)),
            AssignRhs::Array(items) => {
                for item in items.iter().rev() {
                    match item {
                        ArrayInitItem::Value(w) => self.stack.push(Work::EnterWord(*w)),
                        ArrayInitItem::Keyed { key, value, .. } => {
                            self.stack.push(Work::EnterWord(*value));
                            self.stack.push(Work::EnterWord(*key));
                        }
                    }
                }
            }
        }
        if let AssignTarget::Subscript { index, .. } = &assign.target {
            self.stack.push(Work::EnterWord(*index));
        }
    }

    fn run(&mut self, root: Work<'a>) -> Result<(), HirVerifyError> {
        self.stack.push(root);
        while let Some(item) = self.stack.pop() {
            match item {
                Work::EnterStmt(id) => self.enter_stmt(id)?,
                Work::FinishStmt(idx) => self.stmts.finish(idx),
                Work::EnterWord(id) => self.enter_word(id)?,
                Work::FinishWord(idx) => self.words.finish(idx),
                Work::EnterRedir(id) => self.enter_redir(id)?,
                Work::FinishRedir(idx) => self.redirs.finish(idx),
                Work::EnterArith(id) => self.enter_arith(id)?,
                Work::FinishArith(idx) => self.ariths.finish(idx),
                Work::EnterCond(id) => self.enter_cond(id)?,
                Work::FinishCond(idx) => self.conds.finish(idx),
                Work::WordPart(part) => self.visit_word_part(part),
                Work::Param(param) => self.visit_param(param),
                Work::Modifier(modifier) => self.visit_modifier(modifier),
            }
        }
        Ok(())
    }

    fn enter_stmt(&mut self, id: StmtId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.stmts.enter(
            idx,
            |stmt_count| HirVerifyError::InvalidStmtId { id, stmt_count },
            || HirVerifyError::StmtCycle { id },
        )? {
            return Ok(());
        }
        self.stack.push(Work::FinishStmt(idx));
        match &self.unit.stmts[idx].0 {
            Stmt::Empty => {}
            Stmt::Simple(cmd) => {
                self.push_redirs(&cmd.redirs);
                self.push_words(&cmd.args);
                for a in cmd.assigns.iter().rev() {
                    self.push_assignment(a);
                }
            }
            Stmt::DeclCmd(cmd) => {
                self.push_redirs(&cmd.redirs);
                for op in cmd.operands.iter().rev() {
                    match op {
                        crate::stmt::DeclOperand::Word(w) => self.stack.push(Work::EnterWord(*w)),
                        crate::stmt::DeclOperand::Array(a) => self.push_assignment(a),
                    }
                }
                self.push_words(&cmd.header);
                for a in cmd.assigns.iter().rev() {
                    self.push_assignment(a);
                }
            }
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                ..
            } => {
                if pipe_stderr.len() > stages.len() {
                    return Err(HirVerifyError::PipelineStderrMismatch {
                        stmt: id,
                        stages: stages.len(),
                        pipe_stderr: pipe_stderr.len(),
                    });
                }
                for &s in stages.iter().rev() {
                    self.stack.push(Work::EnterStmt(s));
                }
            }
            Stmt::List { first, second, .. } => {
                self.stack.push(Work::EnterStmt(*second));
                self.stack.push(Work::EnterStmt(*first));
            }
            Stmt::Subshell { body, redirs } | Stmt::Block { body, redirs, .. } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterStmt(*body));
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                self.push_redirs(redirs);
                if let Some(el) = else_body {
                    self.stack.push(Work::EnterStmt(*el));
                }
                for &(cond, body) in branches.iter().rev() {
                    self.stack.push(Work::EnterStmt(body));
                    self.stack.push(Work::EnterStmt(cond));
                }
            }
            Stmt::Loop(lp) => self.push_loop_stmt(lp),
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.push_redirs(redirs);
                for arm in arms.iter().rev() {
                    self.stack.push(Work::EnterStmt(arm.body));
                    self.push_words(&arm.patterns);
                }
                self.stack.push(Work::EnterWord(*scrutinee));
            }
            Stmt::FuncDef { names, body, .. } => {
                self.stack.push(Work::EnterStmt(*body));
                self.push_words(names);
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.push_redirs(redirs);
                self.push_words(args);
                self.stack.push(Work::EnterStmt(*body));
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterArith(*expr));
            }
            Stmt::CondCmd { expr, redirs } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterCond(*expr));
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.stack.push(Work::EnterStmt(*always_body));
                self.stack.push(Work::EnterStmt(*try_body));
            }
            Stmt::Coproc { body, .. } => self.stack.push(Work::EnterStmt(*body)),
            Stmt::Flow(
                FlowControl::Return(w)
                | FlowControl::Break(w)
                | FlowControl::Continue(w)
                | FlowControl::Exit(w),
            ) => self.push_opt_word(*w),
        }
        Ok(())
    }

    fn push_loop_stmt(&mut self, lp: &LoopStmt) {
        match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterStmt(*body));
                self.stack.push(Work::EnterStmt(*cond));
            }
            LoopStmt::ForIn {
                items,
                body,
                redirs,
                ..
            }
            | LoopStmt::Select {
                items,
                body,
                redirs,
                ..
            } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterStmt(*body));
                if let Some(words) = items {
                    self.push_words(words);
                }
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterStmt(*body));
                self.push_opt_arith(*step);
                self.push_opt_arith(*cond);
                self.push_opt_arith(*init);
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.push_redirs(redirs);
                self.stack.push(Work::EnterStmt(*body));
                self.stack.push(Work::EnterWord(*count));
            }
        }
    }

    fn enter_redir(&mut self, id: RedirId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.redirs.enter(
            idx,
            |redir_count| HirVerifyError::InvalidRedirId { id, redir_count },
            || HirVerifyError::RedirCycle { id },
        )? {
            return Ok(());
        }
        self.stack.push(Work::FinishRedir(idx));
        match &self.unit.redirs[idx].0.kind {
            RedirKind::File { target, .. }
            | RedirKind::Dup { target, .. }
            | RedirKind::BothOut { target, .. }
            | RedirKind::HereString(target)
            | RedirKind::HereDoc {
                body: HereDocBody::Expanded(target),
                ..
            } => self.stack.push(Work::EnterWord(*target)),
            RedirKind::Close
            | RedirKind::HereDoc {
                body: HereDocBody::Literal(_),
                ..
            } => {}
        }
        Ok(())
    }

    fn enter_word(&mut self, id: WordId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.words.enter(
            idx,
            |word_count| HirVerifyError::InvalidWordId { id, word_count },
            || HirVerifyError::WordCycle { id },
        )? {
            return Ok(());
        }
        self.stack.push(Work::FinishWord(idx));
        for part in self.unit.words[idx].0.parts.iter().rev() {
            self.stack.push(Work::WordPart(part));
        }
        Ok(())
    }

    fn visit_word_part(&mut self, part: &'a WordPart) {
        match part {
            WordPart::Literal { .. } | WordPart::Tilde(_) | WordPart::UnicodeEscape(_) => {}
            WordPart::DoubleQuoted(inner) => {
                for p in inner.iter().rev() {
                    self.stack.push(Work::WordPart(p));
                }
            }
            WordPart::Brace(brace) => match brace.as_ref() {
                BraceExpr::Alternation(words) => self.push_words(words),
                BraceExpr::Ccl(w) => self.stack.push(Work::EnterWord(*w)),
                _ => {}
            },
            WordPart::Param(param) => self.stack.push(Work::Param(param)),
            WordPart::CmdSubst { body, .. } | WordPart::ProcSubst { body, .. } => {
                self.stack.push(Work::EnterStmt(*body));
            }
            WordPart::Arith(id) => self.stack.push(Work::EnterArith(*id)),
            WordPart::Glob(GlobPart::ExtGlob { patterns, .. }) => self.push_words(patterns),
            WordPart::Glob(_) => {}
        }
    }

    fn visit_param(&mut self, param: &'a ParamExpand) {
        for m in param.modifiers.iter().rev() {
            self.stack.push(Work::Modifier(m));
        }
        for id in param.flags().ariths() {
            self.stack.push(Work::EnterArith(id));
        }
        match &param.op {
            ParamOp::None
            | ParamOp::Length
            | ParamOp::Keys { .. }
            | ParamOp::NamesWithPrefix { .. }
            | ParamOp::Transform(_)
            | ParamOp::BadSubst(_) => {}
            ParamOp::Default { word, .. }
            | ParamOp::AssignDefault { word, .. }
            | ParamOp::AssignAlways { word }
            | ParamOp::Alternate { word, .. }
            | ParamOp::Combine { word, .. }
            | ParamOp::SliceText(word)
            | ParamOp::Filter { pattern: word }
            | ParamOp::Trim { pattern: word, .. } => self.stack.push(Work::EnterWord(*word)),
            ParamOp::ErrorIfUnset { msg, .. } | ParamOp::CaseMod { pattern: msg, .. } => {
                self.push_opt_word(*msg);
            }
            ParamOp::Slice { offset, length } => {
                self.push_opt_arith(*length);
                self.stack.push(Work::EnterArith(*offset));
            }
            ParamOp::Replace {
                pattern,
                replacement,
                ..
            } => {
                self.stack.push(Work::EnterWord(*replacement));
                self.stack.push(Work::EnterWord(*pattern));
            }
        }
        if let Some(sub) = &param.subscript {
            match sub {
                Subscript::At | Subscript::Star => {}
                Subscript::Index(id) => self.stack.push(Work::EnterArith(*id)),
                Subscript::IndexOrKey { arith, key } => {
                    self.stack.push(Work::EnterWord(*key));
                    self.stack.push(Work::EnterArith(*arith));
                }
                Subscript::Slice {
                    start,
                    end,
                    raw_key,
                } => {
                    self.push_opt_word(*raw_key);
                    self.push_opt_arith(*end);
                    self.stack.push(Work::EnterArith(*start));
                }
                Subscript::Key(w) => self.stack.push(Work::EnterWord(*w)),
            }
        }
        if let ParamTarget::Nested(inner) | ParamTarget::Indirect(inner) = &param.target {
            self.stack.push(Work::Param(inner));
        }
    }

    fn visit_modifier(&mut self, modifier: &'a ZshModifier) {
        match modifier {
            ZshModifier::Substitute {
                pattern,
                replacement,
                ..
            } => {
                self.stack.push(Work::EnterWord(*replacement));
                self.stack.push(Work::EnterWord(*pattern));
            }
            ZshModifier::Repeat { inner, .. } | ZshModifier::WordApply { inner, .. } => {
                self.stack.push(Work::Modifier(inner));
            }
            _ => {}
        }
    }

    fn enter_arith(&mut self, id: ArithId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.ariths.enter(
            idx,
            |arith_count| HirVerifyError::InvalidArithId { id, arith_count },
            || HirVerifyError::ArithCycle { id },
        )? {
            return Ok(());
        }
        self.stack.push(Work::FinishArith(idx));
        match &self.unit.ariths[idx].0 {
            ArithExpr::Int(_)
            | ArithExpr::Float(_)
            | ArithExpr::Var(_)
            | ArithExpr::CharCode(_)
            | ArithExpr::CharLiteral { .. }
            | ArithExpr::LeadingZeroInt(_)
            | ArithExpr::Error(_) => {}
            ArithExpr::Subscript { index, .. }
            | ArithExpr::Unary { expr: index, .. }
            | ArithExpr::Format { expr: index, .. } => self.stack.push(Work::EnterArith(*index)),
            ArithExpr::Word(w) | ArithExpr::Dynamic(w) => self.stack.push(Work::EnterWord(*w)),
            ArithExpr::Call { args, .. } => {
                for &a in args.iter().rev() {
                    self.stack.push(Work::EnterArith(a));
                }
            }
            ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
                self.stack.push(Work::EnterArith(*rhs));
                self.stack.push(Work::EnterArith(*lhs));
            }
            ArithExpr::Assign { index, value, .. } => {
                self.stack.push(Work::EnterArith(*value));
                self.push_opt_arith(*index);
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                self.stack.push(Work::EnterArith(*else_expr));
                self.stack.push(Work::EnterArith(*then_expr));
                self.stack.push(Work::EnterArith(*cond));
            }
            ArithExpr::PreInc { index, .. }
            | ArithExpr::PreDec { index, .. }
            | ArithExpr::PostInc { index, .. }
            | ArithExpr::PostDec { index, .. } => self.push_opt_arith(*index),
        }
        Ok(())
    }

    fn enter_cond(&mut self, id: CondId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.conds.enter(
            idx,
            |cond_count| HirVerifyError::InvalidCondId { id, cond_count },
            || HirVerifyError::CondCycle { id },
        )? {
            return Ok(());
        }
        self.stack.push(Work::FinishCond(idx));
        match &self.unit.conds[idx].0 {
            CondExpr::WordNonEmpty(w) | CondExpr::Unary { arg: w, .. } => {
                self.stack.push(Work::EnterWord(*w));
            }
            CondExpr::Binary { lhs, rhs, .. } => {
                self.stack.push(Work::EnterWord(*rhs));
                self.stack.push(Work::EnterWord(*lhs));
            }
            CondExpr::Not(inner) => self.stack.push(Work::EnterCond(*inner)),
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                self.stack.push(Work::EnterCond(*rhs));
                self.stack.push(Work::EnterCond(*lhs));
            }
        }
        Ok(())
    }
}
