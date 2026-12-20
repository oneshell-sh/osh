//! Typed Zsh parameter-expansion flags (`${(...)name}`).
//!
//! Zsh treats the letters between the parentheses as a set: the order in which they are written
//! only matters for `(p)` and `(~)`, which change how later string arguments are read. Everything
//! else is applied in one fixed order, so the parser resolves the text into this struct and no
//! later stage looks at flag letters again.

use osh_core::{SmallBytes, Symbol};

use crate::ids::ArithId;

/// The flags of one `${(...)name}` expansion.
#[derive(
    Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is one independent on/off flag letter"
)]
pub struct ZshFlags {
    /// `(@)`: keep array elements separate inside double quotes.
    pub keep_array: bool,
    /// `(A)`: assignment operators create an array.
    pub assign_array: bool,
    /// `(k)`: associative array keys.
    pub keys: bool,
    /// `(v)`: associative array values.
    pub values: bool,
    /// `(t)`: describe the parameter's type.
    pub type_name: bool,
    /// `(X)`: report errors that are otherwise ignored.
    pub strict: bool,
    /// `(*)`: extended globbing for the operator's pattern.
    pub extended_glob: bool,
    /// `(S)`: match substrings.
    pub substring: bool,
    /// `(I:expr:)`: use the n-th match.
    pub match_index: Option<ArithId>,
    /// `(M)`, `(R)`, `(B)`, `(E)`, `(N)`: what a pattern operator returns.
    pub report: MatchReport,
    /// `(c)`, `(w)`, `(W)`: what `${#name}` counts.
    pub length_unit: Option<LengthUnit>,
    /// `(#)`: evaluate numbers as character codes.
    pub char_codes: bool,
    /// `(j:sep:)`, `(F)`.
    pub join: Option<FlagText>,
    /// `(s:sep:)`, `(f)`, `(0)`.
    pub split: Option<FlagText>,
    /// `(U)`, `(L)`, `(C)`.
    pub case: Option<CaseFlag>,
    /// `(g:opts:)`.
    pub escapes: Option<EscapeFlag>,
    /// `(%)`, `(%%)`.
    pub prompt: Option<PromptFlag>,
    /// `(q)` and its variants, `(b)`, `(Q)`.
    pub quote: Option<QuoteFlag>,
    /// `(D)`: abbreviate directory names.
    pub named_dirs: bool,
    /// `(V)`: make special characters visible.
    pub visible: bool,
    /// `(z)`, `(Z:opts:)`.
    pub words: Option<WordSplitFlag>,
    /// `(u)`: keep the first occurrence of each element.
    pub unique: bool,
    /// `(o)`, `(O)`, `(a)`, `(i)`, `(n)`, `(-)`.
    pub sort: Option<SortFlag>,
    /// `(l:width:fill:once:)`.
    pub pad_left: Option<PadFlag>,
    /// `(r:width:fill:once:)`.
    pub pad_right: Option<PadFlag>,
    /// `(m)`: measure padding by display width.
    pub display_width: bool,
    /// `(e)`: expand the result again.
    pub eval: bool,
}

/// No flags at all; what [`crate::ParamExpand::flags`] returns for a plain expansion.
pub(crate) static NO_FLAGS: ZshFlags = ZshFlags {
    keep_array: false,
    assign_array: false,
    keys: false,
    values: false,
    type_name: false,
    strict: false,
    extended_glob: false,
    substring: false,
    match_index: None,
    report: MatchReport {
        matched: false,
        rest: false,
        begin: false,
        end: false,
        length: false,
    },
    length_unit: None,
    char_codes: false,
    join: None,
    split: None,
    case: None,
    escapes: None,
    prompt: None,
    quote: None,
    named_dirs: false,
    visible: false,
    words: None,
    unique: false,
    sort: None,
    pad_left: None,
    pad_right: None,
    display_width: false,
    eval: false,
};

impl ZshFlags {
    /// Splits the flags of `${(...)#name op}` into those that select and edit the value that is
    /// counted and those that apply to the count.
    #[must_use]
    pub fn split_for_length(self) -> (Self, Self) {
        let inner = Self {
            keep_array: self.keep_array,
            assign_array: self.assign_array,
            keys: self.keys,
            values: self.values,
            type_name: self.type_name,
            strict: self.strict,
            extended_glob: self.extended_glob,
            substring: self.substring,
            match_index: self.match_index,
            report: self.report,
            ..Self::default()
        };
        let outer = Self {
            keep_array: false,
            assign_array: false,
            keys: false,
            values: false,
            type_name: false,
            extended_glob: false,
            substring: false,
            match_index: None,
            report: MatchReport::default(),
            ..self
        };
        (inner, outer)
    }

    /// Expressions evaluated by the flags themselves.
    pub fn ariths(&self) -> impl Iterator<Item = ArithId> {
        [
            self.match_index,
            self.pad_left.as_ref().map(|p| p.width),
            self.pad_right.as_ref().map(|p| p.width),
        ]
        .into_iter()
        .flatten()
    }

