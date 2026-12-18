//! Compiled pattern representation with zero-allocation fast paths and Zsh/Ksh glob compiler.

mod anchors;
pub(crate) mod char_class;
mod parser;

pub(crate) use anchors::{PatternAnchors, ends_with_bytes, starts_with_bytes};
pub(crate) use char_class::UnicodeCharClass;

use osh_core::SmallBytes;
use osh_hir::{CharClassItem, ExtGlobKind, GlobPart, HirUnit, WordExpr, WordId, WordPart};

/// Compilation options controlling dialect-specific glob syntax and case sensitivity.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct PatternOpts {
    /// Enable Zsh `EXTENDED_GLOB` operators (`#`, `##`, `^`, `~`).
    pub extended_glob: bool,
    /// Enable Ksh / Bash `extglob` operators (`?(...)`, `*(...)`, `+(...)`, `@(...)`, `!(...)`).
    pub ksh_glob: bool,
    /// Perform ASCII case-insensitive matching (`NO_CASE_GLOB` / `nocasematch`).
    pub nocase: bool,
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

/// Extended compilation flags for Zsh `SH_GLOB` and `disable -p` operator suppression.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct PatternCompileFlags {
    /// Disable Zsh `(a|b)` grouping and `<m-n>` numeric range globbing (`SH_GLOB`).
    pub sh_glob: bool,
    /// Bitmask of pattern operators disabled via `disable -p` (see [`pattern_disable`]).
    pub disabled_mask: u16,
}

/// Runtime shell environment variables referenced by Zsh named character classes
/// (`[[:IFS:]]`, `[[:IFSSPACE:]]`, `[[:WORD:]]`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PatternEnv<'a> {
    pub ifs: &'a [u8],
    pub wordchars: &'a [u8],
    pub posix_identifiers: bool,
}

