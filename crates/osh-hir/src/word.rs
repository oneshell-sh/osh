use std::fmt;

use osh_core::{ConcatMode, SmallBytes, Symbol};
use smallvec::SmallVec;

use crate::ids::{ArithId, CondId, StmtId, WordId};
use crate::param_flags::{NO_FLAGS, ZshFlags};
use crate::stmt::ArithOutput;

/// Structured shell word expression with zero private-use sentinel bytes.
#[derive(
    Clone, Eq, PartialEq, Default, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct WordExpr {
    pub parts: SmallVec<[WordPart; 1]>,
    pub concat_override: Option<ConcatMode>,
}

impl WordExpr {
    /// Creates an empty word expression with no concat override.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a word consisting of a single literal segment.
    #[must_use]
    pub fn literal(bytes: impl Into<SmallBytes>, quoted: bool) -> Self {
        let mut parts = SmallVec::new();
        parts.push(WordPart::Literal {
            bytes: bytes.into(),
            quoted,
        });
        Self {
            parts,
            concat_override: None,
        }
    }
}

/// Atomic part inside a [`WordExpr`].
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(
    derive(Debug),
    serialize_bounds(
        __S: rkyv::ser::Writer + rkyv::ser::Allocator,
        __S::Error: rkyv::rancor::Source,
    ),
    deserialize_bounds(__D::Error: rkyv::rancor::Source),
    bytecheck(bounds(__C: rkyv::validation::ArchiveContext)),
)]
pub enum WordPart {
    Literal {
        bytes: SmallBytes,
        quoted: bool,
    },
    DoubleQuoted(#[rkyv(omit_bounds)] Vec<WordPart>),
    Tilde(TildePrefix),
    Brace(#[rkyv(omit_bounds)] Box<BraceExpr>),
    Param(Box<ParamExpand>),
    /// `$'\uXXXX'` whose encoding depends on the locale in effect when it is expanded.
    UnicodeEscape(char),
    CmdSubst {
        body: StmtId,
        mode: CmdSubstMode,
    },
    Arith(ArithId),
    /// Process substitution: `<(...)`, `>(...)`, or Zsh `=(...)`.
    ProcSubst {
        dir: ProcSubstDir,
        body: StmtId,
    },
    Glob(GlobPart),
}

/// Tilde expansion prefix (`~`, `~user`, `~+`, `~-`, Zsh named dirs and dirstack).
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum TildePrefix {
    Home,
    User(SmallBytes),
    Pwd,
    OldPwd,
    DirStack { offset: i32 },
    NamedDir(Symbol),
}

/// Brace expansion expression (`{a,b}`, `{1..10..2}`, `{a..z}`).
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum BraceExpr {
    Alternation(SmallVec<[WordId; 4]>),
    IntSeq {
        start: i64,
        end: i64,
        step: Option<i64>,
        pad_width: u8,
    },
    CharSeq {
        start: char,
        end: char,
        step: Option<i64>,
    },
    /// Zsh `BRACE_CCL` character-class brace expansion (`{za-q521}`, `{$'\0'-$'\5'}`).
    Ccl(WordId),
}

/// Syntax form of a command substitution.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum CmdSubstMode {
    /// `$(...)`
    DollarParen,
    /// `` `...` ``
    Backtick,
    /// No-fork current-shell capture (`${ ...; }`).
    NoFork,
    /// No-fork value substitution (`${| ...; }`) capturing `$REPLY`.
    FunsubReply,
}

/// Direction of a process substitution.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ProcSubstDir {
    /// `<(...)` (FIFO / `/dev/fd` readable by parent).
    ReadFrom,
    /// `>(...)` (FIFO / `/dev/fd` writable by parent).
    WriteTo,
    /// Zsh `=(...)` (temporary file path readable by parent).
    TempFile,
}

/// Structured filename/pattern glob operator.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum GlobPart {
    Star,
    GlobStar,
    GlobStarFollow,
    Question,
    ExtGlob {
        kind: ExtGlobKind,
        patterns: Vec<WordId>,
    },
    ZshQualifiers(Vec<ZshGlobQualifier>),
}

/// Ksh / Bash / Zsh `KSH_GLOB` extended glob prefix.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ExtGlobKind {
    /// `?(pat|...)`
    ZeroOrOne,
    /// `*(pat|...)`
    ZeroOrMore,
    /// `+(pat|...)`
    OneOrMore,
    /// `@(pat|...)`
    ExactlyOne,
    /// `!(pat|...)`
    Not,
}

