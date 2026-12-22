//! Unit tests for the `OSHB` bytecode bundle codec (`encode_bytecode_bundle`,
//! `decode_bytecode_bundle`, `verify_bytecode_bundle_header`, and direct `exec_chunk`).

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_hir::{ArithBinOp, ArithExpr, HirUnit, LoopStmt, SimpleCmd, Stmt, WordExpr};
use osh_state::ShellState;
use osh_sys::{FileMeta, MockWorld};
use smallvec::smallvec;

use crate::bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH, BytecodeCodecError,
    CachedChunk, CachedChunkRef, CachedEntry, FileStamp, decode_bytecode_bundle,
    decode_bytecode_bundle_lazy, encode_bytecode_bundle, exec_cached_entry, fast_hash64,
    read_aligned_bundle, verify_bytecode_bundle_header,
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
    unit.source = Some(SmallBytes::from_slice(source));
    let (sp0, sp1) = (
        Span::new(SourceId(1), 0, 16),
        Span::new(SourceId(1), 19, 30),
    );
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
        let interner2 = Arc::make_mut(&mut state.core.interner);
        interner2.intern_str("pad_0");
        interner2.intern_str("pad_1");
        interner2.intern_str("pad_2");
    }
    let (decoded_stamp, chunks) = decode_bytecode_bundle(
        &bytes,
        Some(stamp),
        source,
        SourceId(99),
        Arc::make_mut(&mut state.core.interner),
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
    let x_sym2 = state.core.interner.lookup(b"x").unwrap();
    let core = &state.core;
    let val = core
        .scopes
        .get(x_sym2)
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
            assigns: vec![],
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

    // Schema mismatch rejects before stamp, checksum, or rkyv::access.
    let mut bad_schema = encoded.clone();
    let wrong_schema = BYTECODE_SCHEMA_HASH ^ 0x0100_0000_0000_0001;
    bad_schema[8..16].copy_from_slice(&wrong_schema.to_le_bytes());
    for b in &mut bad_schema[80..] {
        *b = 0xFF;
    }
    assert_eq!(
        verify_bytecode_bundle_header(&bad_schema),
        Err(BytecodeCodecError::SchemaMismatch {
            found: wrong_schema,
            expected: BYTECODE_SCHEMA_HASH,
        })
    );
    let mut wrong_stamp = stamp;
    wrong_stamp.content_hash ^= 0x55;
    assert_eq!(
        decode_bytecode_bundle(
            &bad_schema,
            Some(wrong_stamp),
            source,
            SourceId(0),
            &mut Interner::new()
        )
        .unwrap_err(),
        BytecodeCodecError::SchemaMismatch {
            found: wrong_schema,
            expected: BYTECODE_SCHEMA_HASH,
        }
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

    // Trailing byte with valid wire checksum fails validation cleanly.
    let mut trailing = encoded.clone();
    trailing.push(0x00);
    let wire_end = 80 + u64::from_le_bytes(trailing[72..80].try_into().unwrap()) as usize;
    let csum = fast_hash64(&trailing[24..wire_end]);
    trailing[16..24].copy_from_slice(&csum.to_le_bytes());
    let trailing_one_err =
        decode_bytecode_bundle(&trailing, None, source, SourceId(0), &mut Interner::new())
            .unwrap_err();
    assert!(matches!(
        trailing_one_err,
        BytecodeCodecError::InvalidArchive | BytecodeCodecError::TrailingBytes
    ));

    // Aligned trailing zero block with valid wire checksum is rejected cleanly.
    let mut trailing_zeros = encoded.clone();
    trailing_zeros.extend_from_slice(&[0u8; 32]);
    let csum_z = fast_hash64(&trailing_zeros[24..wire_end]);
    trailing_zeros[16..24].copy_from_slice(&csum_z.to_le_bytes());
    let trailing_err = decode_bytecode_bundle(
        &trailing_zeros,
        None,
        source,
        SourceId(0),
        &mut Interner::new(),
    )
    .unwrap_err();
    assert!(matches!(
        trailing_err,
        BytecodeCodecError::InvalidArchive | BytecodeCodecError::TrailingBytes
    ));

    // Unaligned input slice still decodes cleanly via aligned copy fallback.
    let mut shifted = Vec::with_capacity(encoded.len() + 1);
    shifted.push(0xAA);
    shifted.extend_from_slice(&encoded);
    let (_, shifted_chunks) = decode_bytecode_bundle(
        &shifted[1..],
        Some(stamp),
        source,
        SourceId(0),
        &mut Interner::new(),
    )
    .unwrap();
    assert_eq!(shifted_chunks.len(), 1);

    // Magic, version, schema hash, and wire_bundle_len header field sanity.
    assert_eq!(&encoded[0..4], &BYTECODE_CACHE_MAGIC);
    assert_eq!(BYTECODE_CACHE_VERSION, 10);
    assert_ne!(BYTECODE_SCHEMA_HASH, 0);
    assert_eq!(&encoded[8..16], &BYTECODE_SCHEMA_HASH.to_le_bytes());
    let wire_len = u64::from_le_bytes(encoded[72..80].try_into().unwrap()) as usize;
    assert_eq!(80 + wire_len, encoded.len());
}

#[test]
fn decoded_bundle_shares_single_source_backing_across_chunks() {
    let source = b"(( 1 + 1 ))\n(( 2 + 2 ))\n(( 3 + 3 ))\n";
    let interner = Interner::new();
    let mid = 12u32;
    let end = source.len() as u32;

    let make_unit = |start: u32, stop: u32, line: u32| {
        let mut u = HirUnit::new(DialectId::Zsh);
        u.source_byte_base = start;
        u.source_line_base = line;
        u.source = Some(SmallBytes::from_slice(
            &source[start as usize..stop as usize],
        ));
        let sp = Span::new(SourceId(1), start, stop);
        let root = u.alloc_stmt(Stmt::Empty, sp);
        u.set_root(root);
        compile_hir(Arc::new(u)).unwrap()
    };

    let c1 = make_unit(0, mid, 1);
    let c2 = make_unit(mid, end, 2);
    let opts = SyntaxOptions::default();
    let stamp = FileStamp {
        size: source.len() as u64,
        content_hash: fast_hash64(source),
        ..FileStamp::default()
    };
    let entries = [
        CachedChunkRef {
            start_byte: 0,
            end_byte: mid,
            syntax_opts: opts,
            alias_fingerprint: 0,
            disabled_reswords_fp: 0,
            chunk: &c1,
        },
        CachedChunkRef {
            start_byte: mid,
            end_byte: end,
            syntax_opts: opts,
            alias_fingerprint: 0,
            disabled_reswords_fp: 0,
            chunk: &c2,
        },
    ];
    let bytes = encode_bytecode_bundle(stamp, &entries, &interner);

    let mut fresh = Interner::new();
    let (_, decoded) =
        decode_bytecode_bundle(&bytes, Some(stamp), source, SourceId(5), &mut fresh).unwrap();
    assert_eq!(decoded.len(), 2);
    let s1 = decoded[0].chunk.unit.source.as_ref().unwrap();
    let s2 = decoded[1].chunk.unit.source.as_ref().unwrap();
    assert_eq!(s1.as_bytes(), &source[0..mid as usize]);
    assert_eq!(s2.as_bytes(), &source[mid as usize..end as usize]);
    assert!(s1.shares_backing(s2));

    // Empty bundle decodes cleanly without allocating shared source.
    let empty_bytes = encode_bytecode_bundle(stamp, &[], &interner);
    let (_, empty_decoded) =
        decode_bytecode_bundle(&empty_bytes, Some(stamp), source, SourceId(5), &mut fresh).unwrap();
    assert!(empty_decoded.is_empty());
}

#[test]
fn aligned_snapshot_decodes_bundle_zero_copy_and_enforces_bound() {
    let source = b"for x in a b; do (( 1 + 2 )); done\n";
    let mut interner = Interner::new();
    let sym = interner.intern_str("x");
    let mut unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), 0, source.len() as u32);
    let mut args = smallvec![];
    for i in 0..128 {
        args.push(unit.alloc_word(WordExpr::literal(format!("arg_{i:03}_payload"), false), sp));
    }
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args,
            redirs: smallvec![],
        }),
        sp,
    );
    unit.for_extra_vars.push((root, smallvec![sym]));
    unit.source = Some(SmallBytes::from_slice(source));
    unit.set_root(root);

    let compiled = compile_hir(Arc::new(unit)).unwrap();
    let stamp = FileStamp {
        size: source.len() as u64,
        content_hash: fast_hash64(source),
        ..FileStamp::default()
    };
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: source.len() as u32,
        syntax_opts: SyntaxOptions::default(),
        alias_fingerprint: 0,
        disabled_reswords_fp: 0,
        chunk: &compiled,
    };
    let bytes = encode_bytecode_bundle(stamp, &[entry], &interner);
    assert!(
        bytes.len() >= 4096,
        "bundle should exceed 4 KiB to test multi-page snapshot reads"
    );

    let path =
        std::env::temp_dir().join(format!("osh-vm-aligned-codec-{}.oshbc", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();

    let mut file = std::fs::File::open(&path).unwrap();
    let snapshot = read_aligned_bundle(&mut file, bytes.len(), bytes.len())
        .unwrap()
        .expect("within max_bytes bound");
    assert_eq!(snapshot.as_ptr() as usize % 16, 0);
    assert_eq!(snapshot[80..].as_ptr() as usize % 16, 0);

    let mut fresh = Interner::new();
    let (decoded_stamp, chunks) =
        decode_bytecode_bundle(&snapshot, Some(stamp), source, SourceId(11), &mut fresh).unwrap();
    assert_eq!(decoded_stamp, stamp);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].chunk.unit.words.len(), 128);

    // Streams larger than max_bytes are rejected cleanly without unbounded allocation.
    let mut file2 = std::fs::File::open(&path).unwrap();
    assert!(
        read_aligned_bundle(&mut file2, bytes.len(), bytes.len() - 1)
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pure_zstat_cmd_subst_runs_in_process_without_fork() {
    use osh_core::Fd;
    use osh_hir::{WordExpr, WordPart};
    use osh_sys::OsWorld;

    use crate::traits::BuiltinDispatcher;

    struct ZstatMockBuiltins {
        calls: Vec<(u32, Vec<Vec<u8>>)>,
    }
    impl<W: OsWorld> BuiltinDispatcher<W> for ZstatMockBuiltins {
        fn is_builtin(&self, name: &[u8], _dialect: DialectId) -> bool {
            matches!(name, b"zstat" | b"stat")
        }
        fn is_special_builtin(&self, _name: &[u8], _dialect: DialectId) -> bool {
            false
        }
        fn run_builtin(
            &mut self,
            name: &[u8],
            args: &[SmallBytes],
            state: &mut ShellState,
            world: &mut W,
            _host: &mut dyn crate::traits::EvalHost<W>,
        ) -> Result<ExitStatus, crate::error::VmError> {
            let mut rec = vec![name.to_vec()];
            rec.extend(args.iter().map(|a| a.as_bytes().to_vec()));
            self.calls.push((state.core.subshell_depth, rec));
            // Mutate a probe variable to verify whether execution shared the parent ShellState
            // (in-process zero-fork) vs an isolated logical subshell fork.
            let probe = state.intern_str("__zstat_probe");
            let val = osh_state::Value::Scalar(SmallBytes::from(self.calls.len().to_string()));
            let core = &mut state.core;
            let _ = core
                .scopes
                .set_var(probe, val, osh_hir::AssignScope::Global, &core.options);
            let _ = world.write_fd(Fd::STDOUT, b"1700000000\n");
            Ok(ExitStatus::SUCCESS)
        }
    }

    let make_subst_unit = |argv: &[&str]| {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let sp = Span::new(SourceId(0), 0, 1);
        let mut words = smallvec![];
        for arg in argv {
            words.push(unit.alloc_word(WordExpr::literal(*arg, false), sp));
        }
        let body = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: words,
                redirs: smallvec![],
            }),
            sp,
        );
        let subst_word = unit.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::CmdSubst {
                    body,
                    mode: osh_hir::CmdSubstMode::DollarParen,
                }],
                concat_override: None,
            },
            sp,
        );
        (unit, subst_word)
    };

    let mut state = ShellState::new(DialectId::Zsh, false);
    state.session.modules.load("zsh/stat");
    let mut world = MockWorld::new();
    let mut builtins = ZstatMockBuiltins { calls: Vec::new() };
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);

    // 1. Pure `$(zstat -g -F %s +mtime /tmp/f)` runs in-process (zero fork) while exposing
    // `ZSH_SUBSHELL == 1` inside the command substitution and restoring `0` afterward.
    let (u1, w1) = make_subst_unit(&["zstat", "-g", "-F", "%s", "+mtime", "/tmp/f"]);
    let mut ctx = crate::vm::ExecCtx {
        state: &mut state,
        world: &mut world,
        builtins: &mut builtins,
        host: &mut host,
        vm: &mut vm,
    };
    let out = crate::expand::expand_word_scalar(&mut ctx, &u1, w1).unwrap();
    assert_eq!(out.as_bytes(), b"1700000000");
    assert_eq!(builtins.calls.len(), 1);
    assert_eq!(
        builtins.calls[0].0, 1,
        "pure zstat inside $(...) must observe ZSH_SUBSHELL == 1"
    );
    assert_eq!(
        state.core.subshell_depth, 0,
        "subshell_depth must be restored"
    );
    let probe_sym = state.core.interner.lookup(b"__zstat_probe").unwrap();
    let get_probe = |st: &ShellState| {
        st.core
            .scopes
            .get(probe_sym)
            .and_then(|s| s.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '))
    };
    assert_eq!(
        get_probe(&state),
        Some(SmallBytes::from("1")),
        "pure zstat must run in-process without forking"
    );

    // 2. Mutating `-H` / `-A` flags bypass pure capture and run inside an isolated subshell (level 1).
    let (u2, w2) = make_subst_unit(&["zstat", "-H", "st", "/tmp/f"]);
    let (u3, w3) = make_subst_unit(&["zstat", "-A", "arr", "+size", "/tmp/f"]);
    let mut ctx = crate::vm::ExecCtx {
        state: &mut state,
        world: &mut world,
        builtins: &mut builtins,
        host: &mut host,
        vm: &mut vm,
    };
    let _ = crate::expand::expand_word_scalar(&mut ctx, &u2, w2).unwrap();
    let _ = crate::expand::expand_word_scalar(&mut ctx, &u3, w3).unwrap();
    assert_eq!(builtins.calls.len(), 3);
    assert_eq!(builtins.calls[1].0, 1, "zstat -H must isolate in subshell");
    assert_eq!(builtins.calls[2].0, 1, "zstat -A must isolate in subshell");
    assert_eq!(
        get_probe(&state),
        Some(SmallBytes::from("1")),
        "mutating zstat -H/-A must isolate state mutations in subshell"
    );
}

