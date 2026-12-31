//! In-memory screen and window buffer state for Zsh's `zsh/curses` module.

use std::collections::BTreeMap;

use osh_core::SmallBytes;

pub const ATTR_BLINK: u8 = 1 << 0;
pub const ATTR_BOLD: u8 = 1 << 1;
pub const ATTR_DIM: u8 = 1 << 2;
pub const ATTR_REVERSE: u8 = 1 << 3;
pub const ATTR_STANDOUT: u8 = 1 << 4;
pub const ATTR_UNDERLINE: u8 = 1 << 5;

pub const ZCURSES_ATTR_NAMES: &[&str] =
    &["blink", "bold", "dim", "reverse", "standout", "underline"];

pub const ZCURSES_COLOR_NAMES: &[&str] = &[
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white", "default",
];

pub const ZCURSES_KEYCODE_NAMES: &[&str] = &[
    "BREAK",
    "SRESET",
    "RESET",
    "DOWN",
    "UP",
    "LEFT",
    "RIGHT",
    "HOME",
    "BACKSPACE",
    "F0",
    "DL",
    "IL",
    "DC",
    "IC",
    "EIC",
    "CLEAR",
    "EOS",
    "EOL",
    "SF",
    "SR",
    "NPAGE",
    "PPAGE",
    "STAB",
    "CTAB",
    "CATAB",
    "ENTER",
    "PRINT",
    "LL",
    "A1",
    "A3",
    "B2",
    "C1",
    "C3",
    "BTAB",
    "BEG",
    "CANCEL",
    "CLOSE",
    "COMMAND",
    "COPY",
    "CREATE",
    "END",
    "EXIT",
    "FIND",
    "HELP",
    "MARK",
    "MESSAGE",
    "MOVE",
    "NEXT",
    "OPEN",
    "OPTIONS",
    "PREVIOUS",
    "REDO",
    "REFERENCE",
    "REFRESH",
    "REPLACE",
    "RESTART",
    "RESUME",
    "SAVE",
    "SBEG",
    "SCANCEL",
    "SCOMMAND",
    "SCOPY",
    "SCREATE",
    "SDC",
    "SDL",
    "SELECT",
    "SEND",
    "SEOL",
    "SEXIT",
    "SFIND",
    "SHELP",
    "SHOME",
    "SIC",
    "SLEFT",
    "SMESSAGE",
    "SMOVE",
    "SNEXT",
    "SOPTIONS",
    "SPREVIOUS",
    "SPRINT",
    "SREDO",
    "SREPLACE",
    "SRIGHT",
    "SRSUME",
    "SSAVE",
    "SSUSPEND",
    "SUNDO",
    "SUSPEND",
    "UNDO",
    "MOUSE",
    "RESIZE",
];

/// Parses an attribute name into its bitmask flag.
#[must_use]
pub fn attr_bit(name: &[u8]) -> Option<u8> {
    match name {
        b"blink" => Some(ATTR_BLINK),
        b"bold" => Some(ATTR_BOLD),
        b"dim" => Some(ATTR_DIM),
        b"reverse" => Some(ATTR_REVERSE),
        b"standout" => Some(ATTR_STANDOUT),
        b"underline" => Some(ATTR_UNDERLINE),
        _ => None,
    }
}

/// Formats active attribute bits into Zsh attribute names.
#[must_use]
pub fn active_attr_names(attrs: u8) -> Vec<SmallBytes> {
    let table = [
        (ATTR_BLINK, "blink"),
        (ATTR_BOLD, "bold"),
        (ATTR_DIM, "dim"),
        (ATTR_REVERSE, "reverse"),
        (ATTR_STANDOUT, "standout"),
        (ATTR_UNDERLINE, "underline"),
    ];
    table
        .iter()
        .filter(|&&(bit, _)| (attrs & bit) != 0)
        .map(|&(_, name)| SmallBytes::from(name))
        .collect()
}

/// One character cell inside a `zcurses` window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZcursesCell {
    pub ch: char,
    pub fg: SmallBytes,
    pub bg: SmallBytes,
    pub attrs: u8,
}

impl Default for ZcursesCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: SmallBytes::from("default"),
            bg: SmallBytes::from("default"),
            attrs: 0,
        }
    }
}

