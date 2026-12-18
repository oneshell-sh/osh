//! Zsh command-line completion lexer splitting `LBUFFER` + `RBUFFER` into `$words`,
//! `$CURRENT`, `$PREFIX`, `$SUFFIX`, `$IPREFIX`, `$ISUFFIX`, `$QIPREFIX`, `$QISUFFIX`,
//! and `$compstate[context]` / `parameter` / `redirect` / `quoting`.

use osh_core::SmallBytes;

/// Parsed completion context extracted from `(lbuffer, rbuffer)`.
#[derive(Clone, Debug)]
pub(crate) struct CompLineAnalysis {
    pub words: Vec<SmallBytes>,
    /// 1-based index of the active word inside `words`.
    pub current: usize,
    /// Byte span `[word_start..word_end)` in the combined `buffer` being completed.
    pub word_start: usize,
    pub word_end: usize,
    pub prefix: SmallBytes,
    pub suffix: SmallBytes,
    pub iprefix: SmallBytes,
    pub isuffix: SmallBytes,
    pub qiprefix: SmallBytes,
    pub qisuffix: SmallBytes,
    pub quote_char: Option<u8>,
    pub context: &'static str,
    pub parameter: SmallBytes,
    pub redirect: SmallBytes,
    pub raw_word: SmallBytes,
}

#[derive(Clone, Debug)]
struct RawToken {
    start: usize,
    end: usize,
    is_sep: bool,
    is_redir: bool,
    text: Vec<u8>,
}

/// Analyzes `lbuffer` + `rbuffer` at the cursor (`lbuffer.len()`) for Zsh completion.
#[must_use]
pub(crate) fn analyze_completion_line(lbuffer: &[u8], rbuffer: &[u8]) -> CompLineAnalysis {
    let cursor = lbuffer.len();
    let mut buf = Vec::with_capacity(lbuffer.len() + rbuffer.len());
    buf.extend_from_slice(lbuffer);
    buf.extend_from_slice(rbuffer);

    let tokens = lex_tokens(&buf, cursor);

    // Find which token contains `cursor`, or whether cursor sits in whitespace / after a separator.
    let mut active_idx: Option<usize> = None;
    let mut cmd_start_tok = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_sep {
            if tok.end <= cursor {
                cmd_start_tok = i + 1;
            }
            continue;
        }
        if tok.is_redir && cursor == tok.end {
            continue;
        }
        if tok.start <= cursor && cursor <= tok.end {
            active_idx = Some(i);
            break;
        }
        if tok.start > cursor {
            break;
        }
    }

    // End of the active command (stop at next command separator token).
    let mut cmd_end_tok = tokens.len();
    for (i, tok) in tokens.iter().enumerate().skip(cmd_start_tok) {
        if tok.is_sep && tok.start >= cursor {
            cmd_end_tok = i;
            break;
        }
    }

    // Handle Zsh reserved command introducers (`do`, `then`, `else`, `elif`, `{`, `!`, `time`)
    // that begin a new command inside a compound statement (e.g. `for f in 1; do < x`).
    while cmd_start_tok < cmd_end_tok {
        let t = &tokens[cmd_start_tok];
        if t.end <= cursor
            && matches!(
                t.text.as_slice(),
                b"do"
                    | b"then"
                    | b"else"
                    | b"elif"
                    | b"{"
                    | b"!"
                    | b"time"
                    | b"nocorrect"
                    | b"noglob"
            )
        {
            cmd_start_tok += 1;
        } else {
            break;
        }
    }

    // Check for array-value assignment prefix like `a=() b=(...` (Y01 test 26).
    let mut array_param: Option<SmallBytes> = None;
    let mut array_open_pos: Option<usize> = None;
    let mut slice_start = cmd_start_tok;
    while slice_start < cmd_end_tok {
        let t = &tokens[slice_start];
        if t.end <= cursor && is_completed_array_assign(&t.text) {
            slice_start += 1;
            continue;
        }
        if let Some((pname, open_rel)) = split_open_array_assign(&t.text)
            && t.start + open_rel < cursor
        {
            array_param = Some(SmallBytes::from_slice(pname));
            array_open_pos = Some(t.start + open_rel + 1);
        }
        break;
    }

    if let Some(pname) = array_param
        && let Some(open_pos) = array_open_pos
    {
        return analyze_array_value(&buf, cursor, open_pos, pname);
    }

    // Check if the immediately preceding token is a redirection operator (`<`, `>`, `>>`, `2>`, etc.).
    let prev_tok = match active_idx {
        Some(idx) if idx > slice_start => Some(&tokens[idx - 1]),
        None => tokens[slice_start..cmd_end_tok]
            .iter()
            .rev()
            .find(|t| t.end <= cursor),
        _ => None,
    };
    let active_redir = prev_tok.filter(|t| t.is_redir).map(|t| t.text.clone());

    let (word_start, word_end) = match active_idx {
        Some(idx) => (tokens[idx].start, tokens[idx].end),
        None => (cursor, cursor),
    };

    // Build `$words` and `$CURRENT` for the active simple command.
    let mut words = Vec::new();
    let mut current = 1usize;
    let mut inserted_empty = false;

    for (i, tok) in tokens
        .iter()
        .enumerate()
        .take(cmd_end_tok)
        .skip(slice_start)
    {
        if active_idx.is_none() && !inserted_empty && tok.start >= cursor {
            if active_redir.is_none() {
                current = words.len() + 1;
                words.push(SmallBytes::empty());
            }
            inserted_empty = true;
        }
        if tok.is_redir {
            continue;
        }
        if active_idx == Some(i) {
            current = words.len() + 1;
        }
        words.push(strip_outer_quotes(&tok.text));
    }
    if active_idx.is_none() && !inserted_empty {
        current = words.len() + 1;
        words.push(SmallBytes::empty());
    }

    let raw_word = buf[word_start..word_end].to_vec();
    let rel_cursor = cursor.saturating_sub(word_start).min(raw_word.len());
    let (quote_char, qiprefix, qisuffix, unq_pre, unq_suf) =
        split_word_quotes(&raw_word, rel_cursor);

    let (context, parameter, redirect, iprefix, prefix, suffix) =
        if let Some(redir_op) = active_redir {
            (
                "redirect",
                SmallBytes::empty(),
                SmallBytes::from(redir_op),
                SmallBytes::empty(),
                unq_pre,
                unq_suf,
            )
        } else if let Some((ip, pr)) = split_param_context(unq_pre.as_bytes(), quote_char) {
            (
                "parameter",
                SmallBytes::empty(),
                SmallBytes::empty(),
                ip,
                pr,
                unq_suf,
            )
        } else if current == 1
            && let Some((pname, val_pre)) = split_scalar_assign(unq_pre.as_bytes())
        {
            (
                "value",
                SmallBytes::from_slice(pname),
                SmallBytes::empty(),
                SmallBytes::empty(),
                SmallBytes::from_slice(val_pre),
                unq_suf,
            )
        } else {
            (
                "command",
                SmallBytes::empty(),
                SmallBytes::empty(),
                SmallBytes::empty(),
                unq_pre,
                unq_suf,
            )
        };

    // For `redirect` context, Zsh sets `words=($active_word)` and `CURRENT=1`.
    let (final_words, final_current) = if context == "redirect" {
        (vec![strip_outer_quotes(&raw_word)], 1)
    } else {
        (words, current.max(1))
    };

    CompLineAnalysis {
        words: final_words,
        current: final_current,
        word_start,
        word_end,
        prefix,
        suffix,
        iprefix,
        isuffix: SmallBytes::empty(),
        qiprefix,
        qisuffix,
        quote_char,
        context,
        parameter,
        redirect,
        raw_word: SmallBytes::from(raw_word),
    }
}

