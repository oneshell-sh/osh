use osh_core::{AliasMode, Interner, SourceId, SyntaxOptions};
use osh_frontend::{AliasLookup, SyntaxView};
use osh_hir::zsh_text::{format_zsh_func_body, format_zsh_stmt_with_indent};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, BraceExpr, CmdSubstMode, CommentWords,
    CondExpr, HereDocBody, HirUnit, ListOp, ParamOp, RedirKind, SimpleCmd, Stmt, TildePrefix,
    WordId, WordPart, WordSplitFlag, ZshModifier, verify_hir,
};

use crate::parse_zsh_all;

struct MapAliases<'a> {
    normal: &'a [(&'a [u8], &'a [u8])],
    global: &'a [(&'a [u8], &'a [u8])],
}

impl AliasLookup for MapAliases<'_> {
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.normal
            .iter()
            .find_map(|(k, v)| (*k == name).then_some(*v))
    }

    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.global
            .iter()
            .find_map(|(k, v)| (*k == name).then_some(*v))
    }

    fn lookup_suffix(&self, _ext: &[u8]) -> Option<&[u8]> {
        None
    }

    fn fingerprint(&self) -> u64 {
        1
    }
}

fn parse_with_opts(src: &[u8], opts: &SyntaxOptions) -> (HirUnit, Interner) {
    let mut interner = Interner::new();
    let view = SyntaxView::with_options(opts);
    let units = parse_zsh_all(src, SourceId(0), &view, &mut interner).expect("parse ok");
    assert_eq!(units.len(), 1);
    let unit = units.into_iter().next().expect("one unit");
    assert_eq!(verify_hir(&unit), Ok(()));
    (unit, interner)
}

fn format_func_body(src: &[u8], indent: &[u8]) -> String {
    let opts = SyntaxOptions::default();
    let (unit, interner) = parse_with_opts(src, &opts);
    let Some((Stmt::FuncDef { body, .. }, _)) = unit.stmt(unit.root) else {
        panic!("expected FuncDef");
    };
    let bytes = format_zsh_func_body(&unit, *body, &interner, indent);
    String::from_utf8(bytes).expect("utf8")
}

#[test]
fn parses_keyed_and_keyed_append_array_items() {
    let opts = SyntaxOptions::default();
    let (unit, _) = parse_with_opts(b"a=([1]=one [2]+=two [a]+=b x)", &opts);
    let Some((Stmt::Simple(SimpleCmd { assigns, .. }), _)) = unit.stmt(unit.root) else {
        panic!("expected Simple");
    };
    let AssignRhs::Array(items) = &assigns[0].rhs else {
        panic!("expected Array");
    };
    assert_eq!(items.len(), 4);
    assert!(matches!(
        items[0],
        ArrayInitItem::Keyed { append: false, .. }
    ));
    assert!(matches!(
        items[1],
        ArrayInitItem::Keyed { append: true, .. }
    ));
    assert!(matches!(
        items[2],
        ArrayInitItem::Keyed { append: true, .. }
    ));
    assert!(matches!(items[3], ArrayInitItem::Value(_)));
}

