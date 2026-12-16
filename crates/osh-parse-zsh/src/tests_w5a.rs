use osh_core::{AliasMode, Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_frontend::{AliasLookup, SyntaxView};
use osh_hir::zsh_text::{format_zsh_func_body, format_zsh_stmt_with_indent};
use osh_hir::{
    ArrayInitItem, AssignRhs, CondExpr, HirUnit, ParamOp, SimpleCmd, Stmt, Subscript, TildePrefix,
    WordPart, ZshModifier, ZshParamFlag, verify_hir,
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
        p2.zsh_flags.as_slice(),
        &[ZshParamFlag::SplitWordsZ(SmallBytes::from("nc"))]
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
        p5a.subscript,
        Some(Subscript::Slice { end: Some(_), .. })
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
        "\tcase $1 in\n\t\t(one | two) print $1 ;;\n\t\t(*)  ;;\n\tesac"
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
