//! Unit tests for the `OSHB` bytecode bundle codec (`encode_bytecode_bundle`,
//! `decode_bytecode_bundle`, `verify_bytecode_bundle_header`, and direct `exec_chunk`).

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Interner, SourceId, Span, SyntaxOptions};
use osh_hir::{ArithBinOp, ArithExpr, HirUnit, LoopStmt, SimpleCmd, Stmt, WordExpr};
use osh_state::ShellState;
use osh_sys::{FileMeta, MockWorld};
use smallvec::smallvec;

use crate::bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BytecodeCodecError, CachedChunk, CachedChunkRef,
    FileStamp, decode_bytecode_bundle, encode_bytecode_bundle, fast_hash64,
    verify_bytecode_bundle_header,
};
use crate::bytecode::compile_hir;
use crate::traits::{NoopBuiltins, NoopEvalHost};
use crate::vm::ShellVm;

#[test]
fn round_trip_bytecode_bundle_symbol_remap_and_direct_exec_chunk() {
    let source = b"for x in a b; do\n  (( 1 + 2 ))\ndone\n";
    let mut interner1 = Interner::new();
    let x_sym = interner1.intern_str("x");

    let mut unit = HirUnit::new(DialectId::Zsh);
    unit.source_byte_base = 0;
    unit.source_line_base = 1;
    unit.source = Some(Arc::from(&source[..]));
    let sp0 = Span::new(SourceId(1), 0, 16);
    let sp1 = Span::new(SourceId(1), 19, 30);

    let a = unit.alloc_arith(ArithExpr::Int(1), sp1);
    let b = unit.alloc_arith(ArithExpr::Int(2), sp1);
    let sum = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Add,
            lhs: a,
            rhs: b,
        },
        sp1,
    );
    let body = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: sum,
            redirs: smallvec![],
        },
        sp1,
    );
    let wa = unit.alloc_word(WordExpr::literal("a", false), sp0);
    let wb = unit.alloc_word(WordExpr::literal("b", false), sp0);
    let root = unit.alloc_stmt(
        Stmt::Loop(LoopStmt::ForIn {
            var: x_sym,
            items: Some(smallvec![wa, wb]),
            body,
            redirs: smallvec![],
        }),
        sp0,
    );
    unit.set_root(root);

    let compiled = compile_hir(Arc::new(unit)).unwrap();
    let stamp = FileStamp::from_meta_and_bytes(
        FileMeta {
            dev: 7,
            ino: 42,
            size: source.len() as u64,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 123_456_789,
            is_file: true,
            ..FileMeta::default()
        },
        source,
    );
    let opts = SyntaxOptions::for_dialect(DialectId::Zsh, false);
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: source.len() as u32,
        syntax_opts: opts,
        alias_fingerprint: 0x1122_3344_5566_7788,
        disabled_reswords_fp: 0x99aa_bbcc_ddee_ff00,
        chunk: &compiled,
    };

    let bytes = encode_bytecode_bundle(stamp, &[entry], &interner1);
    assert_eq!(verify_bytecode_bundle_header(&bytes), Ok(stamp));

    // Shift symbol IDs in a fresh Interner and execute decoded chunk directly via `exec_chunk`.
    let mut state = ShellState::new(DialectId::Zsh, false);
    {
        let interner2 = Arc::make_mut(&mut state.interner);
        interner2.intern_str("pad_0");
        interner2.intern_str("pad_1");
        interner2.intern_str("pad_2");
    }
    let (decoded_stamp, chunks) = decode_bytecode_bundle(
        &bytes,
        Some(stamp),
        source,
        SourceId(99),
        Arc::make_mut(&mut state.interner),
    )
    .unwrap();
    assert_eq!(decoded_stamp, stamp);
    assert_eq!(chunks.len(), 1);
    let CachedChunk {
        start_byte,
        end_byte,
        syntax_opts,
        alias_fingerprint,
        disabled_reswords_fp,
        chunk,
    } = &chunks[0];
    assert_eq!(*start_byte, 0);
    assert_eq!(*end_byte, source.len() as u32);
    assert_eq!(*syntax_opts, opts);
    assert_eq!(*alias_fingerprint, 0x1122_3344_5566_7788);
    assert_eq!(*disabled_reswords_fp, 0x99aa_bbcc_ddee_ff00);
    assert_eq!(chunk.pc_lines, compiled.pc_lines);
    assert_eq!(chunk.loop_count, compiled.loop_count);
    assert_eq!(chunk.ops.len(), compiled.ops.len());

    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let st = vm
        .exec_chunk(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            Arc::clone(chunk),
        )
        .unwrap();
    assert_eq!(st, ExitStatus::SUCCESS);
    let x_sym2 = state.interner.lookup(b"x").unwrap();
    let val = state
        .scopes
        .get(x_sym2, state.policy.scope_mode)
        .and_then(|s| s.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' ').as_bytes().to_vec());
    assert_eq!(val.as_deref(), Some(b"b".as_slice()));
}