#[test]
fn parses_bad_subst_and_z_flag_and_double_eq_and_colon_slices() {
    let opts = SyntaxOptions::default();

    let (u1, _) = parse_with_opts(b"print ${*this is an error*}", &opts);
    let Some((Stmt::Simple(sc), _)) = u1.stmt(u1.root) else {
        panic!("expected Simple");
    };
    let (w, _) = u1.word(sc.args[1]).expect("arg");
    assert!(matches!(
        &w.parts[0],
        WordPart::Param(p) if matches!(p.op, ParamOp::BadSubst(_))
    ));

    let (u2, _) = parse_with_opts(b"print ${(Z+nc+)line}", &opts);
    let Some((Stmt::Simple(sc2), _)) = u2.stmt(u2.root) else {
        panic!("expected Simple");
    };
    let (w2, _) = u2.word(sc2.args[1]).expect("arg");
    let WordPart::Param(p2) = &w2.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(
        p2.flags().words,
        Some(WordSplitFlag {
            comments: CommentWords::Keep,
            newlines_as_space: true,
        })
    );

    let (u3, _) = parse_with_opts(b": ${(zZ+x+):-}", &opts);
    let Some((Stmt::Simple(sc3), _)) = u3.stmt(u3.root) else {
        panic!("expected Simple");
    };
    let (w3, _) = u3.word(sc3.args[1]).expect("arg");
    let WordPart::Param(p3) = &w3.parts[0] else {
        panic!("expected Param");
    };
    assert!(matches!(
        &p3.op,
        ParamOp::BadSubst(m) if m.as_bytes().starts_with(b"error in flags near position 7")
    ));

    let (u4, _) = parse_with_opts(b"print ${==1:-a b}", &opts);
    let Some((Stmt::Simple(sc4), _)) = u4.stmt(u4.root) else {
        panic!("expected Simple");
    };
    let (w4, _) = u4.word(sc4.args[1]).expect("arg");
    let WordPart::Param(p4) = &w4.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(p4.split_override, Some(false));

    let (u5, _) = parse_with_opts(b"print ${foo::3} ${str:0:}", &opts);
    let Some((Stmt::Simple(sc5), _)) = u5.stmt(u5.root) else {
        panic!("expected Simple");
    };
    let (w5a, _) = u5.word(sc5.args[1]).expect("arg1");
    let WordPart::Param(p5a) = &w5a.parts[0] else {
        panic!("expected Param");
    };
    assert!(matches!(
        p5a.op,
        ParamOp::Slice {
            length: Some(_),
            ..
        }
    ));
    let (w5b, _) = u5.word(sc5.args[2]).expect("arg2");
    let WordPart::Param(p5b) = &w5b.parts[0] else {
        panic!("expected Param");
    };
    assert!(matches!(p5b.op, ParamOp::BadSubst(_)));
}

#[test]
fn unbraced_modifiers_do_not_consume_digits_and_hyphen_tilde_is_named_dir() {
    let opts = SyntaxOptions::default();
    let (u, _) = parse_with_opts(b"print $p:t0 ${p:t2} ~t-t/bar", &opts);
    let Some((Stmt::Simple(sc), _)) = u.stmt(u.root) else {
        panic!("expected Simple");
    };
    let (w1, _) = u.word(sc.args[1]).expect("arg1");
    assert_eq!(w1.parts.len(), 2);
    let WordPart::Param(p1) = &w1.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(p1.modifiers.as_slice(), &[ZshModifier::Tail]);
    assert!(matches!(&w1.parts[1], WordPart::Literal { bytes, .. } if bytes.as_bytes() == b"0"));

    let (w2, _) = u.word(sc.args[2]).expect("arg2");
    let WordPart::Param(p2) = &w2.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(p2.modifiers.as_slice(), &[ZshModifier::TailCount(2)]);

    let (w3, _) = u.word(sc.args[3]).expect("arg3");
    assert!(matches!(
        w3.parts[0],
        WordPart::Tilde(TildePrefix::NamedDir(_))
    ));
}

