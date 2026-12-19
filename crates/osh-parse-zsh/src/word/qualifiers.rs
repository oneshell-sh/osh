use osh_core::SmallBytes;
use osh_hir::ZshGlobQualifier;
use smallvec::SmallVec;

/// Parses qualifiers. `None` means that the text has an expansion or some other qualifier.
pub(super) fn parse(raw: &[u8]) -> Option<SmallVec<[ZshGlobQualifier; 2]>> {
    if raw.is_empty() || raw.contains(&b'$') || raw.contains(&b'`') {
        return None;
    }
    let parsed = parse_zsh_qualifiers(raw);
    (!parsed.iter().any(|q| matches!(q, ZshGlobQualifier::Raw(_)))).then_some(parsed)
}

fn parse_zsh_qualifiers(raw: &[u8]) -> SmallVec<[ZshGlobQualifier; 2]> {
    let mut out = SmallVec::new();
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'.' | b'/' | b'@' | b'*' | b'N' | b'D' => {
                out.push(match raw[i] {
                    b'.' => ZshGlobQualifier::PlainFile,
                    b'/' => ZshGlobQualifier::Directory,
                    b'@' => ZshGlobQualifier::Symlink,
                    b'*' => ZshGlobQualifier::Executable,
                    b'N' => ZshGlobQualifier::NullGlob,
                    _ => ZshGlobQualifier::DotGlob,
                });
                i += 1;
            }
            b'o' | b'O' if i + 1 < raw.len() => {
                out.push(ZshGlobQualifier::SortBy {
                    key: raw[i + 1],
                    reverse: raw[i] == b'O',
                });
                i += 2;
            }
            b'[' => {
                if let Some(rel) = raw[i + 1..].iter().position(|&c| c == b']') {
                    let body = &raw[i + 1..i + 1 + rel];
                    let slice = std::str::from_utf8(body).ok().and_then(|s| {
                        if let Some((a, b)) = s.split_once(',') {
                            Some((a.parse().ok()?, Some(b.parse().ok()?)))
                        } else {
                            Some((s.parse().ok()?, None))
                        }
                    });
                    if let Some((start, end)) = slice {
                        out.push(ZshGlobQualifier::Slice { start, end });
                    } else {
                        out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(
                            &raw[i..i + rel + 2],
                        )));
                    }
                    i += rel + 2;
                } else {
                    out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(&raw[i..])));
                    break;
                }
            }
            _ => {
                out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(&raw[i..=i])));
                i += 1;
            }
        }
    }
    out
}
