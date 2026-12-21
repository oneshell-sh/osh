//! Thread-local direct-mapped cache for compiled shell patterns.

use std::cell::RefCell;

use osh_core::SmallBytes;

use super::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, normalize::classify_node,
    normalize::normalize_node, parser,
};

const CACHE_SLOTS: usize = 256;
const MAX_CACHED_PAT_LEN: usize = 512;

#[derive(Clone)]
struct CacheEntry {
    pat: Vec<u8>,
    opts: PatternOpts,
    flags: PatternCompileFlags,
    multibyte: bool,
    compiled: Pattern,
}

thread_local! {
    static PATTERN_CACHE: RefCell<Vec<Option<CacheEntry>>> =
        RefCell::new(vec![None; CACHE_SLOTS]);
}

#[inline]
fn is_plain_literal(pat: &[u8]) -> bool {
    !pat.iter().any(|&b| {
        matches!(
            b,
            b'*' | b'?' | b'[' | b'\\' | b'(' | b'|' | b'^' | b'~' | b'#' | b'<'
        )
    })
}

#[inline]
fn uses_runtime_env(pat: &[u8], env: PatternEnv<'_>) -> bool {
    env.collate_locale.is_some() || pat.windows(2).any(|w| matches!(w, b"[:" | b"[=" | b"[."))
}

#[inline]
fn hash_key(pat: &[u8], opts: PatternOpts, flags: PatternCompileFlags, multibyte: bool) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in pat {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let meta = u64::from(flags.disabled_mask)
        | (u64::from(flags.pathname) << 16)
        | (u64::from(opts.extended_glob) << 17)
        | (u64::from(opts.ksh_glob) << 18)
        | (u64::from(opts.sh_glob) << 19)
        | (u64::from(opts.nocase) << 20)
        | (u64::from(multibyte) << 21);
    h ^= meta;
    h = h.wrapping_mul(0x0100_0000_01b3);
    h
}

/// Compiles raw pattern bytes with runtime `IFS`/`WORDCHARS`, `SH_GLOB`/`disable -p` flags,
/// and `multibyte` mode, reusing a 256-slot thread-local cache for env-independent patterns.
#[must_use]
pub fn compile_pattern_bytes_cached(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
    flags: PatternCompileFlags,
    multibyte: bool,
) -> Pattern {
    if !opts.nocase && is_plain_literal(pat) {
        return Pattern::Literal(SmallBytes::from_slice(pat));
    }
    let cacheable = pat.len() <= MAX_CACHED_PAT_LEN && !uses_runtime_env(pat, env);
    if cacheable {
        let slot = (hash_key(pat, opts, flags, multibyte) as usize) & (CACHE_SLOTS - 1);
        let hit = PATTERN_CACHE.with(|cache| {
            let borrow = cache.borrow();
            borrow[slot].as_ref().and_then(|e| {
                (e.opts == opts && e.flags == flags && e.multibyte == multibyte && e.pat == pat)
                    .then(|| e.compiled.clone())
            })
        });
        if let Some(compiled) = hit {
            return compiled;
        }
        let compiled = compile_uncached(pat, opts, env, flags, multibyte);
        PATTERN_CACHE.with(|cache| {
            cache.borrow_mut()[slot] = Some(CacheEntry {
                pat: pat.to_vec(),
                opts,
                flags,
                multibyte,
                compiled: compiled.clone(),
            });
        });
        return compiled;
    }
    compile_uncached(pat, opts, env, flags, multibyte)
}

fn compile_uncached(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
    flags: PatternCompileFlags,
    multibyte: bool,
) -> Pattern {
    let (raw_root, capture_count) = parser::parse_pattern_bytes(pat, opts, env, flags);
    let root = normalize_node(raw_root);
    let compiled = classify_node(root, opts.nocase, capture_count);
    if multibyte {
        compiled.with_multibyte(true)
    } else {
        compiled
    }
}