#[test]
fn rejects_corrupt_truncated_stale_and_oob_bytecode_bundles() {
    let source = b"true\n";
    let interner = Interner::new();
    let mut unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), 0, 4);
    let w = unit.alloc_word(WordExpr::literal("true", false), sp);
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w],
            redirs: smallvec![],
        }),
        sp,
    );
    unit.set_root(root);
    let compiled = compile_hir(Arc::new(unit)).unwrap();
    let stamp = FileStamp {
        dev: 1,
        ino: 2,
        size: source.len() as u64,
        mtime_sec: 100,
        mtime_nsec: 200,
        content_hash: fast_hash64(source),
    };
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: source.len() as u32,
        syntax_opts: SyntaxOptions::default(),
        alias_fingerprint: 0,
        disabled_reswords_fp: 0,
        chunk: &compiled,
    };
    let encoded = encode_bytecode_bundle(stamp, &[entry], &interner);

    // Every truncated prefix fails cleanly.
    for cut in 0..encoded.len() {
        let mut fresh = Interner::new();
        assert!(
            decode_bytecode_bundle(&encoded[..cut], None, source, SourceId(0), &mut fresh).is_err()
        );
    }

    // Bad magic.
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        verify_bytecode_bundle_header(&bad_magic),
        Err(BytecodeCodecError::InvalidMagic)
    );

    // Version mismatch.
    let mut bad_ver = encoded.clone();
    bad_ver[4..8].copy_from_slice(&(BYTECODE_CACHE_VERSION + 1).to_le_bytes());
    assert_eq!(
        verify_bytecode_bundle_header(&bad_ver),
        Err(BytecodeCodecError::VersionMismatch {
            found: BYTECODE_CACHE_VERSION + 1,
            expected: BYTECODE_CACHE_VERSION,
        })
    );

    // Stamp mismatch rejects before decode.
    let mut other_stamp = stamp;
    other_stamp.content_hash ^= 1;
    assert_eq!(
        decode_bytecode_bundle(
            &encoded,
            Some(other_stamp),
            source,
            SourceId(0),
            &mut Interner::new()
        )
        .unwrap_err(),
        BytecodeCodecError::StampMismatch
    );

    // Bit flip in payload fails checksum.
    let mut bad_csum = encoded.clone();
    let last = bad_csum.len() - 1;
    bad_csum[last] ^= 0x01;
    assert_eq!(
        verify_bytecode_bundle_header(&bad_csum),
        Err(BytecodeCodecError::ChecksumMismatch)
    );

    // Trailing byte with recomputed checksum fails TrailingBytes.
    let mut trailing = encoded.clone();
    trailing.push(0x00);
    let csum = fast_hash64(&trailing[16..]);
    trailing[8..16].copy_from_slice(&csum.to_le_bytes());
    assert_eq!(
        decode_bytecode_bundle(&trailing, None, source, SourceId(0), &mut Interner::new())
            .unwrap_err(),
        BytecodeCodecError::TrailingBytes
    );

    // Magic constant sanity.
    assert_eq!(&encoded[0..4], &BYTECODE_CACHE_MAGIC);
}
