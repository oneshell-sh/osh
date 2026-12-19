#![forbid(unsafe_code)]

//! Bash 5.x and POSIX `sh` lexer and recursive-descent parser lowering directly
//! into verified [`osh_hir::HirUnit`].

pub mod arith;
pub mod compound;
pub mod cond;
pub mod lexer;
pub mod param;
pub mod parser;
pub mod scan;
pub mod word;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{ArithId, HirUnit, RuntimeParser, VarRef, WordId, WordPart};

use crate::parser::BashParser;

/// Stateless Bash 5.x / POSIX dialect frontend implementing [`DialectFrontend`].
///
/// Inspects `view.options.dialect` to select between Bash 5.x extensions
/// (`DialectId::Bash`) and strict POSIX mode (`DialectId::Posix`).
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct BashFrontend;

impl BashFrontend {
    /// Creates a new [`BashFrontend`] instance.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl DialectFrontend for BashFrontend {
    fn parse_next_unit(
        &self,
        cursor: &mut SourceCursor<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
    ) -> Result<Option<HirUnit>, Diagnostic> {
        let start_pos = cursor.pos();
        let dialect = match view.options.dialect {
            DialectId::Posix => DialectId::Posix,
            _ => DialectId::Bash,
        };
        let mut unit = HirUnit::new(dialect);
        let root = {
            let mut parser = BashParser::new(cursor, *view, interner, &mut unit, dialect);
            parser.parse_top_unit()
        };
        let root = root.map_err(|diag| diag.located_in(cursor.bytes()));
        let root = root.inspect_err(|diag| {
            if diag.discards_line {
                cursor.set_pos(diag.span.start as usize);
                let _ = cursor.read_line();
            }
        })?;
        let Some(root_id) = root else {
            return Ok(None);
        };
        let end_pos = cursor.pos().max(start_pos);
        let line_base = cursor.line_at_pos(start_pos);
        let full_bytes = cursor.bytes();
        unit.source_byte_base = start_pos as u32;
        unit.source_line_base = line_base;
        let slice_end = end_pos.min(full_bytes.len());
        let slice_start = start_pos.min(slice_end);
        let slice = &full_bytes[slice_start..slice_end];
        unit.source = Some(SmallBytes::from_slice(slice));
        unit.set_root(root_id);
        Ok(Some(unit))
    }
}

/// Parses all top-level command units from `source` using [`BashFrontend`].
///
/// # Errors
///
/// Returns [`Diagnostic`] on the first lexical or grammatical error encountered.
pub fn parse_bash_all(
    source: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
) -> Result<Vec<HirUnit>, Diagnostic> {
    let frontend = BashFrontend::new();
    let mut cursor = SourceCursor::new(source_id, source);
    let mut units = Vec::new();
    while let Some(unit) = frontend.parse_next_unit(&mut cursor, view, interner)? {
        units.push(unit);
    }
    Ok(units)
}

/// Parses an already-expanded Bash/POSIX arithmetic expression into a standalone [`HirUnit`].
///
/// # Errors
///
/// Returns an error message when `input` is not a valid arithmetic expression.
pub fn parse_arith_str(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    input: &[u8],
) -> Result<(HirUnit, ArithId), String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let span = Span::new(SourceId(0), 0, input.len() as u32);
    let id = arith::parse_expanded(input, span, &mut wctx).map_err(|d| d.message)?;
    Ok((unit, id))
}

/// Runtime parsing in the Bash dialect.
pub const RUNTIME_PARSER: RuntimeParser = RuntimeParser {
    arith: parse_arith_str,
    var_ref: parse_var_ref,
    text: parse_text,
    commands: check_commands,
};

/// Checks that `text` is a list of complete commands.
///
/// # Errors
///
/// Returns the first syntax error.
pub fn check_commands(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
) -> Result<(), String> {
    let view = SyntaxView::with_options(opts);
    let mut cursor = SourceCursor::new(SourceId(0), text);
    loop {
        match BashFrontend::new().parse_next_unit(&mut cursor, &view, interner) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(diag) => return Err(diag.message),
        }
    }
}

/// Parses `text` as one parameter reference, or returns `None` if it is anything else.
///
/// # Errors
///
/// Returns an error message if the subscript is malformed.
pub fn parse_var_ref(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
) -> Result<Option<VarRef>, String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let span = Span::new(SourceId(0), 0, text.len() as u32);
    let parsed = param::parse_var_ref(text, span, &mut wctx).map_err(|d| d.message)?;
    Ok(parsed.map(|param| VarRef {
        unit,
        param,
        len: text.len(),
    }))
}

/// Parses `text` like a here-document, for values whose expansions have yet to be done.
///
/// # Errors
///
/// Returns an error message if an expansion in `text` is malformed.
pub fn parse_text(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
    quoted: bool,
) -> Result<(HirUnit, WordId), String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let span = Span::new(SourceId(0), 0, text.len() as u32);
    let mut word = word::parse_heredoc_word(text, span, &mut wctx).map_err(|d| d.message)?;
    if quoted {
        let parts = std::mem::take(&mut word.parts).into_vec();
        word.parts.push(WordPart::DoubleQuoted(parts));
    }
    let id = unit.alloc_word(word, span);
    Ok((unit, id))
}

#[cfg(test)]
mod tests {
    use osh_hir::{Stmt, verify_hir};

    use super::*;

    #[test]
    fn bash_frontend_parses_verified_hir_units() {
        let mut interner = Interner::new();
        let opts = SyntaxOptions::for_dialect(DialectId::Bash, false);
        let view = SyntaxView::with_options(&opts);
        let src = b"coproc MYPROC { cat; }\n\
            declare -A m=([k1]=v1 [k2]=v2)\n\
            echo ${var@Q} ${!pfx_*} ${s^^[a-z]} ${ x=1; echo $x; }\n\
            case ab in a*) echo 1 ;& *b) echo 2 ;;& esac\n\
            for (( i = 0; i < 3; i++ )); do (( i += 1 )); done\n";
        let units = parse_bash_all(src, SourceId(0), &view, &mut interner).unwrap();
        assert_eq!(units.len(), 5);
        for u in &units {
            assert_eq!(u.dialect, DialectId::Bash);
            assert_eq!(verify_hir(u), Ok(()));
        }
        assert!(matches!(
            units[0].stmt(units[0].root),
            Some((Stmt::Coproc { name: Some(_), .. }, _))
        ));
    }

    #[test]
    fn posix_frontend_rejects_bash_only_syntax() {
        let mut interner = Interner::new();
        let opts = SyntaxOptions::for_dialect(DialectId::Posix, false);
        let view = SyntaxView::with_options(&opts);
        assert!(parse_bash_all(b"cat <<< hi\n", SourceId(0), &view, &mut interner).is_err());
        assert!(parse_bash_all(b"cat <(echo hi)\n", SourceId(0), &view, &mut interner).is_err());
        let units = parse_bash_all(b"echo {a,b}\n", SourceId(0), &view, &mut interner).unwrap();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].dialect, DialectId::Posix);
        assert_eq!(verify_hir(&units[0]), Ok(()));
    }
}
