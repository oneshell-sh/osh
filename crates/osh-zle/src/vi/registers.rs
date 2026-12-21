//! Unified ZLE Vi registers (`""`, `"0`, `"1`..`"9` killring, `"a`..`"z`, `"A`..`"Z`, `"_`),
//! linewise/characterwise `put` / `put-replace-selection`, and `yank-pop`.

use osh_core::SmallBytes;

use crate::vi::lines::{
    clamp_boundary, clamp_vicmd_cursor, first_non_blank, line_bounds, next_char_byte,
    prev_char_byte,
};

/// Maximum entries retained in the killring (`"1`..`"9` and `yank-pop`).
const MAX_KILLRING: usize = 64;

/// One register / killring payload preserving Zsh's `CUTBUFFER_LINE` flag.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct CutEntry {
    pub text: String,
    pub linewise: bool,
}

impl CutEntry {
    #[must_use]
    pub(crate) fn new(text: String, linewise: bool) -> Self {
        Self { text, linewise }
    }
}

/// Target register selected by `vi-set-buffer` (`"<ch>`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum RegisterSpec {
    /// Unnamed register `""` (default).
    Unnamed,
    /// Last yank register `"0`.
    YankZero,
    /// Numbered delete register `"1`..`"9` (1-based index into killring).
    Numbered(u8),
    /// Named lowercase register `"a`..`"z` (replace on write).
    Named(u8),
    /// Named uppercase register `"A`..`"Z` (append on write).
    NamedAppend(u8),
    /// Black-hole register `"_` (discard writes, empty reads).
    BlackHole,
}

impl RegisterSpec {
    /// Parses a character typed after `"` into a [`RegisterSpec`].
    #[must_use]
    pub(crate) fn from_char(ch: char) -> Option<Self> {
        match ch {
            '"' => Some(Self::Unnamed),
            '0' => Some(Self::YankZero),
            '1'..='9' => Some(Self::Numbered((ch as u8) - b'0')),
            'a'..='z' => Some(Self::Named((ch as u8) - b'a')),
            'A'..='Z' => Some(Self::NamedAppend((ch as u8) - b'A')),
            '_' => Some(Self::BlackHole),
            _ => None,
        }
    }

    /// Advances numbered register `"1`..`"8` -> `"2`..`"9` on `.` repeat (Zsh vi rule).
    #[must_use]
    pub(crate) fn advance_for_repeat(self) -> Self {
        match self {
            Self::Numbered(n) => Self::Numbered(n.saturating_add(1).min(9)),
            other => other,
        }
    }
}

/// Metadata tracking the most recent put/yank so `yank-pop` can cycle cleanly
/// across both characterwise and linewise entries.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct LastYankState {
    /// Original buffer before the put/yank occurred.
    pub base_text: String,
    /// Original cursor byte offset before the put/yank occurred.
    pub base_cursor: usize,
    /// `true` for `vi-put-before` (`P`), `false` for `vi-put-after` (`p` / `yank`).
    pub before: bool,
    /// Current 0-based index into the ring (`0` = unnamed/cutbuffer, `1..` = killring).
    pub ring_index: usize,
}

/// Complete Zsh ZLE Vi register bank + killring.
#[derive(Clone, Default, Debug)]
pub(crate) struct ViRegisters {
    unnamed: Option<CutEntry>,
    yank_zero: Option<CutEntry>,
    /// Most-recent-first delete ring (`killring[0]` is `"1`, `killring[8]` is `"9`).
    killring: Vec<CutEntry>,
    named: [Option<CutEntry>; 26],
    last_yank: Option<LastYankState>,
}

impl ViRegisters {
    /// Returns the unnamed register (`CUTBUFFER`) text, or `""` when empty.
    #[must_use]
    pub(crate) fn cutbuffer(&self) -> &str {
        self.unnamed.as_ref().map_or("", |e| e.text.as_str())
    }

    /// Updates the unnamed register (`CUTBUFFER`), preserving `linewise` if text is unchanged.
    pub(crate) fn set_cutbuffer(&mut self, text: String) {
        if self.unnamed.as_ref().is_some_and(|e| e.text == text) {
            return;
        }
        if text.is_empty() && self.unnamed.is_none() {
            return;
        }
        self.unnamed = Some(CutEntry::new(text, false));
    }

