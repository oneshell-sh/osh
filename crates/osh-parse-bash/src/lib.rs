#![forbid(unsafe_code)]

//! Bash 5.x and POSIX `sh` lexer and recursive-descent parser lowering directly
//! into verified [`osh_hir::HirUnit`].

pub mod arith;
pub mod compound;
pub mod lexer;
pub mod param;
pub mod parser;
pub mod word;

use osh_core::{DialectId, Interner, SourceId, SyntaxOptions};
use osh_frontend::grammar::Grammar;
use osh_frontend::runtime::{self, finish_unit};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{ArithId, HirUnit, RuntimeParser, VarRef};

use crate::parser::BashParser;
use crate::word::Bash;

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
        let start = cursor.pos();
        let mut unit = HirUnit::new(match view.options.dialect {
            DialectId::Posix => DialectId::Posix,
            _ => DialectId::Bash,
        });
        let root = BashParser::new(cursor, *view, interner, &mut unit)
            .parse_top_unit()
            .map_err(|diag| diag.located_in(cursor.bytes()))
            .inspect_err(|diag| {
                if diag.discards_line {
                    cursor.set_pos(diag.span.start as usize);
                    cursor.read_line();
                }
            })?;
        let Some(root) = root else {
            return Ok(None);
        };
        finish_unit(&mut unit, root, cursor, start);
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
    runtime::parse_all::<BashFrontend>(source, source_id, view, interner)
}

/// Parses an arithmetic expression whose expansions have been done.
///
/// # Errors
///
/// Returns an error message when `input` is not a valid arithmetic expression.
pub fn parse_arith_str(
    interner: &mut Interner,
    options: &SyntaxOptions,
    input: &[u8],
) -> Result<(HirUnit, ArithId), String> {
    runtime::parse_standalone(interner, options, input, |span, ctx| {
        arith::parse_expanded(input, span, ctx)
    })
}

/// Runtime parsing in the Bash dialect.
pub const RUNTIME_PARSER: RuntimeParser = RuntimeParser {
    arith: parse_arith_str,
    var_ref: parse_var_ref,
    text: runtime::parse_text::<Bash>,
    commands: runtime::check_commands::<BashFrontend>,
};

/// Parses `text` as one parameter reference, or returns `None` if it is anything else.
///
/// # Errors
///
/// Returns an error message if the subscript is malformed.
pub fn parse_var_ref(
    interner: &mut Interner,
    options: &SyntaxOptions,
    text: &[u8],
) -> Result<Option<VarRef>, String> {
    let (unit, param) = runtime::parse_standalone(interner, options, text, |span, ctx| {
        param::parse_var_ref(text, span, ctx)
    })?;
    Ok(param.map(|param| VarRef {
        unit,
        param,
        len: text.len(),
    }))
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
