//! Live observer-driven trace conformance for `docs/tla/HistFileSync.tla`.
//!
//! Runs two real `ShellSession` instances over a shared in-memory `MockWorld` filesystem,
//! capturing real `HistTraceEvent` emissions from `HistFileTracker::{on_startup, on_pre_prompt,
//! on_post_command, on_exit}` and projecting them onto `HistFileSync.tla` via `everystate conform`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use osh::{HistDiskKind, HistTraceEvent, ShellSession};
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, WaitOpts, WaitStatus,
};

struct SharedHistInner {
    mock: MockWorld,
    hist_bytes: Arc<Mutex<Vec<u8>>>,
    fault_target: Option<&'static [u8]>,
    fault_session: Option<usize>,
    read_faults_left: usize,
    active_session: usize,
}

#[derive(Clone)]
struct SharedHistWorld(Rc<RefCell<SharedHistInner>>, Arc<Mutex<Vec<u8>>>, usize);

impl SharedHistWorld {
    fn new(mock: MockWorld) -> (Self, Self) {
        let initial = mock
            .virtual_file("/shared.hist")
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        let hist_bytes = Arc::new(Mutex::new(initial));
        let inner = Rc::new(RefCell::new(SharedHistInner {
            mock,
            hist_bytes: Arc::clone(&hist_bytes),
            fault_target: None,
            fault_session: None,
            read_faults_left: 0,
            active_session: 0,
        }));
        (
            Self(Rc::clone(&inner), Arc::clone(&hist_bytes), 0),
            Self(inner, hist_bytes, 1),
        )
    }

    fn arm_read_fault(&self, path: &'static [u8], session_idx: usize, count: usize) {
        let mut g = self.0.borrow_mut();
        g.fault_target = Some(path);
        g.fault_session = Some(session_idx);
        g.read_faults_left = count;
    }

    fn disk_bytes(&self, path: &str) -> Vec<u8> {
        self.0
            .borrow()
            .mock
            .virtual_file(path)
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    }

    fn hist_snapshot(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.1)
    }
}

fn entries_at_offset(bytes: &[u8], byte_offset: u64) -> usize {
    let end = (byte_offset as usize).min(bytes.len());
    bytes[..end].iter().filter(|&&b| b == b'\n').count()
}

macro_rules! fwd_mut {
    ($(fn $n:ident(&mut self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&mut self $(, $a: $t)*) -> $r {
            let mut g = self.0.borrow_mut();
            g.active_session = self.2;
            g.mock.$n($($a),*)
        })*
    };
}

macro_rules! fwd_ref {
    ($(fn $n:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&self $(, $a: $t)*) -> $r {
            self.0.borrow().mock.$n($($a),*)
        })*
    };
}

impl FdIo for SharedHistWorld {
    fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
        let mut g = self.0.borrow_mut();
        g.active_session = self.2;
        if f.read
            && !f.write
            && g.fault_target == Some(p.as_bytes())
            && g.fault_session == Some(self.2)
            && g.read_faults_left > 0
        {
            g.read_faults_left -= 1;
            return Err(SysError::permission_denied("open"));
        }
        g.mock.open_fd(p, f, m)
    }

    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
        let mut g = self.0.borrow_mut();
        g.active_session = self.2;
        let n = g.mock.write_fd(fd, buf)?;
        if let Some(cur) = g.mock.virtual_file("/shared.hist") {
            *g.hist_bytes.lock().expect("hist_bytes") = cur.to_vec();
        }
        Ok(n)
    }

    fwd_mut! {
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
        fn flock_fd(&mut self, fd: Fd, exclusive: bool) -> Result<(), SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    fwd_ref! {
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;
    }
}
impl ProcessOps for SharedHistWorld {
    fwd_mut! {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
        fn exit_subshell(&mut self, status: ExitStatus) -> !;
        fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>;
        fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
        fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
    }
}
impl SignalOps for SharedHistWorld {
    fn pending_signals_atomic(&self) -> &AtomicU64 {
        // Not used by `HistFileTracker` paths; return a static zero atomic.
        static ZERO: AtomicU64 = AtomicU64::new(0);
        &ZERO
    }
    fwd_mut! {
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
        fn take_pending_signals(&mut self) -> SignalSet;
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
    }
}
impl FsOps for SharedHistWorld {
    fwd_mut! {
        fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>;
        fn umask(&mut self, mask: Option<u32>) -> u32;
    }
    fwd_ref! {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
    }
}
impl TtyOps for SharedHistWorld {
    fwd_mut! {
        fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError>;
        fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError>;
        fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError>;
        fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError>;
        fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError>;
    }
    fwd_ref! {
        fn isatty(&self, fd: Fd) -> bool;
        fn term_size(&self, fd: Fd) -> Option<(u16, u16)>;
        fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError>;
    }
}
impl osh_sys::NetOps for SharedHistWorld {}
impl HostInfo for SharedHistWorld {
    fwd_ref! {
        fn pid(&self) -> Pid;
    }
}

