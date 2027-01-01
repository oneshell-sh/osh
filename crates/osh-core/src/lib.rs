#![forbid(unsafe_code)]

//! Core zero-copy byte strings, branded primitive identifiers, instantiable symbol
//! interning, and dialect semantic policies for `osh`.

mod bash_quote;
pub mod bytes;
pub mod eval_policy;
pub mod ids;
mod int_constant;
mod nul_free;
pub mod options;
pub mod policy;
pub mod shell_options;
mod signal;
mod var_name;

pub use bash_quote::BashQuoter;
pub use bytes::{SMALL_BYTES_INLINE_CAP, SmallBytes, strip_nul_bytes};
pub use eval_policy::EvalPolicy;
pub use ids::{
    ExitStatus, Fd, Interner, InvalidFdError, JobId, Pgid, Pid, Signal, SourceId, Span, Symbol,
};
pub use int_constant::{IntConstantError, int_constant_len, parse_int_constant};
pub use nul_free::{NulByteError, NulFreeBytes};
pub use options::{EmulationMode, OPTION_WORDS, OptId, OptionBits};
pub use policy::{
    AliasMode, ArrayBase, ConcatMode, DiagStyle, DialectCaps, DialectId, EchoMode, NoMatchPolicy,
    NulPolicy, ShellProfile, SpecialBuiltinMode, SyntaxOptions,
};
pub use shell_options::{
    CondGlobMode, NounsetErrorKind, RematchMode, ShellOptions, SubshellExitTrapPolicy,
};
pub use var_name::{is_ident_cont, is_ident_start, is_valid_ident, split_subscript};

