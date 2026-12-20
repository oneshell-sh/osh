//! What the text of words, redirections and expressions looks like in every dialect.
//!
//! [`crate::zsh_text`] and [`crate::bash_text`] add how each shell lays out commands.

use osh_core::{Fd, Interner, Span, Symbol};

use crate::ids::{ArithId, CondId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignTarget, Assignment, HirUnit, OpenMode, Redir, RedirFd,
    RedirKind,
};
use crate::word::{ArithExpr, CmdSubstMode, CondExpr, ParamTarget, SpecialParam, WordPart};

/// The text so far, and what it is made from.
pub(crate) struct TextBuffer<'a> {
    pub(crate) unit: &'a HirUnit,
    pub(crate) interner: &'a Interner,
    pub(crate) out: Vec<u8>,
}

impl<'a> TextBuffer<'a> {
    pub(crate) fn new(unit: &'a HirUnit, interner: &'a Interner) -> Self {
        Self {
            unit,
            interner,
            out: Vec::with_capacity(64),
        }
    }

    pub(crate) fn put(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    pub(crate) fn sym(&mut self, symbol: Symbol) {
        if let Some(name) = self.interner.try_resolve(symbol) {
            self.put(name);
        }
    }
}

/// Writes the parts of a command that do not depend on its layout.
pub(crate) trait SyntaxText<'a> {
    /// Whether Zsh prints it.
    const ZSH: bool;

    fn buf(&mut self) -> &mut TextBuffer<'a>;

    /// Writes the command of a substitution whose text is not known.
    fn nested_stmt(&mut self, id: StmtId);

    fn put(&mut self, bytes: &[u8]) {
        self.buf().put(bytes);
    }

    fn wrapped(&mut self, open: &[u8], close: &[u8], body: impl FnOnce(&mut Self))
    where
        Self: Sized,
    {
        self.put(open);
        body(self);
        self.put(close);
    }

    fn word(&mut self, id: WordId)
    where
        Self: Sized,
    {
        let unit = self.buf().unit;
        let text = unit.written_text(id);
        if !text.is_empty() {
            self.written_word(id, text);
        } else if let Some((expr, _)) = unit.word(id) {
            self.word_parts(&expr.parts);
        }
    }

    /// Writes a word that was written as `text`.
    fn written_word(&mut self, _id: WordId, text: &[u8]) {
        self.put(text);
    }

    fn words(&mut self, words: &[WordId], separator: &[u8])
    where
        Self: Sized,
    {
        for (i, &word) in words.iter().enumerate() {
            if i > 0 {
                self.put(separator);
            }
            self.word(word);
        }
    }

    /// Writes a word that was made and not read, so it has no text of its own.
    fn word_parts(&mut self, parts: &[WordPart])
    where
        Self: Sized,
    {
        for part in parts {
            match part {
                WordPart::Literal { bytes, .. } => self.put(bytes.as_bytes()),
                WordPart::DoubleQuoted(inner) => {
                    self.wrapped(b"\"", b"\"", |s| s.word_parts(inner));
                }
                WordPart::Param(param) => self.wrapped(b"${", b"}", |s| match &param.target {
                    ParamTarget::Named(name) => s.buf().sym(*name),
                    ParamTarget::Positional(n) => s.put(n.to_string().as_bytes()),
                    ParamTarget::Special(special) => s.put(&[special_param_byte(*special)]),
                    ParamTarget::Nested(_) | ParamTarget::Indirect(_) => {}
                }),
                WordPart::CmdSubst { body, mode } => {
                    let (open, close): (&[u8], &[u8]) = match mode {
                        CmdSubstMode::DollarParen => (b"$(", b")"),
                        CmdSubstMode::Backtick => (b"`", b"`"),
                        CmdSubstMode::NoFork => (b"${ ", b"; }"),
                        CmdSubstMode::FunsubReply => (b"${| ", b"; }"),
                    };
                    self.wrapped(open, close, |s| s.nested_stmt(*body));
                }
                WordPart::Arith(id) => self.wrapped(b"$((", b"))", |s| s.arith(*id)),
                _ => {}
            }
        }
    }

