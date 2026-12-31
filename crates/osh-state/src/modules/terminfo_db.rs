//! Pure terminfo/termcap capability database and ncurses binary parser.
//!
//! Reads compiled ncurses terminfo entries (`0x011a` 16-bit and `0x021e` 32-bit formats)
//! cached per `$TERM` with built-in `xterm-256color`/`vt100`/`dumb` fallbacks. Pure safe Rust
//! with zero external subprocesses.

use std::sync::{Arc, Mutex, OnceLock};

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::{OpenFlags, OsWorld};
use rustc_hash::FxHashMap;

use crate::ShellState;

/// Standard ncurses boolean capability indices `(terminfo_name, termcap_name, index)`.
const BOOL_CAPS: &[(&str, &str, usize)] = &[
    ("am", "am", 1),
    ("xenl", "xn", 7),
    ("bce", "ut", 28),
    ("msgr", "ms", 14),
    ("ccc", "cc", 27),
];

/// Standard ncurses numeric capability indices `(terminfo_name, termcap_name, index)`.
const NUM_CAPS: &[(&str, &str, usize)] = &[
    ("cols", "co", 0),
    ("it", "it", 1),
    ("lines", "li", 2),
    ("colors", "Co", 13),
    ("pairs", "pa", 14),
];

/// Standard ncurses string capability indices `(terminfo_name, termcap_name, index)`.
const STR_CAPS: &[(&str, &str, usize)] = &[
    ("cbt", "bt", 0),
    ("bel", "bl", 1),
    ("cr", "cr", 2),
    ("csr", "cs", 3),
    ("clear", "cl", 5),
    ("el", "ce", 6),
    ("ed", "cd", 7),
    ("cup", "cm", 10),
    ("cud1", "do", 11),
    ("home", "ho", 12),
    ("civis", "vi", 13),
    ("cub1", "le", 14),
    ("cnorm", "ve", 16),
    ("cuf1", "nd", 17),
    ("cuu1", "up", 19),
    ("cvvis", "vs", 20),
    ("bold", "md", 27),
    ("smcup", "ti", 28),
    ("dim", "mh", 30),
    ("rev", "mr", 34),
    ("smso", "so", 35),
    ("smul", "us", 36),
    ("sgr0", "me", 39),
    ("rmcup", "te", 40),
    ("rmso", "se", 43),
    ("rmul", "ue", 44),
    ("kdch1", "kD", 59),
    ("kcud1", "kd", 61),
    ("khome", "kh", 76),
    ("kcub1", "kl", 79),
    ("knp", "kN", 81),
    ("kpp", "kP", 82),
    ("kcuf1", "kr", 83),
    ("kcuu1", "ku", 87),
    ("rmkx", "ke", 88),
    ("smkx", "ks", 89),
    ("cud", "DO", 108),
    ("cub", "LE", 111),
    ("cuf", "RI", 112),
    ("cuu", "UP", 114),
    ("rc", "rc", 126),
    ("sc", "sc", 128),
    ("ht", "ta", 134),
    ("kcbt", "kB", 148),
    ("kend", "@7", 164),
    ("setaf", "AF", 359),
    ("setab", "AB", 360),
    ("op", "op", 297),
    ("oc", "oc", 298),
    ("hpa", "ch", 12),
];

/// Typed capability value stored in [`TermDb`].
#[derive(Clone, Debug)]
pub enum CapVal {
    Bool(bool),
    Num(i32),
    Str(SmallBytes),
}

/// Parsed terminfo and termcap capability tables for a single `$TERM`.
#[derive(Clone, Debug, Default)]
pub struct TermDb {
    pub ti: FxHashMap<SmallBytes, CapVal>,
    pub tc: FxHashMap<SmallBytes, CapVal>,
}

impl TermDb {
    fn add_num(&mut self, ti: &str, tc: &str, v: i32) {
        self.ti.insert(SmallBytes::from(ti), CapVal::Num(v));
        self.tc.insert(SmallBytes::from(tc), CapVal::Num(v));
    }

    fn add_str(&mut self, ti: &str, tc: &str, v: &[u8]) {
        let s = SmallBytes::from_slice(v);
        self.ti.insert(SmallBytes::from(ti), CapVal::Str(s.clone()));
        self.tc.insert(SmallBytes::from(tc), CapVal::Str(s));
    }
}

static TERM_CACHE: OnceLock<Mutex<FxHashMap<SmallBytes, Arc<TermDb>>>> = OnceLock::new();

fn current_term_name(state: &ShellState) -> SmallBytes {
    state
        .core
        .interner
        .lookup(b"TERM")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|s| s.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| SmallBytes::from("dumb"))
}

/// Loads (with per-`$TERM` caching) the terminfo/termcap database for the shell's current `$TERM`.
#[must_use]
pub fn load_term_db<W: OsWorld>(state: &ShellState, world: &mut W) -> Arc<TermDb> {
    let term = current_term_name(state);
    let cache = TERM_CACHE.get_or_init(|| Mutex::new(FxHashMap::default()));
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&term)
    {
        return Arc::clone(hit);
    }

    let db = Arc::new(
        read_terminfo_from_world(term.as_bytes(), state, world)
            .and_then(|bytes| parse_compiled_terminfo(&bytes))
            .unwrap_or_else(|| builtin_fallback_db(term.as_bytes())),
    );
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert(term, Arc::clone(&db));
    }
    db
}

