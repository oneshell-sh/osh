//! Compiled pattern representation with zero-allocation fast paths and Zsh/Ksh glob compiler.

mod anchors;
mod bracket;
mod cache;
pub(crate) mod char_class;
mod collsyms;
mod normalize;
mod parser;

use std::sync::Arc;

pub(crate) use anchors::{PatternAnchors, ends_with_bytes, node_bounds, starts_with_bytes};
pub use cache::compile_pattern_bytes_cached;
pub(crate) use char_class::UnicodeCharClass;
pub use parser::parse_numeric_range;

use normalize::extract_linear;

use osh_core::{DialectId, SmallBytes, SyntaxOptions};
use osh_hir::ExtGlobKind;

/// Compilation options controlling dialect-specific glob syntax and case sensitivity.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct PatternOpts {
    /// Enable Zsh `EXTENDED_GLOB` operators (`#`, `##`, `^`, `~`).
    pub extended_glob: bool,
    /// Enable Ksh / Bash `extglob` operators (`?(...)`, `*(...)`, `+(...)`, `@(...)`, `!(...)`).
    pub ksh_glob: bool,
    /// Read `(`, `|`, `)` and `<` as ordinary characters, as Bash and the `SH_GLOB` of Zsh do.
    pub sh_glob: bool,
    /// Perform ASCII case-insensitive matching (`NO_CASE_GLOB` / `nocasematch`).
    pub nocase: bool,
}

/// Adds `raw` to `out` so that a pattern matches it literally.
pub fn escape_pattern_bytes(raw: &[u8], out: &mut Vec<u8>) {
    for &b in raw {
        if matches!(
            b,
            b'*' | b'?'
                | b'['
                | b']'
                | b'\\'
                | b'('
                | b')'
                | b'|'
                | b'^'
                | b'~'
                | b'#'
                | b'<'
                | b'>'
                | b'-'
                | b'!'
        ) {
            out.push(b'\\');
        }
        out.push(b);
    }
}

impl PatternOpts {
    /// Returns the operators that patterns have in a shell with the options `syntax`.
    #[must_use]
    pub fn of(syntax: &SyntaxOptions, nocase: bool) -> Self {
        Self {
            extended_glob: syntax.extended_glob,
            ksh_glob: syntax.ksh_glob,
            sh_glob: syntax.sh_glob || syntax.dialect != DialectId::Zsh,
            nocase,
        }
    }
}

/// Bitmask constants for Zsh `disable -p` pattern operator suppression.
pub mod pattern_disable {
    pub const STAR: u16 = 1 << 0;
    pub const QMARK: u16 = 1 << 1;
    pub const BRACKET: u16 = 1 << 2;
    pub const CARET: u16 = 1 << 3;
    pub const TILDE: u16 = 1 << 4;
    pub const HASH: u16 = 1 << 5;
    pub const PAREN: u16 = 1 << 6;
    pub const LT: u16 = 1 << 7;
    pub const KSH_AT: u16 = 1 << 8;
    pub const KSH_STAR: u16 = 1 << 9;
    pub const KSH_PLUS: u16 = 1 << 10;
    pub const KSH_QMARK: u16 = 1 << 11;
    pub const KSH_BANG: u16 = 1 << 12;

    /// Builds a [`super::PatternCompileFlags::disabled_mask`] from disabled pattern operator tokens.
    #[must_use]
    pub fn mask_from_bytes<'a>(iter: impl IntoIterator<Item = &'a [u8]>) -> u16 {
        let mut mask = 0u16;
        for tok in iter {
            mask |= match tok {
                b"*" => STAR,
                b"?" => QMARK,
                b"[" => BRACKET,
                b"^" => CARET,
                b"~" => TILDE,
                b"#" => HASH,
                b"(" => PAREN,
                b"<" => LT,
                b"@(" => KSH_AT,
                b"*(" => KSH_STAR,
                b"+(" => KSH_PLUS,
                b"?(" => KSH_QMARK,
                b"!(" => KSH_BANG,
                _ => 0,
            };
        }
        mask
    }
}

/// Extended compilation flags for `disable -p` and POSIX pathname bracket rules.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct PatternCompileFlags {
    /// Bitmask of pattern operators disabled via `disable -p` (see [`pattern_disable`]).
    pub disabled_mask: u16,
    /// Enable `FNM_PATHNAME` rules during bracket parsing (a `/` invalidates `[...]`).
    pub pathname: bool,
}

