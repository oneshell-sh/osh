use super::*;
use crate::bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH, FileStamp, WireBundle,
    WireEntryRef, decode_bytecode_bundle, decode_bytecode_bundle_lazy, fast_hash64,
    read_aligned_bundle,
};

fn pack_custom_lazy_bundle(
    syntax_opts: SyntaxOptions,
    body_root: StmtId,
    body_bytes: &[u8],
) -> (Vec<u8>, usize) {
    let padded_len = align16(body_bytes.len()).unwrap();
    let mut body_blob = body_bytes.to_vec();
    body_blob.resize(padded_len, 0);
    let bundle = WireBundle {
        symbols: Vec::new(),
        order: vec![WireEntryRef::LazyFunc(0)],
        chunks: Vec::new(),
        lazy_funcs: vec![WireLazyFuncGroup {
            start_byte: 0,
            end_byte: 0,
            syntax_opts: osh_hir::pack_syntax_options(syntax_opts),
            alias_fingerprint: 0,
            disabled_reswords_fp: 0,
            body_offset: 0,
            body_len: body_bytes.len() as u32,
            body_checksum: fast_hash64(body_bytes),
            body_has_source: false,
            items: vec![WireLazyFuncItem {
                names: vec![b"bad_fn".to_vec()],
                body_root,
                func_line_base: None,
                source_line: 1,
                defined_at: Span::new(SourceId(0), 0, 0),
                sticky_emulation: None,
                traced: false,
            }],
        }],
        body_blob_len: body_blob.len() as u64,
        zwc_mapped: false,
        zwc_members: Vec::new(),
        sentinel: u32::from_le_bytes(BYTECODE_CACHE_MAGIC),
    };
    let wire = rkyv::to_bytes::<RkyvError>(&bundle).unwrap();
    let wire_end = 80 + wire.len();
    let body_start = align16(wire_end).unwrap();
    let mut out = Vec::with_capacity(body_start + body_blob.len());
    out.extend_from_slice(&BYTECODE_CACHE_MAGIC);
    out.extend_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&[0u8; 48]); // zero FileStamp
    out.extend_from_slice(&(wire.len() as u64).to_le_bytes());
    out.extend_from_slice(&wire);
    out.resize(body_start, 0);
    out.extend_from_slice(&body_blob);
    let csum = fast_hash64(&out[24..wire_end]);
    out[16..24].copy_from_slice(&csum.to_le_bytes());
    (out, body_start)
}

#[test]
fn lazy_bundle_defers_body_validation_and_rejects_bad_or_flipped_bodies() {
    let mut unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), 0, 1);
    let body = unit.alloc_stmt(Stmt::Empty, sp);
    unit.set_root(body);
    let (valid_body, _) = encode_lazy_hir_body_aligned(&unit, &Interner::new());
    let zsh_opts = SyntaxOptions::for_dialect(DialectId::Zsh, false);
    let bash_opts = SyntaxOptions::for_dialect(DialectId::Bash, false);

    for (bytes, _) in [
        pack_custom_lazy_bundle(zsh_opts, body, &[0xFFu8; 64]),
        pack_custom_lazy_bundle(zsh_opts, StmtId(77), &valid_body),
        pack_custom_lazy_bundle(bash_opts, body, &valid_body),
    ] {
        let aligned =
            read_aligned_bundle(&mut std::io::Cursor::new(&bytes), bytes.len(), bytes.len())
                .unwrap()
                .unwrap();
        let (_, entries) = decode_bytecode_bundle_lazy(
            Arc::new(aligned),
            Some(FileStamp::default()),
            b"",
            SourceId(1),
            &mut Interner::new(),
        )
        .unwrap();
        let CachedEntry::LazyFunc(group) = &entries[0] else {
            panic!("expected LazyFunc");
        };
        assert_eq!(
            group
                .archive
                .try_get_with_interner(&mut Interner::new())
                .unwrap_err(),
            CodecError::InvalidArchive
        );
        let eager_err = decode_bytecode_bundle(
            &bytes,
            Some(FileStamp::default()),
            b"",
            SourceId(1),
            &mut Interner::new(),
        )
        .unwrap_err();
        assert_eq!(eager_err, BytecodeCodecError::InvalidArchive);
    }

    // Flip a byte inside the valid body (not trailing alignment padding):
    // lazy startup succeeds (body is untouched), first call rejects via body_checksum,
    // and eager decode rejects with ChecksumMismatch.
    let (mut flip, body_start) = pack_custom_lazy_bundle(zsh_opts, body, &valid_body);
    flip[body_start] ^= 0x01;
    let al = read_aligned_bundle(&mut std::io::Cursor::new(&flip), flip.len(), flip.len())
        .unwrap()
        .unwrap();
    let (_, entries) = decode_bytecode_bundle_lazy(
        Arc::new(al),
        Some(FileStamp::default()),
        b"",
        SourceId(1),
        &mut Interner::new(),
    )
    .unwrap();
    let CachedEntry::LazyFunc(group) = &entries[0] else {
        panic!("expected LazyFunc");
    };
    assert_eq!(
        group
            .archive
            .try_get_with_interner(&mut Interner::new())
            .unwrap_err(),
        CodecError::InvalidArchive
    );
    assert_eq!(
        decode_bytecode_bundle(
            &flip,
            Some(FileStamp::default()),
            b"",
            SourceId(1),
            &mut Interner::new()
        )
        .unwrap_err(),
        BytecodeCodecError::ChecksumMismatch
    );
}