/// Fast deterministic 64-bit word-wise hash for file-stamp fingerprinting and payload integrity.
#[inline]
#[must_use]
pub fn fast_hash64(bytes: &[u8]) -> u64 {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    const K3: u64 = 0x94d0_49bb_1331_11eb;

    let mut acc = K1 ^ (bytes.len() as u64).wrapping_mul(K2);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        acc ^= word.wrapping_mul(K2);
        acc = acc.rotate_left(27).wrapping_mul(K1);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        acc ^= tail.wrapping_mul(K3);
        acc = acc.rotate_left(31).wrapping_mul(K1);
    }
    acc ^= acc >> 30;
    acc = acc.wrapping_mul(K2);
    acc ^= acc >> 27;
    acc = acc.wrapping_mul(K3);
    acc ^ (acc >> 31)
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::collections::BTreeSet;
    use std::hash::BuildHasher;

    use rustc_hash::{FxBuildHasher, FxHashMap};

    use super::*;

    #[test]
    fn small_bytes_size_and_inline_boundary() {
        assert_eq!(std::mem::size_of::<SmallBytes>(), 24);

        let empty = SmallBytes::default();
        assert!(empty.is_empty());
        assert!(empty.is_inline());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.as_bytes(), b"");

        let at_cap = SmallBytes::from(&[b'a'; 22]);
        assert!(at_cap.is_inline());
        assert_eq!(at_cap.len(), 22);
        assert_eq!(at_cap.as_str(), Ok("aaaaaaaaaaaaaaaaaaaaaa"));

        let over_cap = SmallBytes::from(&[b'b'; 23]);
        assert!(!over_cap.is_inline());
        assert_eq!(over_cap.len(), 23);
        assert_eq!(over_cap.as_bytes(), &[b'b'; 23]);

        assert!(SmallBytes::from(vec![b'x'; 22]).is_inline());
        assert!(!SmallBytes::from(vec![b'y'; 23]).is_inline());
    }

    #[test]
    fn inline_and_slice_equality_ordering_and_hash_parity() {
        let inline = SmallBytes::from("hello");
        let heap_parent = SmallBytes::from("0123456789_hello_0123456789");
        let slice = heap_parent.slice(11..16);

        assert!(inline.is_inline());
        assert!(!slice.is_inline());
        assert_eq!(inline, slice);
        assert_eq!(inline.cmp(&slice), Ordering::Equal);

        let hasher = FxBuildHasher;
        assert_eq!(hasher.hash_one(&inline), hasher.hash_one(&slice));
        assert_eq!(
            hasher.hash_one(&inline),
            hasher.hash_one(b"hello".as_slice())
        );

        let mut map: FxHashMap<SmallBytes, u32> = FxHashMap::default();
        map.insert(inline.clone(), 42);
        assert_eq!(map.get(&slice), Some(&42));
        assert_eq!(map.get(b"hello".as_slice()), Some(&42));

        let mut set = BTreeSet::new();
        set.insert(inline);
        assert!(!set.insert(slice));
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn zero_copy_prefix_suffix_and_inline_strips() {
        let orig = SmallBytes::from("foo_middle_payload_exceeding_22_bytes_baz");
        assert!(!orig.is_inline());

        let stripped_prefix = orig.strip_prefix_bytes(b"foo_").expect("prefix matches");
        assert_eq!(
            stripped_prefix.as_bytes(),
            b"middle_payload_exceeding_22_bytes_baz"
        );
        assert!(orig.shares_backing(&stripped_prefix));

        let stripped_both = stripped_prefix
            .strip_suffix_bytes(b"_baz")
            .expect("suffix matches");
        assert_eq!(
            stripped_both.as_bytes(),
            b"middle_payload_exceeding_22_bytes"
        );
        assert!(orig.shares_backing(&stripped_both));

        let sub = stripped_both.slice(7..14);
        assert_eq!(sub.as_bytes(), b"payload");
        assert!(orig.shares_backing(&sub));
        assert_eq!(orig.strip_prefix_bytes(b"nope"), None);
        assert_eq!(orig.strip_suffix_bytes(b"nope"), None);
        let (hi, lo) = (10, 5);
        assert_eq!(orig.try_slice(hi..lo), None);
        assert_eq!(orig.try_slice(0..orig.len() + 1), None);

        let small = SmallBytes::from("foo_bar_baz");
        assert!(small.is_inline());
        let p = small.strip_prefix_bytes(b"foo_").expect("inline prefix");
        assert!(p.is_inline());
        assert_eq!(p, "bar_baz");
        let b = p.strip_suffix_bytes(b"_baz").expect("inline suffix");
        assert!(b.is_inline());
        assert_eq!(b, "bar");
        assert_eq!(small.slice(4..7), "bar");
    }

    #[test]
    fn embedded_nul_preservation_vs_nul_free_rejection() {
        let inline_nul = SmallBytes::from(b"ab\0cd\xff".as_slice());
        assert!(inline_nul.is_inline());
        assert_eq!(inline_nul.as_bytes(), b"ab\0cd\xff");
        assert!(inline_nul.as_str().is_err());
        assert_eq!(
            inline_nul.strip_prefix_bytes(b"ab\0").unwrap().as_bytes(),
            b"cd\xff"
        );

        let heap_nul = SmallBytes::from(b"0123456789\0abcdefghij\0klmno".as_slice());
        assert!(!heap_nul.is_inline());
        assert_eq!(heap_nul.as_bytes(), b"0123456789\0abcdefghij\0klmno");

        assert_eq!(
            NulFreeBytes::try_from(&inline_nul)
                .unwrap_err()
                .nul_position(),
            2
        );
        assert_eq!(
            NulFreeBytes::try_from(&heap_nul)
                .unwrap_err()
                .nul_position(),
            10
        );

        let valid = NulFreeBytes::new(b"/usr/bin/env").expect("valid path");
        assert_eq!(valid.as_bytes(), b"/usr/bin/env");
        assert_eq!(valid.as_c_bytes(), b"/usr/bin/env\0");
        assert_eq!(valid.as_c_str().to_bytes(), b"/usr/bin/env");
        assert_eq!(valid.len(), 12);
        assert!(!valid.is_empty());

        let empty = NulFreeBytes::new(b"").expect("empty C string is valid");
        assert!(empty.is_empty());
        assert_eq!(empty.as_bytes(), b"");
        assert_eq!(empty.as_c_bytes(), b"\0");
    }
}
