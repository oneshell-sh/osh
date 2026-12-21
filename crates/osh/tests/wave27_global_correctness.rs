//! Wave 27 regression tests covering Track 1 global correctness bugs (B1–B7):
//! - B1: Interactive `SIGINT` aborts running shell loops and `restore_interactive_tty` preserves `trap '' SIG`.
//! - B2: `FUNCNEST` and `eval` recursion depth enforced across `eval`/`source` and anonymous functions.
//! - B3: OSR and Whole-Function JIT do not miscompile unmaterialized lazy specials (`UID`, `ZSH_VERSION`, `LINENO`, `OPTIND`).
//! - B4: Whole-Function JIT preserves `$?` on `else` entry and `while`/`until` body entry past call 16.
//! - B5: OSR inline literal trim does not read stale `SliceOrigin::Owned` after an earlier `AssocGet` trim.
//! - B6: `decode_bytecode_bundle` runs `osh_hir::verify_hir`, rejecting cyclic/OOB HIR handles in `.oshbc`/`.zwc`.
//! - B7: MIR `hoist_loop_epoch_guards` does not hoist conditional-branch guards out of loops.

use std::process::Command;

use osh_core::{DialectId, ExitStatus, Interner, Signal, SourceId, Span, SyntaxOptions};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_jit::mir::{
    CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirInst, MirTy, optimize_mir, verify_mir,
};
use osh_state::TrapTrigger;
use osh_sys::{MockWorld, SigDisp};
use osh_vm::{
    BytecodeCodecError, CachedChunkRef, FileStamp, compile_hir, decode_bytecode_bundle,
    encode_bytecode_bundle,
};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

#[test]
fn b1_interactive_sigint_aborts_loop_and_preserves_trap_ignore() {
    let mut world = MockWorld::new();
    world.set_stdin(b"trap '' INT\necho ok\n");
    let mut session = osh::ShellSession::new_fast(world, DialectId::Zsh, true);
    let _ = session.eval_source(b"trap '' INT");
    assert!(matches!(
        session.state.core.traps.get(TrapTrigger::Signal(Signal(2))),
        Some(osh_state::TrapAction::Ignore)
    ));
    // Queued SIGINT with no trap in interactive mode must abort a running loop with exit 130.
    let w2 = MockWorld::new();
    w2.inject_signal(Signal(2));
    let mut s2 = osh::ShellSession::new_fast(w2, DialectId::Zsh, true);
    let st = s2.eval_source(b"i=0; while (( i < 10000 )); do (( i++ )); done; echo AFTER");
    assert_eq!(st, ExitStatus(130));
    assert!(!s2.should_exit(), "interactive SIGINT must not exit shell");
    assert!(
        !s2.world.stdout_bytes().windows(5).any(|w| w == b"AFTER"),
        "loop continued past interactive SIGINT: {:?}",
        String::from_utf8_lossy(s2.world.stdout_bytes())
    );
    // Interactive `trap '' INT` must survive command execution without being clobbered.
    let mut w3 = MockWorld::new();
    w3.set_stdin(b"trap '' INT\n:\n");
    let mut s3 = osh::ShellSession::new_fast(w3, DialectId::Zsh, true);
    let _ = s3.run_interactive_zle();
    assert_eq!(
        s3.world.signal_disposition(Signal(2)),
        SigDisp::Ignore,
        "restore_interactive_tty clobbered trap '' INT"
    );
}

