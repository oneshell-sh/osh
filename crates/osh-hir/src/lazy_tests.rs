use osh_core::{Interner, Span};
use smallvec::smallvec;

use super::*;
use crate::stmt::{SimpleCmd, Stmt};
use crate::word::{ParamExpand, WordExpr, WordPart};

#[test]
fn lazy_archive_defers_deserialization_and_remaps_symbols() {
    let mut interner1 = Interner::new();
    let sym_x1 = interner1.intern_str("lazy_var");
    let span = Span::new(SourceId(1), 0, 14);
    let mut unit = HirUnit::new(DialectId::Zsh);
    unit.source = Some(SmallBytes::from("echo $lazy_var"));
    let cmd = unit.alloc_word(WordExpr::literal("echo", false), span);
    let arg = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand::named(sym_x1)))],
            concat_override: None,
        },
        span,
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![cmd, arg],
            redirs: smallvec![],
        }),
        span,
    );
    unit.set_root(root);

    let mut remapper = SymbolRemapper::new();
    let (encoded, has_source) = encode_hir_unit_aligned(&unit, &mut remapper);
    assert!(has_source);
    let sym_table = remapper.into_table(&interner1);

    let mut interner2 = Interner::new();
    let _ = interner2.intern_str("shift_0");
    let _ = interner2.intern_str("shift_1");
    let sym_map: Arc<[Symbol]> = sym_table
        .iter()
        .map(|b| interner2.intern(b))
        .collect::<Vec<_>>()
        .into();

    // Place archive at a non-zero 16-byte-aligned offset inside a larger AlignedVec.
    let mut buf = AlignedVec::<16>::new();
    buf.extend_from_slice(&[0u8; 32]);
    buf.extend_from_slice(&encoded);
    let lazy = LazyHirArchive::new(
        Arc::new(buf),
        32,
        encoded.len(),
        SourceId(42),
        DialectId::Zsh,
        [root],
        sym_map,
        Some(SmallBytes::from("echo $lazy_var")),
    )
    .unwrap();

    assert!(!lazy.is_loaded());
    assert_eq!(lazy.validate_archived_header(), Ok(()));
    assert!(!lazy.is_loaded(), "header validation must not deserialize");
    let decoded = lazy.try_get().unwrap();
    assert!(lazy.is_loaded());
    assert_eq!(decoded.stmts[0].1.source, SourceId(42));
    assert_eq!(
        decoded.source.as_ref().map(SmallBytes::as_bytes),
        Some(b"echo $lazy_var".as_slice())
    );
    // Second call hits OnceLock fast path and returns the identical Arc.
    assert!(Arc::ptr_eq(decoded, lazy.try_get().unwrap()));
}

#[test]
fn lazy_archive_rejects_misaligned_empty_or_oob_slices() {
    let mut buf = AlignedVec::<16>::new();
    buf.extend_from_slice(&[0u8; 32]);
    let buf: Arc<dyn super::AlignedBytes> = Arc::new(buf);
    let syms: Arc<[Symbol]> = Vec::new().into();

    assert_eq!(
        LazyHirArchive::new(
            Arc::clone(&buf),
            8,
            16,
            SourceId(0),
            DialectId::Zsh,
            [],
            Arc::clone(&syms),
            None
        )
        .unwrap_err(),
        CodecError::InvalidSourceRange
    );
    assert_eq!(
        LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            0,
            SourceId(0),
            DialectId::Zsh,
            [],
            Arc::clone(&syms),
            None
        )
        .unwrap_err(),
        CodecError::InvalidSourceRange
    );
    assert_eq!(
        LazyHirArchive::new(
            Arc::clone(&buf),
            16,
            32,
            SourceId(0),
            DialectId::Zsh,
            [],
            Arc::clone(&syms),
            None
        )
        .unwrap_err(),
        CodecError::InvalidSourceRange
    );
}