impl Default for PatternEnv<'static> {
    fn default() -> Self {
        Self {
            ifs: b" \t\n\0",
            wordchars: b"*?_-.[]~=/&;!#$%^(){}<>",
            posix_identifiers: false,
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

    pub(crate) fn insert_posix_class(&mut self, name: &[u8]) -> bool {
        self.insert_posix_class_with_env(name, PatternEnv::default())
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

/// AST node inside a compiled [`GlobProgram`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum GlobNode {
    Seq(Vec<GlobNode>),
    Literal(SmallBytes),
    AnyByte,
    CharClass(ByteSet),
    UnicodeClass(Box<UnicodeCharClass>),
    Star,
    Alt(Vec<GlobNode>),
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
    NumericRange {
        start: Option<u64>,
        end: Option<u64>,
    },
    StartAnchor,
    EndAnchor,
}

/// Compiled general glob program supporting POSIX, Bash/Ksh extglob, and Zsh `EXTENDED_GLOB`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct GlobProgram {
    pub(crate) root: GlobNode,
    pub(crate) linear: Option<Vec<LinearAtom>>,
    pub(crate) anchors: Box<PatternAnchors>,
    pub(crate) nocase: bool,
    pub(crate) multibyte: bool,
}

impl GlobProgram {
    pub(crate) fn from_node(root: GlobNode, nocase: bool) -> Self {
        let linear = extract_linear(&root);
        let anchors = Box::new(PatternAnchors::from_node(&root, nocase, false));
        Self {
            root,
            linear,
            anchors,
            nocase,
            multibyte: false,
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
    Glob(GlobProgram),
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
                prog.set_multibyte(true);
                Self::Glob(prog)
            }
            Self::PrefixWildcard { suffix } if !suffix.as_bytes().is_ascii() => {
                let root = GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(suffix)]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(prog)
            }
            Self::SuffixWildcard { prefix } if !prefix.as_bytes().is_ascii() => {
                let root = GlobNode::Seq(vec![GlobNode::Literal(prefix), GlobNode::Star]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(prog)
            }
            Self::Contains(mid) if !mid.as_bytes().is_ascii() => {
                let root =
                    GlobNode::Seq(vec![GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]);
                let mut prog = GlobProgram::from_node(root, false);
                prog.set_multibyte(true);
                Self::Glob(prog)
            }
            other => other,
        }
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
    let root = normalize_node(parser::parse_pattern_bytes(pat, opts, env, flags));
    classify_node(root, opts.nocase)
}

/// Compiles structured [`GlobPart`] operators into a [`Pattern`].
///
/// For `WordId`-referencing operators (`ExtGlob`, `ZshNegate`, `ZshExclude`, `ZshRepeat`),
/// prefer [`compile_glob_parts_in_unit`] when a [`HirUnit`] is available.
#[must_use]
pub fn compile_glob_parts(parts: &[GlobPart], opts: PatternOpts) -> Pattern {
    let nodes = compile_parts_list(None, parts, opts);
    let root = normalize_node(GlobNode::Seq(nodes));
    classify_node(root, opts.nocase)
}

/// Compiles structured [`GlobPart`] operators with full [`HirUnit`] resolution
/// for nested `WordId` operands.
#[must_use]
pub fn compile_glob_parts_in_unit(
    unit: &HirUnit,
    parts: &[GlobPart],
    opts: PatternOpts,
) -> Pattern {
    let nodes = compile_parts_list(Some(unit), parts, opts);
    let root = normalize_node(GlobNode::Seq(nodes));
    classify_node(root, opts.nocase)
}

/// Compiles a HIR [`WordExpr`] into a [`Pattern`], keeping literal segments unescaped
/// and compiling [`WordPart::Glob`] segments into structured glob nodes.
#[must_use]
pub fn compile_word_expr_in_unit(unit: &HirUnit, word: &WordExpr, opts: PatternOpts) -> Pattern {
    let root = normalize_node(compile_word_expr_node(unit, word, opts));
    classify_node(root, opts.nocase)
}

fn compile_word_expr_node(unit: &HirUnit, word: &WordExpr, opts: PatternOpts) -> GlobNode {
    let mut nodes = Vec::with_capacity(word.parts.len());
    for part in &word.parts {
        push_word_part(unit, part, opts, &mut nodes);
    }
    GlobNode::Seq(nodes)
}

fn push_word_part(unit: &HirUnit, part: &WordPart, opts: PatternOpts, out: &mut Vec<GlobNode>) {
    match part {
        WordPart::Literal { bytes, .. } if !bytes.is_empty() => {
            out.push(GlobNode::Literal(bytes.clone()));
        }
        WordPart::DoubleQuoted(inner) => {
            for sub in inner {
                push_word_part(unit, sub, opts, out);
            }
        }
        WordPart::Glob(gp) => {
            if let Some(node) = compile_single_glob_part(Some(unit), gp, opts) {
                out.push(node);
            }
        }
        _ => {}
    }
}

fn compile_word_id(unit: Option<&HirUnit>, id: WordId, opts: PatternOpts) -> GlobNode {
    let Some(hir) = unit else {
        return GlobNode::Literal(SmallBytes::empty());
    };
    hir.word(id)
        .map_or(GlobNode::Literal(SmallBytes::empty()), |(w, _)| {
            normalize_node(compile_word_expr_node(hir, w, opts))
        })
}

fn compile_parts_list(
    unit: Option<&HirUnit>,
    parts: &[GlobPart],
    opts: PatternOpts,
) -> Vec<GlobNode> {
    parts
        .iter()
        .filter_map(|part| compile_single_glob_part(unit, part, opts))
        .collect()
}

fn compile_single_glob_part(
    unit: Option<&HirUnit>,
    part: &GlobPart,
    opts: PatternOpts,
) -> Option<GlobNode> {
    match part {
        GlobPart::Star | GlobPart::GlobStar | GlobPart::GlobStarFollow => Some(GlobNode::Star),
        GlobPart::Question => Some(GlobNode::AnyByte),
        GlobPart::CharClass { negated, items } => {
            let mut set = ByteSet::empty();
            for item in items {
                match item {
                    CharClassItem::Byte(b) => set.insert(*b),
                    CharClassItem::Range(lo, hi) => set.insert_range(*lo, *hi),
                    CharClassItem::Named(name) => {
                        let _ = set.insert_posix_class(name.as_bytes());
                    }
                }
            }
            if opts.nocase {
                set.fold_ascii_case();
            }
            if *negated {
                set.invert();
            }
            Some(GlobNode::CharClass(set))
        }
        GlobPart::ZshNumericRange { start, end } => Some(GlobNode::NumericRange {
            start: *start,
            end: *end,
        }),
        GlobPart::ExtGlob { kind, patterns } => {
            let branches: Vec<GlobNode> = patterns
                .iter()
                .map(|&id| compile_word_id(unit, id, opts))
                .collect();
            Some(wrap_extglob(*kind, normalize_node(GlobNode::Alt(branches))))
        }
        GlobPart::ZshNegate(id) => {
            Some(GlobNode::Negate(Box::new(compile_word_id(unit, *id, opts))))
        }
        GlobPart::ZshExclude { include, exclude } => Some(GlobNode::Exclude {
            include: Box::new(compile_word_id(unit, *include, opts)),
            excludes: vec![compile_word_id(unit, *exclude, opts)],
        }),
        GlobPart::ZshRepeat {
            pattern,
            one_or_more,
        } => Some(GlobNode::Repeat {
            inner: Box::new(compile_word_id(unit, *pattern, opts)),
            min: u8::from(*one_or_more),
            max: None,
        }),
        GlobPart::ZshQualifiers(_) => None,
    }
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
        ExtGlobKind::ExactlyOne => inner,
        ExtGlobKind::Not => GlobNode::Negate(Box::new(inner)),
    }
}

