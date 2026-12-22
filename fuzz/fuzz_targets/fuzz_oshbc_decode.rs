#![no_main]

use std::io::Cursor;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use osh_core::{Interner, SourceId};
use osh_sys::FileMeta;
use osh_vm::bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH, CachedEntry,
    decode_bytecode_bundle_lazy, read_aligned_bundle, verify_zwc_header_for_meta,
};
use osh_vm::fast_hash64;

const MAX_BUNDLE_BYTES: usize = 256 * 1024;
const HEADER_LEN: usize = 80;

fn exercise_bundle(data: &[u8]) {
    let mut cursor = Cursor::new(data);
    let Ok(Some(buf)) = read_aligned_bundle(&mut cursor, data.len(), MAX_BUNDLE_BYTES) else {
        return;
    };
    let buf: Arc<dyn osh_hir::AlignedBytes> = Arc::new(buf);
    let _ = verify_zwc_header_for_meta(&buf, FileMeta::default());
    let mut interner = Interner::new();
    if let Ok((_, entries)) =
        decode_bytecode_bundle_lazy(buf, None, b"", SourceId(0), &mut interner)
    {
        for entry in entries {
            if let CachedEntry::LazyFunc(group) = entry {
                let _ = group.archive.try_get_with_interner(&mut interner);
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_BUNDLE_BYTES {
        return;
    }

    // 1. Raw arbitrary input (headers, truncation, magic corruption).
    exercise_bundle(data);

    // 2. When input is large enough, splice a valid magic/version/schema_hash/wire_len/checksum
    //    header so fuzzing penetrates directly into rkyv::access and lazy body validation.
    if data.len() >= HEADER_LEN {
        let mut patched = data.to_vec();
        patched[0..4].copy_from_slice(&BYTECODE_CACHE_MAGIC);
        patched[4..8].copy_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
        patched[8..16].copy_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
        let wire_len = (patched.len() - HEADER_LEN) as u64;
        patched[72..80].copy_from_slice(&wire_len.to_le_bytes());
        let sum = fast_hash64(&patched[24..]);
        patched[16..24].copy_from_slice(&sum.to_le_bytes());
        exercise_bundle(&patched);

        // 3. When input has trailing bytes beyond the header, also split payload and trailing
        //    `body_blob` so mutations directly reach lazy body decoding in `try_get_with_interner`.
        if data.len() > HEADER_LEN {
            let max_wire_len = data.len() - HEADER_LEN;
            let mut raw_len_bytes = [0u8; 8];
            raw_len_bytes.copy_from_slice(&data[72..80]);
            let split_wire_len = match usize::try_from(u64::from_le_bytes(raw_len_bytes)) {
                Ok(raw) if raw >= 1 && raw < max_wire_len => raw,
                _ => max_wire_len / 2,
            };
            if split_wire_len >= 1 {
                patched[72..80].copy_from_slice(&(split_wire_len as u64).to_le_bytes());
                let sum = fast_hash64(&patched[24..HEADER_LEN + split_wire_len]);
                patched[16..24].copy_from_slice(&sum.to_le_bytes());
                exercise_bundle(&patched);
            }
        }
    }
});