    fn assignment(&mut self, assignment: &Assignment)
    where
        Self: Sized,
    {
        match &assignment.target {
            AssignTarget::Var(name) => self.buf().sym(*name),
            AssignTarget::Subscript { var, index } => {
                self.buf().sym(*var);
                self.wrapped(b"[", b"]", |s| s.word(*index));
            }
        }
        self.put(if assignment.append { b"+=" } else { b"=" });
        match &assignment.rhs {
            AssignRhs::Scalar(word) => self.word(*word),
            AssignRhs::Array(items) => self.wrapped(b"(", b")", |s| {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        s.put(b" ");
                    }
                    match item {
                        ArrayInitItem::Value(word) => s.word(*word),
                        ArrayInitItem::Keyed { key, value, append } => {
                            let close: &[u8] = if *append { b"]+=" } else { b"]=" };
                            s.wrapped(b"[", close, |s| s.word(*key));
                            s.word(*value);
                        }
                    }
                }
            }),
        }
    }

    /// Writes the file descriptor before a redirection operator, unless it is `default`.
    fn redir_fd(&mut self, fd: RedirFd, default: i32)
    where
        Self: Sized,
    {
        match fd {
            RedirFd::Explicit(fd) if fd.as_raw() != default => {
                self.put(fd.as_raw().to_string().as_bytes());
            }
            RedirFd::VarAlloc(name) => self.wrapped(b"{", b"}", |s| s.buf().sym(name)),
            RedirFd::Default | RedirFd::Explicit(_) => {}
        }
    }

    /// Writes a redirection that is not a here-document.
    fn plain_redir(&mut self, (redir, span): &(Redir, Span))
    where
        Self: Sized,
    {
        let source = self.buf().unit.source_slice(*span).unwrap_or_default();
        let operator = source.iter().position(|b| matches!(b, b'<' | b'>'));
        let source = &source[operator.unwrap_or_default()..];
        let is_input = match source.first() {
            Some(b) => *b == b'<',
            None => redir.fd == RedirFd::Explicit(Fd::STDIN),
        };
        match &redir.kind {
            RedirKind::HereDoc { .. } => {}
            RedirKind::File { mode, target } => {
                let (operator, default): (&[u8], i32) = match mode {
                    OpenMode::Read => (b"< ", 0),
                    OpenMode::Write => (b"> ", 1),
                    OpenMode::WriteClobber => (b">| ", 1),
                    OpenMode::Append => (b">> ", 1),
                    OpenMode::AppendClobber => (b">>| ", 1),
                    OpenMode::ReadWrite => (b"<> ", 0),
                };
                self.redir_fd(redir.fd, if Self::ZSH { -1 } else { default });
                self.put(operator);
                self.word(*target);
            }
            RedirKind::Dup { target, move_fd } => {
                let text = self.buf().unit.written_text(*target);
                // Bash always says which descriptor a number replaces.
                let is_number = text.iter().all(u8::is_ascii_digit);
                let default = if Self::ZSH || !(is_number || *move_fd) {
                    i32::from(!is_input)
                } else {
                    -1
                };
                self.redir_fd(redir.fd, default);
                self.put(if is_input { b"<&" } else { b">&" });
                self.word(*target);
                if *move_fd {
                    self.put(b"-");
                }
            }
            RedirKind::Close if Self::ZSH => {
                self.redir_fd(redir.fd, i32::from(!is_input));
                self.put(if is_input { b"<&-" } else { b">&-" });
            }
            RedirKind::Close => {
                let fd = match redir.fd {
                    RedirFd::Default => RedirFd::Explicit(Fd::STDOUT),
                    fd => fd,
                };
                self.redir_fd(fd, -1);
                self.put(b">&-");
            }
            RedirKind::BothOut {
                append: false,
                clobber: false,
                target,
            } if Self::ZSH && source.starts_with(b">&") => {
                self.put(b">&");
                self.word(*target);
            }
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                self.put(if *append { b"&>>" } else { b"&>" });
                self.put(if *clobber { b"| " } else { b" " });
                self.word(*target);
            }
            RedirKind::HereString(word) => {
                self.redir_fd(redir.fd, if Self::ZSH { -1 } else { 0 });
                self.put(b"<<< ");
                self.word(*word);
            }
        }
    }

    fn single_quoted(&mut self, text: &[u8])
    where
        Self: Sized,
    {
        self.wrapped(b"'", b"'", |s| {
            for (i, part) in text.split(|&b| b == b'\'').enumerate() {
                s.put(if i > 0 { b"'\\''" } else { b"" });
                s.put(part);
            }
        });
    }

    fn cond(&mut self, id: CondId)
    where
        Self: Sized,
    {
        let unit = self.buf().unit;
        let Some((expr, _)) = unit.cond(id) else {
            return;
        };
        match expr {
            CondExpr::Not(inner) => {
                self.put(b"! ");
                self.cond_operand(expr, *inner);
            }
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                let operator = if matches!(expr, CondExpr::And(..)) {
                    b" && "
                } else {
                    b" || "
                };
                self.cond_operand(expr, *lhs);
                self.put(operator);
                self.cond_operand(expr, *rhs);
            }
            CondExpr::Unary { op, arg } => {
                self.wrapped(op.as_bytes(), b" ", |_| ());
                self.word(*arg);
            }
            CondExpr::Binary { op, lhs, rhs } => {
                self.word(*lhs);
                self.wrapped(b" ", b" ", |s| s.put(op.as_bytes()));
                self.word(*rhs);
            }
            CondExpr::WordNonEmpty(word) => {
                self.put(b"-n ");
                self.word(*word);
            }
        }
    }

    /// Writes a part of `outer`, in parentheses if it needs them.
    fn cond_operand(&mut self, outer: &CondExpr, id: CondId)
    where
        Self: Sized,
    {
        let inner = self.buf().unit.cond(id).map(|(inner, _)| inner);
        let is_group = match (outer, inner) {
            (CondExpr::Not(_), Some(CondExpr::And(..) | CondExpr::Or(..)))
            | (CondExpr::And(..), Some(CondExpr::Or(..))) => true,
            // Zsh also groups what would group by itself.
            (CondExpr::Or(..), Some(CondExpr::And(..))) => Self::ZSH,
            _ => false,
        };
        if is_group {
            self.wrapped(b"( ", b" )", |s| s.cond(id));
        } else {
            self.cond(id);
        }
    }

    fn arith(&mut self, id: ArithId)
    where
        Self: Sized,
    {
        let unit = self.buf().unit;
        let Some((expr, span)) = unit.arith(id) else {
            return;
        };
        match unit.source_slice(*span) {
            Some(text) if !text.is_empty() && !text.starts_with(b"((") => {
                self.put(if Self::ZSH {
                    text.trim_ascii()
                } else {
                    text.trim_ascii_start()
                });
            }
            _ => match expr {
                ArithExpr::Int(n) => self.put(n.to_string().as_bytes()),
                ArithExpr::Var(name) => self.buf().sym(*name),
                ArithExpr::Word(word) | ArithExpr::Dynamic(word) => self.word(*word),
                _ => {}
            },
        }
    }
}

const fn special_param_byte(special: SpecialParam) -> u8 {
    match special {
        SpecialParam::AllAt => b'@',
        SpecialParam::AllStar => b'*',
        SpecialParam::ArgCount => b'#',
        SpecialParam::Status => b'?',
        SpecialParam::Flags => b'-',
        SpecialParam::Pid => b'$',
        SpecialParam::LastBgPid => b'!',
        SpecialParam::Arg0 => b'0',
        SpecialParam::LastArg => b'_',
    }
}