#[test]
fn syntax_options_switches_and_custom_cond_ops() {
    let sh_glob_opts = SyntaxOptions {
        sh_glob: true,
        ..SyntaxOptions::default()
    };
    let _ = parse_with_opts(b"if !(echo ok); then :; fi", &sh_glob_opts);
    let _ = parse_with_opts(b"while(read foo)do(print $foo)done", &sh_glob_opts);

    let posix_aliases_opts = SyntaxOptions {
        alias_mode: AliasMode::GlobalAndSuffix,
        posix_aliases: true,
        ..SyntaxOptions::default()
    };
    let aliases = MapAliases {
        normal: &[(b"!", b"echo nope"), (b"goodalias", b"isafunc")],
        global: &[],
    };
    let mut interner = Interner::new();
    let view = SyntaxView::new(&posix_aliases_opts, &aliases);
    let units = parse_zsh_all(b"! true", SourceId(0), &view, &mut interner).expect("parse");
    assert!(matches!(
        units[0].stmt(units[0].root),
        Some((Stmt::Pipeline { negated: true, .. }, _))
    ));

    let afd_opts = SyntaxOptions {
        alias_mode: AliasMode::GlobalAndSuffix,
        alias_func_def: true,
        ..SyntaxOptions::default()
    };
    let view2 = SyntaxView::new(&afd_opts, &aliases);
    let units2 = parse_zsh_all(
        b"goodalias() { print ok; }",
        SourceId(0),
        &view2,
        &mut interner,
    )
    .expect("alias_func_def ok");
    assert!(matches!(
        units2[0].stmt(units2[0].root),
        Some((Stmt::FuncDef { .. }, _))
    ));

    let posix_str_opts = SyntaxOptions {
        posix_strings: true,
        ..SyntaxOptions::default()
    };
    let (u_str, _) = parse_with_opts(b"print a$'b\\0c'd", &posix_str_opts);
    let Some((Stmt::Simple(sc), _)) = u_str.stmt(u_str.root) else {
        panic!("expected Simple");
    };
    let (w, _) = u_str.word(sc.args[1]).expect("arg");
    assert!(matches!(&w.parts[1], WordPart::Literal { bytes, .. } if bytes.as_bytes() == b"b"));

    let csh_loops = SyntaxOptions {
        csh_junkie_loops: true,
        ..SyntaxOptions::default()
    };
    let _ = parse_with_opts(b"for f in a b; print $f; end", &csh_loops);
    let no_csh = SyntaxOptions {
        csh_junkie_loops: false,
        ..SyntaxOptions::default()
    };
    let mut interner2 = Interner::new();
    let err = parse_zsh_all(
        b"for f in a b; print $f; end",
        SourceId(0),
        &SyntaxView::with_options(&no_csh),
        &mut interner2,
    );
    assert!(err.is_err());

    let csh_quotes = SyntaxOptions {
        csh_junkie_quotes: true,
        ..SyntaxOptions::default()
    };
    let q_err = parse_zsh_all(
        b"print 'line1\nline2'",
        SourceId(0),
        &SyntaxView::with_options(&csh_quotes),
        &mut interner2,
    );
    assert!(q_err.is_err());
    let _ = parse_with_opts(b"print 'line1\\\nline2'", &csh_quotes);

    let no_short = SyntaxOptions {
        short_loops: false,
        short_repeat: false,
        ..SyntaxOptions::default()
    };
    assert!(
        parse_zsh_all(
            b"repeat 2 print hi",
            SourceId(0),
            &SyntaxView::with_options(&no_short),
            &mut interner2,
        )
        .is_err()
    );
    let short_repeat_only = SyntaxOptions {
        short_loops: false,
        short_repeat: true,
        ..SyntaxOptions::default()
    };
    let _ = parse_with_opts(b"repeat 2 print hi", &short_repeat_only);

    let opts = SyntaxOptions::default();
    let (u_cond, _) = parse_with_opts(b"[[ exam -ex ple ]]", &opts);
    let Some((Stmt::CondCmd { expr, .. }, _)) = u_cond.stmt(u_cond.root) else {
        panic!("expected CondCmd");
    };
    assert!(matches!(
        u_cond.cond(*expr),
        Some((CondExpr::Binary { op, .. }, _)) if op.as_bytes() == b"-ex"
    ));
}

