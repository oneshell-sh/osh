use osh_core::{DialectId, Fd, SmallBytes, SourceId, Span, Symbol};
use smallvec::SmallVec;

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::word::{ArithAssignOp, ArithExpr, CondExpr, WordExpr};

/// What the source said at an arithmetic node whose value alone is not enough at runtime.
#[derive(Clone, PartialEq, Eq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct ArithText {
    pub id: ArithId,
    /// The key if `id` is the subscript of an associative array. For an operator that can fail,
    /// the whole expression.
    pub text: SmallBytes,
    /// Where in `text` an error message points.
    pub token: u32,
}

/// The format `[#base_group]` selects for the numbers an expression prints.
#[derive(Copy, Clone, PartialEq, Eq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct ArithOutput {
    pub base: Option<u8>,
    /// `[##base]`: the digits without `base#`.
    pub no_radix: bool,
    /// How many digits `_` separates, or 0 for none.
    pub sep_group: u8,
}

/// What Zsh has read of an expression when it evaluates node `id`, as far as it decides how a
/// variable shows the number stored in it.
#[derive(Copy, Clone, PartialEq, Eq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct ArithNumberFormat {
    pub id: ArithId,
    /// The base of the last number written with one, such as `0xff` or `2#101`.
    pub literal_base: Option<u8>,
    pub output: Option<ArithOutput>,
}

/// Arena-backed semantic IR unit produced by a shell frontend parser.
#[derive(Clone, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct HirUnit {
    pub dialect: DialectId,
    pub root: StmtId,
    pub stmts: Vec<(Stmt, Span)>,
    pub words: Vec<(WordExpr, Span)>,
    pub redirs: Vec<(Redir, Span)>,
    pub ariths: Vec<(ArithExpr, Span)>,
    pub conds: Vec<(CondExpr, Span)>,
    /// Optional additional loop variables for Zsh multi-variable `for k v ... in ...` statements.
    pub for_extra_vars: Vec<(StmtId, SmallVec<[Symbol; 2]>)>,
    /// Optional C-precedence alternate arithmetic roots for Zsh `C_PRECEDENCES` runtime option.
    pub arith_c_prec: Vec<(ArithId, ArithId)>,
    /// Arithmetic form of array assignment subscripts such as `a[i % 8 + 1]=x`, keyed by the
    /// subscript word. Only Tier-2 uses it; Tier-1 expands the word and evaluates its text.
    pub subscript_ariths: Vec<(WordId, ArithId)>,
    /// Arithmetic form of Bash expressions with `$` expansions (`$(( $i + 1 ))`), keyed by their
    /// [`ArithExpr::Dynamic`] node. Only Tier-2 uses it, after checking that expanding the text
    /// first cannot change the parse; Tier-1 expands the text and evaluates the result.
    pub expanded_ariths: Vec<(ArithId, ArithId)>,
    /// Source text of Bash arithmetic nodes that need it at runtime, sorted by node.
    pub arith_texts: Vec<ArithText>,
    /// Number formats of Zsh assignments and whole expressions, sorted by node.
    pub arith_formats: Vec<ArithNumberFormat>,
    /// What was written for the words whose span does not tell, sorted by word. See
    /// [`Self::written_text`].
    pub word_texts: Vec<(WordId, SmallBytes)>,
    /// The parts of words that Bash prints in another way than they were written, and where they
    /// are. An inner one comes before the one around it.
    pub reworded: Vec<(Reworded, Span)>,
    /// Byte offset in the original source where `source` begins.
    pub source_byte_base: u32,
    /// 1-based line number of `source_byte_base` in the original source (`0` if unavailable).
    pub source_line_base: u32,
    /// For inline function bodies (`fn() { ... }`), the 1-based header line used to compute
    /// Zsh function-relative `LINENO` (`file_line - func_line_base`).
    pub func_line_base: Option<u32>,
    /// Optional original source slice covering this unit for `LINENO` and `ZSH_DEBUG_CMD`.
    pub source: Option<SmallBytes>,
}

/// A part of a word that Bash prints in its own way.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum Reworded {
    /// The code of `$(...)`, `<(...)` or `>(...)`.
    Code(StmtId),
    /// The text of `$'...'`.
    Quote(SmallBytes),
}

