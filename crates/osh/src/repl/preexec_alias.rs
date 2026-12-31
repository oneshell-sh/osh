//! Builds Zsh `preexec` hook arguments (`$1` raw, `$2` alias-expanded single line,
//! `$3` alias-expanded full text) matching native Zsh interactive behavior.

use std::collections::HashSet;

use osh_core::SmallBytes;
use osh_parse::AliasLookup;
use osh_state::ShellState;

use crate::alias_snapshot::AliasSnapshot;

const MAX_ALIAS_DEPTH: usize = 32;

/// Computes `[raw, single_line_expanded, full_expanded]` for Zsh `preexec`.
pub(crate) fn args(
    state: &ShellState,
    aliases: &mut AliasSnapshot,
    line: &SmallBytes,
) -> [SmallBytes; 3] {
    aliases.sync(&state.core.aliases, &state.core.interner);
    let aliases_on = state.get_zsh_option("aliases").unwrap_or(true);
    let has_any = !state.core.aliases.normal.is_empty()
        || !state.core.aliases.global.is_empty()
        || !state.core.aliases.suffix.is_empty();
    let comments = state.get_zsh_option("interactive_comments").unwrap_or(true);
    let expanded = if !aliases_on || !has_any {
        line.clone()
    } else {
        let mut active = HashSet::new();
        let mut out = Vec::with_capacity(line.as_bytes().len());
        scan_expand(line.as_bytes(), aliases, comments, &mut active, &mut out, 0);
        SmallBytes::from(out)
    };
    let single = format_single_line(expanded.as_bytes());
    [line.clone(), single, expanded]
}

fn is_sep_byte(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'<' | b'>'
    )
}

fn is_cmd_prefix_word(w: &[u8]) -> bool {
    if matches!(
        w,
        b"then" | b"do" | b"else" | b"elif" | b"!" | b"time" | b"coproc"
    ) {
        return true;
    }
    if let Some(eq) = w.iter().position(|&b| b == b'=')
        && eq > 0
        && (w[0].is_ascii_alphabetic() || w[0] == b'_')
        && w[1..eq]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return true;
    }
    false
}