fn can_fast_path(bytes: &[u8], nocase: bool) -> bool {
    !nocase || !bytes.iter().any(u8::is_ascii_alphabetic)
}

fn classify_node(root: GlobNode, nocase: bool) -> Pattern {
    match &root {
        GlobNode::Literal(lit) if can_fast_path(lit.as_bytes(), nocase) => {
            return Pattern::Literal(lit.clone());
        }
        GlobNode::Star => {
            return Pattern::PrefixWildcard {
                suffix: SmallBytes::empty(),
            };
        }
        GlobNode::Seq(nodes) => match nodes.as_slice() {
            [] => return Pattern::Literal(SmallBytes::empty()),
            [GlobNode::Star, GlobNode::Literal(suffix)]
                if can_fast_path(suffix.as_bytes(), nocase) =>
            {
                return Pattern::PrefixWildcard {
                    suffix: suffix.clone(),
                };
            }
            [GlobNode::Literal(prefix), GlobNode::Star]
                if can_fast_path(prefix.as_bytes(), nocase) =>
            {
                return Pattern::SuffixWildcard {
                    prefix: prefix.clone(),
                };
            }
            [GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]
                if can_fast_path(mid.as_bytes(), nocase) =>
            {
                return Pattern::Contains(mid.clone());
            }
            _ => {}
        },
        _ => {}
    }
    Pattern::Glob(GlobProgram::from_node(root, nocase))
}

fn push_normalized_seq_item(node: GlobNode, lit_buf: &mut Vec<u8>, flat: &mut Vec<GlobNode>) {
    match node {
        GlobNode::Literal(b) => lit_buf.extend_from_slice(b.as_bytes()),
        GlobNode::Seq(inner) => {
            for sub in inner {
                push_normalized_seq_item(sub, lit_buf, flat);
            }
        }
        GlobNode::Star => {
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(lit_buf)));
                lit_buf.clear();
            }
            if !matches!(flat.last(), Some(GlobNode::Star)) {
                flat.push(GlobNode::Star);
            }
        }
        other => {
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(lit_buf)));
                lit_buf.clear();
            }
            flat.push(other);
        }
    }
}

fn normalize_node(node: GlobNode) -> GlobNode {
    match node {
        GlobNode::Seq(nodes) => {
            let mut flat = Vec::with_capacity(nodes.len());
            let mut lit_buf = Vec::new();
            for raw in nodes {
                push_normalized_seq_item(normalize_node(raw), &mut lit_buf, &mut flat);
            }
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(&lit_buf)));
            }
            match flat.len() {
                0 => GlobNode::Literal(SmallBytes::empty()),
                1 => flat.pop().expect("len == 1"),
                _ => GlobNode::Seq(flat),
            }
        }
        GlobNode::Alt(branches) => {
            let mut normalized: Vec<GlobNode> = branches.into_iter().map(normalize_node).collect();
            if normalized.len() == 1 {
                normalized.pop().expect("len == 1")
            } else {
                GlobNode::Alt(normalized)
            }
        }
        GlobNode::Repeat { inner, min, max } => GlobNode::Repeat {
            inner: Box::new(normalize_node(*inner)),
            min,
            max,
        },
        GlobNode::Negate(inner) => GlobNode::Negate(Box::new(normalize_node(*inner))),
        GlobNode::Exclude { include, excludes } => GlobNode::Exclude {
            include: Box::new(normalize_node(*include)),
            excludes: excludes.into_iter().map(normalize_node).collect(),
        },
        other => other,
    }
}

fn extract_linear(root: &GlobNode) -> Option<Vec<LinearAtom>> {
    let mut out = Vec::new();
    collect_linear(root, &mut out)?;
    Some(out)
}

fn collect_linear(node: &GlobNode, out: &mut Vec<LinearAtom>) -> Option<()> {
    match node {
        GlobNode::Literal(b) => {
            out.extend(b.as_bytes().iter().copied().map(LinearAtom::Byte));
            Some(())
        }
        GlobNode::AnyByte => {
            out.push(LinearAtom::AnyByte);
            Some(())
        }
        GlobNode::CharClass(set) => {
            out.push(LinearAtom::Class(*set));
            Some(())
        }
        GlobNode::Star => {
            if !matches!(out.last(), Some(LinearAtom::Star)) {
                out.push(LinearAtom::Star);
            }
            Some(())
        }
        GlobNode::Seq(nodes) => {
            for n in nodes {
                collect_linear(n, out)?;
            }
            Some(())
        }
        GlobNode::Alt(_)
        | GlobNode::UnicodeClass(_)
        | GlobNode::Repeat { .. }
        | GlobNode::Negate(_)
        | GlobNode::Exclude { .. }
        | GlobNode::NumericRange { .. }
        | GlobNode::StartAnchor
        | GlobNode::EndAnchor => None,
    }
}
