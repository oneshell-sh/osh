#![forbid(unsafe_code)]

//! Layer 1 arena-backed Shell High-Level IR (`osh-hir`).
//!
//! Represents parsed shell programs across dialects (`Zsh`, `Posix`, `Bash`)
//! using branded `u32` arena handles and zero private-use sentinel bytes.
//!
//! # Examples
//!
//! ```
//! use osh_core::{DialectId, Interner, SourceId, Span};
//! use osh_hir::{HirUnit, SimpleCmd, Stmt, WordExpr, format_hir, verify_hir};
//! use smallvec::smallvec;
//!
//! let interner = Interner::new();
//! let span = Span::new(SourceId(0), 0, 4);
//! let mut unit = HirUnit::new(DialectId::Zsh);
//! let word = unit.alloc_word(WordExpr::literal("echo", false), span);
//! let root = unit.alloc_stmt(
//!     Stmt::Simple(SimpleCmd {
//!         assigns: vec![],
//!         args: smallvec![word],
//!         redirs: smallvec![],
//!     }),
//!     span,
//! );
//! unit.set_root(root);
//!
//! assert_eq!(verify_hir(&unit), Ok(()));
//! assert_eq!(
//!     format_hir(&unit, &interner),
//!     "(hir Zsh (simple (args (word (lit \"echo\")))))"
//! );
//! ```

pub mod bash_text;
pub mod codec;
pub mod ids;
pub mod lazy;
mod param_flags;
pub mod print;
mod runtime_parse;
pub mod simple;
mod source_text;
pub mod stmt;
mod syntax_text;
pub mod test_expr;
pub mod verify;
pub mod word;
pub mod zsh_text;

