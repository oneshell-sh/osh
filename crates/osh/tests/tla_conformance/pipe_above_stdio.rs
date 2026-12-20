//! Live observer-driven trace conformance for `docs/tla/PipeAboveStdio.tla`.
//!
//! Attaches a real `PipeObserver` to `ShellSession`, executes real command substitutions with
//! closed stdio descriptors (and a `dup_high_cloexec` fault), verifies parity against
//! `TraceWorld::open_fds`, and checks the projected traces via `everystate conform`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd};
use osh_sys::{MockWorld, OsWorld};
use osh_vm::PipeTraceEvent;

use super::{TraceWorld, check_spec};

#[derive(Clone, Debug)]
struct PipeModel {
    init_open: BTreeSet<i32>,
    open_fds: BTreeSet<i32>,
    phase: &'static str,
    r_fd: i32,
    w_fd: i32,
}

fn fmt_set(set: &BTreeSet<i32>) -> String {
    let vals: Vec<String> = set.iter().map(i32::to_string).collect();
    format!("[{}]", vals.join(","))
}

impl PipeModel {
    fn new(init_open: BTreeSet<i32>) -> Self {
        Self {
            open_fds: init_open.clone(),
            init_open,
            phase: "Init",
            r_fd: -1,
            w_fd: -1,
        }
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"initOpen":{},"openFds":{},"phase":"{}","rFd":{},"wFd":{}}}"#,
            fmt_set(&self.init_open),
            fmt_set(&self.open_fds),
            self.phase,
            self.r_fd,
            self.w_fd,
        )
    }

    fn apply(&mut self, ev: PipeTraceEvent) -> String {
        let action = match ev {
            PipeTraceEvent::PipeCloexecOk { r, w } => {
                self.open_fds.extend([r, w]);
                self.r_fd = r;
                self.w_fd = w;
                self.phase = "PipeCreated";
                "PipeCloexecOk"
            }
            PipeTraceEvent::PipeCloexecErr => {
                self.phase = "Error";
                "PipeCloexecErr"
            }
            PipeTraceEvent::LiftReadSkip { r, w } => {
                self.r_fd = r;
                self.w_fd = w;
                self.phase = "ReadLifted";
                "LiftReadSkip"
            }
            PipeTraceEvent::LiftReadDupOk { old_r, new_r, w } => {
                self.open_fds.insert(new_r);
                self.open_fds.remove(&old_r);
                self.r_fd = new_r;
                self.w_fd = w;
                self.phase = "ReadLifted";
                "LiftReadDupOk"
            }
            PipeTraceEvent::LiftReadDupErr {
                r,
                w,
                closed_r,
                closed_w,
            } => {
                if closed_r {
                    self.open_fds.remove(&r);
                }
                if closed_w {
                    self.open_fds.remove(&w);
                }
                self.r_fd = -1;
                self.w_fd = -1;
                self.phase = "Error";
                "LiftReadDupErr"
            }
            PipeTraceEvent::LiftWriteSkip { r, w } => {
                self.r_fd = r;
                self.w_fd = w;
                self.phase = "Done";
                "LiftWriteSkip"
            }
            PipeTraceEvent::LiftWriteDupOk { r, old_w, new_w } => {
                self.open_fds.insert(new_w);
                self.open_fds.remove(&old_w);
                self.r_fd = r;
                self.w_fd = new_w;
                self.phase = "Done";
                "LiftWriteDupOk"
            }
            PipeTraceEvent::LiftWriteDupErr {
                r,
                w,
                closed_r,
                closed_w,
            } => {
                if closed_r {
                    self.open_fds.remove(&r);
                } else {
                    self.r_fd = r;
                }
                if closed_w {
                    self.open_fds.remove(&w);
                }
                if closed_r {
                    self.r_fd = -1;
                }
                self.w_fd = -1;
                self.phase = "Error";
                "LiftWriteDupErr"
            }
        };
        format!(r#"{{"action":"{action}","state":{}}}"#, self.state_json())
    }
}

