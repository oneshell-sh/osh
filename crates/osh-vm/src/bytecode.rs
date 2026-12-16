//! Single-pass Tier-1 bytecode compiler and static PC-range unwind tables.

mod loops;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{ExitStatus, Symbol};
use osh_hir::{
    ArithId, BlockScopeKind, CondId, HirUnit, ListOp, RedirId, Stmt, StmtId, WordId, verify_hir,
};
use smallvec::SmallVec;

use crate::error::VmError;

static NEXT_CHUNK_ID: AtomicU64 = AtomicU64::new(1);

/// Default loop backedge count before a hot loop becomes eligible for Tier-2 OSR.
pub const DEFAULT_HOTNESS_THRESHOLD: u32 = 32;

/// Metadata locating a loop's HIR statement and Tier-1 condition/exit PCs for OSR.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct LoopMeta {
    pub stmt_id: StmtId,
    pub cond_pc: u32,
    pub exit_pc: u32,
}

/// Static PC-range unwind action executed on `return`, `break`, `continue`, `exit`, or errors.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum UnwindKind {
    /// Pop and restore the innermost [`crate::redir::SavedFdFrame`].
    RestoreRedir,
    /// Pop the innermost lexical variable [`osh_state::ScopeFrame`].
    PopScope,
    /// Pop the innermost `case` scrutinee slot.
    PopCase,
    /// Execute a Zsh `always` block before resuming unwinding.
    RunAlways { always_pc: u32, after_pc: u32 },
    /// Leave a `noerrexit`/`noerrreturn`-suppressed condition/LHS region.
    LeaveSuppressErr,
}

/// Half-open PC range `[start_pc, end_pc)` associated with an [`UnwindKind`].
///
/// Entries are emitted in post-order (innermost regions appear before enclosing regions).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct UnwindEntry {
    pub start_pc: u32,
    pub end_pc: u32,
    pub kind: UnwindKind,
}

impl UnwindEntry {
    /// Returns `true` when `pc` lies inside `[start_pc, end_pc)`.
    #[inline]
    #[must_use]
    pub const fn contains(self, pc: u32) -> bool {
        pc >= self.start_pc && pc < self.end_pc
    }
}