/// Zsh trailing glob qualifier inside `*(...)`.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum ZshGlobQualifier {
    PlainFile,
    Directory,
    Symlink,
    Executable,
    NullGlob,
    DotGlob,
    SortBy { key: u8, reverse: bool },
    Slice { start: i32, end: Option<i32> },
    Raw(SmallBytes),
}

/// Full parameter expansion (`$x`, `${x}`, Zsh `${(f)${x}#foo}:t`, etc.).
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct ParamExpand {
    pub target: ParamTarget,
    pub subscript: Option<Subscript>,
    /// Written as `${...}` with braces (vs bare `$name`).
    pub braced: bool,
    /// Written as `$name[sub]` without braces, which `KSH_ARRAYS` reads as literal text.
    pub bare_subscript: bool,
    pub op: ParamOp,
    /// `${(...)name}`; `None` when no flags were written. See [`ParamExpand::flags`].
    pub zsh_flags: Option<Box<ZshFlags>>,
    pub modifiers: SmallVec<[ZshModifier; 2]>,
    /// `${=var}` word-splitting override.
    pub split_override: Option<bool>,
    /// `${~var}` glob-substitution override.
    pub glob_override: Option<bool>,
    /// `${^var}` RC_EXPAND_PARAM override.
    pub rc_expand_override: Option<bool>,
    /// Zsh `${+var}` existence test.
    pub exists_test: bool,
}

impl ParamExpand {
    /// Constructs a plain named parameter expansion (`$name`) with default flags.
    #[must_use]
    pub fn named(name: Symbol) -> Self {
        Self::of(ParamTarget::Named(name))
    }

    /// Constructs a plain expansion of `target`.
    #[must_use]
    pub fn of(target: ParamTarget) -> Self {
        Self {
            target,
            subscript: None,
            braced: false,
            bare_subscript: false,
            op: ParamOp::None,
            zsh_flags: None,
            modifiers: SmallVec::new(),
            split_override: None,
            glob_override: None,
            rc_expand_override: None,
            exists_test: false,
        }
    }

    /// The expansion's flags, all off when none were written.
    #[must_use]
    pub fn flags(&self) -> &ZshFlags {
        self.zsh_flags.as_deref().unwrap_or(&NO_FLAGS)
    }
}

/// Target of a parameter expansion.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(
    derive(Debug),
    serialize_bounds(
        __S: rkyv::ser::Writer + rkyv::ser::Allocator,
        __S::Error: rkyv::rancor::Source,
    ),
    deserialize_bounds(__D::Error: rkyv::rancor::Source),
    bytecheck(bounds(__C: rkyv::validation::ArchiveContext)),
)]
pub enum ParamTarget {
    Named(Symbol),
    Positional(u32),
    Special(SpecialParam),
    /// Zsh nested parameter expansion (`${${(f)x}[1]}`).
    Nested(#[rkyv(omit_bounds)] Box<ParamExpand>),
    /// The parameter named by the value of another one (`${(P)ref}`, `${!ref}`).
    Indirect(#[rkyv(omit_bounds)] Box<ParamExpand>),
}

/// Single-character POSIX/Zsh special shell parameters.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum SpecialParam {
    /// `$@`
    AllAt,
    /// `$*`
    AllStar,
    /// `$#`
    ArgCount,
    /// `$?`
    Status,
    /// `$-`
    Flags,
    /// `$$`
    Pid,
    /// `$!`
    LastBgPid,
    /// `$0`
    Arg0,
    /// `$_`
    LastArg,
}

/// Array or string subscript attached to a parameter expansion.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum Subscript {
    At,
    Star,
    Index(ArithId),
    /// Subscript that is valid both as arithmetic (indexed arrays/scalars) and as a literal
    /// word key (associative arrays), e.g. `a[foo-bar]`, `a[1+2]`, `arr[i-1]`.
    IndexOrKey {
        arith: ArithId,
        key: WordId,
    },
    Slice {
        start: ArithId,
        end: Option<ArithId>,
        raw_key: Option<WordId>,
    },
    Key(WordId),
    Fish(SmallVec<[FishIndex; 2]>),
}

/// Fish-style 1-based index or `start..end` range selector.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum FishIndex {
    Single(ArithId),
    Range {
        start: Option<ArithId>,
        end: Option<ArithId>,
    },
}