#[test]
fn canonical_zsh_text_formatting_matches_zsh_text_c() {
    assert_eq!(
        format_func_body(b"fn() { : && ! ; : }", b"   "),
        "   : && !\n   :"
    );
    assert_eq!(
        format_func_body(b"fn() { ! {!} && ! (!) || ! {!} }", b"  "),
        "  ! {\n    !\n  } && ! (\n    !\n  ) || ! {\n    !\n  }"
    );
    assert_eq!(
        format_func_body(b"fn2() { { echo foo; } always { echo bar; } }", b"\t"),
        "\t{\n\t\techo foo\n\t} always {\n\t\techo bar\n\t}"
    );
    assert_eq!(
        format_func_body(
            b"fn() { case $1 in ( one | two ) print $1 ;; (*) ;; esac }",
            b"\t",
        ),
        "\tcase $1 in\n\t\t(one|two) print $1 ;;\n\t\t(*)  ;;\n\tesac"
    );
    assert_eq!(
        format_func_body(b"fn() { () { print $1; } with args; print end; }", b"\t",),
        "\t() {\n\t\tprint $1\n\t} with args\n\tprint end"
    );
    assert_eq!(
        format_func_body(b"fn() {\n  cat <<-x <<-y\n\tfoo\nx\n\tbar\ny\n}", b"  ",),
        "  cat <<x <<y\nfoo\nx\nbar\ny"
    );
    assert_eq!(
        format_func_body(b"fn() {\n  cat <<-HERE |& cat\n\tFOO\nHERE\n}", b"\t"),
        "\tcat <<HERE 2>&1 | cat\nFOO\nHERE"
    );
    assert_eq!(
        format_func_body(
            b"fn() { typeset foo bar thing=this stuff=(that other) more=woevva; }",
            b"  ",
        ),
        "  typeset foo bar thing=this stuff=(that other) more=woevva "
    );
    assert_eq!(
        format_func_body(b"fn2() { typeset assignfirst=(why not); }", b"  "),
        "  typeset assignfirst=(why not) "
    );
    assert_eq!(
        format_func_body(
            b"fn() { if [[ $1 =~ ^http:* ]]; then url=${1#*=}; fi; }",
            b"\t"
        ),
        "\tif [[ $1 =~ ^http:* ]]\n\tthen\n\t\turl=${1#*=} \n\tfi"
    );

    let opts = SyntaxOptions::default();
    let (u, interner) = parse_with_opts(b"print a b", &opts);
    assert_eq!(
        String::from_utf8(format_zsh_stmt_with_indent(&u, u.root, &interner, b"  ", 0))
            .expect("utf8"),
        "print a b"
    );
}

fn word_single_literal(unit: &HirUnit, wid: WordId) -> &[u8] {
    let (word, _) = unit.word(wid).expect("word exists");
    assert_eq!(word.parts.len(), 1, "expected single-part literal word");
    match &word.parts[0] {
        WordPart::Literal { bytes, .. } => bytes.as_bytes(),
        other => panic!("expected Literal word part, got {other:?}"),
    }
}

fn item_word(item: &ArrayInitItem) -> WordId {
    match *item {
        ArrayInitItem::Value(wid) => wid,
        ArrayInitItem::Keyed { .. } => panic!("expected Value array item, got Keyed"),
    }
}

fn root_array_items(unit: &HirUnit) -> &[ArrayInitItem] {
    let Some((Stmt::Simple(SimpleCmd { assigns, .. }), _)) = unit.stmt(unit.root) else {
        panic!("expected root SimpleCmd");
    };
    assert_eq!(assigns.len(), 1);
    let AssignRhs::Array(items) = &assigns[0].rhs else {
        panic!("expected Array assignment RHS");
    };
    items.as_slice()
}

#[test]
fn array_literal_parses_brace_ranges_and_alternations() {
    let opts = SyntaxOptions::default();

    let (u1, _) = parse_with_opts(b"args=({1..2000})", &opts);
    let items1 = root_array_items(&u1);
    assert_eq!(items1.len(), 1);
    let (w, _) = u1.word(item_word(&items1[0])).expect("word");
    let seq = |start, end| {
        WordPart::Brace(Box::new(BraceExpr::IntSeq {
            start,
            end,
            step: None,
            pad_width: 0,
        }))
    };
    assert_eq!(w.parts.as_slice(), &[seq(1, 2000)]);

    let (u2, _) = parse_with_opts(b"a=({a,b} {1..3})", &opts);
    let items2 = root_array_items(&u2);
    assert_eq!(items2.len(), 2);
    let (w_alt, _) = u2.word(item_word(&items2[0])).expect("alt word");
    assert_eq!(w_alt.parts.len(), 1);
    let WordPart::Brace(b_alt) = &w_alt.parts[0] else {
        panic!("expected Alternation, got {:?}", w_alt.parts[0]);
    };
    let BraceExpr::Alternation(alts) = b_alt.as_ref() else {
        panic!("expected Alternation, got {b_alt:?}");
    };
    assert_eq!(alts.len(), 2);
    assert_eq!(word_single_literal(&u2, alts[0]), b"a");
    assert_eq!(word_single_literal(&u2, alts[1]), b"b");

    let (w_seq, _) = u2.word(item_word(&items2[1])).expect("seq word");
    assert_eq!(w_seq.parts.as_slice(), &[seq(1, 3)]);
}

