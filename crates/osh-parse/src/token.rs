//! The tokens of all dialects. A dialect's lexer produces the ones that its syntax has.

use std::borrow::Cow;

use osh_core::{Fd, SmallBytes, Span};

/// A redirection operator.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RedirOp {
    Less,
    Greater,
    DGreater,
    Clobber,
    AppendClobber,
    LessGreat,
    LessAmp,
    GreatAmp,
    AmpGreat,
    AmpGreatClobber,
    AmpDGreat,
    AmpDGreatClobber,
    DLess,
    DLessDash,
    TLess,
}

/// The file descriptor that is written before a redirection operator.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum RedirPrefix {
    None,
    Fd(Fd),
    /// The name in `{name}`.
    Var(SmallBytes),
}

/// What a token is.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum TokenKind {
    Word(SmallBytes),
    Newline,
    Semi,
    DoubleSemi,
    SemiAmp,
    SemiPipe,
    DoubleSemiAmp,
    Amp,
    AmpBang,
    AmpPipe,
    AndIf,
    Pipe,
    OrIf,
    PipeAmp,
    LParen,
    RParen,
    /// The expression of `((...))`.
    ArithCmd(SmallBytes),
    Redir {
        prefix: RedirPrefix,
        op: RedirOp,
    },
    Eof,
}

impl TokenKind {
    /// Returns a redirection without a file descriptor.
    #[must_use]
    pub const fn redir(op: RedirOp) -> Self {
        Self::Redir {
            prefix: RedirPrefix::None,
            op,
        }
    }

    /// Returns `true` for an operator that ends a `case` clause.
    #[must_use]
    pub const fn ends_case_clause(&self) -> bool {
        matches!(
            self,
            Self::DoubleSemi | Self::SemiAmp | Self::SemiPipe | Self::DoubleSemiAmp
        )
    }

    /// Returns the text of a control operator.
    #[must_use]
    pub const fn control_operator(&self) -> Option<&'static str> {
        Some(match self {
            Self::Semi => ";",
            Self::DoubleSemi => ";;",
            Self::SemiAmp => ";&",
            Self::SemiPipe => ";|",
            Self::DoubleSemiAmp => ";;&",
            Self::Amp => "&",
            Self::AmpBang => "&!",
            Self::AmpPipe => "&|",
            Self::AndIf => "&&",
            Self::Pipe => "|",
            Self::OrIf => "||",
            Self::PipeAmp => "|&",
            _ => return None,
        })
    }
}

/// A token and where it is in the source.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    /// Whether a word has a quote or an escape.
    pub quoted: bool,
    /// Whether an alias that ends with a blank ends here, so the next word can be an alias.
    pub alias_allows_next: bool,
    /// Whether the text comes from an alias.
    pub from_alias: bool,
}

impl Token {
    /// Returns the text of a word without quotes.
    #[must_use]
    pub fn unquoted_word(&self) -> Option<&[u8]> {
        match &self.kind {
            TokenKind::Word(word) if !self.quoted => Some(word.as_bytes()),
            _ => None,
        }
    }

    /// Returns `true` if this is the word `keyword` without quotes.
    #[must_use]
    pub fn is_keyword(&self, keyword: &[u8]) -> bool {
        self.unquoted_word() == Some(keyword)
    }

    /// Returns the text that an error message shows for this token.
    #[must_use]
    pub fn display(&self) -> Cow<'_, str> {
        Cow::Borrowed(match &self.kind {
            TokenKind::Word(word) => return String::from_utf8_lossy(word.as_bytes()),
            TokenKind::Redir { prefix, op } => match prefix {
                RedirPrefix::None => op.text(),
                RedirPrefix::Fd(fd) => return Cow::Owned(fd.as_raw().to_string()),
                RedirPrefix::Var(name) => {
                    return Cow::Owned(format!("{{{}}}", String::from_utf8_lossy(name.as_bytes())));
                }
            },
            TokenKind::LParen => "(",
            TokenKind::RParen => ")",
            TokenKind::ArithCmd(_) => "((",
            kind => kind.control_operator().unwrap_or("\\n"),
        })
    }
}

impl RedirOp {
    const fn text(self) -> &'static str {
        match self {
            Self::Less => "<",
            Self::Greater => ">",
            Self::DGreater => ">>",
            Self::Clobber => ">|",
            Self::AppendClobber => ">>|",
            Self::LessGreat => "<>",
            Self::LessAmp => "<&",
            Self::GreatAmp => ">&",
            Self::AmpGreat => "&>",
            Self::AmpGreatClobber => "&>|",
            Self::AmpDGreat => "&>>",
            Self::AmpDGreatClobber => "&>>|",
            Self::DLess => "<<",
            Self::DLessDash => "<<-",
            Self::TLess => "<<<",
        }
    }
}