#[test]
fn b2_funcnest_and_eval_depth_prevent_stack_overflow() {
    let res = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            "FUNCNEST=5; f() { eval f; }; f; print -r -- rc=$?",
        ])
        .output()
        .expect("run FUNCNEST eval test");
    let stdout = String::from_utf8_lossy(&res.stdout);
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        res.status.success() && stdout.contains("rc=1") && stderr.contains("FUNCNEST"),
        "FUNCNEST across eval failed: status={:?} out={stdout:?} err={stderr:?}",
        res.status
    );

    let anon = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            "FUNCNEST=4; f() { () { f; }; }; f; print -r -- done",
        ])
        .output()
        .expect("run FUNCNEST anon test");
    assert!(
        anon.status.code().is_some(),
        "anon function recursion crashed instead of bounding FUNCNEST"
    );

    // The limit follows the size of the stack rather than a fixed number of levels.
    for stack_kib in [2048, 8192, 32768] {
        let eval_rec = Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -s \"$1\" && exec \"$2\" zsh -fc 'x=\"eval \\\"\\$x\\\"\"; eval \"$x\"'",
            ])
            .args(["sh", &stack_kib.to_string(), OSH_BIN])
            .output()
            .expect("run recursive eval cap");
        assert!(
            eval_rec.status.code() == Some(1)
                && String::from_utf8_lossy(&eval_rec.stderr).contains("maximum nested"),
            "recursive eval must fail cleanly with a stack of {stack_kib} KiB: {eval_rec:?}"
        );
    }
}

#[test]
fn b3_jit_preserves_unmaterialized_lazy_specials() {
    let script = r#"
typeset -i i=0 uid_sum=0 opt_sum=0
while (( i < 64 )); do
  (( uid_sum += UID + 1 ))
  (( opt_sum += OPTIND ))
  (( i++ ))
done
typeset ver_ok=1
i=0
while (( i < 64 )); do
  v=$ZSH_VERSION
  [[ $v == "5.9.2" ]] || ver_ok=0
  (( i++ ))
done
f_uid() { print -r -- "$UID|$ZSH_VERSION|$OPTIND"; }
typeset fn_ok=1
for i in {1..24}; do
  out=$(f_uid)
  [[ $out == "$(id -u)|5.9.2|1" ]] || fn_ok=0
done
typeset expected_uid=$(( 64 * ($(id -u) + 1) ))
print -r -- "uid_match=$(( uid_sum == expected_uid ))|opt=$opt_sum|ver=$ver_ok|fn=$fn_ok"
"#;
    let res = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run JIT lazy specials test");
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        res.status.success() && stdout == "uid_match=1|opt=64|ver=1|fn=1\n",
        "JIT miscompiled lazy specials: status={:?} out={stdout:?} err={:?}",
        res.status,
        String::from_utf8_lossy(&res.stderr)
    );
}

#[test]
fn b4_func_jit_preserves_status_in_else_and_loop_bodies() {
    let script = r#"
f_else() {
  true
  if (( 0 )); then
    :
  else
    return
  fi
}
f_while() {
  false
  while (( 1 )); do
    return
  done
}
f_until() {
  true
  until (( 0 )); do
    return
  done
}
typeset e_bad=0 w_bad=0 u_bad=0 i
for i in {1..30}; do
  f_else; (( $? == 1 )) || (( e_bad++ ))
  f_while; (( $? == 0 )) || (( w_bad++ ))
  f_until; (( $? == 1 )) || (( u_bad++ ))
done
print -r -- "e=$e_bad|w=$w_bad|u=$u_bad"
"#;
    let res = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run func JIT status test");
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        res.status.success() && stdout == "e=0|w=0|u=0\n",
        "func JIT status mismatch: out={stdout:?} err={:?}",
        String::from_utf8_lossy(&res.stderr)
    );
}

