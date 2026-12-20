//! Single-pass Tier-1 bytecode compiler and static PC-range unwind tables.

pub mod codec;
mod loops;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{ExitStatus, SmallBytes, Symbol};
use osh_hir::{
    ArithId, BlockScopeKind, CondId, HirUnit, ListOp, RedirId, Stmt, StmtId, WordId, verify_hir,
};
use smallvec::SmallVec;

use crate::error::VmError;
use crate::osr::runtime::{LoopRuntimeSlot, alloc_loop_slots};

static NEXT_CHUNK_ID: AtomicU64 = AtomicU64::new(1);

/// Default loop backedge count before a hot loop becomes eligible for Tier-2 OSR.
pub const DEFAULT_HOTNESS_THRESHOLD: u32 = 32;

/// Metadata locating a loop's HIR statement and Tier-1 condition/exit PCs for OSR.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub struct LoopMeta {
    pub stmt_id: StmtId,
    pub cond_pc: u32,
    pub exit_pc: u32,
}

/// Sublist hook metadata for Zsh `DEBUG` trap (`DEBUG_BEFORE_CMD`, `ZSH_DEBUG_CMD`, `LINENO`).
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub struct DebugHook {
    pub stmt: StmtId,
    pub start_pc: u32,
    pub end_pc: u32,
    pub lineno: u32,
}

/// Static PC-range unwind action executed on `return`, `break`, `continue`, `exit`, or errors.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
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
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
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
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum Op {
    /// No-op placeholder.
    Nop,
    /// Sets `state.last_status` directly.
    SetStatus(ExitStatus),
    /// Applies redirection list `chunk.redir_lists[idx]` and pushes a saved-FD frame.
    /// On a non-control redirection error, records status 1 and jumps to `fail_target` (past `PopRedirs`).
    PushRedirs { idx: u32, fail_target: u32 },
    /// Pops and restores the top saved-FD frame.
    PopRedirs,
    /// Pushes a lexical variable scope (`ScopeKind::LexicalBlock`).
    PushLexicalScope,
    /// Pops the top lexical variable scope.
    PopLexicalScope,
    /// Executes a `Stmt::Simple` (assignments, builtin, function push, or external spawn).
    ExecSimple(StmtId),
    /// Executes a `Stmt::DeclCmd` (declaration builtin with compound array assignments).
    ExecDecl(StmtId),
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
    /// Evaluates a clause of `for (( init; cond; step ))`. An error ends the loop at `exit_pc`,
    /// and so does a zero value if the clause is the condition.
    ForArith {
        expr: ArithId,
        is_cond: bool,
        exit_pc: u32,
    },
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
    /// Prompts user and advances a `select var in items` iterator, or jumps to `exit_pc` on EOF.
    SelectNext { var: Symbol, exit_pc: u32 },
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
    pub pc_lines: Vec<u32>,
    pub debug_hooks: Vec<DebugHook>,
    pub unwind: Vec<UnwindEntry>,
    pub redir_lists: Vec<SmallVec<[RedirId; 2]>>,
    pub loop_meta: Vec<LoopMeta>,
    pub loop_count: u32,
    pub(crate) loop_slots: Arc<[LoopRuntimeSlot]>,
    pub func_id: Option<u64>,
    pub hotness_threshold: u32,
    /// The line that line numbers count from in a function.
    pub func_line_base: Option<u32>,
}

impl BytecodeChunk {
    /// Returns the first `DebugHook` whose sublist begins at `pc`, if any.
    #[inline]
    #[must_use]
    pub fn debug_before_at(&self, pc: u32) -> Option<DebugHook> {
        self.debug_hooks.iter().copied().find(|h| h.start_pc == pc)
    }

    /// Returns the innermost `DebugHook` whose sublist ends at `pc`, if any.
    #[inline]
    #[must_use]
    pub fn debug_after_at(&self, pc: u32) -> Option<DebugHook> {
        self.debug_hooks
            .iter()
            .rev()
            .copied()
            .find(|h| h.end_pc == pc)
    }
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
    let root = unit.root;
    let func_line_base = unit.func_line_base;
    compile_hir_subroot(unit, root, func_line_base, func_id)
}