    /// String arguments that may name a parameter.
    pub fn texts_mut(&mut self) -> impl Iterator<Item = &mut FlagText> {
        let pads = [&mut self.pad_left, &mut self.pad_right]
            .into_iter()
            .flatten()
            .flat_map(|p| [&mut p.fill, &mut p.once]);
        [&mut self.join, &mut self.split]
            .into_iter()
            .chain(pads)
            .flatten()
    }

    /// Returns `true` if the result is split into several elements.
    #[must_use]
    pub const fn splits(&self) -> bool {
        self.split.is_some() || self.words.is_some()
    }

    /// Returns `true` if applying the flags only reads the value and other parameters.
    #[must_use]
    pub const fn is_pure(&self) -> bool {
        !self.eval
            && self.prompt.is_none()
            && self.match_index.is_none()
            && self.pad_left.is_none()
            && self.pad_right.is_none()
            && !self.named_dirs
    }
}

/// What a pattern operator returns instead of the remaining text.
#[derive(
    Copy, Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is one independent on/off flag letter"
)]
pub struct MatchReport {
    /// `(M)`: the matched text.
    pub matched: bool,
    /// `(R)`: the text left over.
    pub rest: bool,
    /// `(B)`: index where the match begins.
    pub begin: bool,
    /// `(E)`: index just past the match.
    pub end: bool,
    /// `(N)`: length of the match.
    pub length: bool,
}

/// A separator or padding string given to a flag.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct FlagText {
    pub source: FlagTextSource,
    /// Follows `(~)`: the string is active as a pattern in the result.
    pub pattern: bool,
}

impl FlagText {
    /// A fixed string, as used by `(f)`, `(F)` and `(0)`.
    #[must_use]
    pub fn literal(bytes: impl Into<SmallBytes>) -> Self {
        Self {
            source: FlagTextSource::Literal(bytes.into()),
            pattern: false,
        }
    }
}

/// Where the text of a flag argument comes from.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum FlagTextSource {
    Literal(SmallBytes),
    /// After `(p)`: `print`-style escapes are decoded.
    Escaped(SmallBytes),
    /// After `(p)`: the whole argument is `$name`.
    Param(Symbol),
}

/// `(l)` / `(r)` padding.
#[derive(Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct PadFlag {
    pub width: ArithId,
    /// Repeated to fill the field; a space when absent.
    pub fill: Option<FlagText>,
    /// Inserted once next to the value.
    pub once: Option<FlagText>,
}

/// What `${#name}` counts instead of characters or elements.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum LengthUnit {
    /// `(c)`: characters of the joined array.
    Chars,
    /// `(w)`: words.
    Words,
    /// `(W)`: words, counting empty ones.
    AllWords,
}

/// Case conversion.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum CaseFlag {
    Upper,
    Lower,
    Capitalize,
}

/// Options of `(g:opts:)`.
#[derive(
    Copy, Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct EscapeFlag {
    /// `c`: `^X` notation.
    pub control: bool,
    /// `e`: `\M-x` and `\C-x` notation.
    pub emacs: bool,
    /// `o`: octal escapes without a leading zero.
    pub octal: bool,
}

/// `(%)` prompt expansion.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum PromptFlag {
    /// `(%)`: `%` escapes only.
    Percent,
    /// `(%%)`: full prompt expansion, following the prompt options.
    Full,
}

/// How the result is quoted.
#[derive(Copy, Clone, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub enum QuoteFlag {
    /// `(q)`.
    Backslash,
    /// `(qq)`.
    Single,
    /// `(qqq)`.
    Double,
    /// `(qqqq)`.
    AnsiC,
    /// `(q-)`: single quotes only where needed.
    Minimal,
    /// `(q+)`: like `(q-)`, with `$'...'` for unprintable characters.
    Extended,
    /// `(b)`: pattern characters only.
    Pattern,
    /// `(Q)`: remove one level of quotes.
    Remove,
}

/// Options for splitting into shell words.
#[derive(
    Copy, Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct WordSplitFlag {
    pub comments: CommentWords,
    /// `n`: treat newlines as ordinary whitespace.
    pub newlines_as_space: bool,
}

/// What shell-word splitting does with comments.
#[derive(
    Copy, Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub enum CommentWords {
    /// Not recognized.
    #[default]
    Ignore,
    /// `c`: one field per comment.
    Keep,
    /// `C`: removed.
    Strip,
}

/// Sort order.
#[derive(
    Copy, Clone, Default, Eq, PartialEq, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is one independent on/off flag letter"
)]
pub struct SortFlag {
    /// `(O)`.
    pub descending: bool,
    /// `(a)`: array index order, i.e. no sorting at all or a plain reversal.
    pub by_index: bool,
    /// `(i)`.
    pub ignore_case: bool,
    /// `(n)`.
    pub numeric: bool,
    /// `(-)`: like `(n)` with a leading minus sign understood.
    pub signed: bool,
}
