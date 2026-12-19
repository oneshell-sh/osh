//! Static structure of simple commands.
//!
//! A simple command is assignments, words, and redirections. Which command it is, and how its
//! operands are structured, is decided here once; every execution tier consumes the result.
//! The classification is syntactic: callers still check at run time that the named builtin is not
//! disabled or shadowed by a function.

use osh_core::{DialectId, SmallBytes};

use crate::ids::WordId;
use crate::stmt::{HirUnit, SimpleCmd};
use crate::test_expr::{TestExpr, TestToken, parse_test};
use crate::word::WordPart;

/// Returns the text of `parts` after quote removal when it contains no expansion.
///
/// Use [`HirUnit::fixed_arg`] for command arguments, where unquoted text may still expand.
#[must_use]
pub fn literal_text(parts: &[WordPart]) -> Option<SmallBytes> {
    match parts {
        [] => return Some(SmallBytes::empty()),
        [WordPart::Literal { bytes, .. }] => return Some(bytes.clone()),
        [WordPart::DoubleQuoted(inner)] => return literal_text(inner),
        _ => {}
    }
    let mut text = Vec::new();
    for part in parts {
        match part {
            WordPart::Literal { bytes, .. } => text.extend_from_slice(bytes.as_bytes()),
            WordPart::DoubleQuoted(inner) => {
                text.extend_from_slice(literal_text(inner)?.as_bytes());
            }
            _ => return None,
        }
    }
    Some(SmallBytes::from(text))
}

/// Returns `true` for bytes that are special in unquoted glob patterns of any dialect.
#[must_use]
pub const fn is_glob_meta_byte(b: u8) -> bool {
    matches!(
        b,
        b'*' | b'?' | b'[' | b']' | b'\\' | b'(' | b')' | b'|' | b'^' | b'~' | b'#' | b'<' | b'>'
    )
}

/// Command name and arguments after an optional `builtin` prefix.
#[derive(Clone, Debug)]
pub struct CommandHead<'a> {
    pub name: SmallBytes,
    pub args: &'a [WordId],
    /// The command was written as `builtin name`, which bypasses functions.
    pub forced_builtin: bool,
}

/// What a [`SimpleCmd`] does, as far as its syntax determines it.
#[derive(Clone, Debug)]
pub enum SimpleForm<'a> {
    /// Assignments or redirections without a command word.
    NoCommand,
    /// `:`, `true`, or `false` without arguments.
    Const {
        builtin: &'static [u8],
        success: bool,
    },
    Break(Option<WordId>),
    Continue(Option<WordId>),
    Return(Option<WordId>),
    /// `local`, `typeset`, or `integer` with no option other than `-i`.
    Declare {
        builtin: &'static [u8],
        integer: bool,
        operands: &'a [WordId],
    },
    Test {
        builtin: &'static [u8],
        expr: TestExpr<WordId>,
    },
    /// Any other command with a fixed name.
    Call {
        name: SmallBytes,
        args: &'a [WordId],
    },
    /// The command name is only known after expansion.
    Dynamic,
}

impl HirUnit {
    /// Returns the text of a word after quote removal when it contains no expansion.
    #[must_use]
    pub fn word_literal(&self, id: WordId) -> Option<SmallBytes> {
        literal_text(&self.word(id)?.0.parts)
    }

    /// Returns the text of a command argument that expansion cannot change.
    #[must_use]
    pub fn fixed_arg(&self, id: WordId) -> Option<SmallBytes> {
        let parts = &self.word(id)?.0.parts;
        let text = literal_text(parts)?;
        // A lone bracket is a word of its own: `[ ... ]`.
        if matches!(text.as_bytes(), b"[" | b"]") {
            return Some(text);
        }
        let expands = parts.iter().enumerate().any(|(i, part)| {
            let WordPart::Literal {
                bytes,
                quoted: false,
            } = part
            else {
                return false;
            };
            let bytes = bytes.as_bytes();
            bytes.iter().any(|&b| is_glob_meta_byte(b) || b == b'{')
                // Zsh replaces `=cmd` with the path of `cmd`.
                || (i == 0
                    && bytes.starts_with(b"=")
                    && text.len() > 1
                    && self.dialect == DialectId::Zsh)
        });
        (!expands).then_some(text)
    }