fn analyze_array_value(
    buf: &[u8],
    cursor: usize,
    open_pos: usize,
    parameter: SmallBytes,
) -> CompLineAnalysis {
    let slice = &buf[open_pos..];
    let rel_cursor = cursor.saturating_sub(open_pos);
    let close_pos = slice.iter().position(|&b| b == b')').unwrap_or(slice.len());
    let inner = &slice[..close_pos];
    let toks = lex_tokens(inner, rel_cursor.min(inner.len()));

    let mut active_idx = None;
    let mut words = Vec::new();
    let mut current = 1usize;
    let mut inserted = false;
    for (i, t) in toks.iter().enumerate() {
        if t.start <= rel_cursor && rel_cursor <= t.end {
            active_idx = Some(i);
            current = words.len() + 1;
        } else if active_idx.is_none() && !inserted && t.start >= rel_cursor {
            current = words.len() + 1;
            words.push(SmallBytes::empty());
            inserted = true;
        }
        words.push(strip_outer_quotes(&t.text));
    }
    if active_idx.is_none() && !inserted {
        current = words.len() + 1;
        words.push(SmallBytes::empty());
    }
    let (ws, we) = match active_idx {
        Some(i) => (open_pos + toks[i].start, open_pos + toks[i].end),
        None => (cursor, cursor),
    };
    let raw_word = buf[ws..we].to_vec();
    let rcur = cursor.saturating_sub(ws).min(raw_word.len());
    let (quote_char, qiprefix, qisuffix, prefix, suffix) = split_word_quotes(&raw_word, rcur);

    CompLineAnalysis {
        words,
        current,
        word_start: ws,
        word_end: we,
        prefix,
        suffix,
        iprefix: SmallBytes::empty(),
        isuffix: SmallBytes::empty(),
        qiprefix,
        qisuffix,
        quote_char,
        context: "array_value",
        parameter,
        redirect: SmallBytes::empty(),
        raw_word: SmallBytes::from(raw_word),
    }
}

