//! Lazy read-only `$langinfo` associative array for the `zsh/langinfo` module.

use osh_core::SmallBytes;
use osh_sys::OsWorld;

use crate::expand::lazy_tables::lookup_scope_scalar;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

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
                return SmallBytes::from("ANSI_X3.4-1968");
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
        None => SmallBytes::from("ANSI_X3.4-1968"),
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
