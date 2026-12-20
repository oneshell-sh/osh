//! Lazy read-only `$langinfo` associative array for the `zsh/langinfo` module.

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::expand::lazy_tables::{build_colon_array, lookup_scope_scalar, sorted_assoc};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// What the C library calls the character set of the C locale.
const ASCII: &str = if cfg!(target_os = "macos") {
    "US-ASCII"
} else {
    "ANSI_X3.4-1968"
};

const STATIC_LANGINFO: &[(&[u8], &[u8])] = &[
    (b"ABDAY_1", b"Sun"),
    (b"ABDAY_2", b"Mon"),
    (b"ABDAY_3", b"Tue"),
    (b"ABDAY_4", b"Wed"),
    (b"ABDAY_5", b"Thu"),
    (b"ABDAY_6", b"Fri"),
    (b"ABDAY_7", b"Sat"),
    (b"DAY_1", b"Sunday"),
    (b"DAY_2", b"Monday"),
    (b"DAY_3", b"Tuesday"),
    (b"DAY_4", b"Wednesday"),
    (b"DAY_5", b"Thursday"),
    (b"DAY_6", b"Friday"),
    (b"DAY_7", b"Saturday"),
    (b"ABMON_1", b"Jan"),
    (b"ABMON_2", b"Feb"),
    (b"ABMON_3", b"Mar"),
    (b"ABMON_4", b"Apr"),
    (b"ABMON_5", b"May"),
    (b"ABMON_6", b"Jun"),
    (b"ABMON_7", b"Jul"),
    (b"ABMON_8", b"Aug"),
    (b"ABMON_9", b"Sep"),
    (b"ABMON_10", b"Oct"),
    (b"ABMON_11", b"Nov"),
    (b"ABMON_12", b"Dec"),
    (b"MON_1", b"January"),
    (b"MON_2", b"February"),
    (b"MON_3", b"March"),
    (b"MON_4", b"April"),
    (b"MON_5", b"May"),
    (b"MON_6", b"June"),
    (b"MON_7", b"July"),
    (b"MON_8", b"August"),
    (b"MON_9", b"September"),
    (b"MON_10", b"October"),
    (b"MON_11", b"November"),
    (b"MON_12", b"December"),
    (b"AM_STR", b"AM"),
    (b"PM_STR", b"PM"),
    (b"D_FMT", b"%m/%d/%Y"),
    (b"T_FMT", b"%H:%M:%S"),
    (b"T_FMT_AMPM", b"%I:%M:%S %p"),
    (b"D_T_FMT", b"%a %d %b %Y %r %Z"),
    (b"RADIXCHAR", b"."),
    (b"THOUSEP", b""),
    (b"YESEXPR", b"^[+1yY]"),
    (b"NOEXPR", b"^[-0nN]"),
    (b"CRNCYSTR", b"-$"),
    (b"ERA", b""),
    (b"ERA_D_FMT", b""),
    (b"ERA_D_T_FMT", b""),
    (b"ERA_T_FMT", b""),
    (b"ALT_DIGITS", b""),
];

fn active_codeset<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> SmallBytes {
    let locale = lookup_scope_scalar(ctx, b"LC_ALL")
        .filter(|s| !s.is_empty())
        .or_else(|| lookup_scope_scalar(ctx, b"LC_CTYPE").filter(|s| !s.is_empty()))
        .or_else(|| lookup_scope_scalar(ctx, b"LANG").filter(|s| !s.is_empty()));

    match locale {
        Some(loc) => {
            let b = loc.as_bytes();
            if b == b"C" || b == b"POSIX" {
                return SmallBytes::from(ASCII);
            }
            if let Some(dot) = b.iter().position(|&c| c == b'.') {
                let tail = &b[dot + 1..];
                let enc = match tail.iter().position(|&c| c == b'@') {
                    Some(at) => &tail[..at],
                    None => tail,
                };
                if enc.eq_ignore_ascii_case(b"utf-8") || enc.eq_ignore_ascii_case(b"utf8") {
                    return SmallBytes::from("UTF-8");
                }
                if !enc.is_empty() {
                    return SmallBytes::from_slice(enc);
                }
            }
            SmallBytes::from("UTF-8")
        }
        None => SmallBytes::from(ASCII),
    }
}

pub(super) fn lookup_langinfo_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    key: &[u8],
) -> Option<SmallBytes> {
    if key == b"CODESET" {
        return Some(active_codeset(ctx));
    }
    STATIC_LANGINFO
        .iter()
        .find(|&&(k, _)| k == key)
        .map(|&(_, v)| SmallBytes::from_slice(v))
}

pub(super) fn build_langinfo_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut pairs = Vec::with_capacity(STATIC_LANGINFO.len() + 1);
    pairs.push((SmallBytes::from("CODESET"), active_codeset(ctx)));
    for &(k, v) in STATIC_LANGINFO {
        pairs.push((SmallBytes::from_slice(k), SmallBytes::from_slice(v)));
    }
    ParamVal::Assoc(pairs)
}

/// Enumerates all executable files across `$PATH` merged with `path_cache` for `$commands`.
pub(super) fn build_commands_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> ParamVal {
    let mut map: FxHashMap<SmallBytes, SmallBytes> = FxHashMap::default();
    let dirs = build_colon_array(ctx, b"PATH").unwrap_or_else(|| {
        vec![
            SmallBytes::from("/usr/local/bin"),
            SmallBytes::from("/usr/bin"),
            SmallBytes::from("/bin"),
        ]
    });
    for dir in dirs {
        let dir_bytes = if dir.is_empty() {
            b".".as_slice()
        } else {
            dir.as_bytes()
        };
        let Ok(dir_nfb) = NulFreeBytes::new(dir_bytes) else {
            continue;
        };
        let Ok(entries) = ctx.world.read_dir(&dir_nfb) else {
            continue;
        };
        for entry in entries {
            let name = entry.name.as_bytes();
            if name.is_empty() || name == b"." || name == b".." || map.contains_key(&entry.name) {
                continue;
            }
            let mut full = Vec::with_capacity(dir_bytes.len() + 1 + name.len());
            full.extend_from_slice(dir_bytes);
            if !full.ends_with(b"/") {
                full.push(b'/');
            }
            full.extend_from_slice(name);
            if let Ok(full_nfb) = NulFreeBytes::new(full)
                && ctx
                    .world
                    .stat(&full_nfb)
                    .is_ok_and(|st| st.is_file && (st.mode & 0o111) != 0)
            {
                map.insert(entry.name, SmallBytes::from_slice(full_nfb.as_bytes()));
            }
        }
    }
    for (&k, p) in &ctx.state.core.path_table {
        if let Some(name) = ctx.state.core.interner.try_resolve(k) {
            map.insert(
                SmallBytes::from_slice(name),
                SmallBytes::from_slice(p.path.as_bytes()),
            );
        }
    }
    sorted_assoc(map)
}
