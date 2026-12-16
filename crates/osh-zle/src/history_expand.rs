//! Zsh `BANG_HIST` interactive history expansion (`!!`, `!$`, `!*`, `!^`,
//! `!N`, `!-N`, `!prefix`, plus optional `:word` selectors).

use std::fmt;

use osh_core::SmallBytes;
use osh_state::HistoryStore;

/// Result of expanding interactive history designators in a command line.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct HistoryExpandOutcome {
    /// Expanded command line ready to echo, record in history, and execute.
    pub line: SmallBytes,
    /// `true` when at least one history designator was expanded.
    pub expanded: bool,
}

/// Error returned when a history designator references a missing event or word.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct HistoryExpandError {
    pub message: String,
}

impl fmt::Display for HistoryExpandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HistoryExpandError {}

/// Expands Zsh history designators (`!!`, `!$`, `!*`, `!^`, `!N`, `!-N`, `!prefix`)
/// outside single quotes while honoring `\!` escaping and `'...'` quoting.
///
/// # Errors
///
/// Returns [`HistoryExpandError`] when a referenced history event or word selector
/// does not exist.
pub fn expand_history_line(
    line: &[u8],
    history: &HistoryStore,
) -> Result<HistoryExpandOutcome, HistoryExpandError> {
    if !line.contains(&b'!') {
        return Ok(HistoryExpandOutcome {
            line: SmallBytes::from_slice(line),
            expanded: false,
        });
    }

    let mut out = Vec::with_capacity(line.len() + 16);
    let mut expanded = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;

    while i < line.len() {
        let b = line[i];

        if in_single {
            out.push(b);
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }

        if b == b'\\' {
            if let Some(&next) = line.get(i + 1) {
                if next == b'!' {
                    if !in_double {
                        out.push(b'\\');
                    }
                    out.push(b'!');
                } else {
                    out.push(b'\\');
                    out.push(next);
                }
                i += 2;
                continue;
            }
            out.push(b'\\');
            i += 1;
            continue;
        }

        if b == b'\'' && !in_double {
            in_single = true;
            out.push(b);
            i += 1;
            continue;
        }

        if b == b'"' {
            in_double = !in_double;
            out.push(b);
            i += 1;
            continue;
        }

        if b == b'!' {
            let Some(&next) = line.get(i + 1) else {
                out.push(b'!');
                i += 1;
                continue;
            };
            if is_non_expanding_follower(next, in_double) {
                out.push(b'!');
                i += 1;
                continue;
            }
            let (replacement, consumed) = expand_designator(&line[i..], history)?;
            out.extend_from_slice(&replacement);
            expanded = true;
            i += consumed;
            continue;
        }

        out.push(b);
        i += 1;
    }

    Ok(HistoryExpandOutcome {
        line: SmallBytes::from(out),
        expanded,
    })
}

const fn is_non_expanding_follower(next: u8, in_double: bool) -> bool {
    matches!(
        next,
        b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'(' | b';' | b'&' | b'|' | b')' | b'<' | b'>'
    ) || (in_double && next == b'"')
        || (!in_double && next == b'\'')
}

fn expand_designator(
    slice: &[u8],
    history: &HistoryStore,
) -> Result<(Vec<u8>, usize), HistoryExpandError> {
    debug_assert_eq!(slice.first(), Some(&b'!'));
    let next = slice[1];

    // Shorthand word designators referring to the previous event (`!$`, `!*`, `!^`).
    if matches!(next, b'$' | b'*' | b'^') {
        let Some(last) = history.entries().last() else {
            return Err(event_not_found(format!("!{}", char::from(next))));
        };
        let selected = select_word(last.command.as_bytes(), next)?;
        return Ok((selected, 2));
    }

    let (event_bytes, mut consumed) = if next == b'!' {
        let Some(last) = history.entries().last() else {
            return Err(event_not_found("!!"));
        };
        (last.command.as_bytes(), 2usize)
    } else if next == b'-' && slice.get(2).is_some_and(u8::is_ascii_digit) {
        let mut end = 2usize;
        while end < slice.len() && slice[end].is_ascii_digit() {
            end += 1;
        }
        let num_str = std::str::from_utf8(&slice[2..end]).unwrap_or("");
        let offset = num_str.parse::<usize>().unwrap_or(0);
        let entries = history.entries();
        let entry = offset
            .checked_sub(1)
            .and_then(|back| entries.len().checked_sub(back + 1))
            .and_then(|idx| entries.get(idx));
        let Some(found) = entry else {
            return Err(event_not_found(format!("!-{num_str}")));
        };
        (found.command.as_bytes(), end)
    } else if next.is_ascii_digit() {
        let mut end = 1usize;
        while end < slice.len() && slice[end].is_ascii_digit() {
            end += 1;
        }
        let num_str = std::str::from_utf8(&slice[1..end]).unwrap_or("");
        let id = num_str.parse::<u64>().unwrap_or(0);
        let Some(found) = history.get(id) else {
            return Err(event_not_found(format!("!{num_str}")));
        };
        (found.command.as_bytes(), end)
    } else {
        let mut end = 1usize;
        while end < slice.len() && !is_prefix_delimiter(slice[end]) {
            end += 1;
        }
        let prefix = &slice[1..end];
        let found = history
            .entries()
            .iter()
            .rev()
            .find(|e| e.command.as_bytes().starts_with(prefix));
        let Some(entry) = found else {
            return Err(event_not_found(String::from_utf8_lossy(prefix)));
        };
        (entry.command.as_bytes(), end)
    };

    // Optional `:word` selector (e.g., `!!:$`, `!-2:^`, `!echo:1`, `!echo:*`).
    if slice.get(consumed) == Some(&b':')
        && let Some(&sel) = slice.get(consumed + 1)
    {
        if matches!(sel, b'$' | b'*' | b'^') {
            let selected = select_word(event_bytes, sel)?;
            consumed += 2;
            return Ok((selected, consumed));
        }
        if sel.is_ascii_digit() {
            let mut end = consumed + 1;
            while end < slice.len() && slice[end].is_ascii_digit() {
                end += 1;
            }
            let idx_str = std::str::from_utf8(&slice[consumed + 1..end]).unwrap_or("");
            let word_idx = idx_str.parse::<usize>().unwrap_or(usize::MAX);
            let words = split_history_words(event_bytes);
            let Some(word) = words.get(word_idx) else {
                return Err(HistoryExpandError {
                    message: format!("no such word in event: :{idx_str}"),
                });
            };
            return Ok((word.to_vec(), end));
        }
    }

    Ok((event_bytes.to_vec(), consumed))
}