/// Parameter expansion operator applied to the resolved value.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum ParamOp {
    None,
    Length,
    Keys {
        splice: bool,
    },
    Default {
        colon_null: bool,
        word: WordId,
    },
    AssignDefault {
        colon_null: bool,
        word: WordId,
    },
    /// Zsh `${name::=word}`.
    AssignAlways {
        word: WordId,
    },
    ErrorIfUnset {
        colon_null: bool,
        msg: Option<WordId>,
    },
    Alternate {
        colon_null: bool,
        word: WordId,
    },
    Trim {
        side: TrimSide,
        longest: bool,
        pattern: WordId,
    },
    /// Zsh `${name:#pattern}`.
    Filter {
        pattern: WordId,
    },
    Replace {
        mode: ReplaceMode,
        pattern: WordId,
        replacement: WordId,
    },
    CaseMod {
        mode: CaseMode,
        pattern: Option<WordId>,
    },
    /// Zsh `${name:|array}`, `${name:*array}`, `${name:^array}`, `${name:^^array}`.
    Combine {
        op: ArrayOp,
        word: WordId,
    },
    /// `${name:offset}`, `${name:offset:length}`.
    Slice {
        offset: ArithId,
        length: Option<ArithId>,
    },
    /// `${name:text}` where `text` only becomes `offset:length` after expansion.
    SliceText(WordId),
    /// Bash `${!prefix*}`, `${!prefix@}`; the target is the prefix.
    NamesWithPrefix {
        /// `@`: one field per name inside double quotes.
        separate: bool,
    },
    /// Bash `${name@op}`.
    Transform(BashTransform),
    /// Deferred invalid parameter substitution (e.g. `${...}`) reported at runtime.
    BadSubst(SmallBytes),
}

/// How [`ParamOp::Combine`] joins two arrays.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ArrayOp {
    /// `:|`: elements not in the other array.
    Exclude,
    /// `:*`: elements also in the other array.
    Intersect,
    /// `:^`: alternate elements, stopping at the shorter array.
    Zip,
    /// `:^^`: alternate elements, repeating the shorter array.
    ZipLongest,
}

/// Bash `${name@op}` transformations.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum BashTransform {
    /// `@Q`
    Quote,
    /// `@E`
    Escapes,
    /// `@P`
    Prompt,
    /// `@U`
    Upper,
    /// `@u`
    UpperFirst,
    /// `@L`
    Lower,
    /// `@a`
    Attributes,
    /// `@A`
    Assignment,
    /// `@K`
    QuotedPairs,
    /// `@k`
    Pairs,
}

/// Which end of a string a trim operation strips (`#`/`##` vs `%`/`%%`).
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum TrimSide {
    Prefix,
    Suffix,
}

impl fmt::Display for TrimSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prefix => f.write_str("prefix"),
            Self::Suffix => f.write_str("suffix"),
        }
    }
}

/// Anchor and repetition mode of `${var/pat/rep}`.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ReplaceMode {
    First,
    All,
    Prefix,
    Suffix,
    Whole,
}

/// Case-modification operator (`^`, `^^`, `,`, `,,`, `~`, `~~`).
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum CaseMode {
    UpperFirst,
    UpperAll,
    LowerFirst,
    LowerAll,
    ToggleFirst,
    ToggleAll,
}

/// Zsh history-style trailing modifiers (`:h`, `:t`, `:r`, `:e`, `:s/.../.../`).
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(
    derive(Debug),
    serialize_bounds(
        __S: rkyv::ser::Writer + rkyv::ser::Allocator,
        __S::Error: rkyv::rancor::Source,
    ),
    deserialize_bounds(__D::Error: rkyv::rancor::Source),
    bytecheck(bounds(__C: rkyv::validation::ArchiveContext)),
)]
pub enum ZshModifier {
    Head,
    HeadCount(u32),
    Tail,
    TailCount(u32),
    Root,
    Extension,
    Absolute,
    Realpath,
    Physical,
    Upper,
    Lower,
    Quote,
    Unquote,
    Repeat {
        max: Option<u32>,
        #[rkyv(omit_bounds)]
        inner: Box<ZshModifier>,
    },
    WordApply {
        sep: Option<SmallBytes>,
        #[rkyv(omit_bounds)]
        inner: Box<ZshModifier>,
    },
    Substitute {
        pattern: WordId,
        replacement: WordId,
        global: bool,
    },
}