/// Runtime shell environment variables referenced by Zsh named character classes
/// (`[[:IFS:]]`, `[[:IFSSPACE:]]`, `[[:WORD:]]`) and Bash locale-collated bracket ranges.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PatternEnv<'a> {
    pub ifs: &'a [u8],
    pub wordchars: &'a [u8],
    pub posix_identifiers: bool,
    /// Optional `LC_COLLATE` locale for Bash `shopt -u globasciiranges` bracket ranges.
    pub collate_locale: Option<&'a [u8]>,
}

impl Default for PatternEnv<'static> {
    fn default() -> Self {
        Self {
            ifs: b" \t\n\0",
            wordchars: b"*?_-.[]~=/&;!#$%^(){}<>",
            posix_identifiers: false,
            collate_locale: None,
        }
    }
}
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub(crate) struct ByteSet([u64; 4]);

impl ByteSet {
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self([0; 4])
    }

    #[inline]
    pub(crate) fn insert(&mut self, byte: u8) {
        self.0[usize::from(byte >> 6)] |= 1u64 << (byte & 63);
    }

    #[inline]
    pub(crate) fn insert_range(&mut self, lo: u8, hi: u8) {
        if lo <= hi {
            for b in lo..=hi {
                self.insert(b);
            }
        }
    }

    #[inline]
    pub(crate) const fn contains(&self, byte: u8) -> bool {
        (self.0[(byte >> 6) as usize] & (1u64 << (byte & 63))) != 0
    }

    #[inline]
    pub(crate) fn union_with(&mut self, other: &Self) {
        for i in 0..4 {
            self.0[i] |= other.0[i];
        }
    }

    #[inline]
    pub(crate) const fn is_ascii_only(&self) -> bool {
        self.0[2] == 0 && self.0[3] == 0
    }

    #[inline]
    pub(crate) const fn is_full(&self) -> bool {
        self.0[0] == u64::MAX
            && self.0[1] == u64::MAX
            && self.0[2] == u64::MAX
            && self.0[3] == u64::MAX
    }

    #[inline]
    pub(crate) fn singleton(byte: u8, nocase: bool) -> Self {
        let mut set = Self::empty();
        set.insert(byte);
        if nocase && byte.is_ascii_alphabetic() {
            set.insert(byte.to_ascii_lowercase());
            set.insert(byte.to_ascii_uppercase());
        }
        set
    }

    #[inline]
    pub(crate) fn ascii_digits() -> Self {
        let mut set = Self::empty();
        set.insert_range(b'0', b'9');
        set
    }

    pub(crate) fn fold_ascii_case(&mut self) {
        for b in b'a'..=b'z' {
            let upper = b.to_ascii_uppercase();
            if self.contains(b) || self.contains(upper) {
                self.insert(b);
                self.insert(upper);
            }
        }
    }

    pub(crate) fn invert(&mut self) {
        for word in &mut self.0 {
            *word = !*word;
        }
    }

    pub(crate) fn fold_ascii_lower_to_upper(&mut self) {
        for byte in b'a'..=b'z' {
            if self.contains(byte) {
                self.insert(byte.to_ascii_uppercase());
            }
        }
    }

    pub(crate) fn insert_posix_class_with_env(&mut self, name: &[u8], env: PatternEnv<'_>) -> bool {
        match name {
            b"IDENT" => {
                for b in 0u8..=255 {
                    if b.is_ascii_alphanumeric() || b == b'_' {
                        self.insert(b);
                    }
                }
                return true;
            }
            b"IFS" => {
                for &b in env.ifs {
                    self.insert(b);
                }
                return true;
            }
            b"IFSSPACE" => {
                for &b in env.ifs {
                    if matches!(b, b' ' | b'\t' | b'\n' | 0) {
                        self.insert(b);
                    }
                }
                return true;
            }
            b"WORD" => {
                for b in 0u8..=255 {
                    if b.is_ascii_alphanumeric() || env.wordchars.contains(&b) {
                        self.insert(b);
                    }
                }
                return true;
            }
            _ => {}
        }
        let pred: fn(u8) -> bool = match name {
            b"alpha" => |b| b.is_ascii_alphabetic(),
            b"digit" => |b| b.is_ascii_digit(),
            b"alnum" => |b| b.is_ascii_alphanumeric(),
            b"space" => |b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
            b"blank" => |b| matches!(b, b' ' | b'\t'),
            b"lower" => |b| b.is_ascii_lowercase(),
            b"upper" => |b| b.is_ascii_uppercase(),
            b"xdigit" => |b| b.is_ascii_hexdigit(),
            b"cntrl" => |b| b.is_ascii_control(),
            b"graph" => |b| b.is_ascii_graphic(),
            b"print" => |b| b.is_ascii_graphic() || b == b' ',
            b"punct" => |b| b.is_ascii_punctuation(),
            b"ascii" => |b| b.is_ascii(),
            b"word" => |b| b.is_ascii_alphanumeric() || b == b'_',
            _ => return false,
        };
        for b in 0u8..=255 {
            if pred(b) {
                self.insert(b);
            }
        }
        true
    }
}

