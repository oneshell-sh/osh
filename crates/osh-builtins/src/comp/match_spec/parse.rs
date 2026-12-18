//! Parser and validator for Zsh `compadd -M` match specifications.
//!
//! Produces exact Zsh 5.9.2 diagnostic strings (`unknown match specification character`,
//! `missing patterns`, `unterminated character class`, `missing word pattern`).

/// Anchor/scope kind of one match specification rule.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MatchAnchorKind {
    /// `m:` / `M:` — anywhere in line and word.
    Mid,
    /// `l:` / `L:` — left-anchored (`l:lanchor|lpat=wpat` or `l:lanchor||ranchor=wpat`).
    Left,
    /// `r:` / `R:` — right-anchored (`r:lpat|ranchor=wpat` or `r:lanchor||ranchor=wpat`).
    Right,
    /// `b:` / `B:` — anchored at beginning of word (`b:lpat=wpat`).
    Begin,
    /// `e:` / `E:` — anchored at end of word (`e:lpat=wpat`).
    End,
}

/// One pattern element in a match-spec pattern (`?`, literal, `[...]`, or `{...}`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum CharPattern {
    /// `?` matches any single character.
    Any,
    /// Exact literal byte/char.
    Lit(u8),
    /// `[...]` or `[^...]` character class (does not form positional correspondence).
    Class { negated: bool, members: Vec<u8> },
    /// `{...}` equivalence class (positional correspondence between `lpat` and `wpat`).
    Equiv(Vec<u8>),
}

impl CharPattern {
    /// Tests whether byte `b` matches this pattern atom.
    #[must_use]
    pub(crate) fn matches(&self, b: u8) -> bool {
        match self {
            Self::Any => true,
            Self::Lit(c) => *c == b,
            Self::Class { negated, members } => {
                let hit = members.contains(&b);
                if *negated { !hit } else { hit }
            }
            Self::Equiv(members) => members.contains(&b),
        }
    }

    /// Returns the 0-based equivalence index if `self` is `Equiv` and contains `b`.
    #[must_use]
    pub(crate) fn equiv_index(&self, b: u8) -> Option<usize> {
        match self {
            Self::Equiv(members) => members.iter().position(|&c| c == b),
            _ => None,
        }
    }
}

/// Right-hand word pattern (`=wpat`) of a match specification.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum WordPat {
    /// `*` — wildcard matching chars that do NOT match the rule's anchor.
    Star,
    /// `**` — wildcard matching ANY chars (may cross anchors).
    DoubleStar,
    /// Explicit sequence of pattern atoms (may be empty, e.g. `M:_=`).
    Atoms(Vec<CharPattern>),
}

/// One compiled Zsh match-specification rule.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct MatchSpec {
    pub kind: MatchAnchorKind,
    /// True for uppercase (`M`, `L`, `R`, `B`, `E`): matched line text is preserved in match.
    pub preserve_line: bool,
    /// Optional left anchor (`l:lanchor|...` or `r:lanchor||ranchor=...`).
    pub lanchor: Vec<CharPattern>,
    /// Optional right anchor (`r:lpat|ranchor=...` or `l:lanchor||ranchor=...`).
    pub ranchor: Vec<CharPattern>,
    /// True if `||` double-pipe anchor syntax was used.
    pub double_anchor: bool,
    /// Line pattern (`lpat`).
    pub lpat: Vec<CharPattern>,
    /// Word pattern (`wpat`).
    pub wpat: WordPat,
}

/// Sequence of match specs parsed from one or more `-M` flags.
#[derive(Clone, Default, Debug)]
pub(crate) struct MatchSpecList {
    pub specs: Vec<MatchSpec>,
}

/// Parse/validation error formatted for `compadd` stderr (`_tst:compadd: <msg>`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct MatchSpecError {
    pub message: String,
}

impl MatchSpecError {
    fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }
}