impl HirUnit {
    /// Creates an empty HIR unit targeting `dialect`.
    ///
    /// Call [`Self::alloc_stmt`] and [`Self::set_root`] before verifying the unit.
    #[must_use]
    pub fn new(dialect: DialectId) -> Self {
        Self {
            dialect,
            root: StmtId(0),
            stmts: Vec::new(),
            words: Vec::new(),
            redirs: Vec::new(),
            ariths: Vec::new(),
            conds: Vec::new(),
            for_extra_vars: Vec::new(),
            arith_c_prec: Vec::new(),
            subscript_ariths: Vec::new(),
            expanded_ariths: Vec::new(),
            arith_texts: Vec::new(),
            arith_formats: Vec::new(),
            word_texts: Vec::new(),
            reworded: Vec::new(),
            source_byte_base: 0,
            source_line_base: 0,
            func_line_base: None,
            source: None,
        }
    }

    /// Returns the alternate C-precedence arithmetic root for `id`, if one was recorded.
    #[inline]
    #[must_use]
    pub fn c_prec_arith_for(&self, id: ArithId) -> Option<ArithId> {
        for &(zsh_id, c_id) in &self.arith_c_prec {
            if zsh_id == id {
                return Some(c_id);
            }
        }
        None
    }

    /// Returns the arithmetic form recorded for an assignment subscript word, if any.
    #[must_use]
    pub fn subscript_arith_for(&self, index: WordId) -> Option<ArithId> {
        self.subscript_ariths
            .iter()
            .find_map(|&(word, arith)| (word == index).then_some(arith))
    }

    /// Returns the static form recorded for a [`ArithExpr::Dynamic`] node, if any.
    #[must_use]
    pub fn expanded_arith_for(&self, id: ArithId) -> Option<ArithId> {
        if !matches!(self.arith(id)?.0, ArithExpr::Dynamic(_)) {
            return None;
        }
        self.expanded_ariths
            .iter()
            .find_map(|&(dynamic, fixed)| (dynamic == id).then_some(fixed))
    }

    /// Returns `true` if `n += expr` reads `n` before it evaluates `expr`, which `n += n++` can
    /// tell. Zsh reads it afterwards.
    #[must_use]
    pub fn reads_assign_target_first(&self) -> bool {
        self.dialect != DialectId::Zsh
    }

    /// Returns `true` if `a[i] op= value` evaluates `value` before `i`.
    ///
    /// Bash evaluates the subscript of a plain assignment when it stores the element.
    #[must_use]
    pub fn reads_value_before_subscript(&self, op: ArithAssignOp) -> bool {
        op == ArithAssignOp::Assign && self.dialect != DialectId::Zsh
    }

    /// Looks up `id` for Tier-2, seeing through [`Self::expanded_ariths`].
    #[must_use]
    pub fn native_arith(&self, id: ArithId) -> Option<&(ArithExpr, Span)> {
        self.arith(self.expanded_arith_for(id).unwrap_or(id))
    }