/// Linear atom used by the zero-allocation O(N) two-pointer matcher for standard globs.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum LinearAtom {
    Byte(u8),
    AnyByte,
    Class(ByteSet),
    Star,
}

/// Case-matching mode controlled by Zsh `(#i)`, `(#I)`, and `(#l)` globbing flags.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum CaseMode {
    Sensitive,
    Insensitive,
    LowerMatchesUpper,
}

/// AST node inside a compiled [`GlobProgram`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum GlobNode {
    Seq(Vec<GlobNode>),
    Literal(SmallBytes),
    LiteralCase {
        bytes: SmallBytes,
        mode: CaseMode,
    },
    AnyByte,
    CharClass(ByteSet),
    UnicodeClass(Box<UnicodeCharClass>),
    Star,
    Alt(Vec<GlobNode>),
    Capture {
        slot: u16,
        inner: Box<GlobNode>,
    },
    Repeat {
        inner: Box<GlobNode>,
        min: u8,
        max: Option<u8>,
    },
    Negate(Box<GlobNode>),
    Exclude {
        include: Box<GlobNode>,
        excludes: Vec<GlobNode>,
    },
    Approx {
        max_errors: u8,
        inner: Box<GlobNode>,
    },
    NumericRange {
        start: Option<u64>,
        end: Option<u64>,
    },
    StartAnchor,
    EndAnchor,
    NeverMatch,
}

/// Compiled general glob program supporting POSIX, Bash/Ksh extglob, and Zsh `EXTENDED_GLOB`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct GlobProgram {
    pub(crate) root: GlobNode,
    pub(crate) linear: Option<Vec<LinearAtom>>,
    pub(crate) anchors: Box<PatternAnchors>,
    pub(crate) nocase: bool,
    pub(crate) multibyte: bool,
    pub(crate) period: bool,
    pub(crate) pathname: bool,
    pub(crate) has_anchors: bool,
    pub(crate) capture_count: u16,
}

impl GlobProgram {
    pub(crate) fn from_node(root: GlobNode, nocase: bool) -> Self {
        Self::from_node_with_captures(root, nocase, 0)
    }

    pub(crate) fn from_node_with_captures(
        root: GlobNode,
        nocase: bool,
        capture_count: u16,
    ) -> Self {
        let linear = extract_linear(&root);
        let anchors = Box::new(PatternAnchors::from_node(&root, nocase, false));
        let has_anchors = crate::matcher::engine::contains_anchors(&root);
        Self {
            root,
            linear,
            anchors,
            nocase,
            multibyte: false,
            period: false,
            pathname: false,
            has_anchors,
            capture_count,
        }
    }

    pub(crate) fn set_multibyte(&mut self, multibyte: bool) {
        if self.multibyte != multibyte {
            self.multibyte = multibyte;
            if multibyte
                && let Some(ref atoms) = self.linear
                && atoms.iter().any(|a| match a {
                    LinearAtom::Byte(b) => *b >= 0x80,
                    LinearAtom::Class(s) => !s.is_ascii_only(),
                    LinearAtom::AnyByte | LinearAtom::Star => false,
                })
            {
                self.linear = None;
            }
            *self.anchors = PatternAnchors::from_node(&self.root, self.nocase, multibyte);
        }
    }

    pub(crate) fn set_period(&mut self, period: bool) {
        if self.period != period {
            self.period = period;
            if period {
                self.linear = None;
            }
        }
    }

    pub(crate) fn set_pathname(&mut self, pathname: bool) {
        if self.pathname != pathname {
            self.pathname = pathname;
            if pathname {
                self.linear = None;
            }
        }
    }

    /// Returns `true` if the compiled program uses case-insensitive ASCII matching.
    #[inline]
    #[must_use]
    pub const fn is_nocase(&self) -> bool {
        self.nocase
    }
}

/// Compiled shell pattern with specialized zero-allocation fast paths.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Pattern {
    /// Exact byte match (O(1) zero-copy `strip_prefix_bytes` / `strip_suffix_bytes`).
    Literal(SmallBytes),
    /// Leading wildcard followed by literal suffix (`*suffix`).
    PrefixWildcard { suffix: SmallBytes },
    /// Literal prefix followed by trailing wildcard (`prefix*`).
    SuffixWildcard { prefix: SmallBytes },
    /// Literal substring surrounded by wildcards (`*mid*`).
    Contains(SmallBytes),
    /// General compiled glob program.
    Glob(Arc<GlobProgram>),
}