const fn is_prefix_delimiter(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\n'
            | b'\r'
            | b';'
            | b'|'
            | b'&'
            | b'('
            | b')'
            | b'\''
            | b'"'
            | b'<'
            | b'>'
            | b':'
            | b'!'
    )
}

fn select_word(cmd: &[u8], selector: u8) -> Result<Vec<u8>, HistoryExpandError> {
    let words = split_history_words(cmd);
    match selector {
        b'$' => words
            .last()
            .map(|w| w.to_vec())
            .ok_or_else(|| HistoryExpandError {
                message: "no such word in event: $".to_owned(),
            }),
        b'^' => words
            .get(1)
            .map(|w| w.to_vec())
            .ok_or_else(|| HistoryExpandError {
                message: "no such word in event: ^".to_owned(),
            }),
        b'*' => {
            if words.len() <= 1 {
                return Ok(Vec::new());
            }
            let mut joined = Vec::new();
            for (idx, word) in words[1..].iter().enumerate() {
                if idx > 0 {
                    joined.push(b' ');
                }
                joined.extend_from_slice(word);
            }
            Ok(joined)
        }
        _ => Err(HistoryExpandError {
            message: format!("no such word in event: {}", char::from(selector)),
        }),
    }
}

/// Splits a history command into quote-aware shell words for `!$`, `!*`, `!^`, and `:N`.
pub(crate) fn split_history_words(cmd: &[u8]) -> Vec<&[u8]> {
    let mut words = Vec::new();
    let mut i = 0usize;
    while i < cmd.len() {
        while i < cmd.len() && matches!(cmd[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i >= cmd.len() {
            break;
        }
        let start = i;
        let mut in_single = false;
        let mut in_double = false;
        while i < cmd.len() {
            let b = cmd[i];
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' && i + 1 < cmd.len() {
                i += 2;
                continue;
            }
            if b == b'\'' && !in_double {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if !in_double && matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                break;
            }
            i += 1;
        }
        words.push(&cmd[start..i]);
    }
    words
}

fn event_not_found(spec: impl fmt::Display) -> HistoryExpandError {
    HistoryExpandError {
        message: format!("event not found: {spec}"),
    }
}

#[cfg(test)]
mod tests {
    use osh_core::SmallBytes;
    use osh_state::HistoryStore;

    use super::expand_history_line;

    fn sample_history() -> HistoryStore {
        let mut h = HistoryStore::new();
        h.push(1, "git status -s");
        h.push(2, "echo first second third");
        h.push(3, "cargo check --workspace");
        h
    }

    #[test]
    fn expands_all_bang_designators_and_word_selectors() {
        let h = sample_history();

        let r = expand_history_line(b"!!", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("cargo check --workspace"));

        let r = expand_history_line(b"echo !$", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo --workspace"));

        let r = expand_history_line(b"echo !^", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo check"));

        let r = expand_history_line(b"run !*", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("run check --workspace"));

        let r = expand_history_line(b"!-2", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo first second third"));

        let r = expand_history_line(b"!1", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("git status -s"));

        let r = expand_history_line(b"!ec", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo first second third"));

        let r = expand_history_line(b"print !echo:$", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("print third"));
    }

    #[test]
    fn respects_single_quotes_backslash_escapes_and_non_designators() {
        let h = sample_history();

        let r = expand_history_line(b"echo '!!' '!$'", &h).unwrap();
        assert!(!r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo '!!' '!$'"));

        let r = expand_history_line(b"echo \\!!", &h).unwrap();
        assert!(!r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo \\!!"));

        let r = expand_history_line(b"echo \"\\!!\"", &h).unwrap();
        assert!(!r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo \"!!\""));

        let r = expand_history_line(b"echo \\\\!!", &h).unwrap();
        assert!(r.expanded);
        assert_eq!(r.line, SmallBytes::from("echo \\\\cargo check --workspace"));

        let r = expand_history_line(b"! true && echo hi!", &h).unwrap();
        assert!(!r.expanded);
        assert_eq!(r.line, SmallBytes::from("! true && echo hi!"));

        assert!(expand_history_line(b"!nonexistent", &h).is_err());
    }
}