/// Compiles a statement subtree `root` inside `unit` into a [`BytecodeChunk`] without cloning
/// `unit`.
///
/// When `root == unit.root`, runs full [`verify_hir`]; for sub-statements extracted from an
/// already-verified enclosing unit (named/anonymous functions), validates `root` bounds in O(1).
///
/// # Errors
///
/// Returns [`VmError::HirVerify`] if verification or root bounds checking fails.
pub fn compile_hir_subroot(
    unit: Arc<HirUnit>,
    root: StmtId,
    func_line_base: Option<u32>,
    func_id: Option<u64>,
) -> Result<Arc<BytecodeChunk>, VmError> {
    let is_full_unit = root == unit.root;
    if is_full_unit {
        verify_hir(&unit)?;
    } else if (root.0 as usize) >= unit.stmts.len() {
        return Err(VmError::HirVerify(osh_hir::HirVerifyError::InvalidRoot {
            root,
            stmt_count: unit.stmts.len(),
        }));
    }
    let has_lines = unit.source_line_base > 0;
    let init_cap = if is_full_unit {
        unit.stmts.len().saturating_mul(2).max(8)
    } else {
        16
    };
    let mut compiler = Compiler {
        unit: &unit,
        func_line_base,
        subshell_end_line: None,
        line_shift: 0,
        in_bash_funsub: false,
        funsub_for_line: None,
        ops: Vec::with_capacity(init_cap),
        pc_lines: if has_lines {
            Vec::with_capacity(init_cap)
        } else {
            Vec::new()
        },
        debug_hooks: Vec::new(),
        has_lines,
        line_scan_rel: 0,
        line_scan_file_line: unit.source_line_base,
        current_line: u32::MAX,
        unwind: Vec::new(),
        redir_lists: Vec::new(),
        loop_meta: Vec::new(),
        loop_count: 0,
    };
    compiler.init_bash_line_context(root, has_lines, func_id);
    // Unwrap a function definition's outer `{ ... }` block so DEBUG traps fire per statement
    // inside the function body rather than once on the function wrapper block.
    if func_id.is_some()
        && let Some((
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            },
            _,
        )) = unit.stmt(root)
        && redirs.is_empty()
    {
        compiler.compile_sublist(*body)?;
    } else {
        compiler.compile_sublist(root)?;
    }
    compiler.current_line = u32::MAX;
    compiler.emit(Op::ReturnFrame);

    let Compiler {
        ops,
        pc_lines,
        debug_hooks,
        unwind,
        redir_lists,
        loop_meta,
        loop_count,
        ..
    } = compiler;

    let loop_slots = alloc_loop_slots(loop_meta.len());
    Ok(Arc::new(BytecodeChunk {
        chunk_id: NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed),
        unit,
        ops,
        pc_lines,
        debug_hooks,
        unwind,
        redir_lists,
        loop_meta,
        loop_count,
        loop_slots,
        func_id,
        hotness_threshold: DEFAULT_HOTNESS_THRESHOLD,
        func_line_base,
    }))
}

pub(super) struct Compiler<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) func_line_base: Option<u32>,
    pub(super) subshell_end_line: Option<u32>,
    pub(super) line_shift: u32,
    pub(super) in_bash_funsub: bool,
    pub(super) funsub_for_line: Option<u32>,
    pub(super) ops: Vec<Op>,
    pub(super) pc_lines: Vec<u32>,
    pub(super) debug_hooks: Vec<DebugHook>,
    pub(super) has_lines: bool,
    pub(super) line_scan_rel: usize,
    pub(super) line_scan_file_line: u32,
    pub(super) current_line: u32,
    pub(super) unwind: Vec<UnwindEntry>,
    pub(super) redir_lists: Vec<SmallVec<[RedirId; 2]>>,
    pub(super) loop_meta: Vec<LoopMeta>,
    pub(super) loop_count: u32,
}

