#![forbid(unsafe_code)]

//! Real-runtime trace conformance tests verifying `osh` execution traces against
//! `docs/tla/*.tla` specifications via `everystate conform`.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, ShellState};
use osh_sys::{
    DirEntry, FileMeta, ForkOutcome, KillTarget, MockWorld, OpenFlags, OsWorld, PollReady,
    SavedTermios, SigDisp, SignalSet, SpawnSpec, SysError, WaitOpts, WaitStatus,
};
use osh_zle::{ReadLineResult, ZleEditor, ZleHost};

static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

fn run_everystate_conform(spec: &str, lines: &[&str]) -> Option<Output> {
    let require = std::env::var_os("OSH_REQUIRE_EVERYSTATE").is_some();
    if Command::new("everystate")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(
            !require,
            "OSH_REQUIRE_EVERYSTATE set but everystate missing"
        );
        return None;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("root")
        .to_path_buf();
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("osh_tla_{spec}_{}_{seq}.jsonl", std::process::id()));
    std::fs::write(&path, lines.join("\n")).expect("write TLA trace");
    let out = Command::new("everystate")
        .args(["conform", "-trace"])
        .arg(&path)
        .arg("-config")
        .arg(root.join(format!("docs/tla/{spec}.cfg")))
        .arg(root.join(format!("docs/tla/{spec}.tla")))
        .output()
        .expect("everystate conform");
    let _ = std::fs::remove_file(&path);
    Some(out)
}

fn check_spec(spec: &str, valid: &[&str], bad_prefix: usize, bad_tail: &[&str]) {
    let Some(ok) = run_everystate_conform(spec, valid) else {
        return;
    };
    assert!(
        ok.status.success(),
        "{spec}: valid trace failed (rc={:?})\nstdout={}\nstderr={}\ntrace=\n{}",
        ok.status.code(),
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr),
        valid.join("\n"),
    );
    let mut bad = valid[..bad_prefix].to_vec();
    bad.extend_from_slice(bad_tail);
    let out = run_everystate_conform(spec, &bad).expect("everystate");
    assert!(
        !out.status.success(),
        "{spec}: mutated trace unexpectedly passed!\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[derive(Clone, Debug)]
enum Ev {
    RawEnter,
    RawRestoreOk,
    RawRestoreErr,
    TcSetPgrp(Pgid),
    Wait(WaitStatus),
    Pipe(i32, i32),
    DupHi(i32, i32),
    DupErr(i32),
    Close(i32),
}

struct TraceWorld {
    inner: MockWorld,
    evs: Vec<Ev>,
    open_fds: BTreeSet<i32>,
    fault_target: Option<&'static [u8]>,
    read_fault: (usize, usize),
    fail_raw_restores: usize,
    fail_dup_high_at: Option<usize>,
    dup_high_calls: usize,
    sig_on_atomic: Option<Signal>,
    sig_on_take: Option<(usize, Signal)>,
    take_calls: usize,
}

impl TraceWorld {
    fn new(inner: MockWorld) -> Self {
        Self {
            inner,
            evs: Vec::new(),
            open_fds: BTreeSet::from([0, 1, 2]),
            fault_target: None,
            read_fault: (0, 0),
            fail_raw_restores: 0,
            fail_dup_high_at: None,
            dup_high_calls: 0,
            sig_on_atomic: None,
            sig_on_take: None,
            take_calls: 0,
        }
    }
}

macro_rules! delegate_world {
    ($(fn $n:ident(&mut self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&mut self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
    ($(fn $n:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
}

impl OsWorld for TraceWorld {
    fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
        if self.fault_target == Some(p.as_bytes()) && f.read && !f.write {
            if self.read_fault.0 > 0 {
                self.read_fault.0 -= 1;
            } else if self.read_fault.1 > 0 {
                self.read_fault.1 -= 1;
                return Err(SysError::new(13, "open"));
            }
        }
        let fd = self.inner.open_fd(p, f, m)?;
        self.open_fds.insert(fd.as_raw());
        Ok(fd)
    }
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
        let (r, w) = self.inner.pipe_cloexec()?;
        self.open_fds.extend([r.as_raw(), w.as_raw()]);
        self.evs.push(Ev::Pipe(r.as_raw(), w.as_raw()));
        Ok((r, w))
    }
    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
        self.dup_high_calls += 1;
        if self.fail_dup_high_at == Some(self.dup_high_calls) {
            self.evs.push(Ev::DupErr(fd.as_raw()));
            return Err(SysError::new(24, "dup_high_cloexec"));
        }
        let hi = self.inner.dup_high_cloexec(fd, min_fd)?;
        self.open_fds.insert(hi.as_raw());
        self.evs.push(Ev::DupHi(fd.as_raw(), hi.as_raw()));
        Ok(hi)
    }
    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
        self.inner.dup2(from, to)?;
        self.open_fds.insert(to.as_raw());
        Ok(())
    }
    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
        self.inner.close_fd(fd)?;
        self.open_fds.remove(&fd.as_raw());
        self.evs.push(Ev::Close(fd.as_raw()));
        Ok(())
    }
    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        self.inner.tcsetpgrp(fd, pgid)?;
        self.evs.push(Ev::TcSetPgrp(pgid));
        Ok(())
    }
    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
        let st = self.inner.wait_pid(pid, opts)?;
        self.evs.push(Ev::Wait(st));
        Ok(st)
    }
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        let saved = self.inner.raw_mode_enter(fd)?;
        self.evs.push(Ev::RawEnter);
        Ok(saved)
    }
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        if self.fail_raw_restores > 0 {
            self.fail_raw_restores -= 1;
            self.evs.push(Ev::RawRestoreErr);
            return Err(SysError::from_io(
                std::io::Error::from(std::io::ErrorKind::Interrupted),
                "tcsetattr",
            ));
        }
        self.inner.raw_mode_restore(fd, saved)?;
        self.evs.push(Ev::RawRestoreOk);
        Ok(())
    }
    fn take_pending_signals(&mut self) -> SignalSet {
        self.take_calls += 1;
        let mut set = self.inner.take_pending_signals();
        if let Some((at, sig)) = self.sig_on_take
            && self.take_calls == at
        {
            set.insert(sig);
        }
        set
    }
    fn pending_signals_atomic(&self) -> &AtomicU64 {
        let atom = self.inner.pending_signals_atomic();
        if let Some(sig) = self.sig_on_atomic
            && let Some(bit) = SignalSet::bit_for(sig)
        {
            atom.fetch_or(bit, Ordering::Release);
        }
        atom
    }
    delegate_world! {
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
        fn exit_subshell(&mut self, status: ExitStatus) -> !;
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
        fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
        fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
        fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>;
        fn umask(&mut self, mask: Option<u32>) -> u32;
        fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError>;
        fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError>;
        fn flock_fd(&mut self, fd: Fd, exclusive: bool) -> Result<(), SysError>;
    }
    delegate_world! {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
        fn pid(&self) -> Pid;
        fn isatty(&self, fd: Fd) -> bool;
        fn term_size(&self, fd: Fd) -> Option<(u16, u16)>;
        fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError>;
    }
}