/// Flat Tier-1 register/slot VM instruction referencing arenas in [`BytecodeChunk::unit`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Op {
    /// No-op placeholder.
    Nop,
    /// Sets `state.last_status` directly.
    SetStatus(ExitStatus),
    /// Applies redirection list `chunk.redir_lists[idx]` and pushes a saved-FD frame.
    PushRedirs(u32),
    /// Pops and restores the top saved-FD frame.
    PopRedirs,
    /// Pushes a lexical variable scope (`ScopeKind::LexicalBlock`).
    PushLexicalScope,
    /// Pops the top lexical variable scope.
    PopLexicalScope,
    /// Executes a `Stmt::Simple` (assignments, builtin, function push, or external spawn).
    ExecSimple(StmtId),
    /// Executes a multi-stage or timed `Stmt::Pipeline`.
    ExecPipeline(StmtId),
    /// Records single-stage pipeline status into `state.pipestatus`.
    RecordSinglePipeStatus,
    /// Executes a `Stmt::Subshell` body in an isolated OS or logical subshell.
    ExecSubshell(StmtId),
    /// Launches `stmt` asynchronously (`&` / `&!`).
    ExecAsync { stmt: StmtId, disown: bool },
    /// Launches a `Stmt::Coproc`.
    ExecCoproc(StmtId),
    /// Evaluates `(( expr ))`, setting status `0` when non-zero else `1`.
    ExecArithCmd(ArithId),
    /// Evaluates an arithmetic expression for side effects without altering `$?` on zero.
    ExecArithEval(ArithId),
    /// Evaluates `[[ expr ]]`, setting status `0` when true else `1`.
    ExecCondCmd(CondId),
    /// Registers one or more functions from `Stmt::FuncDef`.
    DefFunc(StmtId),
    /// Invokes a Zsh anonymous function `Stmt::AnonFunc` on the explicit call stack.
    CallAnonFunc(StmtId),
    /// Unconditional jump to `pc`.
    Jump(u32),
    /// Jump to `pc` if `state.last_status.is_success()`.
    JumpIfZero(u32),
    /// Jump to `pc` if `!state.last_status.is_success()`.
    JumpIfNonZero(u32),
    /// Logical negation of `state.last_status` (`0 -> 1`, `non-zero -> 0`).
    NegateStatus,
    /// Enters a suppressed region (`if`/`while` condition, `&&`/`||` LHS, `!` negation).
    SuppressErrEnter,
    /// Leaves a suppressed region.
    SuppressErrLeave,
    /// Pushes an active loop descriptor onto the current frame.
    LoopEnter {
        loop_id: u32,
        break_pc: u32,
        continue_pc: u32,
    },
    /// Marks that the innermost loop entered its body at least once.
    LoopMarkBody,
    /// Loop backedge: polls signal traps, increments OSR hotness counter, and jumps to `target_pc`.
    LoopBackedge { loop_id: u32, target_pc: u32 },
    /// Pops the innermost loop descriptor and cleans up its iterator state.
    LoopExit,
    /// Expands `for var in items` and pushes an iterator onto `frame.iter_stack`.
    ForInInit { var: Symbol, stmt: StmtId },
    /// Advances the top `ForIn` iterator into `var`, or jumps to `exit_pc` when exhausted.
    ForInNext { var: Symbol, exit_pc: u32 },
    /// Evaluates Zsh `repeat count` and pushes a countdown iterator onto `frame.iter_stack`.
    RepeatInit { count_word: WordId },
    /// Decrements the top `Repeat` countdown, or jumps to `exit_pc` when zero.
    RepeatNext { exit_pc: u32 },
    /// Expands `case` scrutinee and pushes it onto `frame.case_stack`.
    CaseInit(WordId),
    /// Tests arm `arm_idx` of `Stmt::Case`; jumps to `next_test_pc` if no pattern matches.
    CaseTestArm {
        stmt: StmtId,
        arm_idx: u32,
        next_test_pc: u32,
    },
    /// Pops `frame.case_stack` and sets status `0` if no arm matched.
    CaseEnd,
    /// Enters a Zsh `always` block after normal completion of its `try` body.
    EnterAlwaysNormal { always_pc: u32, after_pc: u32 },
    /// Finishes an `always` block and resumes any pending control flow or error.
    TryAlwaysEnd,
    /// Executes `Stmt::Flow` (`return`, `break`, `continue`, `exit`).
    Flow(StmtId),
    /// Polls pending async signals and dispatches registered traps.
    Safepoint,
    /// Returns from the current [`BytecodeChunk`] frame.
    ReturnFrame,
}

/// Compiled Tier-1 bytecode chunk paired with its arena-backed [`HirUnit`] and static unwind table.
#[derive(Clone, Debug)]
pub struct BytecodeChunk {
    pub chunk_id: u64,
    pub unit: Arc<HirUnit>,
    pub ops: Vec<Op>,
    pub unwind: Vec<UnwindEntry>,
    pub redir_lists: Vec<SmallVec<[RedirId; 2]>>,
    pub loop_meta: Vec<LoopMeta>,
    pub loop_count: u32,
    pub func_id: Option<u64>,
    pub hotness_threshold: u32,
}

/// Compiles a verified [`HirUnit`] into a [`BytecodeChunk`] in a single pass.
///
/// # Errors
///
/// Returns [`VmError::HirVerify`] if `unit` fails structural verification.
pub fn compile_hir(unit: Arc<HirUnit>) -> Result<Arc<BytecodeChunk>, VmError> {
    compile_hir_with_id(unit, None)
}

/// Compiles a verified [`HirUnit`] tagged with an optional function cache ID.
///
/// # Errors
///
/// Returns [`VmError::HirVerify`] if `unit` fails structural verification.
pub fn compile_hir_with_id(
    unit: Arc<HirUnit>,
    func_id: Option<u64>,
) -> Result<Arc<BytecodeChunk>, VmError> {
    verify_hir(&unit)?;
    let mut compiler = Compiler {
        unit: &unit,
        ops: Vec::with_capacity(unit.stmts.len().saturating_mul(2).max(8)),
        unwind: Vec::new(),
        redir_lists: Vec::new(),
        loop_meta: Vec::new(),
        loop_count: 0,
    };
    let root = unit.root;
    compiler.compile_stmt(root)?;
    compiler.emit(Op::ReturnFrame);

    let Compiler {
        ops,
        unwind,
        redir_lists,
        loop_meta,
        loop_count,
        ..
    } = compiler;

    Ok(Arc::new(BytecodeChunk {
        chunk_id: NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed),
        unit,
        ops,
        unwind,
        redir_lists,
        loop_meta,
        loop_count,
        func_id,
        hotness_threshold: DEFAULT_HOTNESS_THRESHOLD,
    }))
}

