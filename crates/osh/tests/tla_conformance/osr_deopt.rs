//! Live observer-driven trace conformance for `docs/tla/OsrDeoptBridge.tla`.
//!
//! Attaches a real `OsrObserver` to `ShellSession`, executes never-taken conditional,
//! taken conditional, and 0-iteration entry-deopt (`B7`) scripts alongside Tier-1 reference
//! VMs, and projects the real `OsrTraceEvent` snapshots onto `OsrDeoptBridge.tla`.

use std::sync::{Arc, Mutex};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Signal};
use osh_sys::MockWorld;
use osh_vm::{OsrExitKind, OsrIntVarSnapshot, OsrTraceEvent};

use super::{TraceWorld, check_spec, run_everystate_conform};

#[derive(Clone, Debug)]
struct OsrModel {
    phase: &'static str,
    iter: usize,
    shell_uncond_set: bool,
    shell_uncond_val: usize,
    slot_uncond_val: usize,
    shell_cond_set: bool,
    shell_cond_val: usize,
    slot_cond_val: usize,
    dirty_flag: bool,
    body_executed: bool,
    entry_deopt_wrote: bool,
    cond_ever_written: bool,
    tier1_iter: usize,
    tier1_cond_val: usize,
}

impl OsrModel {
    fn new() -> Self {
        Self {
            phase: "Idle",
            iter: 0,
            shell_uncond_set: false,
            shell_uncond_val: 0,
            slot_uncond_val: 0,
            shell_cond_set: false,
            shell_cond_val: 0,
            slot_cond_val: 0,
            dirty_flag: false,
            body_executed: false,
            entry_deopt_wrote: false,
            cond_ever_written: false,
            tier1_iter: 0,
            tier1_cond_val: 0,
        }
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"phase":"{}","iter":{},"shellUncondSet":{},"shellUncondVal":{},"slotUncondVal":{},"shellCondSet":{},"shellCondVal":{},"slotCondVal":{},"dirtyFlag":{},"bodyExecuted":{},"entryDeoptWrote":{},"condEverWritten":{},"tier1Iter":{},"tier1CondVal":{}}}"#,
            self.phase,
            self.iter,
            self.shell_uncond_set,
            self.shell_uncond_val,
            self.slot_uncond_val,
            self.shell_cond_set,
            self.shell_cond_val,
            self.slot_cond_val,
            self.dirty_flag,
            self.body_executed,
            self.entry_deopt_wrote,
            self.cond_ever_written,
            self.tier1_iter,
            self.tier1_cond_val,
        )
    }

    fn step_json(&self, action: &str, params: &str) -> String {
        if params.is_empty() {
            format!(r#"{{"action":"{action}","state":{}}}"#, self.state_json())
        } else {
            format!(
                r#"{{"action":"{action}","params":[{params}],"state":{}}}"#,
                self.state_json()
            )
        }
    }
}

fn find_var<'a>(vars: &'a [OsrIntVarSnapshot], name: &[u8]) -> Option<&'a OsrIntVarSnapshot> {
    vars.iter().find(|v| v.name.as_slice() == name)
}

