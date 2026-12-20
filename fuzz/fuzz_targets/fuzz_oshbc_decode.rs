#![no_main]

use std::io::Cursor;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use osh_core::{Interner, SourceId};
use osh_vm::bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH,
    decode_bytecode_bundle_lazy, read_aligned_bundle,
};
use osh_vm::fast_hash64;

const MAX_BUNDLE_BYTES: usize = 256 * 1024;
const HEADER_LEN: usize = 80;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_BUNDLE_BYTES {
        return;
    }

    // 1. Raw arbitrary input (headers, truncation, magic corruption).
    {
        let mut cursor = Cursor::new(data);
        if let Ok(Some(buf)) = read_aligned_bundle(&mut cursor, data.len(), MAX_BUNDLE_BYTES) {
            let mut interner = Interner::new();
            let _ = decode_bytecode_bundle_lazy(Arc::new(buf), None, b"", SourceId(0), &mut interner);
        }
    }

    // 2. When input is large enough, splice a valid magic/version/schema_hash/checksum header
    //    so fuzzing penetrates directly into rkyv::access and lazy body validation.
    if data.len() >= HEADER_LEN {
        let mut patched = data.to_vec();
        patched[0..4].copy_from_slice(&BYTECODE_CACHE_MAGIC);
        patched[4..8].copy_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
        patched[8..16].copy_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
        let sum = fast_hash64(&patched[24..]);
        patched[16..24].copy_from_slice(&sum.to_le_bytes());
        let mut cursor = Cursor::new(patched.as_slice());
        if let Ok(Some(buf)) = read_aligned_bundle(&mut cursor, patched.len(), MAX_BUNDLE_BYTES) {
            let mut interner = Interner::new();
            let _ = decode_bytecode_bundle_lazy(Arc::new(buf), None, b"", SourceId(0), &mut interner);
        }
    }
});
