//! Post-completion insertion, unambiguous prefix calculation, menu cycling,
//! and `zsh/complist` (`ZLS_COLORS`) formatted listing output.

use std::path::Path;

use osh_core::{Fd, SmallBytes};
use osh_state::ShellState;
use osh_state::comp_state::{
    CompGroup, CompMatch, CompMenuState, CompOverlay, CompOverlayAction, CompOverlayGroup,
    CompOverlayItem,
};
use osh_sys::{FileMeta, OsWorld};
use osh_vm::{BuiltinServices, EvalHost, VmError};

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
        if let Some(st) = lstat_match_file(m, world) {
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

fn lstat_match_file<W: OsWorld>(m: &CompMatch, world: &W) -> Option<FileMeta> {
    if !m.is_file {
        return None;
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
    let nfb = osh_core::NulFreeBytes::new(full.as_bytes()).ok()?;
    world.lstat(&nfb).ok()
}

fn file_type_indicator<W: OsWorld>(m: &CompMatch, world: &W) -> Option<u8> {
    if let Some(st) = lstat_match_file(m, world) {
        if st.is_dir {
            return Some(b'/');
        }
        if st.is_symlink {
            return Some(b'@');
        }
        if st.is_file && st.mode & 0o111 != 0 {
            return Some(b'*');
        }
        return None;
    }
    (m.suf.as_bytes() == b"/" || m.text.as_bytes().ends_with(b"/")).then_some(b'/')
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
                let rendered = BuiltinServices::expand_prompt(exp.as_bytes(), state, world, host);
                if !any {
                    out.extend_from_slice(b"\r\n");
                    any = true;
                }
                out.extend_from_slice(rendered.as_bytes());
                if !rendered.as_bytes().ends_with(b"\n") {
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
            let rendered = BuiltinServices::expand_prompt(msg.as_bytes(), state, world, host);
            if !any {
                out.extend_from_slice(b"\r\n");
                any = true;
            }
            out.extend_from_slice(rendered.as_bytes());
            if !rendered.as_bytes().ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
    }

    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(())
}

/// Context needed to snapshot a [`CompOverlay`] for in-place ZLE rendering.
#[derive(Clone, Debug)]
pub(crate) struct OverlayBuildCtx {
    pub orig_buffer: SmallBytes,
    pub orig_cursor_byte: usize,
    pub word_start: usize,
    pub word_end: usize,
    pub quote_char: Option<u8>,
    pub to_end: bool,
    pub selected: Option<usize>,
}

impl OverlayBuildCtx {
    pub(crate) fn from_buf(
        buf: &[u8],
        orig_cursor_byte: usize,
        word_start: usize,
        word_end: usize,
        quote_char: Option<u8>,
        to_end: bool,
        selected: Option<usize>,
    ) -> Self {
        Self {
            orig_buffer: SmallBytes::from_slice(buf),
            orig_cursor_byte,
            word_start,
            word_end,
            quote_char,
            to_end,
            selected,
        }
    }
}

fn push_expanded_lines<W: OsWorld>(
    raw_items: &[SmallBytes],
    out: &mut Vec<SmallBytes>,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) {
    for raw in raw_items {
        let rendered = BuiltinServices::expand_prompt(raw.as_bytes(), state, world, host);
        for line in rendered.as_bytes().split(|&b| b == b'\n') {
            let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
            if !trimmed.is_empty() {
                out.push(SmallBytes::from_slice(trimmed));
            }
        }
    }
}

/// Builds a structured [`CompOverlay`] with expanded headers/messages, `LIST_TYPES`
/// indicators, and optional `ZLS_COLORS` styling for `osh-zle` to render in place.
pub(crate) fn build_completion_overlay<W: OsWorld>(
    groups: &[CompGroup],
    ctx: OverlayBuildCtx,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> CompOverlay {
    let zls_raw = super::read_comp_scalar(state, b"ZLS_COLORS");
    let colors = ListColors::parse(zls_raw.as_bytes());
    let list_types = state.get_zsh_option("listtypes").unwrap_or(true);
    let ec_clean = colors.ec.trim_ascii_end();
    let ec_no_nl = if ec_clean.ends_with(b"\n") || ec_clean.ends_with(b"\r") {
        colors
            .ec
            .split(|&b| b == b'\r' || b == b'\n')
            .next()
            .unwrap_or(&[])
    } else {
        colors.ec.as_slice()
    };

    let mut overlay_groups = Vec::with_capacity(groups.len());
    for g in groups {
        let visible_matches: Vec<&CompMatch> = g.matches.iter().filter(|m| !m.hidden).collect();
        let mut headers = Vec::new();
        if !visible_matches.is_empty() {
            push_expanded_lines(&g.explanations, &mut headers, state, world, host);
        }
        let mut messages = Vec::new();
        push_expanded_lines(&g.messages, &mut messages, state, world, host);
        let one_per_line = visible_matches.iter().any(|m| m.list_one_per_line);

        let mut items = Vec::with_capacity(visible_matches.len());
        for m in visible_matches {
            let (inserted, cursor_rel) =
                format_match_insertion(m, ctx.quote_char, ctx.to_end, false);
            let base = m.display_text();
            let indicator = if list_types && m.disp.is_none() && m.is_file {
                file_type_indicator(m, world)
                    .filter(|&ind| !(ind == b'/' && base.as_bytes().ends_with(b"/")))
            } else {
                None
            };
            let display = match indicator {
                Some(ind) => {
                    let mut buf = Vec::with_capacity(base.len() + 1);
                    buf.extend_from_slice(base.as_bytes());
                    buf.push(ind);
                    SmallBytes::from(buf)
                }
                None => base.clone(),
            };
            let styled_display = if colors.active {
                let code = colors.code_for_match(m, world);
                let mut buf = Vec::with_capacity(
                    colors.lc.len()
                        + code.len()
                        + colors.rc.len()
                        + base.len()
                        + ec_no_nl.len()
                        + 1,
                );
                buf.extend_from_slice(&colors.lc);
                buf.extend_from_slice(code);
                buf.extend_from_slice(&colors.rc);
                buf.extend_from_slice(base.as_bytes());
                buf.extend_from_slice(ec_no_nl);
                if let Some(ind) = indicator {
                    buf.push(ind);
                }
                Some(SmallBytes::from(buf))
            } else {
                None
            };
            items.push(CompOverlayItem {
                insertion: SmallBytes::from(inserted),
                cursor_offset: cursor_rel,
                display,
                styled_display,
            });
        }

        if !headers.is_empty() || !messages.is_empty() || !items.is_empty() {
            overlay_groups.push(CompOverlayGroup {
                headers,
                messages,
                one_per_line,
                items,
            });
        }
    }

    CompOverlay {
        orig_buffer: ctx.orig_buffer,
        orig_cursor_byte: ctx.orig_cursor_byte,
        word_start: ctx.word_start,
        word_end: ctx.word_end,
        groups: overlay_groups,
        selected: ctx.selected,
    }
}

pub(crate) fn present_list<W: OsWorld>(
    always_last_prompt: bool,
    groups: &[CompGroup],
    ctx: OverlayBuildCtx,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    if always_last_prompt {
        let overlay = build_completion_overlay(groups, ctx, state, world, host);
        state.ensure_completion_mut().overlay_action = CompOverlayAction::Show(overlay);
        Ok(())
    } else {
        emit_completion_list(groups, state, world, host)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors OverlayBuildCtx fields from invoke_completion_widget"
)]
pub(crate) fn kept_overlay_snapshot(
    state: &ShellState,
    full_buf: &[u8],
    orig_cursor_byte: usize,
    word_start: usize,
    word_end: usize,
    quote_char: Option<u8>,
    to_end: bool,
    selected: Option<usize>,
) -> (Vec<CompGroup>, OverlayBuildCtx) {
    let Some(rt) = state.completion_ref() else {
        return (
            Vec::new(),
            OverlayBuildCtx {
                orig_buffer: SmallBytes::from_slice(full_buf),
                orig_cursor_byte,
                word_start,
                word_end,
                quote_char,
                to_end,
                selected,
            },
        );
    };
    let groups = rt.menu.last_groups.clone();
    let ctx = OverlayBuildCtx {
        orig_buffer: if rt.menu.active {
            rt.menu.orig_buffer.clone()
        } else {
            SmallBytes::from_slice(full_buf)
        },
        orig_cursor_byte: if rt.menu.active {
            rt.menu.orig_cursor_byte
        } else {
            orig_cursor_byte
        },
        word_start: if rt.menu.active {
            rt.menu.word_start
        } else {
            word_start
        },
        word_end: if rt.menu.active {
            rt.menu.word_end
        } else {
            word_end
        },
        quote_char: if rt.menu.active {
            rt.menu.quote_char
        } else {
            quote_char
        },
        to_end,
        selected,
    };
    (groups, ctx)
}

/// Result of attempting to advance an active menu completion cycle.
pub(crate) struct MenuStepOutcome {
    pub step: Option<(SmallBytes, SmallBytes, OverlayBuildCtx, Vec<CompGroup>)>,
    pub entering_menu: bool,
    pub was_bash_pending: bool,
    pub suppress_bash_relist: bool,
}

/// Advances an active menu completion cycle when the buffer matches `rt.menu.last_*`.
pub(crate) fn step_menu_next(
    state: &mut ShellState,
    lbuf: &SmallBytes,
    rbuf: &SmallBytes,
    automenu: bool,
    bashautolist: bool,
) -> MenuStepOutcome {
    let mut entering_menu = false;
    let mut was_bash_pending = false;
    let mut suppress_bash_relist = false;
    let rt = state.ensure_completion_mut();
    let step = if rt.menu.active
        && !rt.menu.matches.is_empty()
        && rt.menu.last_lbuffer == *lbuf
        && rt.menu.last_rbuffer == *rbuf
    {
        if let Some(cur) = rt.menu.current_index {
            let next_idx = (cur + 1) % rt.menu.matches.len();
            rt.menu.current_index = Some(next_idx);
            apply_menu_match(&rt.menu, next_idx, true).map(|(nl, nr)| {
                let orig_len = rt.menu.orig_buffer.len();
                let removed = rt
                    .menu
                    .word_end
                    .min(orig_len)
                    .saturating_sub(rt.menu.word_start.min(orig_len));
                let inserted_len =
                    (nl.len() + nr.len()).saturating_sub(orig_len.saturating_sub(removed));
                rt.menu.last_lbuffer = nl.clone();
                rt.menu.last_rbuffer = nr.clone();
                let ctx = OverlayBuildCtx::from_buf(
                    rt.menu.orig_buffer.as_bytes(),
                    rt.menu.orig_cursor_byte,
                    rt.menu.word_start,
                    rt.menu.word_start + inserted_len,
                    rt.menu.quote_char,
                    true,
                    Some(next_idx),
                );
                (nl, nr, ctx, rt.menu.last_groups.clone())
            })
        } else if rt.menu.bash_pending {
            was_bash_pending = true;
            None
        } else if rt.menu.list_shown {
            if automenu {
                entering_menu = true;
            } else if bashautolist {
                suppress_bash_relist = true;
            }
            None
        } else {
            None
        }
    } else {
        None
    };
    MenuStepOutcome {
        step,
        entering_menu,
        was_bash_pending,
        suppress_bash_relist,
    }
}
