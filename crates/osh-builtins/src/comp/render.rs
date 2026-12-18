//! Post-completion insertion, unambiguous prefix calculation, menu cycling,
//! and `zsh/complist` (`ZLS_COLORS`) formatted listing output.

use std::path::Path;

use osh_core::{Fd, SmallBytes};
use osh_state::ShellState;
use osh_state::comp_state::{CompGroup, CompMatch, CompMenuState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{shell_quote_zsh, write_all_fd};

/// Parsed `ZLS_COLORS` formatting codes used by `zsh/complist` (including `comptest` tags!).
#[derive(Clone, Debug)]
struct ListColors {
    lc: Vec<u8>,
    rc: Vec<u8>,
    ec: Vec<u8>,
    no: Vec<u8>,
    fi: Vec<u8>,
    di: Vec<u8>,
    ln: Vec<u8>,
    ex: Vec<u8>,
    active: bool,
}

impl ListColors {
    fn parse(raw: &[u8]) -> Self {
        if raw.is_empty() {
            return Self {
                lc: Vec::new(),
                rc: Vec::new(),
                ec: Vec::new(),
                no: Vec::new(),
                fi: Vec::new(),
                di: Vec::new(),
                ln: Vec::new(),
                ex: Vec::new(),
                active: false,
            };
        }
        let mut out = Self {
            lc: b"\x1b[".to_vec(),
            rc: b"m".to_vec(),
            ec: b"\x1b[0m".to_vec(),
            no: b"0".to_vec(),
            fi: b"0".to_vec(),
            di: b"01;34".to_vec(),
            ln: b"01;36".to_vec(),
            ex: b"01;32".to_vec(),
            active: true,
        };
        for part in raw.split(|&b| b == b':') {
            let Some(eq) = part.iter().position(|&b| b == b'=') else {
                continue;
            };
            let key = &part[..eq];
            let val = unescape_zls_val(&part[eq + 1..]);
            match key {
                b"lc" => out.lc = val,
                b"rc" => out.rc = val,
                b"ec" => out.ec = val,
                b"no" => out.no = val,
                b"fi" => out.fi = val,
                b"di" => out.di = val,
                b"ln" => out.ln = val,
                b"ex" => out.ex = val,
                _ => {}
            }
        }
        out
    }

    fn code_for_match<W: OsWorld>(&self, m: &CompMatch, world: &W) -> &[u8] {
        if !m.is_file {
            return &self.no;
        }
        let cwd_str = world.getcwd().map_or_else(
            |_| "/".to_owned(),
            |c| String::from_utf8_lossy(c.as_bytes()).into_owned(),
        );
        let raw_name = if m.no_quote {
            crate::comp::compadd::unescape_backslashes(m.text.as_bytes())
        } else {
            m.text.as_bytes().to_vec()
        };
        let pre_str = String::from_utf8_lossy(m.file_prefix.as_bytes());
        let name_str = String::from_utf8_lossy(&raw_name);
        let name_trimmed = name_str.trim_end_matches('/');
        let rel = if pre_str.is_empty() {
            name_trimmed.to_owned()
        } else if pre_str.ends_with('/') {
            format!("{pre_str}{name_trimmed}")
        } else {
            format!("{pre_str}/{name_trimmed}")
        };
        let full = if Path::new(&rel).is_absolute() {
            rel
        } else {
            format!("{cwd_str}/{rel}")
        };
        if let Ok(nfb) = osh_core::NulFreeBytes::new(full.as_bytes())
            && let Ok(st) = world.lstat(&nfb)
        {
            return if st.is_dir {
                &self.di
            } else if st.is_symlink {
                &self.ln
            } else if st.is_file && st.mode & 0o111 != 0 {
                &self.ex
            } else {
                &self.fi
            };
        }
        if m.suf.as_bytes() == b"/" || m.text.as_bytes().ends_with(b"/") {
            &self.di
        } else {
            &self.fi
        }
    }
}

fn unescape_zls_val(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'e' | b'E' => out.push(0x1b),
                other => out.push(other),
            }
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Computes the longest common prefix of all matches (returned as `(unambiguous, cursor_1based)`).
#[must_use]
pub(crate) fn compute_unambiguous(groups: &[CompGroup]) -> (SmallBytes, usize) {
    let mut first: Option<Vec<u8>> = None;
    for g in groups {
        for m in &g.matches {
            let full = full_match_bytes(m, None);
            match &mut first {
                None => first = Some(full),
                Some(acc) => {
                    let common = acc
                        .iter()
                        .zip(full.iter())
                        .take_while(|(a, b)| a == b)
                        .count();
                    acc.truncate(common);
                }
            }
        }
    }
    let bytes = first.unwrap_or_default();
    let chars = String::from_utf8_lossy(&bytes).chars().count();
    (SmallBytes::from(bytes), chars + 1)
}

/// Formats one match for insertion into the command line (`ipre + pre + text + hsuf + suf + isuf`).
#[must_use]
pub(crate) fn format_match_insertion(
    m: &CompMatch,
    quote_char: Option<u8>,
    to_end: bool,
    add_space: bool,
) -> (Vec<u8>, usize) {
    let mut before_cursor = Vec::new();
    let mut after_cursor = Vec::new();
    if let Some(q) = quote_char {
        before_cursor.push(q);
    }
    before_cursor.extend_from_slice(m.ipre.as_bytes());
    before_cursor.extend_from_slice(m.hpre.as_bytes());
    before_cursor.extend_from_slice(m.pre.as_bytes());
    if m.no_quote || quote_char.is_some() {
        before_cursor.extend_from_slice(m.text.as_bytes());
    } else if !m.text.is_empty() {
        before_cursor.extend_from_slice(&shell_quote_zsh(m.text.as_bytes()));
    }
    before_cursor.extend_from_slice(m.hsuf.as_bytes());
    before_cursor.extend_from_slice(m.suf.as_bytes());
    if add_space
        && !m.explicit_suffix
        && m.suf.is_empty()
        && m.isuf.is_empty()
        && quote_char.is_none()
    {
        before_cursor.push(b' ');
    }
    if to_end {
        before_cursor.extend_from_slice(m.isuf.as_bytes());
    } else {
        after_cursor.extend_from_slice(m.isuf.as_bytes());
    }
    let cursor_rel = before_cursor.len();
    before_cursor.extend_from_slice(&after_cursor);
    (before_cursor, cursor_rel)
}

fn full_match_bytes(m: &CompMatch, quote_char: Option<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(q) = quote_char {
        out.push(q);
    }
    out.extend_from_slice(m.ipre.as_bytes());
    out.extend_from_slice(m.hpre.as_bytes());
    out.extend_from_slice(m.pre.as_bytes());
    if m.no_quote || quote_char.is_some() {
        out.extend_from_slice(m.text.as_bytes());
    } else if !m.text.is_empty() {
        out.extend_from_slice(&shell_quote_zsh(m.text.as_bytes()));
    }
    out
}

/// Applies menu step `index` onto `(orig_buffer, word_start..word_end)` returning `(new_lbuf, new_rbuf)`.
#[must_use]
pub(crate) fn apply_menu_match(
    menu: &CompMenuState,
    index: usize,
    to_end: bool,
) -> Option<(SmallBytes, SmallBytes)> {
    let m = menu.matches.get(index)?;
    let orig = menu.orig_buffer.as_bytes();
    let ws = menu.word_start.min(orig.len());
    let we = menu.word_end.min(orig.len()).max(ws);
    let (inserted, cursor_rel) = format_match_insertion(m, menu.quote_char, to_end, false);
    let mut lbuf = Vec::with_capacity(ws + cursor_rel);
    lbuf.extend_from_slice(&orig[..ws]);
    lbuf.extend_from_slice(&inserted[..cursor_rel]);
    let mut rbuf = Vec::with_capacity((inserted.len() - cursor_rel) + (orig.len() - we));
    rbuf.extend_from_slice(&inserted[cursor_rel..]);
    rbuf.extend_from_slice(&orig[we..]);
    Some((SmallBytes::from(lbuf), SmallBytes::from(rbuf)))
}

/// Renders all completion groups (descriptions `-X`, messages `-x`, and visible matches)
/// using `ZLS_COLORS` (`zsh/complist`) and writes the formatted bytes to `Fd::STDOUT`.
pub(crate) fn emit_completion_list<W: OsWorld>(
    groups: &[CompGroup],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let zls_raw = super::read_comp_scalar(state, b"ZLS_COLORS");
    let colors = ListColors::parse(zls_raw.as_bytes());
    let mut out = Vec::new();
    let mut any = false;

    for g in groups {
        let visible_matches: Vec<&CompMatch> = g.matches.iter().filter(|m| !m.hidden).collect();
        if !visible_matches.is_empty() {
            for exp in &g.explanations {
                let rendered = expand_description_prompt(exp.as_bytes(), state, world, host);
                if !any {
                    out.extend_from_slice(b"\r\n");
                    any = true;
                }
                out.extend_from_slice(&rendered);
                if !rendered.ends_with(b"\n") {
                    out.extend_from_slice(b"\r\n");
                }
            }
            for m in visible_matches {
                if !any {
                    out.extend_from_slice(b"\r\n");
                    any = true;
                }
                let disp = m.display_text();
                if colors.active {
                    let code = colors.code_for_match(m, world);
                    out.extend_from_slice(&colors.lc);
                    out.extend_from_slice(code);
                    out.extend_from_slice(&colors.rc);
                    out.extend_from_slice(disp.as_bytes());
                    out.extend_from_slice(&colors.ec);
                    if !colors.ec.ends_with(b"\n") {
                        out.extend_from_slice(b"\r\n");
                    }
                } else {
                    out.extend_from_slice(disp.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
            }
        }
        for msg in &g.messages {
            let rendered = expand_description_prompt(msg.as_bytes(), state, world, host);
            if !any {
                out.extend_from_slice(b"\r\n");
                any = true;
            }
            out.extend_from_slice(&rendered);
            if !rendered.ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
    }

    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(())
}

/// Expands Zsh prompt escapes (`%F{..}`, `%5F`, `%f`, `%B`, `%b`, `%U`, `%u`, `%S`, `%s`, `%%`)
/// inside completion `-X` / `-x` format strings (Y01 test 9: workers/42164).
fn expand_description_prompt<W: OsWorld>(
    spec: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Vec<u8> {
    if !spec.contains(&b'%') {
        return spec.to_vec();
    }
    // Delegate to Zsh `print -Pn` style prompt expansion via `${(%):-...}`!
    let mut script = Vec::with_capacity(spec.len() + 32);
    script.extend_from_slice(b"__osh_comp_fmt=${(%):-");
    script.extend_from_slice(&shell_quote_zsh(spec));
    script.extend_from_slice(b"}");
    let dialect = state.policy.dialect;
    if host.eval_bytes(state, world, dialect, &script).is_ok() {
        let expanded = super::read_comp_scalar(state, b"__osh_comp_fmt");
        let sym = state.intern(b"__osh_comp_fmt");
        let _ = state.scopes.unset_var(sym, state.policy.scope_mode);
        return expanded.as_bytes().to_vec();
    }
    spec.to_vec()
}