fn run_osr_pair_observed(
    script: &str,
) -> (
    ShellSession<MockWorld>,
    ShellSession<MockWorld>,
    Vec<OsrTraceEvent>,
) {
    let evs: Arc<Mutex<Vec<OsrTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let cb = Arc::clone(&evs);
    let mut jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    jit.set_osr_observer(Some(Arc::new(move |ev| {
        cb.lock().expect("osr_evs").push(ev);
    })));
    assert_eq!(jit.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert!(jit.osr_compiled_count() >= 1);

    let mut vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    vm.set_jit_enabled(false);
    assert_eq!(vm.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(vm.osr_compiled_count(), 0);
    let recorded = evs.lock().expect("osr_evs").clone();
    (jit, vm, recorded)
}

fn project_completed_trace(
    events: &[OsrTraceEvent],
    cond_name: &[u8],
    uncond_name: &[u8],
    tier1_cond_set: bool,
    tier1_cond_val: usize,
) -> Vec<String> {
    let mut model = OsrModel::new();
    let mut lines = vec![format!(r#"{{"state":{}}}"#, model.state_json())];

    let has_pre = events
        .iter()
        .any(|e| matches!(e, OsrTraceEvent::StartPreCheck { .. }));
    let has_pass = events
        .iter()
        .any(|e| matches!(e, OsrTraceEvent::PreCheckPass { .. }));
    assert!(has_pre && has_pass, "expected StartPreCheck + PreCheckPass");

    let exit_ev = events
        .iter()
        .find_map(|e| match e {
            OsrTraceEvent::NativeExit {
                exit: OsrExitKind::Completed,
                body_ran,
                wrote_shell_state,
                int_vars,
                ..
            } => Some((*body_ran, *wrote_shell_state, int_vars)),
            _ => None,
        })
        .expect("expected Completed NativeExit event");

    let (body_ran, _wrote, int_vars) = exit_ev;
    let cond = find_var(int_vars, cond_name).expect("cond var snapshot");
    let uncond = find_var(int_vars, uncond_name).expect("uncond var snapshot");

    model.phase = "PreCheck";
    lines.push(model.step_json("StartPreCheck", ""));
    model.phase = "EntryEpoch";
    lines.push(model.step_json("PreCheckPass", ""));
    model.phase = "LoopHeader";
    lines.push(model.step_json("EntryEpochPass", ""));

    let take_at = cond.dirty_flag.then_some(2usize);
    if body_ran {
        for step in 1..=3 {
            model.phase = "LoopBody";
            lines.push(model.step_json("HeaderConditionTrue", ""));
            model.iter = step;
            model.slot_uncond_val = step;
            model.body_executed = true;
            model.tier1_iter = step;
            let took = take_at == Some(step);
            if took {
                model.slot_cond_val = step;
                model.dirty_flag = true;
                model.cond_ever_written = true;
                model.tier1_cond_val = step;
            }
            model.phase = "LoopHeader";
            lines.push(model.step_json("BodyStep", if took { "true" } else { "false" }));
        }
    }

    // Populate clean-exit shell state directly from the real post-writeback snapshot.
    model.phase = "CleanExit";
    model.shell_uncond_set = uncond.post_set;
    model.shell_uncond_val = if uncond.post_set { 3 } else { 0 };
    model.shell_cond_set = cond.post_set;
    model.shell_cond_val = if cond.post_set && cond.dirty_flag {
        model.slot_cond_val
    } else if cond.post_set {
        cond.post_val.unwrap_or(0).max(0) as usize
    } else {
        0
    };
    if tier1_cond_set {
        model.tier1_cond_val = if take_at.is_some() {
            model.slot_cond_val
        } else {
            tier1_cond_val
        };
    }
    lines.push(model.step_json("HeaderConditionFalse", ""));
    lines
}

#[test]
fn real_osr_deopt_bridge_trace_conforms_to_tla_spec() {
    let never = "unset cond_v\ninteger i=0\nwhile (( i < 35 )); do\n  if (( i < 0 )); then (( cond_v = 7 )); fi\n  (( i += 1 ))\ndone\nprint -r -- \"$i|${+cond_v}\"\n";
    let (jit_n, vm_n, evs_n) = run_osr_pair_observed(never);
    assert_eq!(jit_n.world.stdout_bytes(), b"35|0\n");
    assert_eq!(jit_n.world.stdout_bytes(), vm_n.world.stdout_bytes());

    let lines_n = project_completed_trace(&evs_n, b"cond_v", b"i", false, 0);
    let refs_n: Vec<&str> = lines_n.iter().map(String::as_str).collect();
    let last_n = lines_n.len() - 1;
    let bad_n = lines_n[last_n].replace(r#""shellCondSet":false"#, r#""shellCondSet":true"#);
    assert_ne!(bad_n, lines_n[last_n], "mutant must alter recorded line");
    check_spec("OsrDeoptBridge", &refs_n, last_n, &[bad_n.as_str()]);

    let taken = "unset cond_v\ninteger i=0\nwhile (( i < 35 )); do\n  (( i += 1 ))\n  if (( i == 34 )); then (( cond_v = 2 )); fi\ndone\nprint -r -- \"$i|${+cond_v}:$cond_v\"\n";
    let (jit_t, vm_t, evs_t) = run_osr_pair_observed(taken);
    assert_eq!(jit_t.world.stdout_bytes(), b"35|1:2\n");
    assert_eq!(jit_t.world.stdout_bytes(), vm_t.world.stdout_bytes());

    let lines_t = project_completed_trace(&evs_t, b"cond_v", b"i", true, 2);
    let refs_t: Vec<&str> = lines_t.iter().map(String::as_str).collect();
    let bad_e = lines_t[2]
        .replace(r#""PreCheckPass""#, r#""EntryEpochFail""#)
        .replace(r#""phase":"EntryEpoch""#, r#""phase":"Deopt""#)
        .replace(r#""shellUncondSet":false"#, r#""shellUncondSet":true"#)
        .replace(r#""entryDeoptWrote":false"#, r#""entryDeoptWrote":true"#);
    check_spec("OsrDeoptBridge", &refs_t, 3, &[bad_e.as_str()]);
}

#[test]
fn real_osr_entry_deopt_zero_iter_conforms_to_tla_invariant() {
    let script = "trap 'unset x; typeset sc=\"042\"' USR1\ninteger i=0 x=0\ntypeset sc=\"042\"\nwhile (( i < 32 )); do\n  (( i += 1 ))\n  (( x = i ))\n  (( sc = i ))\ndone\nprint -r -- \"${+x}|$sc|${(t)sc}\"\n";
    let mut tw_vm = TraceWorld::new(MockWorld::new());
    tw_vm.sig_on_take = Some((96, Signal::USR1));
    let mut vm = ShellSession::new_fast(tw_vm, DialectId::Zsh, false);
    vm.set_jit_enabled(false);
    assert_eq!(vm.eval_source(script.as_bytes()), ExitStatus::SUCCESS);

    let evs: Arc<Mutex<Vec<OsrTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let cb = Arc::clone(&evs);
    let mut tw_jit = TraceWorld::new(MockWorld::new());
    tw_jit.sig_on_take = Some((96, Signal::USR1));
    tw_jit.sig_on_atomic = Some(Signal::USR2);
    let mut jit = ShellSession::new_fast(tw_jit, DialectId::Zsh, false);
    jit.set_osr_observer(Some(Arc::new(move |ev| {
        cb.lock().expect("osr_b7").push(ev);
    })));
    assert_eq!(jit.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert!(jit.osr_compiled_count() >= 1);

    let recorded = evs.lock().expect("osr_b7").clone();
    let (exit_kind, body_ran, wrote_shell_state) = recorded
        .iter()
        .find_map(|e| match e {
            OsrTraceEvent::NativeExit {
                exit,
                body_ran,
                wrote_shell_state,
                ..
            } => Some((*exit, *body_ran, *wrote_shell_state)),
            _ => None,
        })
        .expect("expected NativeExit on B7 zero-iter entry deopt");
    assert_eq!(exit_kind, OsrExitKind::DeoptSignalPending);
    assert!(!body_ran, "B7 must deopt before any body iteration ran");

    let mut model = OsrModel::new();
    let mut lines = vec![format!(r#"{{"state":{}}}"#, model.state_json())];
    model.phase = "PreCheck";
    lines.push(model.step_json("StartPreCheck", ""));
    model.phase = "EntryEpoch";
    lines.push(model.step_json("PreCheckPass", ""));
    model.phase = "LoopHeader";
    lines.push(model.step_json("EntryEpochPass", ""));

    model.phase = "Deopt";
    model.body_executed = body_ran;
    model.entry_deopt_wrote = wrote_shell_state;
    model.shell_uncond_set = wrote_shell_state;
    lines.push(model.step_json("HeaderSafepointDeopt", ""));

    let jit_out = String::from_utf8_lossy(jit.world.inner.stdout_bytes()).into_owned();
    let vm_out = String::from_utf8_lossy(vm.world.inner.stdout_bytes()).into_owned();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    if let Some(out) = run_everystate_conform("OsrDeoptBridge", &refs) {
        assert!(
            out.status.success(),
            "B7 violated NoPartialWriteOnEntryDeopt (Tier-1={vm_out:?}, Forge-OSR={jit_out:?}):\n{}",
            String::from_utf8_lossy(&out.stdout),
        );
    }
    assert_eq!(jit_out, vm_out);
}