    /// Returns the killring entries as `SmallBytes` (most recent first, matching Zsh `$killring`).
    #[must_use]
    pub(crate) fn killring(&self) -> Vec<SmallBytes> {
        self.killring
            .iter()
            .map(|e| SmallBytes::from_slice(e.text.as_bytes()))
            .collect()
    }

    /// Replaces the killring entries if modified, preserving `linewise` flags when unchanged.
    pub(crate) fn set_killring(&mut self, entries: Vec<SmallBytes>) {
        if entries.len() == self.killring.len()
            && entries
                .iter()
                .zip(&self.killring)
                .all(|(a, b)| a.as_bytes() == b.text.as_bytes())
        {
            return;
        }
        self.killring = entries
            .into_iter()
            .take(MAX_KILLRING)
            .map(|sb| CutEntry::new(String::from_utf8_lossy(sb.as_bytes()).into_owned(), false))
            .collect();
    }

    /// Clears transient `yank-pop` state (called after any non-yank/non-put command).
    pub(crate) fn clear_last_yank(&mut self) {
        self.last_yank = None;
    }

    /// Stores a yanked range into `reg` (defaulting to unnamed + `"0`).
    pub(crate) fn save_yank(&mut self, reg: Option<RegisterSpec>, text: String, linewise: bool) {
        self.last_yank = None;
        let entry = CutEntry::new(text, linewise);
        match reg.unwrap_or(RegisterSpec::Unnamed) {
            RegisterSpec::BlackHole => {}
            RegisterSpec::Unnamed | RegisterSpec::YankZero | RegisterSpec::Numbered(_) => {
                self.yank_zero = Some(entry.clone());
                self.unnamed = Some(entry);
            }
            RegisterSpec::Named(idx) => {
                self.named[usize::from(idx)] = Some(entry.clone());
                self.unnamed = Some(entry);
            }
            RegisterSpec::NamedAppend(idx) => {
                self.append_named(idx, &entry);
                self.unnamed = Some(entry);
            }
        }
    }

    /// Stores a deleted/killed range into `reg` (defaulting to unnamed + `"1` killring).
    pub(crate) fn save_delete(&mut self, reg: Option<RegisterSpec>, text: String, linewise: bool) {
        self.last_yank = None;
        let entry = CutEntry::new(text, linewise);
        match reg.unwrap_or(RegisterSpec::Unnamed) {
            RegisterSpec::BlackHole => {}
            RegisterSpec::Unnamed | RegisterSpec::YankZero | RegisterSpec::Numbered(_) => {
                self.push_killring(entry.clone());
                self.unnamed = Some(entry);
            }
            RegisterSpec::Named(idx) => {
                self.named[usize::from(idx)] = Some(entry.clone());
                self.unnamed = Some(entry);
            }
            RegisterSpec::NamedAppend(idx) => {
                self.append_named(idx, &entry);
                // Zsh matches classic vi: unnamed gets the newly deleted chunk, not the concat.
                self.unnamed = Some(entry);
            }
        }
    }

    fn push_killring(&mut self, entry: CutEntry) {
        self.killring.insert(0, entry);
        if self.killring.len() > MAX_KILLRING {
            self.killring.truncate(MAX_KILLRING);
        }
    }

    fn append_named(&mut self, idx: u8, entry: &CutEntry) {
        let slot = &mut self.named[usize::from(idx)];
        match slot {
            Some(existing) => {
                if existing.linewise || entry.linewise {
                    existing.text.push('\n');
                    existing.linewise = true;
                }
                existing.text.push_str(&entry.text);
            }
            None => *slot = Some(entry.clone()),
        }
    }

    /// Reads the register requested by `reg`.
    #[must_use]
    pub(crate) fn get(&self, reg: Option<RegisterSpec>) -> Option<CutEntry> {
        match reg.unwrap_or(RegisterSpec::Unnamed) {
            RegisterSpec::BlackHole => None,
            RegisterSpec::Unnamed => self.unnamed.clone(),
            RegisterSpec::YankZero => self.yank_zero.clone(),
            RegisterSpec::Numbered(n) => {
                let idx = usize::from(n.saturating_sub(1));
                self.killring.get(idx).cloned()
            }
            RegisterSpec::Named(idx) | RegisterSpec::NamedAppend(idx) => {
                self.named[usize::from(idx)].clone()
            }
        }
    }