/// Parses a Zsh `-M` specification string (whitespace-separated list of rules).
pub(crate) fn parse_match_specs(input: &[u8]) -> Result<MatchSpecList, MatchSpecError> {
    let mut specs = Vec::new();
    let mut i = 0usize;

    while i < input.len() {
        while i < input.len() && input[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= input.len() {
            break;
        }
        let code = input[i];
        if code == b'x' && input.get(i + 1) == Some(&b':') {
            // `x:` ends the current match spec group.
            i += 2;
            continue;
        }
        let (kind, preserve_line) = match code {
            b'm' => (MatchAnchorKind::Mid, false),
            b'M' => (MatchAnchorKind::Mid, true),
            b'l' => (MatchAnchorKind::Left, false),
            b'L' => (MatchAnchorKind::Left, true),
            b'r' => (MatchAnchorKind::Right, false),
            b'R' => (MatchAnchorKind::Right, true),
            b'b' => (MatchAnchorKind::Begin, false),
            b'B' => (MatchAnchorKind::Begin, true),
            b'e' => (MatchAnchorKind::End, false),
            b'E' => (MatchAnchorKind::End, true),
            other => {
                let ch = char::from(other);
                return Err(MatchSpecError::new(format!(
                    "unknown match specification character `{ch}'"
                )));
            }
        };
        i += 1;
        if input.get(i) != Some(&b':') {
            return Err(MatchSpecError::new("missing patterns"));
        }
        i += 1;
        if i >= input.len() || input[i].is_ascii_whitespace() {
            return Err(MatchSpecError::new("missing patterns"));
        }

        let (lanchor, lpat, ranchor, double_anchor, next_i) =
            parse_lhs_with_anchors(input, i, kind)?;
        i = next_i;
        if input.get(i) != Some(&b'=') {
            return Err(MatchSpecError::new("missing word pattern"));
        }
        i += 1;

        let (wpat, end_i) = parse_word_pattern(input, i)?;
        i = end_i;

        specs.push(MatchSpec {
            kind,
            preserve_line,
            lanchor,
            ranchor,
            double_anchor,
            lpat,
            wpat,
        });
    }

    Ok(MatchSpecList { specs })
}

type LhsParsed = (
    Vec<CharPattern>,
    Vec<CharPattern>,
    Vec<CharPattern>,
    bool,
    usize,
);

fn parse_lhs_with_anchors(
    input: &[u8],
    start: usize,
    kind: MatchAnchorKind,
) -> Result<LhsParsed, MatchSpecError> {
    match kind {
        MatchAnchorKind::Mid | MatchAnchorKind::Begin | MatchAnchorKind::End => {
            let (lpat, next) = parse_pattern_until(input, start, b"=")?;
            Ok((Vec::new(), lpat, Vec::new(), false, next))
        }
        MatchAnchorKind::Left => {
            let (first, pos) = parse_pattern_until(input, start, b"|=")?;
            if input.get(pos) != Some(&b'|') {
                return Err(MatchSpecError::new("missing patterns"));
            }
            if input.get(pos + 1) == Some(&b'|') {
                let (ranchor, end) = parse_pattern_until(input, pos + 2, b"=")?;
                Ok((first, Vec::new(), ranchor, true, end))
            } else {
                let (lpat, end) = parse_pattern_until(input, pos + 1, b"=")?;
                Ok((first, lpat, Vec::new(), false, end))
            }
        }
        MatchAnchorKind::Right => {
            let (first, pos) = parse_pattern_until(input, start, b"|=")?;
            if input.get(pos) != Some(&b'|') {
                return Err(MatchSpecError::new("missing patterns"));
            }
            if input.get(pos + 1) == Some(&b'|') {
                let (ranchor, end) = parse_pattern_until(input, pos + 2, b"=")?;
                Ok((first, Vec::new(), ranchor, true, end))
            } else {
                let (ranchor, end) = parse_pattern_until(input, pos + 1, b"=")?;
                Ok((Vec::new(), first, ranchor, false, end))
            }
        }
    }
}

fn parse_word_pattern(input: &[u8], start: usize) -> Result<(WordPat, usize), MatchSpecError> {
    if input.get(start) == Some(&b'*') {
        if input.get(start + 1) == Some(&b'*')
            && input.get(start + 2).is_none_or(u8::is_ascii_whitespace)
        {
            return Ok((WordPat::DoubleStar, start + 2));
        }
        if input.get(start + 1).is_none_or(u8::is_ascii_whitespace) {
            return Ok((WordPat::Star, start + 1));
        }
    }
    let (atoms, end) = parse_pattern_until(input, start, &[])?;
    Ok((WordPat::Atoms(atoms), end))
}

fn parse_pattern_until(
    input: &[u8],
    mut i: usize,
    stops: &[u8],
) -> Result<(Vec<CharPattern>, usize), MatchSpecError> {
    let mut atoms = Vec::new();
    while i < input.len() {
        let b = input[i];
        if b.is_ascii_whitespace() || stops.contains(&b) {
            break;
        }
        match b {
            b'?' => {
                atoms.push(CharPattern::Any);
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i < input.len() {
                    atoms.push(CharPattern::Lit(input[i]));
                    i += 1;
                }
            }
            b'[' => {
                let (pat, next) = parse_char_class(input, i + 1, b']', true)?;
                atoms.push(pat);
                i = next;
            }
            b'{' => {
                let (pat, next) = parse_char_class(input, i + 1, b'}', false)?;
                atoms.push(pat);
                i = next;
            }
            _ => {
                atoms.push(CharPattern::Lit(b));
                i += 1;
            }
        }
    }
    Ok((atoms, i))
}

fn parse_char_class(
    input: &[u8],
    mut i: usize,
    close: u8,
    allow_negate: bool,
) -> Result<(CharPattern, usize), MatchSpecError> {
    let mut negated = false;
    if allow_negate && matches!(input.get(i), Some(b'^' | b'!')) {
        negated = true;
        i += 1;
    }
    let mut members = Vec::new();
    let start_i = i;
    let mut closed = false;
    while i < input.len() {
        let b = input[i];
        if b == close && i > start_i {
            i += 1;
            closed = true;
            break;
        }
        if b == b'['
            && input.get(i + 1) == Some(&b':')
            && let Some((class_bytes, next)) = parse_posix_class(input, i + 2)
        {
            members.extend_from_slice(&class_bytes);
            i = next;
            continue;
        }
        let ch = if b == b'\\' && i + 1 < input.len() {
            i += 2;
            input[i - 1]
        } else {
            i += 1;
            b
        };
        if input.get(i) == Some(&b'-') && input.get(i + 1).is_some_and(|&n| n != close) {
            i += 1;
            if i >= input.len() {
                return Err(MatchSpecError::new("unterminated character class"));
            }
            let end_ch = if input[i] == b'\\' && i + 1 < input.len() {
                i += 2;
                input[i - 1]
            } else {
                let c = input[i];
                i += 1;
                c
            };
            if ch <= end_ch {
                for c in ch..=end_ch {
                    members.push(c);
                }
            }
        } else {
            members.push(ch);
        }
    }
    if !closed {
        return Err(MatchSpecError::new("unterminated character class"));
    }
    let pat = if close == b'}' {
        CharPattern::Equiv(members)
    } else {
        CharPattern::Class { negated, members }
    };
    Ok((pat, i))
}

fn parse_posix_class(input: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let rest = input.get(start..)?;
    let end_rel = rest.windows(2).position(|w| w == b":]")?;
    let name = &rest[..end_rel];
    let mut out = Vec::new();
    for b in 0u8..=127u8 {
        let hit = match name {
            b"upper" => b.is_ascii_uppercase(),
            b"lower" => b.is_ascii_lowercase(),
            b"alpha" => b.is_ascii_alphabetic(),
            b"digit" => b.is_ascii_digit(),
            b"alnum" => b.is_ascii_alphanumeric(),
            b"punct" => b.is_ascii_punctuation(),
            b"blank" => matches!(b, b' ' | b'\t'),
            b"space" => b.is_ascii_whitespace(),
            b"xdigit" => b.is_ascii_hexdigit(),
            _ => return None,
        };
        if hit {
            out.push(b);
        }
    }
    Some((out, start + end_rel + 2))
}