#[test]
fn array_literal_normal_vs_global_alias_expansion() {
    let aliases = MapAliases {
        normal: &[(b"foo", b"NORMAL_FOO"), (b"baz", b"NORM_BAZ")],
        global: &[(b"bar", b"GLOBAL_BAR"), (b"baz", b"GLOB_BAZ")],
    };

    // With global aliases enabled (Zsh default when `alias -g` exists):
    // - normal-only `foo` must NOT expand inside `a=(...)`
    // - global-only `bar` DOES expand
    // - same-name `baz` expands via the global alias (never the normal alias)
    let global_opts = SyntaxOptions {
        alias_mode: AliasMode::GlobalAndSuffix,
        ..SyntaxOptions::default()
    };
    let view = SyntaxView::new(&global_opts, &aliases);
    for src in [
        b"a=(foo bar baz)".as_slice(),
        b"a=(\n  foo\n  bar\n  baz\n)",
    ] {
        let mut interner = Interner::new();
        let units = parse_zsh_all(src, SourceId(0), &view, &mut interner).expect("parse ok");
        assert_eq!(units.len(), 1);
        assert_eq!(verify_hir(&units[0]), Ok(()));
        let items = root_array_items(&units[0]);
        assert_eq!(items.len(), 3);
        let lits: Vec<&[u8]> = items
            .iter()
            .map(|item| match *item {
                ArrayInitItem::Value(w) => word_single_literal(&units[0], w),
                ArrayInitItem::Keyed { .. } => panic!("unexpected keyed item"),
            })
            .collect();
        assert_eq!(lits, vec![b"foo".as_slice(), b"GLOBAL_BAR", b"GLOB_BAZ"]);
    }

    // With command-position aliases only, neither normal nor global aliases expand inside arrays.
    let cmd_only_opts = SyntaxOptions {
        alias_mode: AliasMode::CommandPosition,
        ..SyntaxOptions::default()
    };
    let view_cmd = SyntaxView::new(&cmd_only_opts, &aliases);
    let mut interner = Interner::new();
    let units =
        parse_zsh_all(b"a=(foo bar baz)", SourceId(0), &view_cmd, &mut interner).expect("parse ok");
    assert_eq!(units.len(), 1);
    assert_eq!(verify_hir(&units[0]), Ok(()));
    let items = root_array_items(&units[0]);
    let lits: Vec<&[u8]> = items
        .iter()
        .map(|item| match *item {
            ArrayInitItem::Value(w) => word_single_literal(&units[0], w),
            ArrayInitItem::Keyed { .. } => panic!("unexpected keyed item"),
        })
        .collect();
    assert_eq!(lits, vec![b"foo".as_slice(), b"bar", b"baz"]);
}

#[test]
fn array_literal_multiline_blank_lines_comments_and_semicolons() {
    let opts = SyntaxOptions {
        interactive_comments: true,
        ..SyntaxOptions::default()
    };
    let src = b"a=(\n  # leading comment\n\n  alpha ; beta ;\n  # mid comment\n\n  {1..3}\n  gamma ; ; \n)\n";
    let (unit, _) = parse_with_opts(src, &opts);
    let items = root_array_items(&unit);
    assert_eq!(items.len(), 4);
    assert_eq!(word_single_literal(&unit, item_word(&items[0])), b"alpha");
    assert_eq!(word_single_literal(&unit, item_word(&items[1])), b"beta");
    assert_eq!(
        unit.word(item_word(&items[2]))
            .expect("w2")
            .0
            .parts
            .as_slice(),
        &[WordPart::Brace(Box::new(BraceExpr::IntSeq {
            start: 1,
            end: 3,
            step: None,
            pad_width: 0,
        }))]
    );
    assert_eq!(word_single_literal(&unit, item_word(&items[3])), b"gamma");
}

