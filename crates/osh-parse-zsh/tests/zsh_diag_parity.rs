//! Regression tests for Zsh 5.9.2 arithmetic and parser diagnostic parity.

use osh_core::{DialectId, Interner, SourceId, SyntaxOptions};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_parse_zsh::{ZshFrontend, parse_arith_str};

fn arith_err(expr: &[u8]) -> String {
    let mut interner = Interner::new();
    let opts = SyntaxOptions::for_dialect(DialectId::Zsh, false);
    parse_arith_str(&mut interner, &opts, expr).expect_err("expected arithmetic parse error")
}

fn parse_err_msg(src: &[u8], opts: SyntaxOptions) -> String {
    let mut interner = Interner::new();
    let view = SyntaxView::with_options(&opts);
    let mut cursor = SourceCursor::new(SourceId(0), src);
    let frontend = ZshFrontend::new();
    frontend
        .parse_next_unit(&mut cursor, &view, &mut interner)
        .expect_err("expected Zsh parse error")
        .message
}

#[test]
fn zsh_arith_diagnostics_match_upstream_wording() {
    assert_eq!(arith_err(b" 3 ? 2 "), "':' expected");
    assert_eq!(arith_err(b" 3 ? 2 : 1 : 4 "), "':' without '?'");
    assert_eq!(arith_err(b" 13 = 42 "), "lvalue required");
    assert_eq!(arith_err(b" a = "), "operand expected at end of string");
    assert_eq!(arith_err(b" 3, "), "operand expected at end of string");
    assert_eq!(arith_err(b" 3,,4 "), "operand expected at `,4 '");
    assert_eq!(arith_err(b" 0b2 "), "operator expected at `2 '");
    assert_eq!(arith_err(b" 2#2 "), "operator expected at `2 '");
    assert_eq!(arith_err(b" 3a"), "operator expected at `a'");
    assert_eq!(
        arith_err(b" 37#z "),
        "invalid base (must be 2 to 36 inclusive): 37"
    );
    assert_eq!(arith_err(b" Inf[0] "), "bad base syntax");
    assert_eq!(arith_err(b"@"), "illegal character: @");
    assert_eq!(arith_err(b"1 +"), "operand expected at end of string");
}

#[test]
fn zsh_parser_diagnostics_match_upstream_wording() {
    let zsh = SyntaxOptions::for_dialect(DialectId::Zsh, false);
    assert_eq!(parse_err_msg(b"! | true", zsh), "parse error near `|'");
    assert_eq!(parse_err_msg(b"if", zsh), "parse error near `if'");
    assert_eq!(
        parse_err_msg(b"print something=${:-=(echo 'C,D),(F,G)'}", zsh),
        "unterminated `=(...)'"
    );

    let mut no_short = zsh;
    no_short.short_loops = false;
    no_short.short_repeat = false;
    assert_eq!(
        parse_err_msg(b"for f in foo bar; print $f", no_short),
        "parse error near `print'"
    );
    assert_eq!(
        parse_err_msg(b"repeat 3 print nonsense", no_short),
        "parse error near `print'"
    );
}
