//! Declarations such as `typeset -a name=(...)`, whose arguments can be array literals.

use osh_core::{SmallBytes, Span};
use osh_hir::{
    AssignScope, AssignTarget, Assignment, ListOp, SimpleCmd, Stmt, StmtId, WordExpr, WordId,
    WordPart,
};
use smallvec::SmallVec;

use super::ZshParser;

/// What the parser knows about a declaration so far.
pub(super) struct Declaration {
    pub(super) scope: AssignScope,
    pub(super) arrays: SmallVec<[Assignment; 2]>,
    /// Whether an argument is neither an option nor an array literal.
    pub(super) has_scalars: bool,
    is_local: bool,
    is_readonly: bool,
    is_tied: bool,
    /// Whether the builtin has to run before the arrays are assigned.
    runs_first: bool,
    options_ended: bool,
}

impl Declaration {
    pub(super) fn of_builtin(name: &[u8]) -> Option<Self> {
        let scope = match name {
            b"local" | b"private" | b"typeset" | b"declare" => AssignScope::Local,
            b"export" => AssignScope::Export,
            b"readonly" => AssignScope::Readonly,
            b"integer" => AssignScope::Integer,
            b"float" => AssignScope::Float,
            _ => return None,
        };
        Some(Self {
            scope,
            arrays: SmallVec::new(),
            has_scalars: false,
            is_local: scope == AssignScope::Local,
            is_readonly: scope == AssignScope::Readonly,
            is_tied: false,
            runs_first: matches!(scope, AssignScope::Export | AssignScope::Readonly),
            options_ended: false,
        })
    }

    /// Returns `true` if `arg` has options, and applies them.
    pub(super) fn is_option(&mut self, arg: &[u8], quoted: bool) -> bool {
        if quoted || self.options_ended || arg.len() < 2 || !matches!(arg[0], b'-' | b'+') {
            return false;
        }
        if arg == b"--" {
            self.options_ended = true;
        } else if arg[0] == b'-' {
            for &letter in &arg[1..] {
                self.apply_option(letter);
            }
        }
        true
    }

    fn apply_option(&mut self, letter: u8) {
        self.is_readonly |= letter == b'r';
        self.is_tied |= letter == b'T';
        self.runs_first |= b"rUluxHgTPLRZ".contains(&letter) || (self.is_local && letter == b'A');
        match letter {
            b'A' => self.scope = AssignScope::Assoc,
            b'g' if self.scope != AssignScope::Assoc => self.scope = AssignScope::Global,
            _ => {}
        }
    }
}

impl ZshParser<'_, '_, '_, '_> {
    /// Allocates the statements for a declaration with array literals.
    pub(super) fn finish_declaration(
        &mut self,
        declaration: Declaration,
        mut command: SimpleCmd,
        span: Span,
    ) -> StmtId {
        let mut arrays = SimpleCmd {
            assigns: declaration.arrays.into_vec(),
            ..SimpleCmd::default()
        };
        if declaration.runs_first {
            for array in &mut arrays.assigns {
                if let AssignTarget::Var(name) = array.target
                    && let Some(name) = self.interner.try_resolve(name)
                {
                    let name = WordExpr::literal(name.to_vec(), true);
                    command.args.push(self.unit.alloc_word(name, span));
                }
                array.scope = AssignScope::Default;
            }
        } else if !declaration.has_scalars && command.assigns.is_empty() {
            arrays.redirs = command.redirs;
            return self.unit.alloc_stmt(Stmt::Simple(arrays), span);
        }
        for assignment in &mut command.assigns {
            assignment.scope = AssignScope::EnvPrefix;
        }
        if !declaration.runs_first {
            return self.alloc_sequence([arrays, command], ListOp::Seq, span);
        }
        if declaration.is_readonly && !declaration.is_tied {
            // The arrays become read-only after they have their values.
            let writable = SimpleCmd {
                assigns: command.assigns.clone(),
                args: self.without_readonly(&command.args, span),
                redirs: SmallVec::new(),
            };
            return self.alloc_sequence([writable, arrays, command], ListOp::And, span);
        }
        arrays.redirs = std::mem::take(&mut command.redirs);
        self.alloc_sequence([command, arrays], ListOp::And, span)
    }

    fn alloc_sequence<const N: usize>(
        &mut self,
        commands: [SimpleCmd; N],
        op: ListOp,
        span: Span,
    ) -> StmtId {
        let stmts = commands.map(|command| self.unit.alloc_stmt(Stmt::Simple(command), span));
        let mut rest = stmts.into_iter();
        let first = rest.next().unwrap_or(stmts[N - 1]);
        rest.fold(first, |first, second| {
            self.unit.alloc_stmt(Stmt::List { first, op, second }, span)
        })
    }

    /// Returns the arguments of a declaration without what makes its parameters read-only.
    fn without_readonly(&mut self, args: &[WordId], span: Span) -> SmallVec<[WordId; 4]> {
        let mut kept = SmallVec::with_capacity(args.len());
        for (i, &arg) in args.iter().enumerate() {
            let word = match self.unit.word(arg).map(|(word, _)| word.parts.as_slice()) {
                Some([WordPart::Literal { bytes, .. }])
                    if i == 0 && bytes.as_bytes() == b"readonly" =>
                {
                    WordExpr::literal(b"typeset".to_vec(), true)
                }
                Some(
                    [
                        WordPart::Literal {
                            bytes,
                            quoted: false,
                        },
                    ],
                ) if i > 0 && is_readonly_option(bytes) => {
                    let options = bytes.as_bytes().iter().copied();
                    let options: Vec<u8> = options.filter(|&b| b != b'r').collect();
                    if options.len() == 1 {
                        continue;
                    }
                    WordExpr::literal(options, false)
                }
                _ => {
                    kept.push(arg);
                    continue;
                }
            };
            kept.push(self.unit.alloc_word(word, span));
        }
        kept
    }
}

fn is_readonly_option(arg: &SmallBytes) -> bool {
    let arg = arg.as_bytes();
    arg.starts_with(b"-") && arg != b"--" && arg.contains(&b'r')
}
