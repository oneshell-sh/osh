use osh_core::{
    AliasMode, ConcatMode, DialectId, Fd, Interner, SmallBytes, SourceId, Span, SyntaxOptions,
};
use smallvec::smallvec;

use super::*;
use crate::print::format_hir;
use crate::stmt::*;
use crate::verify::verify_hir;
use crate::word::*;

fn sp(s: u32, e: u32) -> Span {
    Span::new(SourceId(3), s, e)
}

#[test]
fn syntax_options_pack_round_trip() {
    let dialects = [
        DialectId::Zsh,
        DialectId::Posix,
        DialectId::Bash,
        DialectId::Fish,
    ];
    let aliases = [
        AliasMode::Disabled,
        AliasMode::CommandPosition,
        AliasMode::GlobalAndSuffix,
    ];
    for &dialect in &dialects {
        for &alias_mode in &aliases {
            let mut opts = SyntaxOptions::for_dialect(dialect, false);
            opts.alias_mode = alias_mode;
            let packed = pack_syntax_options(opts);
            assert_eq!(unpack_syntax_options(packed), Ok(opts));
        }
    }
    let all_true = SyntaxOptions {
        dialect: DialectId::Zsh,
        alias_mode: AliasMode::GlobalAndSuffix,
        extended_glob: true,
        ksh_glob: true,
        rc_quotes: true,
        short_loops: true,
        interactive_comments: true,
        ignore_braces: true,
        process_subst: true,
        sh_glob: true,
        posix_aliases: true,
        posix_strings: true,
        alias_func_def: true,
        ignore_close_braces: true,
        csh_junkie_loops: true,
        csh_junkie_quotes: true,
        short_repeat: true,
        ksh_typeset: true,
    };
    assert_eq!(
        unpack_syntax_options(pack_syntax_options(all_true)),
        Ok(all_true)
    );
    let all_false = SyntaxOptions {
        dialect: DialectId::Fish,
        alias_mode: AliasMode::Disabled,
        extended_glob: false,
        ksh_glob: false,
        rc_quotes: false,
        short_loops: false,
        interactive_comments: false,
        ignore_braces: false,
        process_subst: false,
        sh_glob: false,
        posix_aliases: false,
        posix_strings: false,
        alias_func_def: false,
        ignore_close_braces: false,
        csh_junkie_loops: false,
        csh_junkie_quotes: false,
        short_repeat: false,
        ksh_typeset: false,
    };
    assert_eq!(
        unpack_syntax_options(pack_syntax_options(all_false)),
        Ok(all_false)
    );
    assert_eq!(
        unpack_syntax_options([9, 0, 0, 0]),
        Err(CodecError::InvalidTag)
    );
    assert_eq!(
        unpack_syntax_options([0, 9, 0, 0]),
        Err(CodecError::InvalidTag)
    );
}