type FdCb<W> = Box<dyn FnMut(&mut ShellState, &mut W, &[u8], Fd, bool) -> ExitStatus>;
struct TestZleHost<W> {
    on_fd: Option<FdCb<W>>,
}
impl<W: OsWorld> ZleHost<W> for TestZleHost<W> {
    fn expand_prompt(&mut self, _: &mut ShellState, _: &mut W, _: &[u8]) -> SmallBytes {
        SmallBytes::from("$ ")
    }
    fn run_hook_list(&mut self, _: &mut ShellState, _: &mut W, _: &[u8], _: &[SmallBytes]) {}
    fn invoke_widget_fn(
        &mut self,
        _: &mut ShellState,
        _: &mut W,
        _: &[u8],
        _: &[SmallBytes],
    ) -> i32 {
        0
    }
    fn invoke_fd_handler(
        &mut self,
        s: &mut ShellState,
        w: &mut W,
        h: &[u8],
        fd: Fd,
        hup: bool,
    ) -> ExitStatus {
        self.on_fd
            .as_mut()
            .map_or(ExitStatus::SUCCESS, |cb| cb(s, w, h, fd, hup))
    }
}

fn mock_tty(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);
    world.set_stdin(stdin);
    world
}

#[test]
fn real_histfile_sync_trace_conforms_to_tla_spec() {
    let cmd1 = "print -r -- 'echo s2_cmd' >> \"$HISTFILE\"";
    let mut inner = mock_tty(format!("{cmd1}\r\r\x04").as_bytes());
    inner.add_file("/shared.hist", b"echo seed\n".to_vec());
    let mut tw = TraceWorld::new(inner);
    tw.fault_target = Some(b"/shared.hist");
    tw.read_fault = (1, 1);

    let mut sess = ShellSession::new_fast(tw, DialectId::Zsh, true);
    let cfg = b"HISTFILE=/shared.hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt share_history\n";
    assert_eq!(sess.eval_source(cfg), ExitStatus::SUCCESS);
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

    let cmds: Vec<_> = sess
        .state
        .history
        .entries()
        .iter()
        .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
        .collect();
    assert_eq!(cmds.len(), 3, "expected seed + local + foreign: {cmds:?}");
    assert!(cmds.iter().any(|c| c == "echo s2_cmd"));
    let disk_n = String::from_utf8_lossy(
        sess.world
            .inner
            .virtual_file("/shared.hist")
            .expect("shared.hist"),
    )
    .lines()
    .count();
    assert_eq!(disk_n, 3);

    // Unreadable `$HISTFILE` (symlink loop) must stay untouched on exit.
    let mut un = mock_tty(b"echo safe_unreadable\rexit 0\r");
    un.add_symlink("/eloop.hist", "/eloop.hist");
    let mut un_sess = ShellSession::new_fast(un, DialectId::Zsh, true);
    let un_cfg = b"HISTFILE=/eloop.hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt no_append_history\n";
    assert_eq!(un_sess.eval_source(un_cfg), ExitStatus::SUCCESS);
    assert_eq!(un_sess.run_interactive_zle(), ExitStatus::SUCCESS);
    assert!(
        un_sess
            .world
            .lstat(&NulFreeBytes::new("/eloop.hist").expect("nfb"))
            .expect("lstat")
            .is_symlink
    );

    let sync_l = format!(
        r#"{{"action":"PrePromptSync","params":[1],"state":{{"diskEntries":{disk_n},"localLastId":[{},2],"importedFileSize":[{disk_n},2]}}}}"#,
        cmds.len()
    );
    let valid = [
        r#"{"state":{"diskState":"Readable","diskEntries":1,"committedLocal":0,"anyNoAppendRewrite":false,"diskUnreadableClobbered":false,"diskAfterStartupFailClobbered":false,"skippedUnreadForeign":false,"phase":["NotStarted","NotStarted"],"appendMode":[true,true],"shareHistory":[true,true],"startupReadFailed":[false,false],"localLastId":[0,0],"lastPersistedId":[0,0],"prevLastPersistedId":[0,0],"importedFileSize":[0,0],"localCmdCount":[0,0],"unsavedLocal":[0,0],"unsyncedLocalCmds":[0,0]}}"#,
        r#"{"action":"Startup","params":[1],"state":{"phase":["Active","NotStarted"],"localLastId":[1,0],"lastPersistedId":[1,0],"importedFileSize":[1,0]}}"#,
        r#"{"action":"Startup","params":[2],"state":{"phase":["Active","Active"],"localLastId":[1,1],"lastPersistedId":[1,1],"importedFileSize":[1,1]}}"#,
        r#"{"action":"LocalCommand","params":[2],"state":{"localLastId":[1,2],"unsavedLocal":[0,1]}}"#,
        r#"{"action":"PostCommandAppendSyncOk","params":[2],"state":{"diskEntries":2,"committedLocal":1,"lastPersistedId":[1,2],"importedFileSize":[1,2],"unsavedLocal":[0,0]}}"#,
        r#"{"action":"LocalCommand","params":[1],"state":{"localLastId":[2,2],"unsavedLocal":[1,0]}}"#,
        r#"{"action":"PostCommandAppendFailedSync","params":[1],"state":{"diskEntries":3,"committedLocal":2,"lastPersistedId":[2,2],"importedFileSize":[1,2],"unsavedLocal":[0,0],"skippedUnreadForeign":false}}"#,
        &sync_l,
        r#"{"action":"ExitSession","params":[1],"state":{"phase":["Exited","Active"],"diskUnreadableClobbered":false}}"#,
        r#"{"action":"ExitSession","params":[2],"state":{"phase":["Exited","Exited"],"diskEntries":3}}"#,
    ];
    let bad = [
        r#"{"action":"PostCommandAppendFailedSync","params":[1],"state":{"diskEntries":3,"importedFileSize":[3,2],"skippedUnreadForeign":true}}"#,
    ];
    check_spec("HistFileSync", &valid, 6, &bad);
}