    /// Returns `true` when subscript text is worth recording in [`Self::subscript_ariths`]:
    /// an operator expression free of quoting, command substitution, flags, and slices.
    #[must_use]
    pub fn subscript_is_operator_expr(raw: &[u8]) -> bool {
        !raw.starts_with(b"(")
            && !raw.windows(2).any(|w| w == b"$(")
            && raw.iter().any(|b| b"+-*/%".contains(b))
            && raw
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b"_$(){}[] \t+-*/%<>=!&|?:".contains(&b))
    }

    /// Computes the 1-based original file line number for a byte offset inside `self.source`.
    #[must_use]
    pub fn file_line_at_offset(&self, offset: u32) -> Option<u32> {
        if self.source_line_base == 0 {
            return None;
        }
        let Some(src) = self.source.as_ref().map(SmallBytes::as_bytes) else {
            return Some(self.source_line_base);
        };
        let rel = offset.saturating_sub(self.source_byte_base) as usize;
        let end = rel.min(src.len());
        let newlines = src[..end].iter().filter(|&&b| b == b'\n').count();
        Some(self.source_line_base.saturating_add(newlines as u32))
    }

    /// Computes the effective Zsh `LINENO` for a byte offset (function-relative when inside an
    /// inline function definition, otherwise 1-based file line).
    #[must_use]
    pub fn lineno_at_offset(&self, offset: u32) -> Option<u32> {
        let file_line = self.file_line_at_offset(offset)?;
        Some(match self.func_line_base {
            Some(base) => file_line.saturating_sub(base),
            None => file_line,
        })
    }

    /// Returns the raw source byte slice corresponding to `span`, when available.
    #[must_use]
    pub fn source_slice(&self, span: Span) -> Option<&[u8]> {
        let src = self.source.as_ref()?.as_bytes();
        let base = self.source_byte_base as usize;
        let start = (span.start as usize).checked_sub(base)?;
        let end = (span.end as usize).checked_sub(base)?;
        if start <= end && end <= src.len() {
            Some(&src[start..end])
        } else {
            None
        }
    }

    /// Returns any extra loop variable symbols registered for a multi-variable `ForIn` statement.
    #[must_use]
    pub fn for_extra_vars_for(&self, stmt: StmtId) -> &[Symbol] {
        for (id, vars) in &self.for_extra_vars {
            if *id == stmt {
                return vars.as_slice();
            }
        }
        &[]
    }

    /// Sets the root statement handle for this unit.
    #[inline]
    pub fn set_root(&mut self, root: StmtId) {
        self.root = root;
    }

    /// Creates a unit that runs the command `words`, which are taken as they are.
    #[must_use]
    pub fn command<'a>(dialect: DialectId, words: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let span = Span::new(SourceId(0), 0, 0);
        let mut unit = Self::new(dialect);
        let args = words
            .into_iter()
            .map(|word| {
                unit.alloc_word(WordExpr::literal(SmallBytes::from_slice(word), true), span)
            })
            .collect();
        let root = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: SmallVec::new(),
                args,
                redirs: SmallVec::new(),
            }),
            span,
        );
        unit.set_root(root);
        unit
    }

    /// Allocates a statement node and returns its branded [`StmtId`].
    pub fn alloc_stmt(&mut self, stmt: Stmt, span: Span) -> StmtId {
        let id = u32::try_from(self.stmts.len()).expect("HirUnit exceeded u32::MAX statements");
        self.stmts.push((stmt, span));
        StmtId(id)
    }

    /// Allocates a word expression and returns its branded [`WordId`].
    pub fn alloc_word(&mut self, word: WordExpr, span: Span) -> WordId {
        let id = u32::try_from(self.words.len()).expect("HirUnit exceeded u32::MAX words");
        self.words.push((word, span));
        WordId(id)
    }

    /// Allocates a redirection node and returns its branded [`RedirId`].
    pub fn alloc_redir(&mut self, redir: Redir, span: Span) -> RedirId {
        let id = u32::try_from(self.redirs.len()).expect("HirUnit exceeded u32::MAX redirs");
        self.redirs.push((redir, span));
        RedirId(id)
    }

    /// Allocates an arithmetic expression and returns its branded [`ArithId`].
    pub fn alloc_arith(&mut self, arith: ArithExpr, span: Span) -> ArithId {
        let id = u32::try_from(self.ariths.len()).expect("HirUnit exceeded u32::MAX ariths");
        self.ariths.push((arith, span));
        ArithId(id)
    }

    /// Allocates a conditional expression and returns its branded [`CondId`].
    pub fn alloc_cond(&mut self, cond: CondExpr, span: Span) -> CondId {
        let id = u32::try_from(self.conds.len()).expect("HirUnit exceeded u32::MAX conds");
        self.conds.push((cond, span));
        CondId(id)
    }

    /// Looks up a statement and its span by handle.
    #[inline]
    #[must_use]
    pub fn stmt(&self, id: StmtId) -> Option<&(Stmt, Span)> {
        self.stmts.get(id.index())
    }

    /// Looks up a mutable statement and its span by handle.
    #[inline]
    #[must_use]
    pub fn stmt_mut(&mut self, id: StmtId) -> Option<&mut (Stmt, Span)> {
        self.stmts.get_mut(id.index())
    }

    /// Looks up a word expression and its span by handle.
    #[inline]
    #[must_use]
    pub fn word(&self, id: WordId) -> Option<&(WordExpr, Span)> {
        self.words.get(id.index())
    }

    /// Looks up a redirection and its span by handle.
    #[inline]
    #[must_use]
    pub fn redir(&self, id: RedirId) -> Option<&(Redir, Span)> {
        self.redirs.get(id.index())
    }

    /// Looks up an arithmetic expression and its span by handle.
    #[inline]
    #[must_use]
    pub fn arith(&self, id: ArithId) -> Option<&(ArithExpr, Span)> {
        self.ariths.get(id.index())
    }

    /// Looks up a conditional expression and its span by handle.
    #[inline]
    #[must_use]
    pub fn cond(&self, id: CondId) -> Option<&(CondExpr, Span)> {
        self.conds.get(id.index())
    }
}