/// Shell arithmetic expression (`$((...))`, `((...))`, array subscripts).
#[derive(Clone, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum ArithExpr {
    Int(i64),
    Float(f64),
    Var(Symbol),
    Subscript {
        var: Symbol,
        index: ArithId,
    },
    Word(WordId),
    Unary {
        op: ArithUnaryOp,
        expr: ArithId,
    },
    Binary {
        op: ArithBinOp,
        lhs: ArithId,
        rhs: ArithId,
    },
    Assign {
        op: ArithAssignOp,
        target: Symbol,
        index: Option<ArithId>,
        value: ArithId,
    },
    Ternary {
        cond: ArithId,
        then_expr: ArithId,
        else_expr: ArithId,
    },
    Comma {
        lhs: ArithId,
        rhs: ArithId,
    },
    PreInc {
        var: Symbol,
        index: Option<ArithId>,
    },
    PreDec {
        var: Symbol,
        index: Option<ArithId>,
    },
    PostInc {
        var: Symbol,
        index: Option<ArithId>,
    },
    PostDec {
        var: Symbol,
        index: Option<ArithId>,
    },
    /// Zsh math function call (`atan(1.0)`, `atan(3, 2)`, `rand48()`).
    Call {
        name: Symbol,
        args: SmallVec<[ArithId; 2]>,
        raw_args: Option<SmallBytes>,
    },
    /// Zsh `#var` character codepoint of the first character of `$var`.
    CharCode(Symbol),
    /// Zsh `##<char>` non-ASCII literal resolved at runtime per `MULTIBYTE` and active locale.
    CharLiteral {
        raw: SmallBytes,
        next_byte: Option<u8>,
    },
    /// Leading-zero integer literal (`077`, `09`) resolved dynamically per `OCTAL_ZEROES`.
    LeadingZeroInt(SmallBytes),
    /// The value of a whole Zsh expression that contains `[#base_group]`.
    Format {
        output: ArithOutput,
        expr: ArithId,
    },
    /// Deferred runtime math syntax error (Zsh returns status 1 at evaluation time).
    Error(SmallBytes),
    /// Raw arithmetic expression requiring word expansion before runtime math parsing.
    Dynamic(WordId),
}

/// Unary arithmetic operator.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ArithUnaryOp {
    Plus,
    Neg,
    BitNot,
    LogNot,
}

/// Binary arithmetic operator.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ArithBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Shl,
    Shr,
    BitAnd,
    BitXor,
    BitOr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LogAnd,
    LogOr,
    /// `^^`, which Zsh has.
    LogXor,
}

/// Arithmetic assignment operator.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ArithAssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    RemAssign,
    ShlAssign,
    ShrAssign,
    BitAndAssign,
    BitXorAssign,
    BitOrAssign,
    /// `**=`, which only Zsh has, like the ones below.
    PowAssign,
    LogAndAssign,
    LogOrAssign,
    LogXorAssign,
}

impl ArithAssignOp {
    /// Returns the operator that a compound assignment applies before it assigns.
    #[must_use]
    pub const fn binary(self) -> Option<ArithBinOp> {
        Some(match self {
            Self::Assign => return None,
            Self::AddAssign => ArithBinOp::Add,
            Self::SubAssign => ArithBinOp::Sub,
            Self::MulAssign => ArithBinOp::Mul,
            Self::DivAssign => ArithBinOp::Div,
            Self::RemAssign => ArithBinOp::Rem,
            Self::ShlAssign => ArithBinOp::Shl,
            Self::ShrAssign => ArithBinOp::Shr,
            Self::BitAndAssign => ArithBinOp::BitAnd,
            Self::BitXorAssign => ArithBinOp::BitXor,
            Self::BitOrAssign => ArithBinOp::BitOr,
            Self::PowAssign => ArithBinOp::Pow,
            Self::LogAndAssign => ArithBinOp::LogAnd,
            Self::LogOrAssign => ArithBinOp::LogOr,
            Self::LogXorAssign => ArithBinOp::LogXor,
        })
    }
}

/// Conditional expression inside `[[ ... ]]`.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum CondExpr {
    WordNonEmpty(WordId),
    Unary {
        op: SmallBytes,
        arg: WordId,
    },
    Binary {
        op: SmallBytes,
        lhs: WordId,
        rhs: WordId,
    },
    Not(CondId),
    And(CondId, CondId),
    Or(CondId, CondId),
}
