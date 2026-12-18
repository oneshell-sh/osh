use std::error::Error;
use std::fmt;

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignTarget, Assignment, FlowControl, HereDocBody, HirUnit,
    LoopStmt, RedirKind, Stmt,
};
use crate::word::{
    ArithExpr, BraceExpr, CondExpr, FishIndex, GlobPart, ParamExpand, ParamOp, ParamTarget,
    Subscript, WordPart, ZshModifier,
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

#[derive(Copy, Clone, Eq, PartialEq)]
enum State {
    Unvisited,
    Visiting,
    Visited,
}

struct ArenaCheck(Vec<State>);

impl ArenaCheck {
    fn new(len: usize) -> Self {
        Self(vec![State::Unvisited; len])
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

struct Verifier<'a> {
    unit: &'a HirUnit,
    stmts: ArenaCheck,
    words: ArenaCheck,
    redirs: ArenaCheck,
    ariths: ArenaCheck,
    conds: ArenaCheck,
}

/// Verifies all arena handles, root validity, and acyclicity across `unit`.
///
/// # Errors
///
/// Returns [`HirVerifyError`] if `unit.root` is out of bounds, any arena handle
/// references a missing node, a pipeline has inconsistent stderr flags, or any
/// direct or cross-arena cycle exists.
pub fn verify_hir(unit: &HirUnit) -> Result<(), HirVerifyError> {
    if unit.root.index() >= unit.stmts.len() {
        return Err(HirVerifyError::InvalidRoot {
            root: unit.root,
            stmt_count: unit.stmts.len(),
        });
    }
    let mut v = Verifier {
        unit,
        stmts: ArenaCheck::new(unit.stmts.len()),
        words: ArenaCheck::new(unit.words.len()),
        redirs: ArenaCheck::new(unit.redirs.len()),
        ariths: ArenaCheck::new(unit.ariths.len()),
        conds: ArenaCheck::new(unit.conds.len()),
    };
    v.stmt(unit.root)?;
    for i in 0..unit.stmts.len() {
        v.stmt(StmtId(i as u32))?;
    }
    for i in 0..unit.words.len() {
        v.word(WordId(i as u32))?;
    }
    for i in 0..unit.redirs.len() {
        v.redir(RedirId(i as u32))?;
    }
    for i in 0..unit.ariths.len() {
        v.arith(ArithId(i as u32))?;
    }
    for i in 0..unit.conds.len() {
        v.cond(CondId(i as u32))?;
    }
    Ok(())
}

impl Verifier<'_> {
    fn words(&mut self, ids: &[WordId]) -> Result<(), HirVerifyError> {
        ids.iter().try_for_each(|&w| self.word(w))
    }

    fn redirs(&mut self, ids: &[RedirId]) -> Result<(), HirVerifyError> {
        ids.iter().try_for_each(|&r| self.redir(r))
    }

    fn opt_word(&mut self, id: Option<WordId>) -> Result<(), HirVerifyError> {
        id.map_or(Ok(()), |w| self.word(w))
    }

    fn opt_arith(&mut self, id: Option<ArithId>) -> Result<(), HirVerifyError> {
        id.map_or(Ok(()), |a| self.arith(a))
    }

    fn stmt(&mut self, id: StmtId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.stmts.enter(
            idx,
            |stmt_count| HirVerifyError::InvalidStmtId { id, stmt_count },
            || HirVerifyError::StmtCycle { id },
        )? {
            return Ok(());
        }
        match &self.unit.stmts[idx].0 {
            Stmt::Empty => {}
            Stmt::Simple(cmd) => {
                for a in &cmd.assigns {
                    self.assignment(a)?;
                }
                self.words(&cmd.args)?;
                self.redirs(&cmd.redirs)?;
            }
            Stmt::DeclCmd(cmd) => {
                for a in &cmd.assigns {
                    self.assignment(a)?;
                }
                self.words(&cmd.header)?;
                for op in &cmd.operands {
                    match op {
                        crate::stmt::DeclOperand::Word(w) => self.word(*w)?,
                        crate::stmt::DeclOperand::Array(a) => self.assignment(a)?,
                    }
                }
                self.redirs(&cmd.redirs)?;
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
                stages.iter().try_for_each(|&s| self.stmt(s))?;
            }
            Stmt::List { first, second, .. } => {
                self.stmt(*first)?;
                self.stmt(*second)?;
            }
            Stmt::Subshell { body, redirs } | Stmt::Block { body, redirs, .. } => {
                self.stmt(*body)?;
                self.redirs(redirs)?;
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                for &(cond, body) in branches {
                    self.stmt(cond)?;
                    self.stmt(body)?;
                }
                if let Some(el) = else_body {
                    self.stmt(*el)?;
                }
                self.redirs(redirs)?;
            }
            Stmt::Loop(lp) => self.loop_stmt(lp)?,
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.word(*scrutinee)?;
                for arm in arms {
                    self.words(&arm.patterns)?;
                    self.stmt(arm.body)?;
                }
                self.redirs(redirs)?;
            }
            Stmt::FuncDef { names, body, .. } => {
                self.words(names)?;
                self.stmt(*body)?;
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.stmt(*body)?;
                self.words(args)?;
                self.redirs(redirs)?;
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.arith(*expr)?;
                self.redirs(redirs)?;
            }
            Stmt::CondCmd { expr, redirs } => {
                self.cond(*expr)?;
                self.redirs(redirs)?;
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.stmt(*try_body)?;
                self.stmt(*always_body)?;
            }
            Stmt::Coproc { body, .. } => self.stmt(*body)?,
            Stmt::Flow(
                FlowControl::Return(w)
                | FlowControl::Break(w)
                | FlowControl::Continue(w)
                | FlowControl::Exit(w),
            ) => self.opt_word(*w)?,
        }
        self.stmts.finish(idx);
        Ok(())
    }

    fn loop_stmt(&mut self, lp: &LoopStmt) -> Result<(), HirVerifyError> {
        match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                self.stmt(*cond)?;
                self.stmt(*body)?;
                self.redirs(redirs)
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
                if let Some(words) = items {
                    self.words(words)?;
                }
                self.stmt(*body)?;
                self.redirs(redirs)
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.opt_arith(*init)?;
                self.opt_arith(*cond)?;
                self.opt_arith(*step)?;
                self.stmt(*body)?;
                self.redirs(redirs)
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.word(*count)?;
                self.stmt(*body)?;
                self.redirs(redirs)
            }
        }
    }

    fn assignment(&mut self, assign: &Assignment) -> Result<(), HirVerifyError> {
        if let AssignTarget::Subscript { index, .. } = &assign.target {
            self.word(*index)?;
        }
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.word(*w),
            AssignRhs::Array(items) => items.iter().try_for_each(|item| match item {
                ArrayInitItem::Value(w) => self.word(*w),
                ArrayInitItem::Keyed { key, value, .. } => {
                    self.word(*key)?;
                    self.word(*value)
                }
            }),
        }
    }

    fn redir(&mut self, id: RedirId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.redirs.enter(
            idx,
            |redir_count| HirVerifyError::InvalidRedirId { id, redir_count },
            || HirVerifyError::RedirCycle { id },
        )? {
            return Ok(());
        }
        match &self.unit.redirs[idx].0.kind {
            RedirKind::File { target, .. }
            | RedirKind::Dup { target, .. }
            | RedirKind::BothOut { target, .. }
            | RedirKind::HereString(target)
            | RedirKind::HereDoc {
                body: HereDocBody::Expanded(target),
                ..
            } => self.word(*target)?,
            RedirKind::Close
            | RedirKind::HereDoc {
                body: HereDocBody::Literal(_),
                ..
            } => {}
        }
        self.redirs.finish(idx);
        Ok(())
    }

    fn word(&mut self, id: WordId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.words.enter(
            idx,
            |word_count| HirVerifyError::InvalidWordId { id, word_count },
            || HirVerifyError::WordCycle { id },
        )? {
            return Ok(());
        }
        for part in &self.unit.words[idx].0.parts {
            self.word_part(part)?;
        }
        self.words.finish(idx);
        Ok(())
    }

    fn word_part(&mut self, part: &WordPart) -> Result<(), HirVerifyError> {
        match part {
            WordPart::Literal { .. } | WordPart::Tilde(_) => Ok(()),
            WordPart::DoubleQuoted(inner) => inner.iter().try_for_each(|p| self.word_part(p)),
            WordPart::Brace(BraceExpr::Alternation(words)) => self.words(words),
            WordPart::Brace(BraceExpr::Ccl(w)) => self.word(*w),
            WordPart::Brace(_) => Ok(()),
            WordPart::Param(param) => self.param(param),
            WordPart::CmdSubst { body, .. } | WordPart::ProcSubst { body, .. } => self.stmt(*body),
            WordPart::Arith(id) => self.arith(*id),
            WordPart::Glob(glob) => match glob {
                GlobPart::ExtGlob { patterns, .. } => self.words(patterns),
                GlobPart::ZshNegate(w) | GlobPart::ZshRepeat { pattern: w, .. } => self.word(*w),
                GlobPart::ZshExclude { include, exclude } => {
                    self.word(*include)?;
                    self.word(*exclude)
                }
                _ => Ok(()),
            },
        }
    }

    fn param(&mut self, param: &ParamExpand) -> Result<(), HirVerifyError> {
        if let ParamTarget::Nested(inner) = &param.target {
            self.param(inner)?;
        }
        if let Some(sub) = &param.subscript {
            match sub {
                Subscript::At | Subscript::Star => {}
                Subscript::Index(id) => self.arith(*id)?,
                Subscript::IndexOrKey { arith, key } => {
                    self.arith(*arith)?;
                    self.word(*key)?;
                }
                Subscript::Slice {
                    start,
                    end,
                    raw_key,
                } => {
                    self.arith(*start)?;
                    self.opt_arith(*end)?;
                    self.opt_word(*raw_key)?;
                }
                Subscript::Key(w) => self.word(*w)?,
                Subscript::Fish(indices) => {
                    for item in indices {
                        match item {
                            FishIndex::Single(id) => self.arith(*id)?,
                            FishIndex::Range { start, end } => {
                                self.opt_arith(*start)?;
                                self.opt_arith(*end)?;
                            }
                        }
                    }
                }
            }
        }
        match &param.op {
            ParamOp::None
            | ParamOp::Length
            | ParamOp::Keys { .. }
            | ParamOp::Indirect
            | ParamOp::BadSubst(_) => {}
            ParamOp::Default { word, .. }
            | ParamOp::AssignDefault { word, .. }
            | ParamOp::Alternate { word, .. }
            | ParamOp::Trim { pattern: word, .. } => self.word(*word)?,
            ParamOp::ErrorIfUnset { msg, .. } | ParamOp::CaseMod { pattern: msg, .. } => {
                self.opt_word(*msg)?;
            }
            ParamOp::Replace {
                pattern,
                replacement,
                ..
            } => {
                self.word(*pattern)?;
                self.word(*replacement)?;
            }
        }
        param
            .modifiers
            .iter()
            .try_for_each(|m| self.verify_modifier(m))
    }

    fn verify_modifier(&mut self, modifier: &ZshModifier) -> Result<(), HirVerifyError> {
        match modifier {
            ZshModifier::Substitute {
                pattern,
                replacement,
                ..
            } => {
                self.word(*pattern)?;
                self.word(*replacement)
            }
            ZshModifier::Repeat { inner, .. } | ZshModifier::WordApply { inner, .. } => {
                self.verify_modifier(inner)
            }
            _ => Ok(()),
        }
    }

    fn arith(&mut self, id: ArithId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.ariths.enter(
            idx,
            |arith_count| HirVerifyError::InvalidArithId { id, arith_count },
            || HirVerifyError::ArithCycle { id },
        )? {
            return Ok(());
        }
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
            | ArithExpr::Format { expr: index, .. } => self.arith(*index)?,
            ArithExpr::Word(w) | ArithExpr::Dynamic(w) => self.word(*w)?,
            ArithExpr::Call { args, .. } => args.iter().try_for_each(|&a| self.arith(a))?,
            ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
                self.arith(*lhs)?;
                self.arith(*rhs)?;
            }
            ArithExpr::Assign { index, value, .. } => {
                self.opt_arith(*index)?;
                self.arith(*value)?;
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                self.arith(*cond)?;
                self.arith(*then_expr)?;
                self.arith(*else_expr)?;
            }
            ArithExpr::PreInc { index, .. }
            | ArithExpr::PreDec { index, .. }
            | ArithExpr::PostInc { index, .. }
            | ArithExpr::PostDec { index, .. } => self.opt_arith(*index)?,
        }
        self.ariths.finish(idx);
        Ok(())
    }

    fn cond(&mut self, id: CondId) -> Result<(), HirVerifyError> {
        let idx = id.index();
        if !self.conds.enter(
            idx,
            |cond_count| HirVerifyError::InvalidCondId { id, cond_count },
            || HirVerifyError::CondCycle { id },
        )? {
            return Ok(());
        }
        match &self.unit.conds[idx].0 {
            CondExpr::WordNonEmpty(w) | CondExpr::Unary { arg: w, .. } => self.word(*w)?,
            CondExpr::Binary { lhs, rhs, .. } => {
                self.word(*lhs)?;
                self.word(*rhs)?;
            }
            CondExpr::Not(inner) => self.cond(*inner)?,
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                self.cond(*lhs)?;
                self.cond(*rhs)?;
            }
        }
        self.conds.finish(idx);
        Ok(())
    }
}
