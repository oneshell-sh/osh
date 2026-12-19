//! Parsing of shell text that only exists at run time.

use osh_core::{Interner, SyntaxOptions};

use crate::ids::{ArithId, WordId};
use crate::stmt::HirUnit;
use crate::word::ParamExpand;

/// A parameter reference read from text, such as the value used by `${(P)ref}` or `${!ref}`.
#[derive(Clone, Debug)]
pub struct VarRef {
    /// Owns the expressions in the subscript.
    pub unit: HirUnit,
    /// Only the target and the subscript are set.
    pub param: ParamExpand,
    /// How many bytes of the text belong to the reference.
    pub len: usize,
}

/// Parses an arithmetic expression.
pub type ParseArith =
    fn(&mut Interner, &SyntaxOptions, &[u8]) -> Result<(HirUnit, ArithId), String>;

/// Parses the parameter reference at the start of the text, if there is one.
pub type ParseVarRef = fn(&mut Interner, &SyntaxOptions, &[u8]) -> Result<Option<VarRef>, String>;

/// Parses text whose expansions have yet to be done, as in the value of `${(e)var}`.
///
/// The text reads like a here-document: quotes are ordinary characters and only `$`, `` ` `` and
/// `\\` are special. If `quoted` is `false`, the expansions split into words.
pub type ParseText =
    fn(&mut Interner, &SyntaxOptions, &[u8], quoted: bool) -> Result<(HirUnit, WordId), String>;

/// Checks that the text is a list of complete commands.
pub type CheckCommands = fn(&mut Interner, &SyntaxOptions, &[u8]) -> Result<(), String>;

/// The parts of a frontend that the VM needs while running.
#[derive(Copy, Clone, Debug)]
pub struct RuntimeParser {
    pub arith: ParseArith,
    pub var_ref: ParseVarRef,
    pub text: ParseText,
    pub commands: CheckCommands,
}