/// Alias matching the MIR specification name (`osh_pattern::CompiledPattern`).
pub type CompiledPattern = Pattern;

impl Pattern {
    /// Enables or disables UTF-8 multibyte semantics for `?` matching and split boundaries.
    #[must_use]
    pub fn with_multibyte(self, multibyte: bool) -> Self {
        if !multibyte {
            return self;
        }
        match self {
            Self::Glob(mut prog) => {
                Arc::make_mut(&mut prog).set_multibyte(true);
                Self::Glob(prog)
            }
            Self::PrefixWildcard { suffix } if !suffix.as_bytes().is_ascii() => {
                let root = GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(suffix)]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(Arc::new(prog))
            }
            Self::SuffixWildcard { prefix } if !prefix.as_bytes().is_ascii() => {
                let root = GlobNode::Seq(vec![GlobNode::Literal(prefix), GlobNode::Star]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(Arc::new(prog))
            }
            Self::Contains(mid) if !mid.as_bytes().is_ascii() => {
                let root =
                    GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(Arc::new(prog))
            }
            other => other,
        }
    }

    /// Enables or disables `FNM_PERIOD` (leading `.` must be matched by an explicit `.`).
    #[must_use]
    pub fn with_period(self, period: bool) -> Self {
        if !period {
            return self;
        }
        let mut prog = match self {
            Self::Literal(_) => return self,
            Self::PrefixWildcard { suffix } => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(suffix)]),
                false,
            )),
            Self::SuffixWildcard { prefix } => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Literal(prefix), GlobNode::Star]),
                false,
            )),
            Self::Contains(mid) => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]),
                false,
            )),
            Self::Glob(prog) => prog,
        };
        Arc::make_mut(&mut prog).set_period(true);
        Self::Glob(prog)
    }

    /// Enables or disables `FNM_PATHNAME` (`*`, `?`, `[...]` cannot match `/`).
    #[must_use]
    pub fn with_pathname(self, pathname: bool) -> Self {
        if !pathname {
            return self;
        }
        let mut prog = match self {
            Self::Literal(_) => return self,
            Self::PrefixWildcard { suffix } => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(suffix)]),
                false,
            )),
            Self::SuffixWildcard { prefix } => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Literal(prefix), GlobNode::Star]),
                false,
            )),
            Self::Contains(mid) => Arc::new(GlobProgram::from_node(
                GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]),
                false,
            )),
            Self::Glob(prog) => prog,
        };
        Arc::make_mut(&mut prog).set_pathname(true);
        Self::Glob(prog)
    }
}

/// Compiles raw pattern bytes into a [`Pattern`], classifying literal, prefix,
/// suffix, and contains patterns into specialized fast-path variants.
#[must_use]
pub fn compile_pattern_bytes(pat: &[u8], opts: PatternOpts) -> Pattern {
    compile_pattern_bytes_with_env(pat, opts, PatternEnv::default())
}

/// Compiles raw pattern bytes using runtime `IFS`/`WORDCHARS` for Zsh named classes.
#[must_use]
pub fn compile_pattern_bytes_with_env(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
) -> Pattern {
    compile_pattern_bytes_full(pat, opts, env, PatternCompileFlags::default())
}

/// Compiles raw pattern bytes with runtime `IFS`/`WORDCHARS` and `SH_GLOB`/`disable -p` flags.
#[must_use]
pub fn compile_pattern_bytes_full(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
    flags: PatternCompileFlags,
) -> Pattern {
    compile_pattern_bytes_cached(pat, opts, env, flags, false)
}

pub(super) fn wrap_extglob(kind: ExtGlobKind, inner: GlobNode) -> GlobNode {
    match kind {
        ExtGlobKind::ZeroOrOne => GlobNode::Repeat {
            inner: Box::new(inner),
            min: 0,
            max: Some(1),
        },
        ExtGlobKind::ZeroOrMore => GlobNode::Repeat {
            inner: Box::new(inner),
            min: 0,
            max: None,
        },
        ExtGlobKind::OneOrMore => GlobNode::Repeat {
            inner: Box::new(inner),
            min: 1,
            max: None,
        },
        ExtGlobKind::ExactlyOne => GlobNode::Repeat {
            inner: Box::new(inner),
            min: 1,
            max: Some(1),
        },
        ExtGlobKind::Not => GlobNode::Negate(Box::new(inner)),
    }
}
