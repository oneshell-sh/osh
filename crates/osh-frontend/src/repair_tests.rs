use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_hir::{ArithId, HirUnit, ParamExpand, StmtId, WordExpr, WordPart};

use crate::context::{Diagnostic, SyntaxView};
use crate::cursor::{SourceCursor, SourceText};
use crate::input::ShellInput;
use crate::scan::{HereDocScan, MultibyteEncoding, Scanner};
use crate::word::{
    WordCtx, WordSyntax, expand_bash_brace_items, parse_dquoted_param_subword,
    try_expand_cross_quote_brace,
};

struct BashWordSyntax;

impl WordSyntax for BashWordSyntax {
    const ZSH: bool = false;
    const SCAN: Scanner = Scanner::BASH;

    fn parse_code(
        _source: SourceText<'_>,
        _view: &SyntaxView<'_>,
        _interner: &mut Interner,
        unit: &mut HirUnit,
    ) -> Result<StmtId, Diagnostic> {
        Ok(unit.alloc_stmt(osh_hir::Stmt::Empty, Span::new(SourceId(0), 0, 0)))
    }

    fn parse_arith(
        _source: &[u8],
        span: Span,
        _ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ArithId, Diagnostic> {
        Err(Diagnostic::new(span, "unsupported in unit test"))
    }

    fn parse_strict_arith(
        _source: &[u8],
        span: Span,
        _ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ArithId, Diagnostic> {
        Err(Diagnostic::new(span, "unsupported in unit test"))
    }

    fn parse_braced_param(
        _body: &[u8],
        _in_double: bool,
        span: Span,
        _ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ParamExpand, Diagnostic> {
        Err(Diagnostic::new(span, "unsupported in unit test"))
    }

    fn name_end(_raw: &[u8], start: usize, _ctx: &WordCtx<'_, '_, Self>) -> usize {
        start
    }
}

#[test]
fn cross_quote_brace_expansion_handles_i64_min_step() {
    let raw = br#""${a}"{1..2..-9223372036854775808}"#;
    let expanded = try_expand_cross_quote_brace(raw).expect("brace sequence should expand");
    assert_eq!(expanded, vec![br#""${a}"1"#.to_vec()]);
}

#[test]
fn cross_quote_brace_expansion_rejects_full_i64_range_without_overflow() {
    assert_eq!(
        expand_bash_brace_items(b"-9223372036854775808..9223372036854775807..1"),
        None
    );
    assert_eq!(
        expand_bash_brace_items(b"9223372036854775807..-9223372036854775808..1"),
        None
    );
    assert_eq!(
        try_expand_cross_quote_brace(br#""${a}"{-9223372036854775808..9223372036854775807..1}"#),
        None
    );
    assert_eq!(
        try_expand_cross_quote_brace(br#""${a}"{9223372036854775807..-9223372036854775808..1}"#),
        None
    );
    assert_eq!(
        try_expand_cross_quote_brace(br#""${a}"{a..z..4294967296}"#),
        Some(vec![br#""${a}"a"#.to_vec()])
    );
}

#[test]
fn heredoc_inside_comsub_does_not_end_on_non_whitespace_before_rparen() {
    let mut scan = HereDocScan::default();
    let op = b"<<EOF\n";
    let op_len = scan.operator_len(|i| op.get(i).copied());
    assert_eq!(op_len, 5);

    let body = b"hello\nEOFfoo)\nEOF\n)\n";
    let res = scan.bodies_scan(false, |i| body.get(i).copied());
    assert!(!res.closed_by_rparen);
    assert_eq!(res.eof_delimited, None);
    assert_eq!(res.len, b"hello\nEOFfoo)\nEOF\n".len());
}

#[test]
fn heredoc_inside_comsub_allows_only_horizontal_ws_before_rparen() {
    let mut scan = HereDocScan::default();
    let op = b"<<EOF\n";
    assert_eq!(scan.operator_len(|i| op.get(i).copied()), 5);

    let body = b"hello\nEOF \t)\n";
    let res = scan.bodies_scan(false, |i| body.get(i).copied());
    assert!(res.closed_by_rparen);
    assert_eq!(res.eof_delimited.as_deref(), Some(b"EOF".as_slice()));
    assert_eq!(res.len, b"hello\nEOF".len());
    assert_eq!(res.skip_before_rparen, 2);
}

#[test]
fn scanner_steps_over_big5_and_sjis_trailing_backslash() {
    for enc in [MultibyteEncoding::Big5, MultibyteEncoding::ShiftJis] {
        // Big5 0xa5 0x5c and SJIS 0x95 0x5c both end in ASCII `\` (0x5c).
        let lead = if enc == MultibyteEncoding::Big5 {
            0xa5
        } else {
            0x95
        };

        let comsub: Vec<u8> = [b"$(echo \"".as_slice(), &[lead, b'\\'], b"\")"].concat();
        let mut mb = Some(enc);
        assert_eq!(
            Scanner::BASH.find_matching_paren_shell_mb(&comsub, 1, &mut mb),
            Some(comsub.len() - 1)
        );

        let param: Vec<u8> = [b"${v:-\"".as_slice(), &[lead, b'\\'], b"\"}"].concat();
        let mut mb = Some(enc);
        assert_eq!(
            Scanner::BASH.find_matching_param_brace_in_mb(&param, 1, false, false, &mut mb),
            Some(param.len() - 1)
        );
        let mut mb = Some(enc);
        assert_eq!(
            Scanner::BASH.find_matching_param_brace_in_mb(&param, 1, true, true, &mut mb),
            Some(param.len() - 1)
        );

        let dquote: Vec<u8> = [b"\"".as_slice(), &[lead, b'\\'], b"\""].concat();
        let mut mb = Some(enc);
        assert_eq!(
            Scanner::BASH.skip_double_quoted_in_mb(&dquote, 0, false, &mut mb),
            Some(dquote.len())
        );

        // Also test trailing `}` (0x7d) inside Big5/SJIS so brace pairing doesn't misfire.
        let param_brace_trail: Vec<u8> = [b"${v:-".as_slice(), &[lead, b'}'], b"}"].concat();
        let mut mb = Some(enc);
        assert_eq!(
            Scanner::BASH.find_matching_param_brace_in_mb(
                &param_brace_trail,
                1,
                false,
                false,
                &mut mb
            ),
            Some(param_brace_trail.len() - 1)
        );
    }
}

#[test]
fn shell_input_scans_big5_and_sjis_trailing_backslash_in_comsub_and_param() {
    let opts = SyntaxOptions::for_dialect(DialectId::Bash, false);
    let view = SyntaxView::with_options(&opts);

    for (enc, lead) in [
        (MultibyteEncoding::Big5, 0xa5u8),
        (MultibyteEncoding::ShiftJis, 0x95u8),
    ] {
        // "$(echo "<lead>\")"
        let comsub: Vec<u8> = [b"\"$(echo \"".as_slice(), &[lead, b'\\'], b"\")\""].concat();
        let mut cursor = SourceCursor::new(SourceId(0), &comsub);
        let mut input = ShellInput::new(&mut cursor, view, Scanner::BASH);
        input.set_multibyte(enc);
        let mut out = Vec::new();
        let mut quoted = false;
        let mark = input.mark_start();
        let scanned = input
            .scan_atom(&mut out, &mut quoted, mark)
            .expect("big5/sjis comsub inside quotes should scan cleanly");
        assert_eq!(scanned, Some(true));
        assert_eq!(out, comsub);

        // "${v:-"<lead>\"}"
        let param: Vec<u8> = [b"\"${v:-\"".as_slice(), &[lead, b'\\'], b"\"}\""].concat();
        let mut cursor = SourceCursor::new(SourceId(0), &param);
        let mut input = ShellInput::new(&mut cursor, view, Scanner::BASH);
        input.set_multibyte(enc);
        let mut out = Vec::new();
        let mut quoted = false;
        let mark = input.mark_start();
        let scanned = input
            .scan_atom(&mut out, &mut quoted, mark)
            .expect("big5/sjis param inside quotes should scan cleanly");
        assert_eq!(scanned, Some(true));
        assert_eq!(out, param);
    }
}

#[test]
fn word_param_parses_big5_trailing_backslash_in_dquoted_inner_quoted() {
    let opts = SyntaxOptions::for_dialect(DialectId::Bash, false);
    let view = SyntaxView::with_options(&opts);
    let raw: Vec<u8> = [b"\"".as_slice(), &[0xa5, b'\\'], b"\""].concat();
    let mut interner = Interner::new();
    let mut unit = HirUnit::new(DialectId::Bash);
    let mut ctx = WordCtx::<BashWordSyntax>::new(
        SourceText::whole(SourceId(0), &raw),
        &view,
        &mut interner,
        &mut unit,
    );
    ctx.set_multibyte(MultibyteEncoding::Big5);

    let expr: WordExpr =
        parse_dquoted_param_subword(&raw, false, Span::new(SourceId(0), 0, 4), &mut ctx)
            .expect("dquoted param inner should preserve trailing 0x5c");
    assert_eq!(expr.parts.len(), 1);
    match &expr.parts[0] {
        WordPart::DoubleQuoted(inner) => {
            assert_eq!(
                inner.as_slice(),
                &[WordPart::Literal {
                    bytes: SmallBytes::from_slice(&[0xa5, b'\\']),
                    quoted: true,
                }]
            );
        }
        other => panic!("expected DoubleQuoted, got {other:?}"),
    }
}