#[derive(Clone, Debug)]
struct HistModel {
    disk_state: &'static str,
    disk_entries: usize,
    committed_local: usize,
    any_no_append_rewrite: bool,
    disk_unreadable_clobbered: bool,
    disk_after_startup_fail_clobbered: bool,
    skipped_unread_foreign: bool,
    phase: [&'static str; 2],
    append_mode: [bool; 2],
    share_history: [bool; 2],
    startup_read_failed: [bool; 2],
    local_last_id: [usize; 2],
    last_persisted_id: [usize; 2],
    prev_last_persisted_id: [usize; 2],
    imported_file_size: [usize; 2],
    local_cmd_count: [usize; 2],
    unsaved_local: [usize; 2],
    unsynced_local_cmds: [usize; 2],
}

fn disk_name(kind: HistDiskKind) -> &'static str {
    match kind {
        HistDiskKind::Missing => "Missing",
        HistDiskKind::Readable => "Readable",
        HistDiskKind::Unreadable => "Unreadable",
    }
}

impl HistModel {
    fn new(
        disk_state: &'static str,
        disk_entries: usize,
        append_mode: [bool; 2],
        share_history: [bool; 2],
    ) -> Self {
        Self {
            disk_state,
            disk_entries,
            committed_local: 0,
            any_no_append_rewrite: false,
            disk_unreadable_clobbered: false,
            disk_after_startup_fail_clobbered: false,
            skipped_unread_foreign: false,
            phase: ["NotStarted", "NotStarted"],
            append_mode,
            share_history,
            startup_read_failed: [false, false],
            local_last_id: [0, 0],
            last_persisted_id: [0, 0],
            prev_last_persisted_id: [0, 0],
            imported_file_size: [0, 0],
            local_cmd_count: [0, 0],
            unsaved_local: [0, 0],
            unsynced_local_cmds: [0, 0],
        }
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"diskState":"{}","diskEntries":{},"committedLocal":{},"anyNoAppendRewrite":{},"diskUnreadableClobbered":{},"diskAfterStartupFailClobbered":{},"skippedUnreadForeign":{},"phase":["{}","{}"],"appendMode":[{},{}],"shareHistory":[{},{}],"startupReadFailed":[{},{}],"localLastId":[{},{}],"lastPersistedId":[{},{}],"prevLastPersistedId":[{},{}],"importedFileSize":[{},{}],"localCmdCount":[{},{}],"unsavedLocal":[{},{}],"unsyncedLocalCmds":[{},{}]}}"#,
            self.disk_state,
            self.disk_entries,
            self.committed_local,
            self.any_no_append_rewrite,
            self.disk_unreadable_clobbered,
            self.disk_after_startup_fail_clobbered,
            self.skipped_unread_foreign,
            self.phase[0],
            self.phase[1],
            self.append_mode[0],
            self.append_mode[1],
            self.share_history[0],
            self.share_history[1],
            self.startup_read_failed[0],
            self.startup_read_failed[1],
            self.local_last_id[0],
            self.local_last_id[1],
            self.last_persisted_id[0],
            self.last_persisted_id[1],
            self.prev_last_persisted_id[0],
            self.prev_last_persisted_id[1],
            self.imported_file_size[0],
            self.imported_file_size[1],
            self.local_cmd_count[0],
            self.local_cmd_count[1],
            self.unsaved_local[0],
            self.unsaved_local[1],
            self.unsynced_local_cmds[0],
            self.unsynced_local_cmds[1],
        )
    }

    fn step_json(&self, action: &str, s: usize) -> String {
        format!(
            r#"{{"action":"{action}","params":[{}],"state":{}}}"#,
            s + 1,
            self.state_json()
        )
    }

    fn apply_local_command(&mut self, s: usize) -> String {
        self.local_cmd_count[s] += 1;
        self.local_last_id[s] += 1;
        self.unsaved_local[s] += 1;
        self.step_json("LocalCommand", s)
    }

    fn apply_event(
        &mut self,
        s: usize,
        ev: HistTraceEvent,
        imported_entries: usize,
        disk_entries_now: usize,
    ) -> String {
        let action = match ev {
            HistTraceEvent::Startup {
                disk,
                disk_entries,
                last_persisted_id,
                startup_read_failed,
                ..
            } => {
                self.phase[s] = "Active";
                self.disk_state = disk_name(disk);
                self.startup_read_failed[s] = startup_read_failed;
                if matches!(disk, HistDiskKind::Readable) {
                    self.disk_entries = disk_entries;
                    self.local_last_id[s] = last_persisted_id as usize;
                    self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                    self.last_persisted_id[s] = last_persisted_id as usize;
                    self.imported_file_size[s] = imported_entries;
                }
                "Startup"
            }
            HistTraceEvent::PrePromptSync {
                imported_delta,
                last_persisted_id,
                unsynced_local_len,
                ..
            } => {
                self.disk_entries = disk_entries_now;
                self.imported_file_size[s] = imported_entries;
                self.local_last_id[s] += imported_delta;
                self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                self.last_persisted_id[s] = last_persisted_id as usize;
                self.unsynced_local_cmds[s] = unsynced_local_len;
                "PrePromptSync"
            }
            HistTraceEvent::PostCommandAppend {
                sync_ok,
                write_ok,
                appended_count,
                prev_imported_file_size,
                imported_file_size,
                last_persisted_id,
                unsynced_local_len,
            } => {
                if !write_ok {
                    self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                    "PostCommandWriteFailed"
                } else if sync_ok {
                    self.disk_state = "Readable";
                    self.disk_entries = disk_entries_now;
                    self.committed_local += appended_count;
                    self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                    self.local_last_id[s] = last_persisted_id as usize;
                    self.last_persisted_id[s] = last_persisted_id as usize;
                    self.imported_file_size[s] = imported_entries;
                    self.unsaved_local[s] = 0;
                    self.unsynced_local_cmds[s] = unsynced_local_len;
                    "PostCommandAppendSyncOk"
                } else {
                    self.disk_entries = disk_entries_now;
                    self.committed_local += appended_count;
                    self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                    self.last_persisted_id[s] = last_persisted_id as usize;
                    self.unsaved_local[s] = 0;
                    self.imported_file_size[s] = imported_entries;
                    if imported_file_size > prev_imported_file_size {
                        self.skipped_unread_foreign = true;
                    }
                    self.unsynced_local_cmds[s] = unsynced_local_len;
                    "PostCommandAppendFailedSync"
                }
            }
            HistTraceEvent::Exit {
                disk,
                blocked_unreadable,
                blocked_startup_fail,
                wrote_append,
                rewrote,
                appended_count,
                last_persisted_id,
                unsynced_local_len,
                ..
            } => {
                self.phase[s] = "Exited";
                self.prev_last_persisted_id[s] = self.last_persisted_id[s];
                if blocked_unreadable {
                    self.disk_state = "Unreadable";
                    self.disk_unreadable_clobbered = false;
                } else if blocked_startup_fail {
                    self.disk_state = disk_name(disk);
                    self.disk_after_startup_fail_clobbered = false;
                } else if wrote_append {
                    self.disk_state = "Readable";
                    self.disk_entries = disk_entries_now;
                    self.committed_local += appended_count;
                    self.last_persisted_id[s] = last_persisted_id as usize;
                    self.imported_file_size[s] = imported_entries;
                    self.unsaved_local[s] = 0;
                    self.unsynced_local_cmds[s] = unsynced_local_len;
                } else if rewrote {
                    self.disk_state = "Readable";
                    self.disk_entries = disk_entries_now;
                    self.any_no_append_rewrite = true;
                    self.last_persisted_id[s] = last_persisted_id as usize;
                    self.imported_file_size[s] = imported_entries;
                    self.unsaved_local[s] = 0;
                    self.unsynced_local_cmds[s] = unsynced_local_len;
                }
                "ExitSession"
            }
        };
        self.step_json(action, s)
    }
}