#[test]
fn real_fg_job_control_trace_conforms_to_tla_spec() {
    let mut zle_state = ShellState::new(DialectId::Zsh, true);
    let mut tw = TraceWorld::new(mock_tty(b"echo ok\r"));
    tw.fail_raw_restores = 1;
    let mut editor = ZleEditor::new();
    let mut host = TestZleHost { on_fd: None };
    assert_eq!(
        editor.read_line(&mut zle_state, &mut tw, &mut host),
        ReadLineResult::Line(SmallBytes::from("echo ok"))
    );
    assert!(!tw.inner.is_raw_mode(Fd::STDIN));

    let mut trace = vec![
        r#"{"state":{"shellPhase":"Idle","ttyOwner":"Shell","jobState":"None","jobRegistered":false,"ttyMode":"Cooked","rawSaved":false,"rawGuardActive":false}}"#,
    ];
    for ev in &tw.evs {
        match ev {
            Ev::RawEnter => trace.push(r#"{"action":"EnterZleRawMode","state":{"shellPhase":"Editing","ttyMode":"Raw","rawSaved":true,"rawGuardActive":true}}"#),
            Ev::RawRestoreErr => trace.push(r#"{"action":"RawRestoreNowFail","state":{"shellPhase":"Editing","ttyMode":"Raw","rawSaved":true,"rawGuardActive":true}}"#),
            Ev::RawRestoreOk => trace.push(r#"{"action":"DropRawModeGuard","state":{"shellPhase":"Idle","ttyMode":"Cooked","rawSaved":false,"rawGuardActive":false}}"#),
            _ => {}
        }
    }

    let mut inner = mock_tty(b"");
    inner.add_dir("/bin");
    let work = NulFreeBytes::new("/bin/work").expect("nfb");
    let wfd = inner
        .open_fd(&work, OpenFlags::WRITE_TRUNC, 0o755)
        .expect("work");
    inner.close_fd(wfd).expect("close");
    let mut statuses = VecDeque::from([
        WaitStatus::Stopped(Signal(20)),
        WaitStatus::Exited(ExitStatus::SUCCESS),
    ]);
    inner.set_spawn_hook(Box::new(move |_| {
        Ok(statuses
            .pop_front()
            .unwrap_or(WaitStatus::Exited(ExitStatus::SUCCESS)))
    }));
    let shell_pgid = inner.tcgetpgrp(Fd::STDIN).expect("shell pgid");

    let mut sess = ShellSession::new_fast(TraceWorld::new(inner), DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(b"setopt monitor\n/bin/work\n"),
        ExitStatus::from_signal(Signal(20))
    );
    let reg = sess
        .state
        .jobs
        .iter()
        .any(|(_, j)| matches!(j.state, JobState::Stopped(Signal(20))));
    assert!(reg);
    assert_eq!(
        sess.world.inner.tcgetpgrp(Fd::STDIN).expect("tty"),
        shell_pgid
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::TcSetPgrp(p) if *p != shell_pgid))
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::TcSetPgrp(p) if *p == shell_pgid))
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::Wait(WaitStatus::Stopped(Signal(20)))))
    );

    assert_eq!(sess.eval_source(b"/bin/work\n"), ExitStatus::SUCCESS);
    assert_eq!(
        sess.world.inner.tcgetpgrp(Fd::STDIN).expect("tty"),
        shell_pgid
    );

    let stop_l = format!(
        r#"{{"action":"WaitChildStopped","state":{{"shellPhase":"Idle","ttyOwner":"Shell","jobState":"Stopped","jobRegistered":{reg}}}}}"#
    );
    trace.extend([
        r#"{"action":"EnterFgJob","state":{"shellPhase":"Spawning","jobState":"Running","jobRegistered":false}}"#,
        r#"{"action":"AttachChildGiveTty","state":{"shellPhase":"Waiting","ttyOwner":"Job"}}"#,
        stop_l.as_str(),
        r#"{"action":"ClearStoppedJob","state":{"shellPhase":"Idle","jobState":"None","jobRegistered":false}}"#,
        r#"{"action":"EnterFgJob","state":{"shellPhase":"Spawning","jobState":"Running"}}"#,
        r#"{"action":"AttachChildGiveTty","state":{"shellPhase":"Waiting","ttyOwner":"Job"}}"#,
        r#"{"action":"WaitChildExit","state":{"shellPhase":"Idle","ttyOwner":"Shell","jobState":"Exited"}}"#,
    ]);
    let bad = [
        r#"{"action":"WaitChildStopped","state":{"shellPhase":"Idle","ttyOwner":"Job","jobState":"Stopped","jobRegistered":true}}"#,
    ];
    check_spec("FgJobControl", &trace, 6, &bad);
}