    /// Returns `true` when argument `id` is exactly `expected`, however it is quoted.
    #[must_use]
    pub fn arg_is(&self, id: WordId, expected: &[u8]) -> bool {
        self.word(id)
            .is_some_and(|(word, _)| match word.parts.as_slice() {
                [WordPart::Literal { bytes, .. }] => bytes.as_bytes() == expected,
                parts => literal_text(parts).is_some_and(|text| text.as_bytes() == expected),
            })
    }

    /// Splits argument words into a fixed command name and its arguments.
    #[must_use]
    pub fn command_head<'a>(&self, words: &'a [WordId]) -> Option<CommandHead<'a>> {
        let (&first, args) = words.split_first()?;
        let name = self.fixed_arg(first)?;
        if name.as_bytes() == b"builtin" {
            let (&first, args) = args.split_first()?;
            return Some(CommandHead {
                name: self.fixed_arg(first)?,
                args,
                forced_builtin: true,
            });
        }
        Some(CommandHead {
            name,
            args,
            forced_builtin: false,
        })
    }

    fn test_token(&self, id: WordId) -> TestToken {
        self.fixed_arg(id)
            .map_or(TestToken::Dynamic, |text| TestToken::of(text.as_bytes()))
    }
}

impl SimpleCmd {
    /// Returns `true` when the command has neither assignments nor redirections.
    #[must_use]
    pub fn is_bare(&self) -> bool {
        self.assigns.is_empty() && self.redirs.is_empty()
    }

    /// Classifies the command. Assignments and redirections are left to the caller.
    #[must_use]
    pub fn form<'a>(&'a self, unit: &HirUnit) -> SimpleForm<'a> {
        let Some((&first, args)) = self.args.split_first() else {
            return SimpleForm::NoCommand;
        };
        let Some(name) = unit.fixed_arg(first) else {
            return SimpleForm::Dynamic;
        };
        builtin_form(unit, name.as_bytes(), args).unwrap_or(SimpleForm::Call { name, args })
    }
}

fn builtin_form<'a>(unit: &HirUnit, name: &[u8], args: &'a [WordId]) -> Option<SimpleForm<'a>> {
    let constant = |builtin, success| {
        args.is_empty()
            .then_some(SimpleForm::Const { builtin, success })
    };
    let optional = || match *args {
        [] => Some(None),
        [word] => Some(Some(word)),
        _ => None,
    };
    match name {
        b":" => constant(b":", true),
        b"true" => constant(b"true", true),
        b"false" => constant(b"false", false),
        b"break" => optional().map(SimpleForm::Break),
        b"continue" => optional().map(SimpleForm::Continue),
        b"return" => optional().map(SimpleForm::Return),
        b"local" => declare_form(unit, b"local", args),
        b"typeset" => declare_form(unit, b"typeset", args),
        b"integer" => declare_form(unit, b"integer", args),
        b"test" => test_form(unit, b"test", args),
        b"[" => {
            let (&last, args) = args.split_last()?;
            unit.arg_is(last, b"]")
                .then(|| test_form(unit, b"[", args))?
        }
        _ => None,
    }
}

fn test_form<'a>(
    unit: &HirUnit,
    builtin: &'static [u8],
    args: &[WordId],
) -> Option<SimpleForm<'a>> {
    let expr = parse_test(args, |word| unit.test_token(word)).ok()?;
    Some(SimpleForm::Test { builtin, expr })
}