#[derive(Clone)]
enum RawStep {
    LocalCmd(usize),
    Hist {
        session: usize,
        ev: HistTraceEvent,
        imported_entries: usize,
        disk_entries: usize,
    },
}

#[test]
fn real_histfile_sync_trace_conforms_to_tla_spec() {
    let mut mock = super::mock_tty(b"");
    mock.add_file("/shared.hist", b"echo seed\n".to_vec());
    let (w1, w2) = SharedHistWorld::new(mock);

    let steps: Arc<Mutex<Vec<RawStep>>> = Arc::new(Mutex::new(Vec::new()));
    let snap = w1.hist_snapshot();
    let record = |session: usize| {
        let steps = Arc::clone(&steps);
        let snap = Arc::clone(&snap);
        Arc::new(move |ev: HistTraceEvent| {
            let imp_bytes = match ev {
                HistTraceEvent::Startup {
                    imported_file_size, ..
                }
                | HistTraceEvent::PrePromptSync {
                    imported_file_size, ..
                }
                | HistTraceEvent::PostCommandAppend {
                    imported_file_size, ..
                }
                | HistTraceEvent::Exit {
                    imported_file_size, ..
                } => imported_file_size,
            };
            let bytes = snap.lock().expect("hist_bytes");
            let imported_entries = entries_at_offset(&bytes, imp_bytes);
            let disk_entries = bytes.iter().filter(|&&b| b == b'\n').count();
            steps.lock().expect("steps").push(RawStep::Hist {
                session,
                ev,
                imported_entries,
                disk_entries,
            });
        })
    };

    let mut s1 = ShellSession::new_fast(w1.clone(), DialectId::Zsh, true);
    let mut s2 = ShellSession::new_fast(w2.clone(), DialectId::Zsh, true);
    let cfg = b"HISTFILE=/shared.hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt share_history\n";
    assert_eq!(s1.eval_source(cfg), ExitStatus::SUCCESS);
    assert_eq!(s2.eval_source(cfg), ExitStatus::SUCCESS);
    s1.set_hist_observer(Some(record(0)));
    s2.set_hist_observer(Some(record(1)));

    // 1. Both sessions start up from the same readable 1-entry `$HISTFILE`.
    s1.hist_on_startup();
    s2.hist_on_startup();

    // 2. Session 2 executes a local command and appends cleanly (`PostCommandAppendSyncOk`).
    s2.state
        .session
        .history
        .push(0, SmallBytes::from("echo s2_cmd"));
    steps.lock().expect("steps").push(RawStep::LocalCmd(1));
    s2.hist_on_post_command();

    // 3. Session 1 executes a local command while pre-append read fails (`PostCommandAppendFailedSync`).
    s1.state
        .session
        .history
        .push(0, SmallBytes::from("echo s1_cmd"));
    steps.lock().expect("steps").push(RawStep::LocalCmd(0));
    w1.arm_read_fault(b"/shared.hist", 0, 1);
    s1.hist_on_post_command();

    // 4. Session 1 pre-prompt sync imports `echo s2_cmd` and skips its own `echo s1_cmd`.
    s1.hist_on_pre_prompt();
    let s1_cmds: Vec<_> = s1
        .state
        .session
        .history
        .entries()
        .iter()
        .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
        .collect();
    assert_eq!(s1_cmds, vec!["echo seed", "echo s1_cmd", "echo s2_cmd"]);

    // 5. Both sessions exit cleanly.
    s1.hist_on_exit();
    s2.hist_on_exit();
    assert_eq!(
        w1.disk_bytes("/shared.hist")
            .iter()
            .filter(|&&b| b == b'\n')
            .count(),
        3
    );

    let recorded = steps.lock().expect("steps").clone();
    let mut model = HistModel::new("Readable", 1, [true, true], [true, true]);
    let mut lines = vec![format!(r#"{{"state":{}}}"#, model.state_json())];
    let mut fail_sync_idx = None;
    for step in recorded {
        let line = match step {
            RawStep::LocalCmd(s) => model.apply_local_command(s),
            RawStep::Hist {
                session,
                ev,
                imported_entries,
                disk_entries,
            } => {
                if matches!(
                    ev,
                    HistTraceEvent::PostCommandAppend {
                        sync_ok: false,
                        write_ok: true,
                        ..
                    }
                ) {
                    fail_sync_idx = Some(lines.len());
                }
                model.apply_event(session, ev, imported_entries, disk_entries)
            }
        };
        lines.push(line);
    }

    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let idx = fail_sync_idx.expect("PostCommandAppendFailedSync recorded");
    let bad_line = lines[idx]
        .replace(r#""importedFileSize":[1,2]"#, r#""importedFileSize":[3,2]"#)
        .replace(
            r#""skippedUnreadForeign":false"#,
            r#""skippedUnreadForeign":true"#,
        );
    assert_ne!(bad_line, lines[idx], "mutant must alter recorded line");
    super::check_spec("HistFileSync", &refs, idx, &[bad_line.as_str()]);

    // Verify full interactive `run_interactive_zle()` leaves an unreadable `$HISTFILE` untouched.
    let mut un = super::mock_tty(b"echo safe_unreadable\rexit 0\r");
    un.add_symlink("/eloop.hist", "/eloop.hist");
    let un_events: Arc<Mutex<Vec<HistTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let un_cb = Arc::clone(&un_events);
    let mut un_sess = ShellSession::new_fast(un, DialectId::Zsh, true);
    un_sess.set_hist_observer(Some(Arc::new(move |ev| {
        un_cb.lock().expect("un_events").push(ev);
    })));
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
    let un_recorded = un_events.lock().expect("un_events").clone();
    assert!(un_recorded.iter().any(|ev| matches!(
        ev,
        HistTraceEvent::Exit {
            blocked_unreadable: true,
            ..
        }
    )));
}