impl Compiler<'_> {
    #[inline]
    pub(super) fn lineno_at_offset(&mut self, offset: u32) -> Option<u32> {
        if self.unit.source_line_base == 0 {
            return None;
        }
        let file_line = match self.unit.source.as_ref().map(SmallBytes::as_bytes) {
            None => self.unit.source_line_base,
            Some(src) => {
                let rel =
                    (offset.saturating_sub(self.unit.source_byte_base) as usize).min(src.len());
                if rel >= self.line_scan_rel {
                    let delta = src[self.line_scan_rel..rel]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count() as u32;
                    self.line_scan_rel = rel;
                    self.line_scan_file_line = self.line_scan_file_line.saturating_add(delta);
                } else {
                    let count = src[..rel].iter().filter(|&&b| b == b'\n').count() as u32;
                    self.line_scan_rel = rel;
                    self.line_scan_file_line = self.unit.source_line_base.saturating_add(count);
                }
                self.line_scan_file_line
            }
        };
        Some(match self.func_line_base {
            Some(base) if self.unit.dialect != osh_core::DialectId::Bash => {
                file_line.saturating_sub(base)
            }
            _ if self.line_shift > 0 => file_line.saturating_sub(self.line_shift).max(1),
            _ => file_line,
        })
    }

    #[inline]
    pub(super) fn pc(&self) -> u32 {
        u32::try_from(self.ops.len()).expect("bytecode chunk exceeded u32::MAX ops")
    }

    #[inline]
    pub(super) fn emit(&mut self, op: Op) -> usize {
        let idx = self.ops.len();
        self.ops.push(op);
        if self.has_lines {
            self.pc_lines.push(self.current_line);
        }
        idx
    }

    pub(super) fn compile_sublist(&mut self, id: StmtId) -> Result<(), VmError> {
        let Some((stmt, span)) = self.unit.stmt(id) else {
            return Err(VmError::Runtime(format!("invalid stmt handle {id}")));
        };
        match stmt {
            Stmt::Empty => {
                self.emit(Op::Nop);
                Ok(())
            }
            Stmt::List {
                first,
                op: ListOp::Seq,
                second,
            } => {
                let (first, second) = (*first, *second);
                self.compile_sublist(first)?;
                self.emit(Op::Safepoint);
                self.compile_sublist(second)?;
                Ok(())
            }
            _ => {
                let prev_line = self.current_line;
                let lineno = self.stmt_lineno(span.start).unwrap_or(0);
                if self.has_lines {
                    self.current_line = lineno;
                }
                let start_pc = self.pc();
                self.compile_stmt(id)?;
                let end_pc = self.pc();
                self.current_line = prev_line;
                if end_pc > start_pc {
                    self.debug_hooks.push(DebugHook {
                        stmt: id,
                        start_pc,
                        end_pc,
                        lineno,
                    });
                }
                Ok(())
            }
        }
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
        let push_pc = self.emit(Op::PushRedirs {
            idx,
            fail_target: 0,
        });
        let start_pc = self.pc();
        body(self)?;
        let end_pc = self.pc();
        self.unwind.push(UnwindEntry {
            start_pc,
            end_pc,
            kind: UnwindKind::RestoreRedir,
        });
        self.emit(Op::PopRedirs);
        let after_pc = self.pc();
        self.ops[push_pc] = Op::PushRedirs {
            idx,
            fail_target: after_pc,
        };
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
        let (stmt, span) = self
            .unit
            .stmt(id)
            .ok_or_else(|| VmError::Runtime(format!("invalid stmt handle {id}")))?;
        let prev_line = self.current_line;
        if self.has_lines
            && let Some(ln) = self.stmt_lineno(span.start)
        {
            self.current_line = ln;
        }
        let res = self.compile_stmt_inner(id, stmt);
        // In Bash these leave what their last command recorded.
        if self.unit.dialect == osh_core::DialectId::Zsh
            && matches!(stmt, Stmt::If { .. } | Stmt::Loop(_) | Stmt::Case { .. })
        {
            self.emit(Op::RecordSinglePipeStatus);
        }
        self.current_line = prev_line;
        res
    }

    fn compile_stmt_inner(&mut self, id: StmtId, stmt: &Stmt) -> Result<(), VmError> {
        match stmt {
            Stmt::Empty => {
                self.emit(Op::Nop);
            }
            Stmt::Simple(_) => {
                self.emit(Op::ExecSimple(id));
            }
            Stmt::DeclCmd(_) => {
                self.emit(Op::ExecDecl(id));
            }
            Stmt::Pipeline {
                stages,
                negated,
                timed,
                ..
            } => {
                if stages.len() == 1 && timed.is_none() {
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
                    self.compile_sublist(*first)?;
                    self.emit(Op::Safepoint);
                    self.compile_sublist(*second)?;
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
                    BlockScopeKind::Shared => c.compile_sublist(body),
                    BlockScopeKind::Lexical => {
                        c.emit(Op::PushLexicalScope);
                        let start_pc = c.pc();
                        c.compile_sublist(body)?;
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
                self.with_bash_compound_redirs(redirs, |c| {
                    let mut end_jumps = Vec::with_capacity(branches.len());
                    for &(cond, then_body) in branches {
                        c.with_suppressed_err(|c2| c2.compile_sublist(cond))?;
                        let j_false = c.emit(Op::JumpIfNonZero(0));
                        c.compile_sublist(then_body)?;
                        end_jumps.push(c.emit(Op::Jump(0)));
                        let next_branch = c.pc();
                        c.ops[j_false] = Op::JumpIfNonZero(next_branch);
                    }
                    if let Some(eb) = *else_body {
                        c.compile_sublist(eb)?;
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
                if let Some(end_ln) = self.subshell_end_line {
                    self.current_line = end_ln;
                }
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
                self.compile_sublist(*try_body)?;
                let try_end = self.pc();
                let enter_idx = self.emit(Op::EnterAlwaysNormal {
                    always_pc: 0,
                    after_pc: 0,
                });
                let always_pc = self.pc();
                self.compile_sublist(*always_body)?;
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