#[test]
fn array_literal_typeset_indexed_and_assoc_keyed() {
    let opts = SyntaxOptions::default();

    // `typeset -a` indexed array literal with brace sequence.
    let (u_arr, interner_a) = parse_with_opts(b"typeset -a arr=(x {1..2})", &opts);
    let Some((Stmt::Simple(SimpleCmd { assigns, args, .. }), _)) = u_arr.stmt(u_arr.root) else {
        panic!("expected SimpleCmd for typeset -a");
    };
    assert!(args.is_empty());
    assert_eq!(assigns.len(), 1);
    assert_eq!(assigns[0].scope, AssignScope::Local);
    assert!(matches!(
        assigns[0].target,
        AssignTarget::Var(sym) if interner_a.try_resolve(sym) == Some(b"arr".as_slice())
    ));
    let AssignRhs::Array(arr_items) = &assigns[0].rhs else {
        panic!("expected Array RHS");
    };
    assert_eq!(arr_items.len(), 2);
    assert_eq!(word_single_literal(&u_arr, item_word(&arr_items[0])), b"x");
    assert_eq!(
        u_arr
            .word(item_word(&arr_items[1]))
            .expect("ab")
            .0
            .parts
            .as_slice(),
        &[WordPart::Brace(Box::new(BraceExpr::IntSeq {
            start: 1,
            end: 2,
            step: None,
            pad_width: 0,
        }))]
    );

    // `typeset -A` predeclares associative `m`, then assigns keyed & keyed-append items.
    let (u_assoc, interner_m) = parse_with_opts(b"typeset -A m=(\n  [k]=v\n  [k2]+=v2\n)", &opts);
    let Some((
        Stmt::List {
            first: decl_id,
            op: ListOp::And,
            second: assign_id,
        },
        _,
    )) = u_assoc.stmt(u_assoc.root)
    else {
        panic!("expected predeclare List::And for typeset -A");
    };
    let Some((Stmt::Simple(decl_cmd), _)) = u_assoc.stmt(*decl_id) else {
        panic!("expected SimpleCmd predeclare");
    };
    let decl_words: Vec<&[u8]> = decl_cmd
        .args
        .iter()
        .map(|&w| word_single_literal(&u_assoc, w))
        .collect();
    assert_eq!(decl_words, vec![b"typeset".as_slice(), b"-A", b"m"]);
    let Some((Stmt::Simple(SimpleCmd { assigns, args, .. }), _)) = u_assoc.stmt(*assign_id) else {
        panic!("expected SimpleCmd array assign for typeset -A");
    };
    assert!(args.is_empty());
    assert_eq!(assigns.len(), 1);
    assert_eq!(assigns[0].scope, AssignScope::Default);
    assert!(matches!(
        assigns[0].target,
        AssignTarget::Var(sym) if interner_m.try_resolve(sym) == Some(b"m".as_slice())
    ));
    let AssignRhs::Array(m_items) = &assigns[0].rhs else {
        panic!("expected Array RHS");
    };
    assert_eq!(m_items.len(), 2);
    assert!(matches!(
        m_items[0],
        ArrayInitItem::Keyed { key, value, append: false }
            if word_single_literal(&u_assoc, key) == b"k"
                && word_single_literal(&u_assoc, value) == b"v"
    ));
    assert!(matches!(
        m_items[1],
        ArrayInitItem::Keyed { key, value, append: true }
            if word_single_literal(&u_assoc, key) == b"k2"
                && word_single_literal(&u_assoc, value) == b"v2"
    ));
}