#[test]
fn b5_osr_inline_trim_does_not_read_stale_owned_slice() {
    let script = r#"
typeset -A m=( [k]="pre_OLDVAL_suf" )
typeset -i i=0 bad=0
typeset s="" t=""
while (( i < 80 )); do
  if (( i % 2 == 0 )); then
    s=${m[k]}
    t=${s#pre_}
    t=${t%_suf}
    [[ $t == "OLDVAL" ]] || (( bad++ ))
  else
    s="pre_NEW_12345_suf"
    t=${s#pre_}
    t=${t%_suf}
    [[ $t == "NEW_12345" ]] || (( bad++ ))
  fi
  (( i++ ))
done
print -r -- "bad=$bad"
"#;
    let res = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run OSR stale owned trim test");
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(
        res.status.success() && stdout == "bad=0\n",
        "OSR inline trim stale owned slice: out={stdout:?} err={:?}",
        String::from_utf8_lossy(&res.stderr)
    );
}

#[test]
fn b6_bytecode_bundle_decode_rejects_cyclic_hir_unit() {
    let span = Span::new(SourceId(0), 0, 1);
    let mut valid_unit = HirUnit::new(DialectId::Zsh);
    let empty = valid_unit.alloc_stmt(Stmt::Empty, span);
    valid_unit.set_root(empty);
    let mut interner = Interner::new();
    let mut chunk =
        (*compile_hir(std::sync::Arc::new(valid_unit)).expect("compile valid HIR")).clone();
    // Swap in a self-cyclic HIR unit (Stmt::Subshell pointing to StmtId(0)) to simulate a
    // crafted `.oshbc`/`.zwc` bundle whose checksum matches its wire payload.
    let mut cyclic_unit = HirUnit::new(DialectId::Zsh);
    let s0 = cyclic_unit.alloc_stmt(
        Stmt::Subshell {
            body: StmtId(0),
            redirs: Default::default(),
        },
        span,
    );
    cyclic_unit.set_root(s0);
    chunk.unit = std::sync::Arc::new(cyclic_unit);
    let stamp = FileStamp {
        dev: 1,
        ino: 1,
        size: 1,
        mtime_sec: 1,
        mtime_nsec: 0,
        content_hash: 0,
    };
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: 1,
        syntax_opts: SyntaxOptions::for_dialect(DialectId::Zsh, false),
        alias_fingerprint: 0,
        disabled_reswords_fp: 0,
        chunk: &chunk,
    };
    let blob = encode_bytecode_bundle(stamp, &[entry], &interner);
    let decoded = decode_bytecode_bundle(&blob, Some(stamp), b":", SourceId(0), &mut interner);
    assert!(
        matches!(decoded, Err(BytecodeCodecError::InvalidArchive)),
        "expected cyclic HIR bundle to be rejected as InvalidArchive, got: {decoded:?}"
    );
}

#[test]
fn b7_mir_hoist_does_not_hoist_conditional_branch_guard_epoch() {
    let sp = Span::new(SourceId(0), 0, 1);
    let mut interner = Interner::new();
    let sym_i = interner.intern_str("i");
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let slot_i = b.add_local(LocalSlotMeta {
        name: sym_i,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: true,
    });
    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let cold_branch = b.create_block();
    let latch = b.create_block();
    let exit = b.create_block();

    let i_phi = b.add_block_param(header, MirTy::Int64);
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 9,
        live_mappings: [(0, i_phi)].into_iter().collect(),
    });

    b.switch_to_block(entry);
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);
    let limit = b.const_int(10, sp);
    let epoch = b.const_int(1, sp);
    b.jump(header, vec![zero]);

    b.switch_to_block(header);
    b.safepoint(deopt, sp);
    let cond = b.icmp(CmpOp::Lt, i_phi, limit, sp);
    b.branch(cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let take_cold = b.icmp(CmpOp::Eq, i_phi, limit, sp);
    b.branch(take_cold, cold_branch, vec![], latch, vec![]);

    b.switch_to_block(cold_branch);
    b.guard_epoch(epoch, deopt, sp);
    b.jump(latch, vec![]);

    b.switch_to_block(latch);
    let next_i = b.iadd(i_phi, one, sp);
    b.store_local_int(slot_i, next_i, sp);
    b.loop_backedge_tick(0, deopt, sp);
    b.jump(header, vec![next_i]);

    b.switch_to_block(exit);
    let st = b.int_to_status(zero, sp);
    b.ret(st);

    let mut func = b.build_verified().expect("valid MIR");
    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(
        stats.guards_hoisted, 0,
        "conditional-branch GuardEpoch must not be hoisted into preheader"
    );
    assert!(
        !func.blocks[entry.index()]
            .insts
            .iter()
            .any(|(inst, _)| matches!(inst, MirInst::GuardEpoch { .. })),
        "entry preheader unexpectedly received conditional GuardEpoch"
    );
}