fn read_terminfo_from_world<W: OsWorld>(
    term: &[u8],
    state: &ShellState,
    world: &mut W,
) -> Option<Vec<u8>> {
    if term.is_empty() || term.contains(&b'/') || term == b"." || term == b".." {
        return None;
    }
    let first = term[0] as char;
    let term_s = std::str::from_utf8(term).ok()?;
    let mut roots: Vec<String> = Vec::with_capacity(4);
    if let Some(sym) = state.core.interner.lookup(b"TERMINFO")
        && let Some(slot) = state.core.scopes.get(sym)
        && let Some(val) = slot.value.as_ref()
    {
        let p = String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned();
        if !p.is_empty() {
            roots.push(p);
        }
    }
    roots.push("/usr/share/terminfo".to_owned());
    roots.push("/lib/terminfo".to_owned());
    roots.push("/etc/terminfo".to_owned());

    for root in roots {
        let path_str = format!("{root}/{first}/{term_s}");
        if let Ok(nfb) = NulFreeBytes::new(path_str.as_bytes())
            && let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0)
        {
            let mut out = Vec::with_capacity(4096);
            let mut buf = [0u8; 4096];
            while let Ok(n) = world.read_fd(fd, &mut buf) {
                if n == 0 || out.len() >= 65536 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            let _ = world.close_fd(fd);
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

/// Parses a compiled ncurses terminfo blob (`0x011a` 16-bit or `0x021e` 32-bit format).
#[must_use]
pub fn parse_compiled_terminfo(data: &[u8]) -> Option<TermDb> {
    if data.len() < 12 {
        return None;
    }
    let magic = i16::from_le_bytes([data[0], data[1]]);
    let num_sz = match magic {
        0x011a => 2usize,
        0x021e => 4usize,
        _ => return None,
    };
    let name_sz = usize::try_from(i16::from_le_bytes([data[2], data[3]])).ok()?;
    let bool_cnt = usize::try_from(i16::from_le_bytes([data[4], data[5]])).ok()?;
    let num_cnt = usize::try_from(i16::from_le_bytes([data[6], data[7]])).ok()?;
    let str_cnt = usize::try_from(i16::from_le_bytes([data[8], data[9]])).ok()?;
    let str_tbl_sz = usize::try_from(i16::from_le_bytes([data[10], data[11]])).ok()?;

    let bool_off = 12usize.checked_add(name_sz)?;
    let mut num_off = bool_off.checked_add(bool_cnt)?;
    if num_off % 2 == 1 {
        num_off += 1;
    }
    let str_off = num_off.checked_add(num_cnt.checked_mul(num_sz)?)?;
    let tbl_off = str_off.checked_add(str_cnt.checked_mul(2)?)?;
    let tbl_end = tbl_off.checked_add(str_tbl_sz)?;
    if tbl_end > data.len() {
        return None;
    }

    let bools = &data[bool_off..bool_off + bool_cnt];
    let str_tbl = &data[tbl_off..tbl_end];
    let mut db = TermDb::default();

    for &(ti_name, tc_name, idx) in BOOL_CAPS {
        if let Some(&b) = bools.get(idx)
            && b == 1
        {
            db.ti.insert(SmallBytes::from(ti_name), CapVal::Bool(true));
            db.tc.insert(SmallBytes::from(tc_name), CapVal::Bool(true));
        }
    }

    for &(ti_name, tc_name, idx) in NUM_CAPS {
        if idx < num_cnt {
            let pos = num_off + idx * num_sz;
            let val = if num_sz == 4 {
                i32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
            } else {
                i32::from(i16::from_le_bytes([data[pos], data[pos + 1]]))
            };
            if val >= 0 {
                db.ti.insert(SmallBytes::from(ti_name), CapVal::Num(val));
                db.tc.insert(SmallBytes::from(tc_name), CapVal::Num(val));
            }
        }
    }

    for &(ti_name, tc_name, idx) in STR_CAPS {
        if idx < str_cnt {
            let pos = str_off + idx * 2;
            let s_off = i16::from_le_bytes([data[pos], data[pos + 1]]);
            if s_off >= 0 {
                let start = s_off as usize;
                if start < str_tbl.len()
                    && let Some(rel_end) = str_tbl[start..].iter().position(|&b| b == 0)
                {
                    let val = SmallBytes::from_slice(&str_tbl[start..start + rel_end]);
                    db.ti
                        .insert(SmallBytes::from(ti_name), CapVal::Str(val.clone()));
                    db.tc.insert(SmallBytes::from(tc_name), CapVal::Str(val));
                }
            }
        }
    }

    Some(db)
}

/// Built-in fallback capability database for `xterm-256color`/`vt100`/`dumb` when no compiled
/// terminfo file is readable.
#[must_use]
pub fn builtin_fallback_db(term: &[u8]) -> TermDb {
    let mut db = TermDb::default();
    db.add_num("cols", "co", 80);
    db.add_num("lines", "li", 24);
    db.add_str("cr", "cr", b"\r");
    db.add_str("cud1", "do", b"\n");
    db.add_str("bel", "bl", b"\x07");
    if term == b"dumb" {
        return db;
    }
    let has_256 = term.windows(3).any(|w| w == b"256")
        || term.starts_with(b"xterm")
        || term.starts_with(b"alacritty")
        || term.starts_with(b"kitty")
        || term.starts_with(b"wezterm")
        || term.starts_with(b"tmux");
    if has_256 {
        db.add_num("colors", "Co", 256);
    } else if term != b"vt100" {
        db.add_num("colors", "Co", 8);
    }
    db.add_str("civis", "vi", b"\x1b[?25l");
    db.add_str("cnorm", "ve", b"\x1b[?12l\x1b[?25h");
    db.add_str("cuu1", "up", b"\x1b[A");
    db.add_str("cuf1", "nd", b"\x1b[C");
    db.add_str("cub1", "le", b"\x08");
    db.add_str("smkx", "ks", b"\x1b[?1h\x1b=");
    db.add_str("rmkx", "ke", b"\x1b[?1l\x1b>");
    db.add_str("sgr0", "me", b"\x1b(B\x1b[m");
    db.add_str("bold", "md", b"\x1b[1m");
    db.add_str("dim", "mh", b"\x1b[2m");
    db.add_str("smul", "us", b"\x1b[4m");
    db.add_str("rmul", "ue", b"\x1b[24m");
    db.add_str("rev", "mr", b"\x1b[7m");
    db.add_str("clear", "cl", b"\x1b[H\x1b[2J");
    db.add_str("el", "ce", b"\x1b[K");
    db.add_str("ed", "cd", b"\x1b[J");
    db.add_str("cup", "cm", b"\x1b[%i%p1%d;%p2%dH");
    db.add_str(
        "setaf",
        "AF",
        b"\x1b[%?%p1%{8}%<%t3%p1%d%e%p1%{16}%<%t9%p1%{8}%-%d%e38;5;%p1%d%;m",
    );
    db.add_str(
        "setab",
        "AB",
        b"\x1b[%?%p1%{8}%<%t4%p1%d%e%p1%{16}%<%t10%p1%{8}%-%d%e48;5;%p1%d%;m",
    );
    db
}

/// Renders a single [`CapVal`] into its Zsh `$terminfo` / `$termcap` string representation.
#[must_use]
pub fn render_cap_val(v: &CapVal) -> SmallBytes {
    match v {
        CapVal::Bool(true) => SmallBytes::from("yes"),
        CapVal::Bool(false) => SmallBytes::from("no"),
        CapVal::Num(n) => SmallBytes::from(n.to_string()),
        CapVal::Str(s) => s.clone(),
    }
}

/// Builds the `$terminfo` associative array respecting the current `$TERM`.
#[must_use]
pub fn build_terminfo_assoc<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> FxHashMap<SmallBytes, SmallBytes> {
    let db = load_term_db(state, world);
    cap_map_to_assoc(&db.ti)
}

/// Builds the `$termcap` associative array respecting the current `$TERM`.
#[must_use]
pub fn build_termcap_assoc<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> FxHashMap<SmallBytes, SmallBytes> {
    let db = load_term_db(state, world);
    cap_map_to_assoc(&db.tc)
}

/// Looks up a single `$terminfo` capability respecting the current `$TERM`.
#[must_use]
pub fn lookup_terminfo_cap<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    key: &[u8],
) -> Option<SmallBytes> {
    let db = load_term_db(state, world);
    db.ti.get(key).map(render_cap_val)
}

/// Looks up a single `$termcap` capability respecting the current `$TERM`.
#[must_use]
pub fn lookup_termcap_cap<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    key: &[u8],
) -> Option<SmallBytes> {
    let db = load_term_db(state, world);
    db.tc.get(key).map(render_cap_val)
}

fn cap_map_to_assoc(src: &FxHashMap<SmallBytes, CapVal>) -> FxHashMap<SmallBytes, SmallBytes> {
    let mut out = FxHashMap::with_capacity_and_hasher(src.len(), Default::default());
    for (k, v) in src {
        out.insert(k.clone(), render_cap_val(v));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_db_matches_term_capabilities() {
        let xterm = builtin_fallback_db(b"xterm-256color");
        assert!(matches!(
            xterm.ti.get(b"colors".as_slice()),
            Some(CapVal::Num(256))
        ));
        assert!(matches!(
            xterm.tc.get(b"Co".as_slice()),
            Some(CapVal::Num(256))
        ));
        assert!(matches!(
            xterm.ti.get(b"civis".as_slice()),
            Some(CapVal::Str(s)) if s.as_bytes() == b"\x1b[?25l"
        ));

        let dumb = builtin_fallback_db(b"dumb");
        assert!(!dumb.ti.contains_key(b"colors".as_slice()));
        assert!(!dumb.ti.contains_key(b"civis".as_slice()));
    }
}