fn build_rich_unit(interner: &mut Interner, source: &[u8]) -> HirUnit {
    let sym_x = interner.intern_str("alpha");
    let sym_y = interner.intern_str("beta");
    let sym_fn = interner.intern_str("my_func");
    let sym_fd = interner.intern_str("fd_var");
    let sym_dir = interner.intern_str("proj");

    let mut u = HirUnit::new(DialectId::Zsh);
    u.source_byte_base = 4;
    u.source_line_base = 2;
    u.func_line_base = Some(2);
    u.source = Some(SmallBytes::from_slice(&source[4..source.len()]));

    let w_lit = u.alloc_word(WordExpr::literal("echo", false), sp(4, 8));
    let w_pat = u.alloc_word(WordExpr::literal("*.rs", false), sp(9, 13));
    let w_rep = u.alloc_word(WordExpr::literal("ok", true), sp(14, 16));

    // Arithmetic expressions covering all variants.
    let a_int = u.alloc_arith(ArithExpr::Int(-42), sp(4, 7));
    let a_flt = u.alloc_arith(ArithExpr::Float(3.25), sp(4, 8));
    let a_var = u.alloc_arith(ArithExpr::Var(sym_x), sp(4, 9));
    let a_sub = u.alloc_arith(
        ArithExpr::Subscript {
            var: sym_y,
            index: a_int,
        },
        sp(4, 10),
    );
    let a_w = u.alloc_arith(ArithExpr::Word(w_lit), sp(4, 8));
    let a_un = u.alloc_arith(
        ArithExpr::Unary {
            op: ArithUnaryOp::BitNot,
            expr: a_int,
        },
        sp(4, 8),
    );
    let a_bin = u.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Pow,
            lhs: a_var,
            rhs: a_flt,
        },
        sp(4, 10),
    );
    let a_asgn = u.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_x,
            index: Some(a_int),
            value: a_bin,
        },
        sp(4, 12),
    );
    let a_tern = u.alloc_arith(
        ArithExpr::Ternary {
            cond: a_un,
            then_expr: a_sub,
            else_expr: a_w,
        },
        sp(4, 12),
    );
    let a_comma = u.alloc_arith(
        ArithExpr::Comma {
            lhs: a_asgn,
            rhs: a_tern,
        },
        sp(4, 14),
    );
    let a_pre = u.alloc_arith(
        ArithExpr::PreInc {
            var: sym_x,
            index: None,
        },
        sp(4, 8),
    );
    let a_post = u.alloc_arith(
        ArithExpr::PostDec {
            var: sym_y,
            index: Some(a_int),
        },
        sp(4, 8),
    );
    let a_call = u.alloc_arith(
        ArithExpr::Call {
            name: sym_fn,
            args: smallvec![a_pre, a_post],
            raw_args: Some(SmallBytes::from("a,b")),
        },
        sp(4, 12),
    );
    let a_cc = u.alloc_arith(ArithExpr::CharCode(sym_x), sp(4, 7));
    let a_lz = u.alloc_arith(ArithExpr::LeadingZeroInt(SmallBytes::from("077")), sp(4, 7));
    let a_fmt = u.alloc_arith(
        ArithExpr::Format {
            base: Some(16),
            no_radix: true,
            sep_group: Some(4),
            expr: a_call,
        },
        sp(4, 12),
    );
    let a_err = u.alloc_arith(ArithExpr::Error(SmallBytes::from("bad math")), sp(4, 12));
    let a_dyn = u.alloc_arith(ArithExpr::Dynamic(w_lit), sp(4, 8));
    let a_root = u.alloc_arith(
        ArithExpr::Comma {
            lhs: a_comma,
            rhs: a_fmt,
        },
        sp(4, 16),
    );
    let _ = (a_cc, a_lz, a_err, a_dyn);
    u.arith_c_prec.push((a_root, a_bin));

    // Conditionals covering all variants.
    let c_w = u.alloc_cond(CondExpr::WordNonEmpty(w_lit), sp(4, 8));
    let c_u = u.alloc_cond(
        CondExpr::Unary {
            op: SmallBytes::from("-n"),
            arg: w_pat,
        },
        sp(4, 10),
    );
    let c_b = u.alloc_cond(
        CondExpr::Binary {
            op: SmallBytes::from("=="),
            lhs: w_lit,
            rhs: w_rep,
        },
        sp(4, 12),
    );
    let c_not = u.alloc_cond(CondExpr::Not(c_u), sp(4, 12));
    let c_and = u.alloc_cond(CondExpr::And(c_w, c_b), sp(4, 12));
    let c_or = u.alloc_cond(CondExpr::Or(c_not, c_and), sp(4, 14));

    // Complex word exercising ParamExpand, DoubleQuoted, Tilde, Brace, Glob, Arith.
    let nested_param = ParamExpand {
        target: ParamTarget::Nested(Box::new(ParamExpand {
            target: ParamTarget::Special(SpecialParam::AllAt),
            subscript: Some(Subscript::Fish(smallvec![
                FishIndex::Single(a_int),
                FishIndex::Range {
                    start: Some(a_int),
                    end: None
                },
            ])),
            op: ParamOp::Replace {
                mode: ReplaceMode::All,
                pattern: w_pat,
                replacement: w_rep,
            },
            zsh_flags: smallvec![
                ZshParamFlag::SplitLines,
                ZshParamFlag::SplitOn(SmallBytes::from(":")),
                ZshParamFlag::JoinWith(SmallBytes::from(",")),
                ZshParamFlag::Keys,
                ZshParamFlag::Values,
                ZshParamFlag::SplitWordsZ(SmallBytes::from("cn")),
                ZshParamFlag::Raw(SmallBytes::from("@")),
            ],
            modifiers: smallvec![
                ZshModifier::HeadCount(2),
                ZshModifier::Repeat {
                    max: Some(3),
                    inner: Box::new(ZshModifier::Tail),
                },
                ZshModifier::Substitute {
                    pattern: w_pat,
                    replacement: w_rep,
                    global: true,
                },
            ],
            split_override: Some(true),
            glob_override: Some(false),
            rc_expand_override: Some(true),
            exists_test: false,
        })),
        subscript: Some(Subscript::Slice {
            start: a_int,
            end: Some(a_int),
            raw_key: Some(w_pat),
        }),
        op: ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: true,
            pattern: w_pat,
        },
        zsh_flags: smallvec![
            ZshParamFlag::Upper,
            ZshParamFlag::Unique,
            ZshParamFlag::SortDesc
        ],
        modifiers: smallvec![ZshModifier::Root, ZshModifier::Quote],
        split_override: None,
        glob_override: None,
        rc_expand_override: None,
        exists_test: true,
    };

    let empty_stmt = u.alloc_stmt(Stmt::Empty, sp(4, 5));
    let w_complex = u.alloc_word(
        WordExpr {
            parts: smallvec![
                WordPart::Tilde(TildePrefix::DirStack { offset: -2 }),
                WordPart::Tilde(TildePrefix::NamedDir(sym_dir)),
                WordPart::DoubleQuoted(vec![
                    WordPart::Literal {
                        bytes: SmallBytes::from("hi\0bin"),
                        quoted: true
                    },
                    WordPart::Param(Box::new(nested_param)),
                ]),
                WordPart::Brace(BraceExpr::IntSeq {
                    start: 1,
                    end: 10,
                    step: Some(2),
                    pad_width: 2
                }),
                WordPart::Brace(BraceExpr::CharSeq {
                    start: 'a',
                    end: 'z',
                    step: Some(-1)
                }),
                WordPart::Brace(BraceExpr::Alternation(smallvec![w_lit, w_rep])),
                WordPart::Brace(BraceExpr::Ccl(w_pat)),
                WordPart::CmdSubst {
                    body: empty_stmt,
                    mode: CmdSubstMode::NoFork
                },
                WordPart::Arith(a_root),
                WordPart::ProcSubst {
                    dir: ProcSubstDir::TempFile,
                    body: empty_stmt
                },
                WordPart::Glob(GlobPart::CharClass {
                    negated: true,
                    items: smallvec![
                        CharClassItem::Byte(b'x'),
                        CharClassItem::Range(b'0', b'9'),
                        CharClassItem::Named(SmallBytes::from("alpha")),
                    ],
                }),
                WordPart::Glob(GlobPart::ExtGlob {
                    kind: ExtGlobKind::Not,
                    patterns: smallvec![w_pat]
                }),
                WordPart::Glob(GlobPart::ZshNumericRange {
                    start: Some(1),
                    end: Some(99)
                }),
                WordPart::Glob(GlobPart::ZshExclude {
                    include: w_pat,
                    exclude: w_rep
                }),
                WordPart::Glob(GlobPart::ZshRepeat {
                    pattern: w_pat,
                    one_or_more: true
                }),
                WordPart::Glob(GlobPart::ZshQualifiers(smallvec![
                    ZshGlobQualifier::PlainFile,
                    ZshGlobQualifier::SortBy {
                        key: b'm',
                        reverse: true
                    },
                    ZshGlobQualifier::Slice {
                        start: 1,
                        end: Some(-1)
                    },
                    ZshGlobQualifier::Raw(SmallBytes::from("N")),
                ])),
            ],
            concat_override: Some(ConcatMode::Cartesian {
                empty_annihilates: true,
            }),
        },
        sp(4, 24),
    );

    // Redirections covering all kinds.
    let r_file = u.alloc_redir(
        Redir {
            fd: RedirFd::Explicit(Fd::STDERR),
            kind: RedirKind::File {
                mode: OpenMode::AppendClobber,
                target: w_rep,
            },
        },
        sp(4, 10),
    );
    let r_dup = u.alloc_redir(
        Redir {
            fd: RedirFd::VarAlloc(sym_fd),
            kind: RedirKind::Dup {
                target: w_lit,
                move_fd: true,
            },
        },
        sp(4, 10),
    );
    let r_hd = u.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::HereDoc {
                strip_tabs: true,
                delimiter: SmallBytes::from("EOF"),
                body: HereDocBody::Expanded(w_lit),
            },
        },
        sp(4, 12),
    );
    let r_hs = u.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::HereString(w_complex),
        },
        sp(4, 12),
    );

    // Statements covering all major variants.
    let s_simple = u.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![Assignment {
                scope: AssignScope::Assoc,
                target: AssignTarget::Subscript {
                    var: sym_x,
                    index: w_lit
                },
                append: true,
                rhs: AssignRhs::Array(smallvec![
                    ArrayInitItem::Value(w_lit),
                    ArrayInitItem::Keyed {
                        key: w_pat,
                        value: w_rep,
                        append: false
                    },
                ]),
            },],
            args: smallvec![w_lit, w_complex],
            redirs: smallvec![r_file, r_dup, r_hd, r_hs],
        }),
        sp(4, 24),
    );
    let s_pipe = u.alloc_stmt(
        Stmt::Pipeline {
            stages: smallvec![s_simple, empty_stmt],
            pipe_stderr: smallvec![true],
            negated: true,
            timed: true,
        },
        sp(4, 24),
    );
    let s_sub = u.alloc_stmt(
        Stmt::Subshell {
            body: s_pipe,
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_blk = u.alloc_stmt(
        Stmt::Block {
            body: s_sub,
            scope: BlockScopeKind::Lexical,
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_for = u.alloc_stmt(
        Stmt::Loop(LoopStmt::ForIn {
            var: sym_x,
            items: Some(smallvec![w_lit]),
            body: s_blk,
            redirs: smallvec![],
        }),
        sp(4, 24),
    );
    u.for_extra_vars.push((s_for, smallvec![sym_y]));
    let s_cfor = u.alloc_stmt(
        Stmt::Loop(LoopStmt::CFor {
            init: Some(a_int),
            cond: Some(a_root),
            step: None,
            body: s_for,
            redirs: smallvec![],
        }),
        sp(4, 24),
    );
    let s_case = u.alloc_stmt(
        Stmt::Case {
            scrutinee: w_lit,
            arms: smallvec![CaseArm {
                patterns: smallvec![w_pat],
                body: s_cfor,
                terminator: CaseTerminator::ContinueTest
            }],
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_if = u.alloc_stmt(
        Stmt::If {
            branches: smallvec![(s_case, empty_stmt)],
            else_body: Some(empty_stmt),
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_fn = u.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![w_lit],
            body: s_if,
            attrs: FuncDefAttrs {
                sticky_emulation: Some(DialectId::Posix),
                has_trailing_redirs: true,
                traced: true,
                source_text: Some(SmallBytes::from("{ :; }")),
            },
        },
        sp(4, 24),
    );
    let s_anon = u.alloc_stmt(
        Stmt::AnonFunc {
            body: s_fn,
            args: smallvec![w_rep],
            redirs: smallvec![],
            traced: true,
        },
        sp(4, 24),
    );
    let s_arith = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_root,
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_cond = u.alloc_stmt(
        Stmt::CondCmd {
            expr: c_or,
            redirs: smallvec![],
        },
        sp(4, 24),
    );
    let s_try = u.alloc_stmt(
        Stmt::TryAlways {
            try_body: s_arith,
            always_body: s_cond,
        },
        sp(4, 24),
    );
    let s_coproc = u.alloc_stmt(
        Stmt::Coproc {
            name: Some(sym_fn),
            body: s_try,
        },
        sp(4, 24),
    );
    let s_flow = u.alloc_stmt(Stmt::Flow(FlowControl::Return(Some(w_rep))), sp(4, 24));
    let s_tail = u.alloc_stmt(
        Stmt::List {
            first: s_coproc,
            op: ListOp::And,
            second: s_flow,
        },
        sp(4, 24),
    );
    let root = u.alloc_stmt(
        Stmt::List {
            first: s_anon,
            op: ListOp::Disown,
            second: s_tail,
        },
        sp(4, 24),
    );
    u.set_root(root);
    u
}

#[test]
fn round_trip_exhaustive_hir_and_symbol_remapping() {
    let source = b"    echo hello world\nnext line here!\n";
    let mut interner1 = Interner::new();
    let unit = build_rich_unit(&mut interner1, source);
    assert_eq!(verify_hir(&unit), Ok(()));
    let orig_sexpr = format_hir(&unit, &interner1);

    let mut enc = HirEncoder::new();
    enc.write_hir_unit(&unit);
    let mut encoded = Vec::new();
    enc.write_symbol_table_and_body(&mut encoded, &interner1);

    // Decode into a fresh Interner with different pre-populated symbols so all Symbol IDs shift!
    let mut interner2 = Interner::new();
    interner2.intern_str("noise_0");
    interner2.intern_str("noise_1");
    interner2.intern_str("noise_2");
    let mut dec = HirDecoder::from_symbol_table(&encoded, SourceId(99), &mut interner2).unwrap();
    let out = dec.read_hir_unit(source, 4, source.len() as u32).unwrap();
    assert_eq!(dec.remaining(), 0);
    assert_eq!(
        out.source.as_ref().map(SmallBytes::as_bytes),
        Some(&source[4..])
    );
    assert_eq!(out.func_line_base, Some(2));
    assert_eq!(out.source_byte_base, 4);
    assert_eq!(out.source_line_base, 2);
    assert_eq!(out.arith_c_prec, unit.arith_c_prec);
    assert!(out.stmts.iter().all(|(_, sp)| sp.source == SourceId(99)));
    assert!(out.words.iter().all(|(_, sp)| sp.source == SourceId(99)));
    assert_eq!(verify_hir(&out), Ok(()));
    assert_eq!(format_hir(&out, &interner2), orig_sexpr);

    // Re-encoding and decoding into the SAME interner2 yields exact struct equality.
    let mut enc2 = HirEncoder::new();
    enc2.write_hir_unit(&out);
    let mut reencoded = Vec::new();
    enc2.write_symbol_table_and_body(&mut reencoded, &interner2);
    let mut dec2 = HirDecoder::from_symbol_table(&reencoded, SourceId(99), &mut interner2).unwrap();
    let round2 = dec2.read_hir_unit(source, 4, source.len() as u32).unwrap();
    assert_eq!(dec2.remaining(), 0);
    assert_eq!(round2, out);
}

#[test]
fn rejects_corrupt_truncated_and_invalid_payloads() {
    let source = b"echo ok\n";
    let mut interner = Interner::new();
    let sym = interner.intern_str("x");
    let mut unit = HirUnit::new(DialectId::Zsh);
    let w = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand::named(sym)))],
            concat_override: None,
        },
        sp(0, 4),
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w],
            redirs: smallvec![],
        }),
        sp(0, 4),
    );
    unit.source = Some(SmallBytes::from_slice(source));
    unit.set_root(root);

    let mut enc = HirEncoder::new();
    enc.write_hir_unit(&unit);
    let mut encoded = Vec::new();
    enc.write_symbol_table_and_body(&mut encoded, &interner);

    // 1. Truncation at every prefix length fails cleanly without panicking.
    for cut in 0..encoded.len() {
        let mut fresh = Interner::new();
        let res = HirDecoder::from_symbol_table(&encoded[..cut], SourceId(0), &mut fresh)
            .and_then(|mut d| d.read_hir_unit(source, 0, source.len() as u32));
        assert!(res.is_err());
    }

    // 2. Shorter source buffer than unit end_byte fails InvalidSourceRange.
    let mut fresh = Interner::new();
    let mut dec = HirDecoder::from_symbol_table(&encoded, SourceId(0), &mut fresh).unwrap();
    assert_eq!(
        dec.read_hir_unit(b"short", 0, source.len() as u32),
        Err(CodecError::InvalidSourceRange)
    );

    // 3. Out-of-bounds local symbol ID fails InvalidSymbolId.
    let mut bad_sym = Vec::new();
    bad_sym.push(0); // sym_count = 0
    // HirUnit: dialect=0, root=0, byte_base=0, line_base=0, func_line=None, has_source=false
    bad_sym.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    bad_sym.push(0); // arith_c_prec len = 0
    bad_sym.push(1); // for_extra_vars len = 1
    bad_sym.push(0); // stmt_id = 0
    bad_sym.push(1); // syms len = 1
    bad_sym.push(5); // local symbol id 5 (OOB since sym_count == 0)
    let mut fresh2 = Interner::new();
    let mut dec2 = HirDecoder::from_symbol_table(&bad_sym, SourceId(0), &mut fresh2).unwrap();
    assert_eq!(
        dec2.read_hir_unit(source, 0, 0),
        Err(CodecError::InvalidSymbolId)
    );
}