pub use codec::{
    CodecError, SymbolRemapper, finalize_decoded_hir_unit, finalize_decoded_hir_unit_with_source,
    pack_syntax_options, remap_hir_unit_for_archive, unpack_syntax_options,
};
pub use ids::{ArithId, CondId, RedirId, StmtId, WordId};
pub use lazy::{
    AlignedBytes, ArchivedLazyHirBody, LazyArchiveContext, LazyHirArchive, LazyHirBody, LazySource,
    encode_hir_unit_aligned, encode_lazy_hir_body_aligned,
};
pub use param_flags::{
    CaseFlag, CommentWords, EscapeFlag, FlagText, FlagTextSource, LengthUnit, MatchReport, PadFlag,
    PromptFlag, QuoteFlag, SortFlag, WordSplitFlag, ZshFlags,
};
pub use print::format_hir;
pub use runtime_parse::{RuntimeParser, VarRef};
pub use simple::{CommandHead, SimpleForm, is_glob_meta_byte, is_zsh_decl_builtin, literal_text};
pub use stmt::{
    ArithNumberFormat, ArithOutput, ArithText, ArrayInitItem, AssignRhs, AssignScope, AssignTarget,
    Assignment, BlockScopeKind, CaseArm, CaseTerminator, DeclCmd, DeclOperand, FlowControl,
    FuncDefAttrs, HereDocBody, HirUnit, ListOp, LoopStmt, OpenMode, Redir, RedirFd, RedirKind,
    Reworded, SimpleCmd, Stmt, TimeFormat,
};
pub use test_expr::{TestBinaryOp, TestExpr, TestIntOp, TestParseError, TestToken, parse_test};
pub use verify::{HirVerifyError, HirVerifyScratch, verify_hir, verify_hir_with_scratch};
pub use word::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithUnaryOp, ArrayOp, BashTransform, BraceExpr,
    CaseMode, CmdSubstMode, CondExpr, ExtGlobKind, GlobPart, ParamExpand, ParamOp, ParamTarget,
    ProcSubstDir, ReplaceMode, SpecialParam, Subscript, TildePrefix, TrimSide, WordExpr, WordPart,
    ZshGlobQualifier, ZshModifier,
};
pub use zsh_text::format_zsh_stmt;

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, Fd, Interner, SourceId, Span};
    use smallvec::smallvec;

    use super::*;

    fn test_span() -> Span {
        Span::new(SourceId(0), 0, 1)
    }

    #[test]
    fn valid_hir_construction_verification_and_sexpr_format() {
        let mut interner = Interner::new();
        let sym_s = interner.intern_str("s");
        let span = test_span();

        let mut unit = HirUnit::new(DialectId::Zsh);

        let pat_word = unit.alloc_word(WordExpr::literal("foo_", false), span);
        let trim_param = ParamExpand {
            op: ParamOp::Trim {
                side: TrimSide::Prefix,
                longest: false,
                pattern: pat_word,
            },
            ..ParamExpand::named(sym_s)
        };
        let cmd_name = unit.alloc_word(WordExpr::literal("print", false), span);
        let arg_word = unit.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::Param(Box::new(trim_param))],
                concat_override: None,
            },
            span,
        );
        let out_path = unit.alloc_word(WordExpr::literal("/tmp/out.txt", true), span);
        let redir = unit.alloc_redir(
            Redir {
                fd: RedirFd::Explicit(Fd::STDOUT),
                kind: RedirKind::File {
                    mode: OpenMode::Write,
                    target: out_path,
                },
            },
            span,
        );

        let simple = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![cmd_name, arg_word],
                redirs: smallvec![redir],
            }),
            span,
        );
        let lhs = unit.alloc_arith(ArithExpr::Var(sym_s), span);
        let rhs = unit.alloc_arith(ArithExpr::Int(1), span);
        let cmp = unit.alloc_arith(
            ArithExpr::Binary {
                op: ArithBinOp::Gt,
                lhs,
                rhs,
            },
            span,
        );
        let arith_stmt = unit.alloc_stmt(
            Stmt::ArithCmd {
                expr: cmp,
                redirs: smallvec![],
            },
            span,
        );
        let root = unit.alloc_stmt(
            Stmt::List {
                first: arith_stmt,
                op: ListOp::And,
                second: simple,
            },
            span,
        );
        unit.set_root(root);

        assert_eq!(verify_hir(&unit), Ok(()));
        assert!(unit.stmt(root).is_some());
        assert!(unit.word(pat_word).is_some());
        assert!(unit.redir(redir).is_some());
        assert!(unit.arith(cmp).is_some());

        let formatted = format_hir(&unit, &interner);
        assert_eq!(
            formatted,
            "(hir Zsh (list And (arith-cmd (Gt \"s\" 1)) (simple (args (word (lit \"print\")) (word (param \"s\" :trim(prefix,longest=false) (word (lit \"foo_\"))))) (redirs (redir fd:1 Write (word (qlit \"/tmp/out.txt\")))))))"
        );
    }

    #[test]
    fn verify_rejects_out_of_bounds_stmt_word_redir_arith_cond_and_root() {
        let span = test_span();

        // Empty unit has invalid root StmtId(0).
        let empty = HirUnit::new(DialectId::Zsh);
        assert_eq!(
            verify_hir(&empty),
            Err(HirVerifyError::InvalidRoot {
                root: StmtId(0),
                stmt_count: 0,
            })
        );

        // Out-of-bounds StmtId in List.
        let mut bad_stmt = HirUnit::new(DialectId::Zsh);
        let root = bad_stmt.alloc_stmt(
            Stmt::List {
                first: StmtId(99),
                op: ListOp::Seq,
                second: StmtId(0),
            },
            span,
        );
        bad_stmt.set_root(root);
        assert_eq!(
            verify_hir(&bad_stmt),
            Err(HirVerifyError::InvalidStmtId {
                id: StmtId(99),
                stmt_count: 1,
            })
        );

        // Out-of-bounds WordId in SimpleCmd.
        let mut bad_word = HirUnit::new(DialectId::Posix);
        let root = bad_word.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![WordId(7)],
                redirs: smallvec![],
            }),
            span,
        );
        bad_word.set_root(root);
        assert_eq!(
            verify_hir(&bad_word),
            Err(HirVerifyError::InvalidWordId {
                id: WordId(7),
                word_count: 0,
            })
        );

        // Out-of-bounds RedirId in Block.
        let mut bad_redir = HirUnit::new(DialectId::Zsh);
        let inner = bad_redir.alloc_stmt(Stmt::Empty, span);
        let root = bad_redir.alloc_stmt(
            Stmt::Block {
                body: inner,
                scope: BlockScopeKind::Shared,
                redirs: smallvec![RedirId(3)],
            },
            span,
        );
        bad_redir.set_root(root);
        assert_eq!(
            verify_hir(&bad_redir),
            Err(HirVerifyError::InvalidRedirId {
                id: RedirId(3),
                redir_count: 0,
            })
        );

        // Out-of-bounds ArithId in ArithCmd.
        let mut bad_arith = HirUnit::new(DialectId::Zsh);
        let root = bad_arith.alloc_stmt(
            Stmt::ArithCmd {
                expr: ArithId(2),
                redirs: smallvec![],
            },
            span,
        );
        bad_arith.set_root(root);
        assert_eq!(
            verify_hir(&bad_arith),
            Err(HirVerifyError::InvalidArithId {
                id: ArithId(2),
                arith_count: 0,
            })
        );

        // Out-of-bounds CondId in CondCmd.
        let mut bad_cond = HirUnit::new(DialectId::Zsh);
        let root = bad_cond.alloc_stmt(
            Stmt::CondCmd {
                expr: CondId(5),
                redirs: smallvec![],
            },
            span,
        );
        bad_cond.set_root(root);
        assert_eq!(
            verify_hir(&bad_cond),
            Err(HirVerifyError::InvalidCondId {
                id: CondId(5),
                cond_count: 0,
            })
        );
    }

    #[test]
    fn verify_rejects_direct_and_cross_arena_cycles() {
        let span = test_span();

        // Direct self-referential statement cycle.
        let mut self_cycle = HirUnit::new(DialectId::Zsh);
        let s0 = self_cycle.alloc_stmt(
            Stmt::Subshell {
                body: StmtId(0),
                redirs: smallvec![],
            },
            span,
        );
        self_cycle.set_root(s0);
        assert_eq!(
            verify_hir(&self_cycle),
            Err(HirVerifyError::StmtCycle { id: StmtId(0) })
        );

        // Cross-arena cycle: Stmt(0) -> Word(0) -> CmdSubst(Stmt(0)).
        let mut cross_cycle = HirUnit::new(DialectId::Zsh);
        let w0 = cross_cycle.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::CmdSubst {
                    body: StmtId(0),
                    mode: CmdSubstMode::DollarParen,
                }],
                concat_override: None,
            },
            span,
        );
        let s0 = cross_cycle.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![w0],
                redirs: smallvec![],
            }),
            span,
        );
        cross_cycle.set_root(s0);
        assert_eq!(
            verify_hir(&cross_cycle),
            Err(HirVerifyError::StmtCycle { id: StmtId(0) })
        );

        // Printer handles cyclic and out-of-bounds references safely without panicking.
        let interner = Interner::new();
        assert!(format_hir(&cross_cycle, &interner).contains("<cycle-stmt#0>"));
        let empty = HirUnit::new(DialectId::Zsh);
        assert!(format_hir(&empty, &interner).contains("<invalid-stmt#0>"));
    }

    #[test]
    fn verify_rejects_pipeline_stderr_mismatch_and_handles_complex_words() {
        let mut interner = Interner::new();
        let sym_x = interner.intern_str("x");
        let span = test_span();

        let mut bad_pipe = HirUnit::new(DialectId::Zsh);
        let s0 = bad_pipe.alloc_stmt(Stmt::Empty, span);
        let root = bad_pipe.alloc_stmt(
            Stmt::Pipeline {
                stages: smallvec![s0],
                pipe_stderr: smallvec![false, true],
                negated: false,
                timed: None,
            },
            span,
        );
        bad_pipe.set_root(root);
        assert_eq!(
            verify_hir(&bad_pipe),
            Err(HirVerifyError::PipelineStderrMismatch {
                stmt: root,
                stages: 1,
                pipe_stderr: 2,
            })
        );

        // Nested double-quoted word with parameter expansion verifies cleanly.
        let mut unit = HirUnit::new(DialectId::Zsh);
        let inner_param = WordPart::Param(Box::new(ParamExpand::named(sym_x)));
        let dq_word = unit.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::DoubleQuoted(vec![
                    WordPart::Literal {
                        bytes: "val=".into(),
                        quoted: true,
                    },
                    inner_param,
                ])],
                concat_override: None,
            },
            span,
        );
        let root = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![dq_word],
                redirs: smallvec![],
            }),
            span,
        );
        unit.set_root(root);
        assert_eq!(verify_hir(&unit), Ok(()));
        assert_eq!(
            format_hir(&unit, &interner),
            "(hir Zsh (simple (args (word (dquote (qlit \"val=\") (param \"x\"))))))"
        );
    }

    #[test]
    fn hir_node_size_guards() {
        let word_sz = std::mem::size_of::<WordExpr>();
        let stmt_sz = std::mem::size_of::<Stmt>();
        let part_sz = std::mem::size_of::<WordPart>();
        // `SmallBytes` is 24 B -> `WordPart` is 40 B -> `SmallVec<[WordPart; 1]>` + `Option<ConcatMode>` is 64 B.
        assert!(
            part_sz <= 40,
            "WordPart={part_sz}, WordExpr={word_sz}, Stmt={stmt_sz}"
        );
        assert!(
            word_sz <= 64,
            "WordExpr={word_sz}, WordPart={part_sz}, Stmt={stmt_sz}"
        );
        assert!(
            stmt_sz <= 80,
            "WordExpr={word_sz}, WordPart={part_sz}, Stmt={stmt_sz}"
        );
    }
}
