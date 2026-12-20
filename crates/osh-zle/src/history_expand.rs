//! Zsh `BANG_HIST` interactive history expansion (`!!`, `!$`, `!*`, `!^`,
//! `!N`, `!-N`, `!prefix`, plus optional `:word` selectors).

use std::fmt;
use std::path::Path;

use osh_core::SmallBytes;
use osh_state::HistoryStore;

use crate::history_mods::{apply_modifier, split_history_words};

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
    let mut scratch = history.clone();
    expand_history_line_mut(line, &mut scratch, Path::new("/"))
}

/// Expands Zsh history designators, word ranges, and chained modifiers (`:s`, `:gs`, `:&`,
/// `:h[N]`, `:t[N]`, `:P`, `:r`, `:e`, `:l`, `:u`), updating `history`'s last substitution for
/// `:&` and resolving `:P` against `cwd`.
///
/// # Errors
///
/// Returns [`HistoryExpandError`] when a referenced event, word, or modifier fails.
/// Result of expanding Bash history designators (`!!`, `!n`, `!str`, `!?str?`, `^old^new^`, `:p`, `:q`, `:x`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct BashHistoryExpandOutcome {
    pub line: SmallBytes,
    pub expanded: bool,
    pub print_only: bool,
}

pub fn expand_history_line_mut(
    line: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
) -> Result<HistoryExpandOutcome, HistoryExpandError> {
    let r = expand_history_core(line, history, cwd, [b'!', 0, 0], false, false)?;
    Ok(HistoryExpandOutcome {
        line: r.line,
        expanded: r.expanded,
    })
}

/// Expands Bash `set -H` history designators on `line`, honoring `histchars` (`!^#`),
/// `${!...}`, `[!...]`, single quotes, `\!`, `!?str?` with `:%`, `:p`, `:q`, and `:x`.
///
/// # Errors
///
/// Returns [`HistoryExpandError`] when a referenced event, word, or modifier fails.
pub fn expand_bash_history_line_mut(
    line: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
    histchars: [u8; 3],
) -> Result<BashHistoryExpandOutcome, HistoryExpandError> {
    expand_history_core(line, history, cwd, histchars, true, false)
}

/// Same as [`expand_bash_history_line_mut`], also respecting Bash POSIX double-quote
/// history inhibition when `posix` is enabled.
///
/// # Errors
///
/// Returns [`HistoryExpandError`] when a referenced event, word, or modifier fails.
pub fn expand_bash_history_line_with_opts_mut(
    line: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
    histchars: [u8; 3],
    posix: bool,
) -> Result<BashHistoryExpandOutcome, HistoryExpandError> {
    expand_history_core(line, history, cwd, histchars, true, posix)
}