#[test]
fn read_hir_unit_shared_slices_zero_copy_from_single_backing() {
    let source = b"echo first_unit_line_one\necho second_unit_line_two_extra\n";
    let mut interner = Interner::new();
    let mut u1 = HirUnit::new(DialectId::Zsh);
    let r1 = u1.alloc_stmt(Stmt::Empty, sp(0, 25));
    u1.source_line_base = 1;
    u1.source = Some(SmallBytes::from_slice(&source[0..25]));
    u1.set_root(r1);

    let mut u2 = HirUnit::new(DialectId::Zsh);
    let r2 = u2.alloc_stmt(Stmt::Empty, sp(25, source.len() as u32));
    u2.source_byte_base = 25;
    u2.source_line_base = 2;
    u2.source = Some(SmallBytes::from_slice(&source[25..]));
    u2.set_root(r2);

    let mut enc = HirEncoder::new();
    enc.write_hir_unit(&u1);
    enc.write_hir_unit(&u2);
    let mut encoded = Vec::new();
    enc.write_symbol_table_and_body(&mut encoded, &interner);

    let shared = SmallBytes::from_slice(source);
    let mut dec = HirDecoder::from_symbol_table(&encoded, SourceId(7), &mut interner).unwrap();
    let d1 = dec.read_hir_unit_shared(&shared, 0, 25).unwrap();
    let d2 = dec
        .read_hir_unit_shared(&shared, 25, source.len() as u32)
        .unwrap();
    assert_eq!(dec.remaining(), 0);

    let s1 = d1.source.as_ref().unwrap();
    let s2 = d2.source.as_ref().unwrap();
    assert_eq!(s1.as_bytes(), &source[0..25]);
    assert_eq!(s2.as_bytes(), &source[25..]);
    assert!(s1.shares_backing(&shared));
    assert!(s2.shares_backing(&shared));
    assert!(s1.shares_backing(s2));

    // Inverted or out-of-bounds range rejects cleanly.
    let mut dec_bad = HirDecoder::from_symbol_table(&encoded, SourceId(7), &mut interner).unwrap();
    assert_eq!(
        dec_bad.read_hir_unit_shared(&shared, 30, 20),
        Err(CodecError::InvalidSourceRange)
    );
}