#[test]
fn real_pipe_above_stdio_trace_conforms_to_tla_spec() {
    // Case 1: stdout closed (`init = {0, 2, 4}`) -> read end lands on 1, lifted to 5.
    let mut tw = TraceWorld::new(MockWorld::new());
    let saved = tw
        .dup_high_cloexec(Fd::STDOUT, Fd::new(4).expect("4"))
        .expect("save");
    assert_eq!(saved.as_raw(), 4);
    tw.close_fd(Fd::STDOUT).expect("close 1");
    tw.evs.clear();
    let init1 = tw.open_fds.clone();
    assert_eq!(init1, BTreeSet::from([0, 2, 4]));

    let evs1: Arc<Mutex<Vec<PipeTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let cb1 = Arc::clone(&evs1);
    let mut sess = ShellSession::new_fast(tw, DialectId::Zsh, false);
    sess.set_pipe_observer(Some(Arc::new(move |ev| {
        cb1.lock().expect("evs1").push(ev);
    })));
    assert_eq!(
        sess.eval_source(b"r=$(echo mock_hi); print -u4 -- \"$r\"\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.world.inner.stdout_bytes(), b"mock_hi\n");

    let recorded1 = evs1.lock().expect("evs1").clone();
    assert!(!recorded1.is_empty());
    let mut model1 = PipeModel::new(init1);
    let mut lines1 = vec![format!(r#"{{"state":{}}}"#, model1.state_json())];
    for ev in recorded1 {
        lines1.push(model1.apply(ev));
    }
    let refs1: Vec<&str> = lines1.iter().map(String::as_str).collect();
    let bad_skip = lines1[2]
        .replace(r#""LiftReadDupOk""#, r#""LiftReadSkip""#)
        .replace(r#""openFds":[0,2,3,4,5]"#, r#""openFds":[0,1,2,3,4]"#)
        .replace(r#""rFd":5"#, r#""rFd":1"#);
    assert_ne!(bad_skip, lines1[2], "mutant must alter recorded line");
    check_spec("PipeAboveStdio", &refs1, 2, &[bad_skip.as_str()]);

    // Case 2: stdin & stdout closed (`init = {2}`), second `dup_high_cloexec` fails -> no leak.
    let mut tw2 = TraceWorld::new(MockWorld::new());
    tw2.close_fd(Fd::STDIN).expect("close 0");
    tw2.close_fd(Fd::STDOUT).expect("close 1");
    tw2.evs.clear();
    tw2.dup_high_calls = 0;
    tw2.fail_dup_high_at = Some(2);
    let init2 = tw2.open_fds.clone();
    assert_eq!(init2, BTreeSet::from([2]));

    let evs2: Arc<Mutex<Vec<PipeTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let cb2 = Arc::clone(&evs2);
    let mut sess2 = ShellSession::new_fast(tw2, DialectId::Zsh, false);
    sess2.set_pipe_observer(Some(Arc::new(move |ev| {
        cb2.lock().expect("evs2").push(ev);
    })));
    let _ = sess2.eval_source(b"r=$(echo fail_hi)\n");
    assert_eq!(
        sess2.world.open_fds, init2,
        "FD leak: {:?}",
        sess2.world.evs
    );

    let recorded2 = evs2.lock().expect("evs2").clone();
    assert!(!recorded2.is_empty());
    let mut model2 = PipeModel::new(init2);
    let mut lines2 = vec![format!(r#"{{"state":{}}}"#, model2.state_json())];
    for ev in recorded2 {
        lines2.push(model2.apply(ev));
    }
    let refs2: Vec<&str> = lines2.iter().map(String::as_str).collect();
    let last_idx = lines2.len() - 1;
    let bad_leak = lines2[last_idx]
        .replace(r#""openFds":[2]"#, r#""openFds":[2,3]"#)
        .replace(r#""rFd":-1"#, r#""rFd":3"#);
    assert_ne!(
        bad_leak, lines2[last_idx],
        "mutant must alter recorded line"
    );
    check_spec("PipeAboveStdio", &refs2, last_idx, &[bad_leak.as_str()]);
}