/// Top-level or nested shell statement node.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum Stmt {
    Empty,
    Simple(SimpleCmd),
    /// Declaration builtin (`declare`/`typeset`/`local`/`export`/`readonly`) with one or more
    /// compound array assignments, executed as a single logical builtin operation.
    DeclCmd(Box<DeclCmd>),
    Pipeline {
        stages: SmallVec<[StmtId; 4]>,
        pipe_stderr: SmallVec<[bool; 4]>,
        negated: bool,
        timed: Option<TimeFormat>,
    },
    List {
        first: StmtId,
        op: ListOp,
        second: StmtId,
    },
    Subshell {
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Block {
        body: StmtId,
        scope: BlockScopeKind,
        redirs: SmallVec<[RedirId; 2]>,
    },
    If {
        branches: SmallVec<[(StmtId, StmtId); 2]>,
        else_body: Option<StmtId>,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Loop(LoopStmt),
    Case {
        scrutinee: WordId,
        arms: SmallVec<[CaseArm; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
    },
    FuncDef {
        /// Zsh allows defining multiple names with one body: `f g () { ... }`.
        names: SmallVec<[WordId; 1]>,
        body: StmtId,
        attrs: FuncDefAttrs,
    },
    AnonFunc {
        body: StmtId,
        args: SmallVec<[WordId; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
        traced: bool,
    },
    ArithCmd {
        expr: ArithId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    CondCmd {
        expr: CondId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    TryAlways {
        try_body: StmtId,
        always_body: StmtId,
    },
    Coproc {
        name: Option<Symbol>,
        body: StmtId,
    },
    Flow(FlowControl),
}

/// How `time` words its report.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum TimeFormat {
    /// As `$TIMEFORMAT` or `$TIMEFMT` says.
    Configured,
    /// `time -p`
    Posix,
}

impl TimeFormat {
    /// What to write in front of the command.
    pub(crate) const fn keyword(self) -> &'static [u8] {
        match self {
            Self::Configured => b"time ",
            Self::Posix => b"time -p ",
        }
    }
}

/// Simple command consisting of prefix assignments, argv words, and redirections.
#[derive(
    Clone, Eq, PartialEq, Default, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct SimpleCmd {
    pub assigns: SmallVec<[Assignment; 2]>,
    pub args: SmallVec<[WordId; 4]>,
    pub redirs: SmallVec<[RedirId; 2]>,
}

/// Source-ordered operand inside a [`DeclCmd`].
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum DeclOperand {
    /// Non-array word operand expanded via normal word expansion.
    Word(WordId),
    /// Compound array assignment (`arr=(...)` / `map=([k]=v)` / `arr+=(...)`).
    Array(Assignment),
}

/// Declaration builtin containing compound array operands executed as one atomic command.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct DeclCmd {
    pub assigns: SmallVec<[Assignment; 2]>,
    pub header: SmallVec<[WordId; 4]>,
    pub operands: SmallVec<[DeclOperand; 4]>,
    pub redirs: SmallVec<[RedirId; 2]>,
}

/// Variable assignment inside a simple command or declaration builtin.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct Assignment {
    pub scope: AssignScope,
    pub target: AssignTarget,
    pub append: bool,
    pub rhs: AssignRhs,
}

/// Storage and visibility modifier for an assignment.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum AssignScope {
    #[default]
    Default,
    EnvPrefix,
    Local,
    Global,
    Export,
    Readonly,
    Integer,
    Float,
    Array,
    Assoc,
}