/// One logical window tracked by `zsh/curses`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZcursesWindow {
    pub name: SmallBytes,
    pub nlines: usize,
    pub ncols: usize,
    pub begin_y: usize,
    pub begin_x: usize,
    pub cur_y: usize,
    pub cur_x: usize,
    pub attrs: u8,
    pub fg: SmallBytes,
    pub bg: SmallBytes,
    pub bg_ch: char,
    pub scrollok: bool,
    pub timeout_ms: i32,
    pub cells: Vec<ZcursesCell>,
    pub dirty: bool,
}

impl ZcursesWindow {
    /// Creates a blank window filled with spaces using default colors.
    #[must_use]
    pub fn new(
        name: SmallBytes,
        nlines: usize,
        ncols: usize,
        begin_y: usize,
        begin_x: usize,
    ) -> Self {
        let len = nlines.saturating_mul(ncols);
        Self {
            name,
            nlines,
            ncols,
            begin_y,
            begin_x,
            cur_y: 0,
            cur_x: 0,
            attrs: 0,
            fg: SmallBytes::from("default"),
            bg: SmallBytes::from("default"),
            bg_ch: ' ',
            scrollok: false,
            timeout_ms: -1,
            cells: vec![ZcursesCell::default(); len],
            dirty: true,
        }
    }

    #[must_use]
    pub fn cell_index(&self, y: usize, x: usize) -> Option<usize> {
        (y < self.nlines && x < self.ncols).then(|| y * self.ncols + x)
    }

    pub fn write_char(&mut self, ch: char) {
        if self.nlines == 0 || self.ncols == 0 {
            return;
        }
        if ch == '\n' {
            self.cur_x = 0;
            if self.cur_y + 1 < self.nlines {
                self.cur_y += 1;
            } else if self.scrollok {
                self.scroll_lines(1);
            }
            self.dirty = true;
            return;
        }
        if ch == '\r' {
            self.cur_x = 0;
            return;
        }
        if let Some(idx) = self.cell_index(self.cur_y, self.cur_x) {
            self.cells[idx] = ZcursesCell {
                ch,
                fg: self.fg.clone(),
                bg: self.bg.clone(),
                attrs: self.attrs,
            };
            self.dirty = true;
        }
        if self.cur_x + 1 < self.ncols {
            self.cur_x += 1;
        } else {
            self.cur_x = 0;
            if self.cur_y + 1 < self.nlines {
                self.cur_y += 1;
            } else if self.scrollok {
                self.scroll_lines(1);
            }
        }
    }

    pub fn scroll_lines(&mut self, delta: isize) {
        if self.nlines == 0 || self.ncols == 0 || delta == 0 {
            return;
        }
        let blank = ZcursesCell {
            ch: self.bg_ch,
            fg: self.fg.clone(),
            bg: self.bg.clone(),
            attrs: self.attrs,
        };
        let n = delta.unsigned_abs().min(self.nlines);
        if delta > 0 {
            let shift = n * self.ncols;
            self.cells.drain(0..shift);
            self.cells.resize(self.nlines * self.ncols, blank);
        } else {
            let total = self.nlines * self.ncols;
            let shift = n * self.ncols;
            self.cells.truncate(total.saturating_sub(shift));
            let mut next = vec![blank; shift];
            next.append(&mut self.cells);
            self.cells = next;
        }
        self.dirty = true;
    }
}

/// Session-scoped `zsh/curses` state stored in [`crate::SessionState`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZcursesState {
    pub initialized: bool,
    pub term_lines: usize,
    pub term_cols: usize,
    pub window_order: Vec<SmallBytes>,
    pub windows: BTreeMap<SmallBytes, ZcursesWindow>,
}

impl ZcursesState {
    /// Initializes `stdscr` with `(lines, cols)` and resets all other windows.
    pub fn init(&mut self, lines: usize, cols: usize) {
        self.initialized = true;
        self.term_lines = lines.max(1);
        self.term_cols = cols.max(1);
        self.window_order.clear();
        self.windows.clear();
        let stdscr = SmallBytes::from("stdscr");
        self.window_order.push(stdscr.clone());
        self.windows.insert(
            stdscr.clone(),
            ZcursesWindow::new(stdscr, self.term_lines, self.term_cols, 0, 0),
        );
    }

    /// Ends curses mode and clears all windows.
    pub fn end(&mut self) {
        self.initialized = false;
        self.window_order.clear();
        self.windows.clear();
    }
}