    /// Performs `vi-put-before` (`before = true`) or `vi-put-after` (`before = false`),
    /// returning `(new_text, new_cursor_byte)`.
    pub(crate) fn put(
        &mut self,
        text: &str,
        cursor: usize,
        reg: Option<RegisterSpec>,
        count: usize,
        before: bool,
    ) -> Option<(String, usize)> {
        let entry = self.get(reg)?;
        let count = count.max(1);
        let (new_text, new_cursor) = apply_put(text, cursor, &entry, count, before);
        // Track yank-pop state only when pasting from unnamed / killring.
        let ring_index = match reg.unwrap_or(RegisterSpec::Unnamed) {
            RegisterSpec::Unnamed => 0,
            RegisterSpec::Numbered(n) => usize::from(n),
            _ => 0,
        };
        self.last_yank = Some(LastYankState {
            base_text: text.to_owned(),
            base_cursor: cursor,
            before,
            ring_index,
        });
        Some((new_text, new_cursor))
    }

    /// Cycles the previous put/yank to the next killring entry (`yank-pop`).
    pub(crate) fn yank_pop(&mut self) -> Option<(String, usize)> {
        let state = self.last_yank.as_mut()?;
        // Build effective ring: index 0 is `unnamed`, followed by `killring` entries
        // skipping a duplicate at killring[0] if it equals `unnamed`.
        let mut ring: Vec<CutEntry> = Vec::with_capacity(self.killring.len() + 1);
        if let Some(ref u) = self.unnamed {
            ring.push(u.clone());
        }
        for (i, item) in self.killring.iter().enumerate() {
            if i == 0 && self.unnamed.as_ref() == Some(item) {
                continue;
            }
            ring.push(item.clone());
        }
        if ring.len() <= 1 {
            return None;
        }
        state.ring_index = (state.ring_index + 1) % ring.len();
        let entry = &ring[state.ring_index];
        Some(apply_put(
            &state.base_text,
            state.base_cursor,
            entry,
            1,
            state.before,
        ))
    }

    /// Replaces the active visual selection `[sel_start..sel_end)` with `reg` content
    /// (`put-replace-selection`), saving the replaced selection into the unnamed/killring
    /// register (unless `reg` is black-hole? No: in Zsh, replaced text is saved to default
    /// killring/unnamed just like `d`, AFTER reading the source register!).
    pub(crate) fn put_replace_selection(
        &mut self,
        text: &str,
        sel_start: usize,
        sel_end: usize,
        sel_linewise: bool,
        reg: Option<RegisterSpec>,
        count: usize,
    ) -> Option<(String, usize)> {
        let entry = self.get(reg)?;
        let count = count.max(1);
        let sel_start = clamp_boundary(text, sel_start);
        let sel_end = clamp_boundary(text, sel_end).max(sel_start);

        let replaced_text = text[sel_start..sel_end].to_owned();
        let (new_text, new_cursor) = if sel_linewise {
            put_over_linewise_selection(text, sel_start, sel_end, &entry, count)
        } else {
            put_over_charwise_selection(text, sel_start, sel_end, &entry, count)
        };

        // Save replaced selection into unnamed + killring AFTER reading `entry`
        // (so `"9p0P` pastes `"9` and moves the replaced selection into unnamed/`"1`).
        self.save_delete(None, replaced_text, sel_linewise);
        Some((new_text, new_cursor))
    }
}

/// Core pure `put` geometry for both characterwise and linewise entries.
#[must_use]
fn apply_put(
    text: &str,
    cursor: usize,
    entry: &CutEntry,
    count: usize,
    before: bool,
) -> (String, usize) {
    let cursor = clamp_boundary(text, cursor);
    if entry.linewise {
        let mut block = String::with_capacity((entry.text.len() + 1) * count);
        for i in 0..count {
            if i > 0 {
                block.push('\n');
            }
            block.push_str(&entry.text);
        }
        let (ls, le) = line_bounds(text, cursor);
        if before {
            let mut out = String::with_capacity(text.len() + block.len() + 1);
            out.push_str(&text[..ls]);
            out.push_str(&block);
            out.push('\n');
            out.push_str(&text[ls..]);
            let (_, first_le) = line_bounds(&out, ls);
            let new_cursor = first_non_blank(&out, ls, first_le);
            (out, new_cursor)
        } else {
            let mut out = String::with_capacity(text.len() + block.len() + 1);
            out.push_str(&text[..le]);
            out.push('\n');
            let insert_start = out.len();
            out.push_str(&block);
            out.push_str(&text[le..]);
            let (_, first_le) = line_bounds(&out, insert_start);
            let new_cursor = first_non_blank(&out, insert_start, first_le);
            (out, new_cursor)
        }
    } else {
        let mut payload = String::with_capacity(entry.text.len() * count);
        for _ in 0..count {
            payload.push_str(&entry.text);
        }
        let (_, le) = line_bounds(text, cursor);
        let insert_at = if before || cursor >= le {
            cursor
        } else {
            next_char_byte(text, cursor)
        };
        let mut out = String::with_capacity(text.len() + payload.len());
        out.push_str(&text[..insert_at]);
        out.push_str(&payload);
        out.push_str(&text[insert_at..]);
        let new_cursor = if payload.is_empty() {
            clamp_vicmd_cursor(&out, insert_at)
        } else {
            clamp_vicmd_cursor(&out, prev_char_byte(&out, insert_at + payload.len()))
        };
        (out, new_cursor)
    }
}