/// Left-hand side of a variable assignment.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum AssignTarget {
    Var(Symbol),
    Subscript { var: Symbol, index: WordId },
}

/// Right-hand side of a variable assignment.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum AssignRhs {
    Scalar(WordId),
    Array(SmallVec<[ArrayInitItem; 4]>),
}

/// Element inside an array initializer `(...)`.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum ArrayInitItem {
    Value(WordId),
    Keyed {
        key: WordId,
        value: WordId,
        append: bool,
    },
}

/// I/O redirection attached to a command or compound statement.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct Redir {
    pub fd: RedirFd,
    pub kind: RedirKind,
}

/// Target file descriptor selector for a [`Redir`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum RedirFd {
    /// Implicit descriptor (`0` for input redirections, `1` for output redirections).
    #[default]
    Default,
    /// Explicit numeric descriptor (`2>`, `3<&0`).
    Explicit(Fd),
    /// Automatic FD allocation stored into a variable (`{fd}>file`).
    VarAlloc(Symbol),
}

/// Redirection operation kind.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum RedirKind {
    File {
        mode: OpenMode,
        target: WordId,
    },
    Dup {
        target: WordId,
        move_fd: bool,
    },
    Close,
    BothOut {
        append: bool,
        clobber: bool,
        target: WordId,
    },
    HereDoc {
        strip_tabs: bool,
        delimiter: SmallBytes,
        body: HereDocBody,
    },
    HereString(WordId),
}

/// File open mode for [`RedirKind::File`].
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum OpenMode {
    Read,
    Write,
    WriteClobber,
    Append,
    AppendClobber,
    ReadWrite,
}

/// Here-document payload, either verbatim or subject to word expansion.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum HereDocBody {
    Literal(SmallBytes),
    Expanded(WordId),
}

/// Scoping rule for brace/begin compound blocks.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum BlockScopeKind {
    /// Shares the enclosing variable scope (`{ ...; }`).
    #[default]
    Shared,
    /// Introduces a lexical scope (Fish `begin ... end`).
    Lexical,
}

/// Operator joining two statements in a list.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ListOp {
    /// `;` or newline
    Seq,
    /// `&&`
    And,
    /// `||`
    Or,
    /// `&`
    Async,
    /// Zsh `&!` / `&|`
    Disown,
}

/// Shell loop statement variants.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum LoopStmt {
    While {
        cond: StmtId,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Until {
        cond: StmtId,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    ForIn {
        var: Symbol,
        /// `None` iterates over positional parameters (`"$@"`).
        items: Option<SmallVec<[WordId; 4]>>,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    CFor {
        init: Option<ArithId>,
        cond: Option<ArithId>,
        step: Option<ArithId>,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Repeat {
        count: WordId,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
    Select {
        var: Symbol,
        items: Option<SmallVec<[WordId; 4]>>,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
    },
}

/// Single arm inside a `case` statement.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct CaseArm {
    pub patterns: SmallVec<[WordId; 2]>,
    /// Zsh read the parentheses with the patterns as one word.
    pub is_group: bool,
    pub body: StmtId,
    pub terminator: CaseTerminator,
}

/// Case-arm terminator controlling fallthrough behavior.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum CaseTerminator {
    /// `;;` — terminate the `case` statement.
    #[default]
    Break,
    /// `;&` — execute the next arm unconditionally.
    Fallthrough,
    /// `;;&` (Bash) / `;|` (Zsh) — continue testing subsequent arm patterns.
    ContinueTest,
}

/// Function definition metadata (e.g. Zsh sticky emulation via `emulate <mode> -c`).
#[derive(
    Clone, Eq, PartialEq, Hash, Default, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct FuncDefAttrs {
    pub sticky_emulation: Option<DialectId>,
    pub has_trailing_redirs: bool,
    pub traced: bool,
    pub source_text: Option<SmallBytes>,
}

/// Structured loop/function/process control transfer.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum FlowControl {
    Return(Option<WordId>),
    Break(Option<WordId>),
    Continue(Option<WordId>),
    Exit(Option<WordId>),
}