fn run_osr_pair(script: &str) -> (ShellSession<MockWorld>, ShellSession<MockWorld>) {
    let mut jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    assert_eq!(jit.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert!(jit.osr_compiled_count() >= 1);
    let mut vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    vm.set_jit_enabled(false);
    assert_eq!(vm.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(vm.osr_compiled_count(), 0);
    (jit, vm)
}

#[test]
fn real_osr_deopt_bridge_trace_conforms_to_tla_spec() {
    let never = "unset cond_v\ninteger i=0\nwhile (( i < 35 )); do\n  if (( i < 0 )); then (( cond_v = 7 )); fi\n  (( i += 1 ))\ndone\nprint -r -- \"$i|${+cond_v}\"\n";
    let (jit_n, vm_n) = run_osr_pair(never);
    assert_eq!(jit_n.world.stdout_bytes(), b"35|0\n");
    assert_eq!(jit_n.world.stdout_bytes(), vm_n.world.stdout_bytes());
    let cond_set = jit_n
        .state
        .interner
        .lookup(b"cond_v")
        .and_then(|s| jit_n.state.scopes.get(s, jit_n.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .is_some();
    assert!(!cond_set);

    let exit_n = format!(
        r#"{{"action":"HeaderConditionFalse","state":{{"phase":"CleanExit","shellUncondSet":true,"shellUncondVal":3,"shellCondSet":{cond_set},"tier1Iter":3}}}}"#
    );
    let valid_n = [
        r#"{"state":{"phase":"Idle","iter":0,"shellUncondSet":false,"shellUncondVal":0,"slotUncondVal":0,"shellCondSet":false,"shellCondVal":0,"slotCondVal":0,"dirtyFlag":false,"bodyExecuted":false,"entryDeoptWrote":false,"condEverWritten":false,"tier1Iter":0,"tier1CondVal":0}}"#,
        r#"{"action":"StartPreCheck","state":{"phase":"PreCheck","dirtyFlag":false,"bodyExecuted":false}}"#,
        r#"{"action":"PreCheckPass","state":{"phase":"EntryEpoch"}}"#,
        r#"{"action":"EntryEpochPass","state":{"phase":"LoopHeader"}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[false],"state":{"phase":"LoopHeader","iter":1,"slotUncondVal":1,"dirtyFlag":false,"bodyExecuted":true,"tier1Iter":1}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[false],"state":{"phase":"LoopHeader","iter":2,"slotUncondVal":2,"dirtyFlag":false,"tier1Iter":2}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[false],"state":{"phase":"LoopHeader","iter":3,"slotUncondVal":3,"dirtyFlag":false,"tier1Iter":3}}"#,
        &exit_n,
    ];
    let bad_n = [
        r#"{"action":"HeaderConditionFalse","state":{"phase":"CleanExit","shellUncondSet":true,"shellUncondVal":3,"shellCondSet":true,"shellCondVal":0}}"#,
    ];
    check_spec("OsrDeoptBridge", &valid_n, 10, &bad_n);

    let taken = "unset cond_v\ninteger i=0\nwhile (( i < 35 )); do\n  (( i += 1 ))\n  if (( i == 34 )); then (( cond_v = 2 )); fi\ndone\nprint -r -- \"$i|${+cond_v}:$cond_v\"\n";
    let (jit_t, vm_t) = run_osr_pair(taken);
    assert_eq!(jit_t.world.stdout_bytes(), b"35|1:2\n");
    assert_eq!(jit_t.world.stdout_bytes(), vm_t.world.stdout_bytes());

    let valid_t = [
        r#"{"state":{"phase":"Idle","iter":0,"shellUncondSet":false,"shellCondSet":false}}"#,
        r#"{"action":"StartPreCheck","state":{"phase":"PreCheck"}}"#,
        r#"{"action":"PreCheckPass","state":{"phase":"EntryEpoch"}}"#,
        r#"{"action":"EntryEpochPass","state":{"phase":"LoopHeader"}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[false],"state":{"phase":"LoopHeader","iter":1,"dirtyFlag":false}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[true],"state":{"phase":"LoopHeader","iter":2,"dirtyFlag":true,"slotCondVal":2,"tier1CondVal":2}}"#,
        r#"{"action":"HeaderConditionTrue","state":{"phase":"LoopBody"}}"#,
        r#"{"action":"BodyStep","params":[false],"state":{"phase":"LoopHeader","iter":3,"dirtyFlag":true}}"#,
        r#"{"action":"HeaderConditionFalse","state":{"phase":"CleanExit","shellUncondSet":true,"shellUncondVal":3,"shellCondSet":true,"shellCondVal":2}}"#,
    ];
    let bad_e = [
        r#"{"action":"EntryEpochFail","state":{"phase":"Deopt","shellUncondSet":true,"entryDeoptWrote":true}}"#,
    ];
    check_spec("OsrDeoptBridge", &valid_t, 3, &bad_e);
}

// Confirmed real `osh` finding (reproduce via
// `OSH_REQUIRE_EVERYSTATE=1 rust-forge nextest run -p osh --test tla_conformance --run-ignored only`).
#[test]
#[ignore = "FINDING B7: crates/osh-vm/src/osr.rs:305 writes back unconditional vars on 0-iteration entry deopt, violating OsrDeoptBridge::NoPartialWriteOnEntryDeopt (Tier-1=0|042|scalar vs Forge-OSR=1|42|integer)"]
fn known_finding_b7_osr_entry_deopt_writeback_violates_tla_invariant() {
    let script = "trap 'unset x; typeset sc=\"042\"' USR1\ninteger i=0 x=0\ntypeset sc=\"042\"\nwhile (( i < 32 )); do\n  (( i += 1 ))\n  (( x = i ))\n  (( sc = i ))\ndone\nprint -r -- \"${+x}|$sc|${(t)sc}\"\n";
    let mut tw_vm = TraceWorld::new(MockWorld::new());
    tw_vm.sig_on_take = Some((96, Signal(10)));
    let mut vm = ShellSession::new_fast(tw_vm, DialectId::Zsh, false);
    vm.set_jit_enabled(false);
    assert_eq!(vm.eval_source(script.as_bytes()), ExitStatus::SUCCESS);

    let mut tw_jit = TraceWorld::new(MockWorld::new());
    tw_jit.sig_on_take = Some((96, Signal(10)));
    tw_jit.sig_on_atomic = Some(Signal(12));
    let mut jit = ShellSession::new_fast(tw_jit, DialectId::Zsh, false);
    assert_eq!(jit.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert!(jit.osr_compiled_count() >= 1);

    let jit_out = String::from_utf8_lossy(jit.world.inner.stdout_bytes()).into_owned();
    let vm_out = String::from_utf8_lossy(vm.world.inner.stdout_bytes()).into_owned();
    let revived = jit_out != vm_out;
    let deopt_l = format!(
        r#"{{"action":"HeaderSafepointDeopt","state":{{"phase":"Deopt","shellUncondSet":{revived},"bodyExecuted":false,"entryDeoptWrote":{revived}}}}}"#
    );
    let trace = [
        r#"{"state":{"phase":"Idle","iter":0,"shellUncondSet":false,"shellUncondVal":0,"bodyExecuted":false,"entryDeoptWrote":false}}"#,
        r#"{"action":"StartPreCheck","state":{"phase":"PreCheck","bodyExecuted":false}}"#,
        r#"{"action":"PreCheckPass","state":{"phase":"EntryEpoch"}}"#,
        r#"{"action":"EntryEpochPass","state":{"phase":"LoopHeader","bodyExecuted":false}}"#,
        &deopt_l,
    ];
    if let Some(out) = run_everystate_conform("OsrDeoptBridge", &trace) {
        assert!(
            out.status.success(),
            "B7 violated NoPartialWriteOnEntryDeopt (Tier-1={vm_out:?}, Forge-OSR={jit_out:?}):\n{}",
            String::from_utf8_lossy(&out.stdout),
        );
    }
    assert_eq!(jit_out, vm_out);
}

#[test]
fn real_zle_fd_watch_trace_conforms_to_tla_spec() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = MockWorld::new();
    let (stdin_r, stdin_w) = world.pipe_cloexec().expect("stdin pipe");
    world.dup2(stdin_r, Fd::STDIN).expect("dup2 stdin");
    world.close_fd(stdin_r).expect("close stdin_r");
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);

    let (sigusr1, sigwinch) = (Signal(10), Signal(28));
    world.inject_signal(sigusr1);
    world.inject_signal(sigwinch);

    let (fail_r, fail_w) = world.pipe_cloexec().expect("fail pipe");
    world.write_fd(fail_w, b"err").expect("write fail");
    state
        .zle_fd_handlers
        .insert(fail_r.as_raw(), SmallBytes::from("fail_fn"));

    let fail_calls = std::rc::Rc::new(std::cell::Cell::new(0u8));
    let fail_cb = std::rc::Rc::clone(&fail_calls);
    let mut host = TestZleHost::<MockWorld> {
        on_fd: Some(Box::new(move |_st, w: &mut MockWorld, _h, _fd, _hup| {
            let n = fail_cb.get() + 1;
            fail_cb.set(n);
            if n == 4 {
                let _ = w.write_fd(stdin_w, b"ok\r");
            }
            ExitStatus::FAILURE
        })),
    };
    let mut editor = ZleEditor::new();
    assert_eq!(
        editor.read_line(&mut state, &mut world, &mut host),
        ReadLineResult::Line(SmallBytes::from("ok"))
    );
    assert_eq!(fail_calls.get(), 4);
    assert!(!state.zle_fd_handlers.contains_key(&fail_r.as_raw()));
    let rem = world.take_pending_signals();
    assert!(rem.contains(sigusr1) && !rem.contains(sigwinch));

    let fail_t = [
        r#"{"state":{"handlerRegistered":true,"handlerHealthy":false,"fdConsecErrors":0,"fdBurstCycles":0,"fdInjectedUnread":false,"unreadQueued":false,"stdinReady":false,"pendingZleSig":false,"pendingUserSig":false,"userSigLost":false,"healthyEvicted":false,"stdinStarved":false,"lastStep":"Init"}}"#,
        r#"{"action":"InjectSignals","params":[true,true],"state":{"pendingZleSig":true,"pendingUserSig":true}}"#,
        r#"{"action":"PollMaskedSignals","state":{"pendingZleSig":false,"pendingUserSig":true,"userSigLost":false,"lastStep":"SignalPoll"}}"#,
        r#"{"action":"PollFdFailing","state":{"handlerRegistered":true,"fdConsecErrors":1,"lastStep":"FdHandled"}}"#,
        r#"{"action":"PollFdFailing","state":{"handlerRegistered":true,"fdConsecErrors":2,"lastStep":"FdHandled"}}"#,
        r#"{"action":"PollFdFailing","state":{"handlerRegistered":true,"fdConsecErrors":3,"lastStep":"FdHandled"}}"#,
        r#"{"action":"PollFdFailing","state":{"handlerRegistered":false,"fdConsecErrors":0,"lastStep":"FdHandled"}}"#,
        r#"{"action":"StdinArrives","state":{"stdinReady":true}}"#,
        r#"{"action":"ReadStdinPreempts","state":{"stdinReady":false,"fdBurstCycles":0,"lastStep":"ReadStdin"}}"#,
    ];
    let bad_f = [
        r#"{"action":"PollFdFailing","state":{"handlerRegistered":true,"fdConsecErrors":4,"lastStep":"FdHandled"}}"#,
    ];
    check_spec("ZleFdWatchFairness", &fail_t, 6, &bad_f);

    let (noisy_r, noisy_w) = world.pipe_cloexec().expect("noisy pipe");
    world.write_fd(noisy_w, b"ready").expect("write noisy");
    world.write_fd(stdin_w, b"\r").expect("write enter");
    state
        .zle_fd_handlers
        .insert(noisy_r.as_raw(), SmallBytes::from("noisy_fn"));
    let noisy_calls = std::rc::Rc::new(std::cell::Cell::new(0u8));
    let noisy_cb = std::rc::Rc::clone(&noisy_calls);
    let mut noisy_host = TestZleHost::<MockWorld> {
        on_fd: Some(Box::new(move |st, _w: &mut MockWorld, _h, _fd, _hup| {
            noisy_cb.set(noisy_cb.get() + 1);
            st.zle_unread_keys.push_front(b'x');
            ExitStatus::SUCCESS
        })),
    };
    assert_eq!(
        editor.read_line(&mut state, &mut world, &mut noisy_host),
        ReadLineResult::Line(SmallBytes::empty())
    );
    assert!(noisy_calls.get() >= 1 && state.zle_fd_handlers.contains_key(&noisy_r.as_raw()));

    let healthy = [
        r#"{"state":{"handlerRegistered":true,"handlerHealthy":true,"fdConsecErrors":0,"fdBurstCycles":0,"fdInjectedUnread":false,"unreadQueued":false,"stdinReady":true,"pendingZleSig":false,"pendingUserSig":false,"userSigLost":false,"healthyEvicted":false,"stdinStarved":false,"lastStep":"Init"}}"#,
        r#"{"action":"PollFdHealthyStillReadable","params":[true],"state":{"handlerRegistered":true,"fdBurstCycles":1,"fdInjectedUnread":true,"unreadQueued":true,"healthyEvicted":false,"lastStep":"FdHandled"}}"#,
        r#"{"action":"ReadStdinPreempts","state":{"stdinReady":false,"fdBurstCycles":0,"fdInjectedUnread":true,"unreadQueued":true,"stdinStarved":false,"lastStep":"ReadStdin"}}"#,
        r#"{"action":"ConsumeFdInjectedUnread","state":{"fdInjectedUnread":false,"unreadQueued":false,"stdinStarved":false,"lastStep":"ConsumeUnread"}}"#,
    ];
    let bad_h = [
        r#"{"action":"ConsumeFdInjectedUnread","state":{"stdinReady":true,"fdInjectedUnread":false,"unreadQueued":false,"stdinStarved":true,"lastStep":"ConsumeUnread"}}"#,
    ];
    check_spec("ZleFdWatchFairness", &healthy, 2, &bad_h);

    for fd in [noisy_w, noisy_r, fail_w, fail_r, stdin_w] {
        let _ = world.close_fd(fd);
    }
}

#[test]
fn real_pipe_above_stdio_trace_conforms_to_tla_spec() {
    let mut tw = TraceWorld::new(MockWorld::new());
    let saved = tw
        .dup_high_cloexec(Fd::STDOUT, Fd::new(4).expect("4"))
        .expect("save");
    assert_eq!(saved.as_raw(), 4);
    tw.close_fd(Fd::STDOUT).expect("close 1");
    tw.evs.clear();
    let init1 = tw.open_fds.clone();
    assert_eq!(init1, BTreeSet::from([0, 2, 4]));

    let mut sess = ShellSession::new_fast(tw, DialectId::Zsh, false);
    assert_eq!(
        sess.eval_source(b"r=$(echo mock_hi); print -u4 -- \"$r\"\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.world.inner.stdout_bytes(), b"mock_hi\n");
    assert!(matches!(sess.world.evs.first(), Some(Ev::Pipe(1, 3))));
    assert!(matches!(sess.world.evs.get(1), Some(Ev::DupHi(1, 5))));
    assert!(matches!(sess.world.evs.get(2), Some(Ev::Close(1))));

    let ok_t = [
        r#"{"state":{"initOpen":[0,2,4],"openFds":[0,2,4],"phase":"Init","rFd":-1,"wFd":-1}}"#,
        r#"{"action":"PipeCloexecOk","state":{"openFds":[0,1,2,3,4],"phase":"PipeCreated","rFd":1,"wFd":3}}"#,
        r#"{"action":"LiftReadDupOk","state":{"openFds":[0,2,3,4,5],"phase":"ReadLifted","rFd":5,"wFd":3}}"#,
        r#"{"action":"LiftWriteSkip","state":{"openFds":[0,2,3,4,5],"phase":"Done","rFd":5,"wFd":3}}"#,
    ];
    let bad_ok = [
        r#"{"action":"LiftReadSkip","state":{"openFds":[0,1,2,3,4],"phase":"ReadLifted","rFd":1,"wFd":3}}"#,
        r#"{"action":"LiftWriteSkip","state":{"openFds":[0,1,2,3,4],"phase":"Done","rFd":1,"wFd":3}}"#,
    ];
    check_spec("PipeAboveStdio", &ok_t, 2, &bad_ok);

    let mut tw2 = TraceWorld::new(MockWorld::new());
    tw2.close_fd(Fd::STDIN).expect("close 0");
    tw2.close_fd(Fd::STDOUT).expect("close 1");
    tw2.evs.clear();
    tw2.dup_high_calls = 0;
    tw2.fail_dup_high_at = Some(2);
    let init2 = tw2.open_fds.clone();
    assert_eq!(init2, BTreeSet::from([2]));

    let mut sess2 = ShellSession::new_fast(tw2, DialectId::Zsh, false);
    let _ = sess2.eval_source(b"r=$(echo fail_hi)\n");
    assert_eq!(
        sess2.world.open_fds, init2,
        "FD leak: {:?}",
        sess2.world.evs
    );
    assert!(matches!(sess2.world.evs.first(), Some(Ev::Pipe(0, 1))));
    assert!(matches!(sess2.world.evs.get(1), Some(Ev::DupHi(0, 3))));
    assert!(matches!(sess2.world.evs.get(2), Some(Ev::Close(0))));
    assert!(matches!(sess2.world.evs.get(3), Some(Ev::DupErr(1))));

    let err_t = [
        r#"{"state":{"initOpen":[2],"openFds":[2],"phase":"Init","rFd":-1,"wFd":-1}}"#,
        r#"{"action":"PipeCloexecOk","state":{"openFds":[0,1,2],"phase":"PipeCreated","rFd":0,"wFd":1}}"#,
        r#"{"action":"LiftReadDupOk","state":{"openFds":[1,2,3],"phase":"ReadLifted","rFd":3,"wFd":1}}"#,
        r#"{"action":"LiftWriteDupErr","state":{"openFds":[2],"phase":"Error","rFd":-1,"wFd":-1}}"#,
    ];
    let bad_e = [
        r#"{"action":"LiftWriteDupErr","state":{"openFds":[2,3],"phase":"Error","rFd":3,"wFd":-1}}"#,
    ];
    check_spec("PipeAboveStdio", &err_t, 3, &bad_e);
}