pub(super) struct Compiler<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) ops: Vec<Op>,
    pub(super) unwind: Vec<UnwindEntry>,
    pub(super) redir_lists: Vec<SmallVec<[RedirId; 2]>>,
    pub(super) loop_meta: Vec<LoopMeta>,
    pub(super) loop_count: u32,
}

impl Compiler<'_> {
    #[inline]
    pub(super) fn pc(&self) -> u32 {
        u32::try_from(self.ops.len()).expect("bytecode chunk exceeded u32::MAX ops")
    }

    #[inline]
    pub(super) fn emit(&mut self, op: Op) -> usize {
        let idx = self.ops.len();
        self.ops.push(op);
        idx
    }

    pub(super) fn alloc_loop_id(&mut self, stmt_id: StmtId) -> u32 {
        let id = self.loop_count;
        self.loop_count = self.loop_count.saturating_add(1);
        self.loop_meta.push(LoopMeta {
            stmt_id,
            cond_pc: 0,
            exit_pc: 0,
        });
        id
    }

    pub(super) fn set_loop_meta(&mut self, loop_id: u32, cond_pc: u32, exit_pc: u32) {
        if let Some(meta) = self.loop_meta.get_mut(loop_id as usize) {
            meta.cond_pc = cond_pc;
            meta.exit_pc = exit_pc;
        }
    }

    fn alloc_redirs(&mut self, redirs: &SmallVec<[RedirId; 2]>) -> u32 {
        let idx = u32::try_from(self.redir_lists.len()).expect("redir list overflow");
        self.redir_lists.push(redirs.clone());
        idx
    }

    pub(super) fn with_redirs(
        &mut self,
        redirs: &SmallVec<[RedirId; 2]>,
        body: impl FnOnce(&mut Self) -> Result<(), VmError>,
    ) -> Result<(), VmError> {
        if redirs.is_empty() {
            return body(self);
        }
        let idx = self.alloc_redirs(redirs);
        self.emit(Op::PushRedirs(idx));
        let start_pc = self.pc();
        body(self)?;
        let end_pc = self.pc();
        self.unwind.push(UnwindEntry {
            start_pc,
            end_pc,
            kind: UnwindKind::RestoreRedir,
        });
        self.emit(Op::PopRedirs);
        Ok(())
    }

    pub(super) fn with_suppressed_err(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<(), VmError>,
    ) -> Result<(), VmError> {
        self.emit(Op::SuppressErrEnter);
        let start_pc = self.pc();
        body(self)?;
        let end_pc = self.pc();
        self.unwind.push(UnwindEntry {
            start_pc,
            end_pc,
            kind: UnwindKind::LeaveSuppressErr,
        });
        self.emit(Op::SuppressErrLeave);
        Ok(())
    }

    pub(super) fn compile_stmt(&mut self, id: StmtId) -> Result<(), VmError> {
        let stmt = &self
            .unit
            .stmt(id)
            .ok_or_else(|| VmError::Runtime(format!("invalid stmt handle {id}")))?
            .0;

        match stmt {
            Stmt::Empty => {
                self.emit(Op::Nop);
            }
            Stmt::Simple(_) => {
                self.emit(Op::ExecSimple(id));
            }
            Stmt::Pipeline {
                stages,
                negated,
                timed,
                ..
            } => {
                if stages.len() == 1 && !*timed {
                    let stage0 = stages[0];
                    if *negated {
                        self.with_suppressed_err(|c| c.compile_stmt(stage0))?;
                        self.emit(Op::RecordSinglePipeStatus);
                        self.emit(Op::NegateStatus);
                    } else {
                        self.compile_stmt(stage0)?;
                        self.emit(Op::RecordSinglePipeStatus);
                    }
                } else if *negated {
                    self.with_suppressed_err(|c| {
                        c.emit(Op::ExecPipeline(id));
                        Ok(())
                    })?;
                } else {
                    self.emit(Op::ExecPipeline(id));
                }
            }
            Stmt::List { first, op, second } => match op {
                ListOp::Seq => {
                    self.compile_stmt(*first)?;
                    self.emit(Op::Safepoint);
                    self.compile_stmt(*second)?;
                }
                ListOp::And => {
                    let first_id = *first;
                    self.with_suppressed_err(|c| c.compile_stmt(first_id))?;
                    let skip = self.emit(Op::JumpIfNonZero(0));
                    self.emit(Op::Safepoint);
                    self.compile_stmt(*second)?;
                    let end = self.pc();
                    self.ops[skip] = Op::JumpIfNonZero(end);
                }
                ListOp::Or => {
                    let first_id = *first;
                    self.with_suppressed_err(|c| c.compile_stmt(first_id))?;
                    let skip = self.emit(Op::JumpIfZero(0));
                    self.emit(Op::Safepoint);
                    self.compile_stmt(*second)?;
                    let end = self.pc();
                    self.ops[skip] = Op::JumpIfZero(end);
                }
                ListOp::Async | ListOp::Disown => {
                    self.emit(Op::ExecAsync {
                        stmt: *first,
                        disown: *op == ListOp::Disown,
                    });
                    self.emit(Op::Safepoint);
                    self.compile_stmt(*second)?;
                }
            },
            Stmt::Subshell { body, redirs } => {
                let body = *body;
                self.with_redirs(redirs, |c| {
                    c.emit(Op::ExecSubshell(body));
                    Ok(())
                })?;
            }
            Stmt::Block {
                body,
                scope,
                redirs,
            } => {
                let body = *body;
                let scope = *scope;
                self.with_redirs(redirs, |c| match scope {
                    BlockScopeKind::Shared => c.compile_stmt(body),
                    BlockScopeKind::Lexical => {
                        c.emit(Op::PushLexicalScope);
                        let start_pc = c.pc();
                        c.compile_stmt(body)?;
                        let end_pc = c.pc();
                        c.unwind.push(UnwindEntry {
                            start_pc,
                            end_pc,
                            kind: UnwindKind::PopScope,
                        });
                        c.emit(Op::PopLexicalScope);
                        Ok(())
                    }
                })?;
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                self.with_redirs(redirs, |c| {
                    let mut end_jumps = Vec::with_capacity(branches.len());
                    for &(cond, then_body) in branches {
                        c.with_suppressed_err(|c2| c2.compile_stmt(cond))?;
                        let j_false = c.emit(Op::JumpIfNonZero(0));
                        c.compile_stmt(then_body)?;
                        end_jumps.push(c.emit(Op::Jump(0)));
                        let next_branch = c.pc();
                        c.ops[j_false] = Op::JumpIfNonZero(next_branch);
                    }
                    if let Some(eb) = *else_body {
                        c.compile_stmt(eb)?;
                    } else {
                        c.emit(Op::SetStatus(ExitStatus::SUCCESS));
                    }
                    let end_pc = c.pc();
                    for j in end_jumps {
                        c.ops[j] = Op::Jump(end_pc);
                    }
                    Ok(())
                })?;
            }
            Stmt::Loop(loop_stmt) => self.compile_loop(id, loop_stmt)?,
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => self.compile_case(id, *scrutinee, arms, redirs)?,
            Stmt::FuncDef { .. } => {
                self.emit(Op::DefFunc(id));
            }
            Stmt::AnonFunc { redirs, .. } => {
                self.with_redirs(redirs, |c| {
                    c.emit(Op::CallAnonFunc(id));
                    Ok(())
                })?;
            }
            Stmt::ArithCmd { expr, redirs } => {
                let expr = *expr;
                self.with_redirs(redirs, |c| {
                    c.emit(Op::ExecArithCmd(expr));
                    Ok(())
                })?;
            }
            Stmt::CondCmd { expr, redirs } => {
                let expr = *expr;
                self.with_redirs(redirs, |c| {
                    c.emit(Op::ExecCondCmd(expr));
                    Ok(())
                })?;
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                let try_start = self.pc();
                self.compile_stmt(*try_body)?;
                let try_end = self.pc();
                let enter_idx = self.emit(Op::EnterAlwaysNormal {
                    always_pc: 0,
                    after_pc: 0,
                });
                let always_pc = self.pc();
                self.compile_stmt(*always_body)?;
                self.emit(Op::TryAlwaysEnd);
                let after_pc = self.pc();
                self.ops[enter_idx] = Op::EnterAlwaysNormal {
                    always_pc,
                    after_pc,
                };
                self.unwind.push(UnwindEntry {
                    start_pc: try_start,
                    end_pc: try_end,
                    kind: UnwindKind::RunAlways {
                        always_pc,
                        after_pc,
                    },
                });
            }
            Stmt::Coproc { .. } => {
                self.emit(Op::ExecCoproc(id));
            }
            Stmt::Flow(_) => {
                self.emit(Op::Flow(id));
            }
        }
        Ok(())
    }
}