/// Replaces linewise selection `sel_start..sel_end` (line start to line end before `\n`).
#[must_use]
fn put_over_linewise_selection(
    text: &str,
    sel_start: usize,
    sel_end: usize,
    entry: &CutEntry,
    count: usize,
) -> (String, usize) {
    let mut payload = String::new();
    for i in 0..count {
        if i > 0 && entry.linewise {
            payload.push('\n');
        }
        payload.push_str(&entry.text);
    }
    let mut out = String::with_capacity(text.len() + payload.len());
    out.push_str(&text[..sel_start]);
    out.push_str(&payload);
    out.push_str(&text[sel_end..]);
    let new_cursor = if entry.linewise {
        let (_, le) = line_bounds(&out, sel_start);
        first_non_blank(&out, sel_start, le)
    } else if payload.is_empty() {
        clamp_vicmd_cursor(&out, sel_start)
    } else {
        clamp_vicmd_cursor(&out, prev_char_byte(&out, sel_start + payload.len()))
    };
    (out, new_cursor)
}

/// Replaces characterwise selection `sel_start..sel_end` with `entry`.
///
/// Matches Zsh `put-replace-selection` (X02zlevi tests 58–68):
/// - Charwise entry: replaces `sel_start..sel_end`, cursor lands on last inserted char.
/// - Linewise entry:
///   - If `sel_start > 0` and `text[sel_start - 1] != '\n'`, inserts a leading `\n`.
///   - If `sel_end < text.len()` and `text[sel_end] != '\n'`, inserts a trailing `\n`.
///   - Cursor lands at first non-blank of the inserted line(s).
#[must_use]
fn put_over_charwise_selection(
    text: &str,
    sel_start: usize,
    sel_end: usize,
    entry: &CutEntry,
    count: usize,
) -> (String, usize) {
    if !entry.linewise {
        let mut payload = String::with_capacity(entry.text.len() * count);
        for _ in 0..count {
            payload.push_str(&entry.text);
        }
        let mut out = String::with_capacity(text.len() + payload.len());
        out.push_str(&text[..sel_start]);
        out.push_str(&payload);
        out.push_str(&text[sel_end..]);
        let new_cursor = if payload.is_empty() {
            clamp_vicmd_cursor(&out, sel_start)
        } else {
            clamp_vicmd_cursor(&out, prev_char_byte(&out, sel_start + payload.len()))
        };
        return (out, new_cursor);
    }

    let mut block = String::with_capacity((entry.text.len() + 1) * count);
    for i in 0..count {
        if i > 0 {
            block.push('\n');
        }
        block.push_str(&entry.text);
    }
    let need_leading_nl = sel_start > 0 && text.as_bytes()[sel_start - 1] != b'\n';
    let need_trailing_nl = sel_end < text.len() && text.as_bytes()[sel_end] != b'\n';

    let mut out = String::with_capacity(text.len() + block.len() + 2);
    out.push_str(&text[..sel_start]);
    if need_leading_nl {
        out.push('\n');
    }
    let block_start = out.len();
    out.push_str(&block);
    if need_trailing_nl {
        out.push('\n');
    }
    out.push_str(&text[sel_end..]);
    let (_, le) = line_bounds(&out, block_start);
    let new_cursor = first_non_blank(&out, block_start, le);
    (out, new_cursor)
}
