//! Regression tests for legacy Zsh `$[ ... ]` arithmetic substitution parsing.

use osh_core::{Interner, SourceId, SyntaxOptions};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{ArithExpr, AssignRhs, HirUnit, Stmt, WordPart};
use osh_parse_zsh::ZshFrontend;

fn parse_one(src: &[u8]) -> (HirUnit, Interner) {
    let mut interner = Interner::new();
    let mut cursor = SourceCursor::new(SourceId(0), src);
    let opts = SyntaxOptions::default();
    let view = SyntaxView::with_options(&opts);
    let unit = ZshFrontend
        .parse_next_unit(&mut cursor, &view, &mut interner)
        .expect("parse must succeed")
        .expect("expected unit");
    (unit, interner)
}

#[test]
fn parses_spaced_bracket_arith_in_assignment() {
    let (unit, _) = parse_one(b"elapsed=$[ $SECONDS - $start ]\n");
    let Some((Stmt::Simple(cmd), _)) = unit.stmt(unit.root) else {
        panic!("expected simple command");
    };
    assert!(cmd.args.is_empty(), "spaces inside $[...] must not split");
    assert_eq!(cmd.assigns.len(), 1);
    let AssignRhs::Scalar(rhs) = cmd.assigns[0].rhs else {
        panic!("expected scalar RHS");
    };
    let (word, _) = unit.word(rhs).expect("word");
    assert_eq!(word.parts.len(), 1);
    let WordPart::Arith(aid) = word.parts[0] else {
        panic!("expected WordPart::Arith, got {:?}", word.parts[0]);
    };
    assert!(matches!(
        unit.arith(aid),
        Some((ArithExpr::Binary { .. }, _))
    ));
}

#[test]
fn parses_double_quoted_and_nested_bracket_arith() {
    let (unit, _) = parse_one(b"print \"$[ a[2] + 3 ]\" $[ $[1 + 1] * 3 ] ${$[1 + 2]}\n");
    let Some((Stmt::Simple(cmd), _)) = unit.stmt(unit.root) else {
        panic!("expected simple command");
    };
    assert_eq!(cmd.args.len(), 4);

    let (dq_word, _) = unit.word(cmd.args[1]).expect("arg1");
    let WordPart::DoubleQuoted(inner) = &dq_word.parts[0] else {
        panic!("expected DoubleQuoted");
    };
    assert!(matches!(inner.as_slice(), [WordPart::Arith(_)]));

    let (nested_word, _) = unit.word(cmd.args[2]).expect("arg2");
    assert!(matches!(nested_word.parts.as_slice(), [WordPart::Arith(_)]));

    let (braced_word, _) = unit.word(cmd.args[3]).expect("arg3");
    assert!(matches!(braced_word.parts.as_slice(), [WordPart::Param(_)]));
}

#[test]
fn rejects_unterminated_bracket_arith() {
    let mut interner = Interner::new();
    let mut cursor = SourceCursor::new(SourceId(0), b"echo $[ 1 + 2\n");
    let opts = SyntaxOptions::default();
    let view = SyntaxView::with_options(&opts);
    let err = ZshFrontend
        .parse_next_unit(&mut cursor, &view, &mut interner)
        .expect_err("unterminated $[...] must fail");
    assert!(
        err.message.contains("unterminated '$[...]'"),
        "unexpected diag: {}",
        err.message
    );
}