fn lex_tokens(buf: &[u8], _cursor: usize) -> Vec<RawToken> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let len = buf.len();
    while i < len {
        while i < len && matches!(buf[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let start = i;
        // Command separators: `;`, `;;`, `&`, `&&`, `|`, `||`, `\n`.
        if matches!(buf[i], b';' | b'&' | b'|' | b'\n') {
            let b0 = buf[i];
            i += 1;
            if i < len && buf[i] == b0 && b0 != b'\n' {
                i += 1;
            }
            out.push(RawToken {
                start,
                end: i,
                is_sep: true,
                is_redir: false,
                text: buf[start..i].to_vec(),
            });
            continue;
        }
        // Redirection operators: `<`, `>`, `>>`, `<<`, `<&`, `>&`, `<>`.
        if matches!(buf[i], b'<' | b'>') {
            i += 1;
            if i < len && matches!(buf[i], b'<' | b'>' | b'&' | b'|' | b'!') {
                i += 1;
            }
            out.push(RawToken {
                start,
                end: i,
                is_sep: false,
                is_redir: true,
                text: buf[start..i].to_vec(),
            });
            continue;
        }
        // Regular shell word (preserving quotes, escapes, and `(...)` after `=`).
        let mut paren_depth = 0usize;
        while i < len {
            let b = buf[i];
            if paren_depth == 0
                && matches!(b, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>')
            {
                break;
            }
            match b {
                b'\\' if i + 1 < len => i += 2,
                b'\'' => {
                    i += 1;
                    while i < len && buf[i] != b'\'' {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'"' => {
                    i += 1;
                    while i < len && buf[i] != b'"' {
                        if buf[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'(' if i > start && buf[i - 1] == b'=' => {
                    paren_depth += 1;
                    i += 1;
                }
                b')' if paren_depth > 0 => {
                    paren_depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        out.push(RawToken {
            start,
            end: i,
            is_sep: false,
            is_redir: false,
            text: buf[start..i].to_vec(),
        });
    }
    out
}

fn split_word_quotes(
    raw: &[u8],
    cursor: usize,
) -> (Option<u8>, SmallBytes, SmallBytes, SmallBytes, SmallBytes) {
    if let Some(&q) = raw.first()
        && (q == b'"' || q == b'\'')
    {
        let closed = raw.len() >= 2 && raw.last() == Some(&q);
        let inner_end = if closed { raw.len() - 1 } else { raw.len() };
        let inner_cur = cursor.saturating_sub(1).min(inner_end.saturating_sub(1));
        let pre = &raw[1..1 + inner_cur];
        let suf = &raw[1 + inner_cur..inner_end];
        let qip = SmallBytes::from_slice(&[q]);
        let qis = if closed {
            SmallBytes::from_slice(&[q])
        } else {
            SmallBytes::empty()
        };
        return (
            Some(q),
            qip,
            qis,
            SmallBytes::from_slice(pre),
            SmallBytes::from_slice(suf),
        );
    }
    (
        None,
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::from_slice(&raw[..cursor]),
        SmallBytes::from_slice(&raw[cursor..]),
    )
}

fn strip_outer_quotes(raw: &[u8]) -> SmallBytes {
    if let Some(&q) = raw.first()
        && (q == b'"' || q == b'\'')
    {
        let end = if raw.len() >= 2 && raw.last() == Some(&q) {
            raw.len() - 1
        } else {
            raw.len()
        };
        return SmallBytes::from_slice(&raw[1..end]);
    }
    SmallBytes::from_slice(raw)
}

/// Detects `$name` / `${name` parameter completion at the end of `prefix`.
fn split_param_context(pre: &[u8], quote_char: Option<u8>) -> Option<(SmallBytes, SmallBytes)> {
    if quote_char == Some(b'\'') {
        return None;
    }
    let dollar = pre.iter().rposition(|&b| b == b'$')?;
    if dollar > 0 && pre[dollar - 1] == b'\\' {
        return None;
    }
    let after = &pre[dollar + 1..];
    if let Some(rest) = after.strip_prefix(b"{") {
        if rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return Some((
                SmallBytes::from_slice(&pre[..dollar + 2]),
                SmallBytes::from_slice(rest),
            ));
        }
        return None;
    }
    if after
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Some((
            SmallBytes::from_slice(&pre[..dollar + 1]),
            SmallBytes::from_slice(after),
        ));
    }
    None
}

fn is_completed_array_assign(tok: &[u8]) -> bool {
    let Some(eq) = tok.iter().position(|&b| b == b'=') else {
        return false;
    };
    eq > 0
        && tok[..eq]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && tok.get(eq + 1) == Some(&b'(')
        && tok.last() == Some(&b')')
}

fn split_open_array_assign(tok: &[u8]) -> Option<(&[u8], usize)> {
    let eq = tok.iter().position(|&b| b == b'=')?;
    if eq == 0
        || !tok[..eq]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    if tok.get(eq + 1) == Some(&b'(') && tok.last() != Some(&b')') {
        return Some((&tok[..eq], eq + 1));
    }
    None
}

fn split_scalar_assign(pre: &[u8]) -> Option<(&[u8], &[u8])> {
    let eq = pre.iter().position(|&b| b == b'=')?;
    if eq == 0
        || !pre[..eq]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some((&pre[..eq], &pre[eq + 1..]))
}