#[test]
fn lazy_funcdef_bundle_defers_deserialization_until_called_and_executes_identically() {
    use osh_hir::{AssignRhs, AssignScope, AssignTarget, Assignment, FuncDefAttrs};

    let source = b"my_lazy_fn() { lazy_out=ok; }\n";
    let mut interner1 = Interner::new();
    let var_sym = interner1.intern_str("lazy_out");
    let sp = Span::new(SourceId(1), 0, source.len() as u32);

    let mut unit = HirUnit::new(DialectId::Zsh);
    unit.source_byte_base = 0;
    unit.source_line_base = 1;
    unit.source = Some(SmallBytes::from_slice(source));
    let val_w = unit.alloc_word(WordExpr::literal("ok", false), sp);
    let body = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(var_sym),
                append: false,
                rhs: AssignRhs::Scalar(val_w),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        sp,
    );
    let name_w = unit.alloc_word(WordExpr::literal("my_lazy_fn", false), sp);
    let root = unit.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![name_w],
            body,
            attrs: FuncDefAttrs::default(),
        },
        sp,
    );
    unit.set_root(root);

    let compiled = compile_hir(Arc::new(unit)).unwrap();
    let stamp = FileStamp {
        size: source.len() as u64,
        content_hash: fast_hash64(source),
        ..FileStamp::default()
    };
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: source.len() as u32,
        syntax_opts: SyntaxOptions::default(),
        alias_fingerprint: 0,
        disabled_reswords_fp: 0,
        chunk: &compiled,
    };
    let bytes = encode_bytecode_bundle(stamp, &[entry], &interner1);

    let mut cursor = std::io::Cursor::new(bytes.as_slice());
    let aligned = read_aligned_bundle(&mut cursor, bytes.len(), bytes.len() + 64)
        .unwrap()
        .unwrap();

    let mut state = ShellState::new(DialectId::Zsh, false);
    let _ = Arc::make_mut(&mut state.core.interner).intern_str("pad_shift");
    let (dec_stamp, entries) = decode_bytecode_bundle_lazy(
        Arc::new(aligned),
        Some(stamp),
        source,
        SourceId(7),
        Arc::make_mut(&mut state.core.interner),
    )
    .unwrap();
    assert_eq!(dec_stamp, stamp);
    assert_eq!(entries.len(), 1);
    assert!(matches!(entries[0], CachedEntry::LazyFunc(_)));

    let mut world = MockWorld::new();
    let (mut builtins, mut host, mut vm) = (NoopBuiltins, NoopEvalHost, ShellVm::new(None));
    let st = exec_cached_entry(
        &mut vm,
        &mut state,
        &mut world,
        &mut builtins,
        &mut host,
        entries.into_iter().next().unwrap(),
    )
    .unwrap();
    assert_eq!(st, ExitStatus::SUCCESS);

    let fn_sym = state.core.interner.lookup(b"my_lazy_fn").unwrap();
    assert!(state.core.functions.get(fn_sym).unwrap().is_lazy_unloaded());

    // Invoke `my_lazy_fn` and verify it lazily decodes and runs cleanly.
    let mut call_unit = HirUnit::new(DialectId::Zsh);
    let call_w = call_unit.alloc_word(WordExpr::literal("my_lazy_fn", false), sp);
    let call_root = call_unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![call_w],
            redirs: smallvec![],
        }),
        sp,
    );
    call_unit.set_root(call_root);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &call_unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert!(!state.core.functions.get(fn_sym).unwrap().is_lazy_unloaded());
    let out_sym = state.core.interner.lookup(b"lazy_out").unwrap();
    let out_val = state
        .core
        .scopes
        .get(out_sym)
        .and_then(|s| s.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    assert_eq!(out_val, Some(SmallBytes::from("ok")));

    // Legacy eager `decode_bytecode_bundle` also materializes lazy func groups cleanly.
    let (_, eager_chunks) = decode_bytecode_bundle(
        &bytes,
        Some(stamp),
        source,
        SourceId(8),
        &mut Interner::new(),
    )
    .unwrap();
    assert_eq!(eager_chunks.len(), 1);

    // `TRAP*` definitions stay eager so `trap` listing keeps `source_text`.
    let mut trap_u = HirUnit::new(DialectId::Zsh);
    let tn = trap_u.alloc_word(WordExpr::literal("TRAPINT", false), sp);
    let tb = trap_u.alloc_stmt(Stmt::Empty, sp);
    let tr = trap_u.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![tn],
            body: tb,
            attrs: FuncDefAttrs::default(),
        },
        sp,
    );
    trap_u.set_root(tr);
    let tc = compile_hir(Arc::new(trap_u)).unwrap();
    let tref = CachedChunkRef {
        start_byte: 0,
        end_byte: 0,
        syntax_opts: SyntaxOptions::default(),
        alias_fingerprint: 0,
        disabled_reswords_fp: 0,
        chunk: &tc,
    };
    let tb_bytes = encode_bytecode_bundle(FileStamp::default(), &[tref], &interner1);
    let t_al = read_aligned_bundle(&mut std::io::Cursor::new(&tb_bytes), tb_bytes.len(), 4096)
        .unwrap()
        .unwrap();
    let (_, t_ent) =
        decode_bytecode_bundle_lazy(Arc::new(t_al), None, b"", SourceId(9), &mut Interner::new())
            .unwrap();
    assert!(matches!(t_ent.as_slice(), [CachedEntry::Chunk(_)]));
}