fn declare_form<'a>(
    unit: &HirUnit,
    builtin: &'static [u8],
    mut args: &'a [WordId],
) -> Option<SimpleForm<'a>> {
    let mut integer = builtin == b"integer";
    while let Some((&first, rest)) = args.split_first() {
        let Some(text) = unit.word_literal(first) else {
            break;
        };
        match text.as_bytes() {
            b"-i" => integer = true,
            b"--" => {
                args = rest;
                break;
            }
            [b'-' | b'+', ..] => return None,
            _ => break,
        }
        args = rest;
    }
    (!args.is_empty()).then_some(SimpleForm::Declare {
        builtin,
        integer,
        operands: args,
    })
}

/// Returns `true` for the Zsh commands whose arguments may be assignments.
#[must_use]
pub fn is_zsh_decl_builtin(name: &[u8]) -> bool {
    matches!(
        name,
        b"export"
            | b"typeset"
            | b"local"
            | b"declare"
            | b"readonly"
            | b"integer"
            | b"float"
            | b"private"
    )
}

#[cfg(test)]
mod tests {
    use osh_core::{SourceId, Span};
    use smallvec::SmallVec;

    use super::*;
    use crate::word::WordExpr;

    /// Builds a command whose words are unquoted, or double-quoted when they start with `"`.
    fn command(dialect: DialectId, words: &[&str]) -> (HirUnit, SimpleCmd) {
        let mut unit = HirUnit::new(dialect);
        let span = Span::new(SourceId(0), 0, 1);
        let mut args = SmallVec::new();
        for word in words {
            let expr = match word.strip_prefix('"') {
                Some(text) => {
                    let mut expr = WordExpr::new();
                    expr.parts
                        .push(WordPart::DoubleQuoted(vec![WordPart::Literal {
                            bytes: SmallBytes::from(text),
                            quoted: true,
                        }]));
                    expr
                }
                None => WordExpr::literal(*word, false),
            };
            args.push(unit.alloc_word(expr, span));
        }
        let cmd = SimpleCmd {
            assigns: SmallVec::new(),
            args,
            redirs: SmallVec::new(),
        };
        (unit, cmd)
    }

    #[test]
    fn quoting_does_not_change_which_command_it_is() {
        for words in [&["[", "a", "]"][..], &["\"[", "a", "\"]"], &["\"test", "a"]] {
            let (unit, cmd) = command(DialectId::Bash, words);
            assert!(
                matches!(cmd.form(&unit), SimpleForm::Test { .. }),
                "{words:?}"
            );
        }
        let (unit, cmd) = command(DialectId::Bash, &["[", "a"]);
        assert!(matches!(cmd.form(&unit), SimpleForm::Call { .. }));
    }

    #[test]
    fn unquoted_text_that_may_expand_is_not_fixed() {
        for (dialect, word, fixed) in [
            (DialectId::Bash, "a*", false),
            (DialectId::Bash, "\"a*", true),
            (DialectId::Bash, "~/bin", false),
            (DialectId::Bash, "{a,b}", false),
            (DialectId::Bash, "==", true),
            (DialectId::Zsh, "==", false),
            (DialectId::Zsh, "=", true),
            (DialectId::Zsh, "\"==", true),
        ] {
            let (unit, cmd) = command(dialect, &[word]);
            assert_eq!(unit.fixed_arg(cmd.args[0]).is_some(), fixed, "{word}");
        }
    }

    #[test]
    fn declarations_expose_their_operands() {
        let (unit, cmd) = command(DialectId::Zsh, &["typeset", "-i", "n=1", "m"]);
        assert!(matches!(
            cmd.form(&unit),
            SimpleForm::Declare { builtin: b"typeset", integer: true, operands } if operands.len() == 2
        ));
        let (unit, cmd) = command(DialectId::Zsh, &["typeset", "-A", "m"]);
        assert!(matches!(cmd.form(&unit), SimpleForm::Call { .. }));
    }
}