#[test]
fn lazy_archive_try_get_and_header_validation_reject_corrupt_oob_and_dialect_mismatch() {
    // 1. Corrupt bytes: never fabricate an empty HirUnit.
    let mut corrupt = AlignedVec::<16>::new();
    corrupt.extend_from_slice(&[0xFFu8; 64]);
    let lazy_bad = LazyHirArchive::new(
        Arc::new(corrupt),
        0,
        64,
        SourceId(1),
        DialectId::Zsh,
        [StmtId(0)],
        Vec::new().into(),
        None,
    )
    .unwrap();
    assert_eq!(
        lazy_bad.validate_archived_header(),
        Err(CodecError::InvalidArchive)
    );
    assert_eq!(lazy_bad.try_get().unwrap_err(), CodecError::InvalidArchive);
    assert!(!lazy_bad.is_loaded());
    assert_eq!(lazy_bad.try_get().unwrap_err(), CodecError::InvalidArchive);

    // 2. Valid archived Zsh unit with 1 statement: reject OOB expected root and Bash dialect.
    let interner = Interner::new();
    let mut unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), 0, 1);
    let root = unit.alloc_stmt(Stmt::Empty, sp);
    unit.set_root(root);
    let mut remapper = SymbolRemapper::new();
    let (encoded, _) = encode_hir_unit_aligned(&unit, &mut remapper);
    let _ = remapper.into_table(&interner);
    let buf_len = encoded.len();
    let expected_csum = osh_core::fast_hash64(&encoded);
    let buf: Arc<dyn super::AlignedBytes> = Arc::new(encoded);
    let syms: Arc<[Symbol]> = Vec::new().into();

    let oob = LazyHirArchive::new(
        Arc::clone(&buf),
        0,
        buf_len,
        SourceId(0),
        DialectId::Zsh,
        [StmtId(99)],
        Arc::clone(&syms),
        None,
    )
    .unwrap();
    assert_eq!(
        oob.validate_archived_header(),
        Err(CodecError::InvalidArchive)
    );
    assert_eq!(oob.try_get().unwrap_err(), CodecError::InvalidArchive);

    let wrong_dialect = LazyHirArchive::new(
        Arc::clone(&buf),
        0,
        buf_len,
        SourceId(0),
        DialectId::Bash,
        [root],
        syms,
        None,
    )
    .unwrap();
    assert_eq!(
        wrong_dialect.validate_archived_header(),
        Err(CodecError::InvalidArchive)
    );
    assert_eq!(
        wrong_dialect.try_get().unwrap_err(),
        CodecError::InvalidArchive
    );

    // 3. Per-body checksum passes on intact bytes and rejects a 1-bit flip on first decode.
    let mut flipped = buf.as_bytes().to_vec();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0x01;
    let mut flipped_aligned = AlignedVec::<16>::with_capacity(flipped.len());
    flipped_aligned.extend_from_slice(&flipped);
    let ok_csum = LazyHirArchive::new(
        Arc::clone(&buf),
        0,
        buf_len,
        SourceId(0),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_body_checksum(expected_csum);
    assert!(ok_csum.try_get().is_ok());

    let bad_csum = LazyHirArchive::new(
        Arc::new(flipped_aligned),
        0,
        flipped.len(),
        SourceId(0),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_body_checksum(expected_csum);
    assert_eq!(
        bad_csum.validate_archived_header(),
        Err(CodecError::InvalidArchive)
    );
    assert_eq!(bad_csum.try_get().unwrap_err(), CodecError::InvalidArchive);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "requires host filesystem and clock I/O disallowed under Miri isolation"
)]
fn lazy_source_file_slice_reads_exact_range_and_handles_drift() {
    let dir = std::env::temp_dir().join(format!(
        "osh-lazy-src-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("script.zsh");
    let full = b"line1\nline2\necho $lazy_var\nline4\n";
    std::fs::write(&path, full).unwrap();
    let start = 12u32;
    let end = 26u32;
    let path_sb = SmallBytes::from_slice(path.to_string_lossy().as_bytes());

    let mut unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), start, end);
    unit.source_byte_base = start;
    unit.source_line_base = 3;
    unit.source = Some(SmallBytes::from_slice(&full[start as usize..end as usize]));
    let root = unit.alloc_stmt(Stmt::Empty, sp);
    unit.set_root(root);

    let mut remapper = SymbolRemapper::new();
    let (encoded, has_source) = encode_hir_unit_aligned(&unit, &mut remapper);
    assert!(has_source);
    let buf: Arc<dyn super::AlignedBytes> = Arc::new(encoded);

    let ok = LazyHirArchive::new(
        Arc::clone(&buf),
        0,
        buf.as_bytes().len(),
        SourceId(7),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_lazy_source(LazySource::FileSlice {
        path: path_sb.clone(),
        start,
        end,
        expected_size: full.len() as u64,
    });
    let decoded = ok.try_get().unwrap();
    assert_eq!(decoded.source_slice(sp), Some(&b"echo $lazy_var"[..]));
    assert_eq!(decoded.file_line_at_offset(start), Some(3));

    // Size mismatch returns None gracefully without failing decode.
    let bad_size = LazyHirArchive::new(
        Arc::clone(&buf),
        0,
        buf.as_bytes().len(),
        SourceId(7),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_lazy_source(LazySource::FileSlice {
        path: path_sb,
        start,
        end,
        expected_size: full.len() as u64 + 1,
    });
    assert_eq!(bad_size.try_get().unwrap().source, None);

    // Missing file returns None gracefully without failing decode.
    let missing = LazyHirArchive::new(
        buf,
        0,
        bad_size.len,
        SourceId(7),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_lazy_source(LazySource::FileSlice {
        path: SmallBytes::from_slice(dir.join("missing.zsh").to_string_lossy().as_bytes()),
        start,
        end,
        expected_size: full.len() as u64,
    });
    assert_eq!(missing.try_get().unwrap().source, None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn self_contained_lazy_body_defers_symbol_interning_until_decode() {
    let mut interner1 = Interner::new();
    let sym_v = interner1.intern_str("deferred_sym_xyz");
    let span = Span::new(SourceId(0), 0, 10);
    let mut unit = HirUnit::new(DialectId::Zsh);
    let arg = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand::named(sym_v)))],
            concat_override: None,
        },
        span,
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![arg],
            redirs: smallvec![],
        }),
        span,
    );
    unit.set_root(root);

    let (encoded, _) = encode_lazy_hir_body_aligned(&unit, &interner1);
    let len = encoded.len();
    let lazy = LazyHirArchive::new(
        Arc::new(encoded),
        0,
        len,
        SourceId(9),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .unwrap()
    .with_self_contained_symbols();

    let mut interner2 = Interner::new();
    let _ = interner2.intern_str("offset_0");
    let _ = interner2.intern_str("offset_1");
    assert_eq!(lazy.validate_archived_header(), Ok(()));
    assert_eq!(lazy.try_get().unwrap_err(), CodecError::NeedsInterner);
    assert_eq!(lazy.decode_now().unwrap_err(), CodecError::NeedsInterner);
    assert!(!lazy.is_loaded());
    assert_eq!(interner2.lookup(b"deferred_sym_xyz"), None);

    let decoded = lazy.try_get_with_interner(&mut interner2).unwrap();
    let expected_sym = interner2.lookup(b"deferred_sym_xyz").expect("interned");
    assert_eq!(expected_sym, Symbol(2));
    match &decoded.words[0].0.parts[0] {
        WordPart::Param(p) => assert_eq!(p.target, crate::word::ParamTarget::Named(expected_sym)),
        other => panic!("unexpected part: {other:?}"),
    }
    // Once decoded, try_get() hits OnceLock without needing an interner.
    assert!(Arc::ptr_eq(decoded, lazy.try_get().unwrap()));
}