#[test]
fn array_literal_nested_parens_cmd_subst_and_heredoc() {
    let opts = SyntaxOptions::default();

    // 1. Nested parens (including `((...))` that must NOT trigger ArithCmd) and `$(...)`.
    let (u_nested, _) =
        parse_with_opts(b"a=((foo|bar) ((x)) $(print hi) \"$(print 'a b')\")", &opts);
    let items = root_array_items(&u_nested);
    assert_eq!(items.len(), 4);
    assert!(
        !u_nested
            .word(item_word(&items[0]))
            .expect("w0")
            .0
            .parts
            .is_empty(),
        "nested paren glob word must parse"
    );
    assert!(
        !u_nested
            .word(item_word(&items[1]))
            .expect("w1")
            .0
            .parts
            .is_empty(),
        "double-paren word inside array must not be mis-lexed as ArithCmd"
    );
    assert!(matches!(
        u_nested
            .word(item_word(&items[2]))
            .expect("w2")
            .0
            .parts
            .as_slice(),
        [WordPart::CmdSubst {
            mode: CmdSubstMode::DollarParen,
            ..
        }]
    ));
    assert!(matches!(
        u_nested.word(item_word(&items[3])).expect("w3").0.parts.as_slice(),
        [WordPart::DoubleQuoted(inner)]
            if matches!(
                inner.as_slice(),
                [WordPart::CmdSubst {
                    mode: CmdSubstMode::DollarParen,
                    ..
                }]
            )
    ));

    // 2. Heredoc command followed on next line by an array literal.
    let mut interner = Interner::new();
    let view = SyntaxView::with_options(&opts);
    let units = parse_zsh_all(
        b"cat <<EOF\nhello\nEOF\na=(one two)\n",
        SourceId(0),
        &view,
        &mut interner,
    )
    .expect("heredoc + array parses");
    assert_eq!(units.len(), 2);
    for u in &units {
        assert_eq!(verify_hir(u), Ok(()));
    }
    let Some((Stmt::Simple(cat_cmd), _)) = units[0].stmt(units[0].root) else {
        panic!("expected SimpleCmd for cat");
    };
    let (redir, _) = units[0].redir(cat_cmd.redirs[0]).expect("heredoc redir");
    assert!(matches!(
        &redir.kind,
        RedirKind::HereDoc {
            delimiter,
            body: HereDocBody::Expanded(w),
            ..
        } if delimiter.as_bytes() == b"EOF" && word_single_literal(&units[0], *w) == b"hello\n"
    ));
    let arr_after = root_array_items(&units[1]);
    assert_eq!(arr_after.len(), 2);
    assert_eq!(
        word_single_literal(&units[1], item_word(&arr_after[0])),
        b"one"
    );
    assert_eq!(
        word_single_literal(&units[1], item_word(&arr_after[1])),
        b"two"
    );

    // 3. Pending heredoc drained by `skip_newlines_raw` inside a multiline array literal.
    let (u_inline, _) = parse_with_opts(b"cat <<EOF; a=(\nhello\nEOF\none {1..2}\n)\n", &opts);
    let Some((
        Stmt::List {
            first,
            op: ListOp::Seq,
            second,
        },
        _,
    )) = u_inline.stmt(u_inline.root)
    else {
        panic!("expected Seq list");
    };
    let Some((Stmt::Simple(first_cmd), _)) = u_inline.stmt(*first) else {
        panic!("expected cat SimpleCmd");
    };
    let (r_inline, _) = u_inline
        .redir(first_cmd.redirs[0])
        .expect("inline heredoc redir");
    assert!(matches!(
        &r_inline.kind,
        RedirKind::HereDoc {
            delimiter,
            body: HereDocBody::Expanded(w),
            ..
        } if delimiter.as_bytes() == b"EOF" && word_single_literal(&u_inline, *w) == b"hello\n"
    ));
    let Some((Stmt::Simple(second_cmd), _)) = u_inline.stmt(*second) else {
        panic!("expected array SimpleCmd");
    };
    let AssignRhs::Array(inline_items) = &second_cmd.assigns[0].rhs else {
        panic!("expected Array RHS");
    };
    assert_eq!(inline_items.len(), 2);
    assert_eq!(
        word_single_literal(&u_inline, item_word(&inline_items[0])),
        b"one"
    );
    assert_eq!(
        u_inline
            .word(item_word(&inline_items[1]))
            .expect("i1")
            .0
            .parts
            .as_slice(),
        &[WordPart::Brace(Box::new(BraceExpr::IntSeq {
            start: 1,
            end: 2,
            step: None,
            pad_width: 0,
        }))]
    );
}