fn expand_history_core(
    line: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
    histchars: [u8; 3],
    bash: bool,
    posix: bool,
) -> Result<BashHistoryExpandOutcome, HistoryExpandError> {
    let expand_ch = histchars[0];
    let subst_ch = histchars[1];
    let comment_ch = histchars[2];
    if expand_ch == 0 {
        return Ok(BashHistoryExpandOutcome {
            line: SmallBytes::from_slice(line),
            expanded: false,
            print_only: false,
        });
    }

    if bash && subst_ch != 0 && line.starts_with(&[subst_ch]) {
        return expand_bash_quick_subst(line, history, cwd, histchars, posix);
    }

    if !line.contains(&expand_ch) {
        return Ok(BashHistoryExpandOutcome {
            line: SmallBytes::from_slice(line),
            expanded: false,
            print_only: false,
        });
    }

    let mut out = Vec::with_capacity(line.len() + 16);
    let mut expanded = false;
    let mut print_only = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_stack: Vec<(bool, bool)> = Vec::new();
    let mut last_search: Option<Vec<u8>> = None;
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

        if bash && posix && in_double {
            if b == b'\\' && i + 1 < line.len() {
                out.push(b'\\');
                out.push(line[i + 1]);
                i += 2;
                continue;
            }
            out.push(b);
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        if b == b'\\' {
            if let Some(&next) = line.get(i + 1) {
                if next == expand_ch {
                    if bash || !in_double {
                        out.push(b'\\');
                    }
                    out.push(expand_ch);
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

        if bash {
            if b == b'$' && line.get(i + 1) == Some(&b'(') && line.get(i + 2) != Some(&b'(') {
                paren_stack.push((true, in_double));
                in_double = false;
                out.extend_from_slice(b"$(");
                i += 2;
                continue;
            }
            if !in_double {
                if b == b'(' {
                    paren_stack.push((false, false));
                } else if b == b')'
                    && let Some((true, saved)) = paren_stack.pop()
                {
                    in_double = saved;
                }
            }
        }

        if bash
            && comment_ch != 0
            && !in_double
            && b == comment_ch
            && (out.is_empty()
                || out.last().is_some_and(|&p| {
                    p.is_ascii_whitespace() || matches!(p, b';' | b'|' | b'&' | b'(')
                }))
        {
            out.extend_from_slice(&line[i..]);
            break;
        }

        if b == expand_ch {
            let Some(&next) = line.get(i + 1) else {
                out.push(expand_ch);
                i += 1;
                continue;
            };
            let prev = out.last().copied();
            if is_non_expanding_follower(next, in_double)
                || (bash && (out.ends_with(b"${") || prev == Some(b'[')))
            {
                out.push(expand_ch);
                i += 1;
                continue;
            }
            let (replacement, consumed, is_p) =
                expand_designator(&line[i..], &out, history, cwd, bash, &mut last_search)?;
            out.extend_from_slice(&replacement);
            expanded = true;
            print_only |= is_p;
            i += consumed;
            continue;
        }

        out.push(b);
        i += 1;
    }

    Ok(BashHistoryExpandOutcome {
        line: SmallBytes::from(out),
        expanded,
        print_only,
    })
}

fn expand_bash_quick_subst(
    line: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
    histchars: [u8; 3],
    posix: bool,
) -> Result<BashHistoryExpandOutcome, HistoryExpandError> {
    let subst_ch = histchars[1];
    let Some(last) = history.entries().last() else {
        return Err(HistoryExpandError {
            message: format!(
                "{}: event not found",
                String::from_utf8_lossy(line.trim_ascii_end())
            ),
        });
    };
    let read_part = |mut idx: usize| -> (Vec<u8>, usize) {
        let mut pat = Vec::new();
        while idx < line.len() && line[idx] != subst_ch && line[idx] != b'\n' {
            if line[idx] == b'\\' && line.get(idx + 1) == Some(&subst_ch) {
                pat.push(subst_ch);
                idx += 2;
            } else {
                pat.push(line[idx]);
                idx += 1;
            }
        }
        if line.get(idx) == Some(&subst_ch) {
            idx += 1;
        }
        (pat, idx)
    };
    let (old_pat, next_i) = read_part(1);
    let (new_pat, i) = read_part(next_i);
    let mut words = vec![last.command.as_bytes().trim_ascii().to_vec()];
    let mut synth = vec![b':', b's', b'/'];
    synth.extend_from_slice(&old_pat);
    synth.push(b'/');
    synth.extend_from_slice(&new_pat);
    synth.push(b'/');
    let _ = apply_modifier(history, cwd, &mut words, &synth, 1)?;
    let mut joined = words.into_iter().next().unwrap_or_default();
    let rest = expand_history_core(&line[i..], history, cwd, histchars, true, posix)?;
    joined.extend_from_slice(rest.line.as_bytes());
    Ok(BashHistoryExpandOutcome {
        line: SmallBytes::from(joined),
        expanded: true,
        print_only: rest.print_only,
    })
}

const fn is_non_expanding_follower(next: u8, in_double: bool) -> bool {
    matches!(
        next,
        b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'(' | b';' | b'&' | b'|' | b')' | b'<' | b'>' | b'}'
    ) || (in_double && next == b'"')
        || (!in_double && next == b'\'')
}

fn expand_designator(
    slice: &[u8],
    so_far: &[u8],
    history: &mut HistoryStore,
    cwd: &Path,
    bash: bool,
    last_search: &mut Option<Vec<u8>>,
) -> Result<(Vec<u8>, usize, bool), HistoryExpandError> {
    let next = slice[1];
    let make_err = |spec: &[u8], fallback: &str| {
        if bash {
            bash_event_err(spec)
        } else {
            event_not_found(fallback)
        }
    };

    let (event_bytes, mut consumed): (Vec<u8>, usize) =
        if matches!(next, b'$' | b'*' | b'^' | b':') || (bash && next == b'%') {
            let Some(last) = history.entries().last() else {
                return Err(make_err(&slice[..2], &format!("!{}", char::from(next))));
            };
            (last.command.as_bytes().to_vec(), 1usize)
        } else if next == b'!' {
            let Some(last) = history.entries().last() else {
                return Err(make_err(b"!!", "!!"));
            };
            (last.command.as_bytes().to_vec(), 2usize)
        } else if bash && next == b'#' {
            (so_far.to_vec(), 2usize)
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
                return Err(make_err(&slice[..end], &format!("!-{num_str}")));
            };
            (found.command.as_bytes().to_vec(), end)
        } else if next.is_ascii_digit() {
            let mut end = 1usize;
            while end < slice.len() && slice[end].is_ascii_digit() {
                end += 1;
            }
            let num_str = std::str::from_utf8(&slice[1..end]).unwrap_or("");
            let id = num_str.parse::<u64>().unwrap_or(0);
            let Some(found) = history.get(id) else {
                return Err(make_err(&slice[..end], &format!("!{num_str}")));
            };
            (found.command.as_bytes().to_vec(), end)
        } else if next == b'?' {
            let mut end = 2usize;
            while end < slice.len() && slice[end] != b'?' && slice[end] != b'\n' {
                end += 1;
            }
            let needle = &slice[2..end];
            if slice.get(end) == Some(&b'?') {
                end += 1;
            }
            if bash && !needle.is_empty() {
                *last_search = Some(needle.to_vec());
            }
            let target = if bash {
                last_search.as_deref().unwrap_or(needle)
            } else {
                needle
            };
            let found = history.entries().iter().rev().find(|e| {
                !target.is_empty()
                    && e.command
                        .as_bytes()
                        .windows(target.len())
                        .any(|w| w == target)
            });
            let Some(entry) = found else {
                return Err(make_err(&slice[..end], &String::from_utf8_lossy(needle)));
            };
            (entry.command.as_bytes().to_vec(), end)
        } else {
            let mut end = 1usize;
            while end < slice.len()
                && !is_prefix_delimiter(slice[end], bash)
                && (!bash || !matches!(slice[end], b'^' | b'$' | b'*' | b'-' | b'%'))
            {
                end += 1;
            }
            let prefix = &slice[1..end];
            let found = history
                .entries()
                .iter()
                .rev()
                .find(|e| e.command.as_bytes().trim_ascii_start().starts_with(prefix));
            let Some(entry) = found else {
                return Err(make_err(&slice[..end], &String::from_utf8_lossy(prefix)));
            };
            (entry.command.as_bytes().to_vec(), end)
        };

    let mut words: Vec<Vec<u8>> = if bash
        && slice.get(consumed) == Some(&b':')
        && slice.get(consumed + 1) == Some(&b'%')
    {
        consumed += 2;
        let all = split_history_words(&event_bytes);
        let needle = last_search.as_deref().unwrap_or(b"");
        let matched = all
            .into_iter()
            .rev()
            .find(|w| !needle.is_empty() && w.windows(needle.len()).any(|x| x == needle));
        vec![matched.unwrap_or(b"").to_vec()]
    } else if bash
        && slice.get(consumed) == Some(&b'-')
        && slice
            .get(consumed + 1)
            .is_some_and(|&c| c.is_ascii_digit() || matches!(c, b'^' | b'$' | b'*'))
    {
        let words_all = split_history_words(&event_bytes);
        let last = words_all.len().saturating_sub(1);
        let mut i = consumed + 1;
        let end = parse_word_bound(slice, &mut i, last).unwrap_or(last);
        consumed = i;
        words_all[..=end.min(last)]
            .iter()
            .map(|w| w.to_vec())
            .collect()
    } else if let Some((selected, next_pos)) = parse_word_selector(&event_bytes, slice, consumed)? {
        consumed = next_pos;
        selected
    } else {
        vec![event_bytes.trim_ascii().to_vec()]
    };

    let mut print_only = false;
    while slice.get(consumed) == Some(&b':') {
        if bash {
            match slice.get(consumed + 1).copied() {
                Some(b'p') => {
                    print_only = true;
                    consumed += 2;
                    continue;
                }
                Some(b'q') => {
                    let mut joined = Vec::new();
                    for (idx, w) in words.iter().enumerate() {
                        if idx > 0 {
                            joined.push(b' ');
                        }
                        joined.extend_from_slice(w);
                    }
                    words = vec![bash_quote_word(&joined)];
                    consumed += 2;
                    continue;
                }
                Some(b'x') => {
                    for w in &mut words {
                        *w = bash_quote_word(w);
                    }
                    consumed += 2;
                    continue;
                }
                Some(b'e') => {
                    for w in &mut words {
                        if let Some(dot) = w.iter().rposition(|&b| b == b'.')
                            && w[dot..].iter().all(|&b| b != b'/')
                        {
                            *w = w[dot..].to_vec();
                        } else {
                            w.clear();
                        }
                    }
                    consumed += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(next_pos) = apply_modifier(history, cwd, &mut words, slice, consumed + 1)? else {
            if bash {
                return Err(HistoryExpandError {
                    message: format!(
                        "{}: history expansion failed",
                        String::from_utf8_lossy(slice)
                    ),
                });
            }
            break;
        };
        consumed = next_pos;
    }

    let mut joined = Vec::new();
    for (idx, w) in words.iter().enumerate() {
        if idx > 0 {
            joined.push(b' ');
        }
        joined.extend_from_slice(w);
    }
    Ok((joined, consumed, print_only))
}

type SelectedWords = (Vec<Vec<u8>>, usize);

fn parse_word_selector(
    event_bytes: &[u8],
    slice: &[u8],
    pos: usize,
) -> Result<Option<SelectedWords>, HistoryExpandError> {
    let (has_colon, start) = if slice.get(pos) == Some(&b':') {
        (true, pos + 1)
    } else {
        (false, pos)
    };
    let Some(&c) = slice.get(start) else {
        return Ok(None);
    };
    let is_word_start = if has_colon {
        c.is_ascii_digit() || matches!(c, b'^' | b'$' | b'*' | b'-')
    } else {
        matches!(c, b'^' | b'$' | b'*')
    };
    if !is_word_start {
        return Ok(None);
    }

    let words = split_history_words(event_bytes);
    if words.is_empty() {
        return Err(HistoryExpandError {
            message: "no such word in event".to_owned(),
        });
    }
    let last = words.len() - 1;
    let mut i = start;

    let (first_idx, end_idx) = match slice[i] {
        b'*' => {
            i += 1;
            if words.len() <= 1 {
                return Ok(Some((Vec::new(), i)));
            }
            (1, last)
        }
        b'-' => {
            i += 1;
            let end =
                parse_word_bound(slice, &mut i, last).unwrap_or_else(|| last.saturating_sub(1));
            (0, end)
        }
        _ => {
            let first =
                parse_word_bound(slice, &mut i, last).ok_or_else(|| HistoryExpandError {
                    message: "bad word specifier".to_owned(),
                })?;
            if slice.get(i) == Some(&b'-') {
                i += 1;
                let end =
                    parse_word_bound(slice, &mut i, last).unwrap_or_else(|| last.saturating_sub(1));
                (first, end)
            } else if slice.get(i) == Some(&b'*') {
                i += 1;
                (first, last)
            } else {
                (first, first)
            }
        }
    };

    if first_idx > last || end_idx > last || first_idx > end_idx {
        return Err(HistoryExpandError {
            message: "no such word in event".to_owned(),
        });
    }
    Ok(Some((
        words[first_idx..=end_idx]
            .iter()
            .map(|w| w.to_vec())
            .collect(),
        i,
    )))
}

fn parse_word_bound(input: &[u8], i: &mut usize, last: usize) -> Option<usize> {
    match input.get(*i).copied()? {
        b'^' => {
            *i += 1;
            Some(1)
        }
        b'$' => {
            *i += 1;
            Some(last)
        }
        c if c.is_ascii_digit() => {
            let start = *i;
            while *i < input.len() && input[*i].is_ascii_digit() {
                *i += 1;
            }
            std::str::from_utf8(&input[start..*i]).ok()?.parse().ok()
        }
        _ => None,
    }
}

const fn is_prefix_delimiter(b: u8, bash: bool) -> bool {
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
            | b'"'
            | b'<'
            | b'>'
            | b':'
            | b'!'
    ) || (!bash && b == b'\'')
}

fn bash_quote_word(w: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(w.len() + 2);
    out.push(b'\'');
    for &b in w {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn bash_event_err(spec: &[u8]) -> HistoryExpandError {
    HistoryExpandError {
        message: format!("{}: event not found", String::from_utf8_lossy(spec)),
    }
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
        let cases: &[(&[u8], &str)] = &[
            (b"!!", "cargo check --workspace"),
            (b"echo !$", "echo --workspace"),
            (b"echo !^", "echo check"),
            (b"run !*", "run check --workspace"),
            (b"!-2", "echo first second third"),
            (b"!1", "git status -s"),
            (b"!ec", "echo first second third"),
            (b"print !echo:$", "print third"),
        ];
        for &(input, expected) in cases {
            let r = expand_history_line(input, &h).unwrap();
            assert!(r.expanded);
            assert_eq!(r.line, SmallBytes::from(expected));
        }
    }

    #[test]
    fn respects_single_quotes_backslash_escapes_and_non_designators() {
        let h = sample_history();
        for &(input, expected, exp) in &[
            (b"echo '!!' '!$'".as_slice(), "echo '!!' '!$'", false),
            (b"echo \\!!", "echo \\!!", false),
            (b"echo \"\\!!\"", "echo \"!!\"", false),
            (b"echo \\\\!!", "echo \\\\cargo check --workspace", true),
            (b"! true && echo hi!", "! true && echo hi!", false),
        ] {
            let r = expand_history_line(input, &h).unwrap();
            assert_eq!(r.expanded, exp);
            assert_eq!(r.line, SmallBytes::from(expected));
        }
        assert!(expand_history_line(b"!nonexistent", &h).is_err());
    }
}