fn scan_expand(
    src: &[u8],
    aliases: &dyn AliasLookup,
    comments: bool,
    active: &mut HashSet<Vec<u8>>,
    out: &mut Vec<u8>,
    depth: usize,
) {
    let mut i = 0;
    let mut cmd_pos = true;
    while i < src.len() {
        let b = src[i];
        match b {
            b' ' | b'\t' => {
                out.push(b);
                i += 1;
            }
            b'\n' | b';' | b'&' | b'|' | b'(' | b'{' => {
                out.push(b);
                i += 1;
                cmd_pos = true;
            }
            b')' | b'}' => {
                out.push(b);
                i += 1;
                cmd_pos = false;
            }
            b'#' if comments && (i == 0 || matches!(src[i - 1], b' ' | b'\t' | b'\n' | b';')) => {
                let start = i;
                while i < src.len() && src[i] != b'\n' {
                    i += 1;
                }
                out.extend_from_slice(&src[start..i]);
            }
            b'\'' => {
                let start = i;
                i += 1;
                while i < src.len() && src[i] != b'\'' {
                    i += 1;
                }
                if i < src.len() {
                    i += 1;
                }
                out.extend_from_slice(&src[start..i]);
                cmd_pos = false;
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < src.len() {
                    if src[i] == b'\\' && i + 1 < src.len() {
                        i += 2;
                    } else if src[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.extend_from_slice(&src[start..i]);
                cmd_pos = false;
            }
            b'\\' if i + 1 < src.len() => {
                out.push(b);
                out.push(src[i + 1]);
                i += 2;
                cmd_pos = false;
                while i < src.len() && !is_sep_byte(src[i]) {
                    if src[i] == b'\\' && i + 1 < src.len() {
                        out.push(src[i]);
                        out.push(src[i + 1]);
                        i += 2;
                    } else {
                        out.push(src[i]);
                        i += 1;
                    }
                }
            }
            _ if is_sep_byte(b) => {
                out.push(b);
                i += 1;
            }
            _ => {
                let start = i;
                while i < src.len() && !is_sep_byte(src[i]) {
                    if src[i] == b'\\' || src[i] == b'\'' || src[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                let word = &src[start..i];
                let clean_word = i == src.len() || is_sep_byte(src[i]);
                if clean_word && depth < MAX_ALIAS_DEPTH && !active.contains(word) {
                    let repl = if cmd_pos {
                        aliases
                            .lookup_normal(word)
                            .or_else(|| aliases.lookup_global(word))
                    } else {
                        aliases.lookup_global(word)
                    };
                    if let Some(val) = repl {
                        let owned_val = val.to_vec();
                        let ends_blank = owned_val.last().is_some_and(|&c| c == b' ' || c == b'\t');
                        let was_cmd_pos = cmd_pos;
                        active.insert(word.to_vec());
                        scan_expand(&owned_val, aliases, comments, active, out, depth + 1);
                        active.remove(word);
                        cmd_pos = was_cmd_pos && ends_blank;
                        continue;
                    }
                }
                out.extend_from_slice(word);
                if cmd_pos {
                    cmd_pos = clean_word && is_cmd_prefix_word(word);
                }
            }
        }
    }
}

fn ends_without_semi(s: &[u8]) -> bool {
    if matches!(s.last(), Some(b';' | b'&' | b'|' | b'{' | b'(')) {
        return true;
    }
    let last_word = s
        .rsplit(|&b| matches!(b, b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b'{'))
        .find(|w| !w.is_empty())
        .unwrap_or(b"");
    matches!(last_word, b"then" | b"do" | b"else" | b"elif")
}

/// Flattens a multiline command into Zsh's `$2` single-line `preexec` form.
pub(crate) fn format_single_line(expanded: &[u8]) -> SmallBytes {
    if !expanded.contains(&b'\n') {
        return SmallBytes::from_slice(expanded);
    }
    let mut out = Vec::with_capacity(expanded.len());
    for raw_line in expanded.split(|&b| b == b'\n') {
        let trimmed = raw_line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            if ends_without_semi(&out) {
                out.push(b' ');
            } else {
                out.extend_from_slice(b"; ");
            }
        }
        out.extend_from_slice(trimmed);
    }
    SmallBytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use osh_core::DialectId;

    fn add_alias(st: &mut ShellState, name: &[u8], val: &[u8], global: bool) {
        let sym = st.intern(name);
        let table = std::sync::Arc::make_mut(&mut st.core.aliases);
        if global {
            table.global.insert(sym, SmallBytes::from_slice(val));
        } else {
            table.normal.insert(sym, SmallBytes::from_slice(val));
        }
        table.fingerprint = table.fingerprint.wrapping_add(1);
    }

    #[test]
    fn expands_normal_chained_global_and_preserves_quotes_and_recursion() {
        let mut st = ShellState::new(DialectId::Zsh, true);
        add_alias(&mut st, b"ll", b"ls -la", false);
        add_alias(&mut st, b"sudo", b"sudo ", false);
        add_alias(&mut st, b"G", b"| grep foo", true);
        add_alias(&mut st, b"ls", b"ls --color", false);
        let mut snap = AliasSnapshot::default();

        let [a1, a2, a3] = args(&st, &mut snap, &SmallBytes::from_slice(b"ll /tmp"));
        assert_eq!(a1.as_bytes(), b"ll /tmp");
        assert_eq!(a2.as_bytes(), b"ls --color -la /tmp");
        assert_eq!(a3.as_bytes(), b"ls --color -la /tmp");

        let [_, c2, _] = args(&st, &mut snap, &SmallBytes::from_slice(b"sudo ll"));
        assert_eq!(c2.as_bytes(), b"sudo  ls --color -la");

        let [_, g2, _] = args(&st, &mut snap, &SmallBytes::from_slice(b"echo hi G"));
        assert_eq!(g2.as_bytes(), b"echo hi | grep foo");

        let [_, q2, _] = args(&st, &mut snap, &SmallBytes::from_slice(b"'ll' \\ll"));
        assert_eq!(q2.as_bytes(), b"'ll' \\ll");

        let [m1, m2, m3] = args(
            &st,
            &mut snap,
            &SmallBytes::from_slice(b"if true; then\nll\nfi"),
        );
        assert_eq!(m1.as_bytes(), b"if true; then\nll\nfi");
        assert_eq!(m2.as_bytes(), b"if true; then ls --color -la; fi");
        assert_eq!(m3.as_bytes(), b"if true; then\nls --color -la\nfi");
    }
}
