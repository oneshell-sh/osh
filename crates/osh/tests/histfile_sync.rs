#![forbid(unsafe_code)]

//! Integration tests for `$HISTFILE` startup loading, exit persistence,
//! `INC_APPEND_HISTORY`, `SHARE_HISTORY` live cross-session sync, `EXTENDED_HISTORY`,
//! `HIST_SAVE_NO_DUPS`, `$SAVEHIST` trimming, and multiline round-trips.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, Signal};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    OsWorld, PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec,
    SysError, TtyOps, WaitOpts, WaitStatus,
};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn mock_tty_world(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_stdin(stdin);
    world
}

fn history_commands<W: OsWorld>(sess: &ShellSession<W>) -> Vec<String> {
    sess.state
        .session
        .history
        .entries()
        .iter()
        .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
        .collect()
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("osh-histfile-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_pty_script(body: &str, args: &[&str]) -> (bool, String, String) {
    let preamble = r#"
import fcntl, os, pty, select, struct, sys, termios, time

def spawn_osh_pty(osh_bin, zdotdir, histfile, rows=24, cols=80):
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(zdotdir)
        os.environ["ZDOTDIR"] = zdotdir
        os.environ["HISTFILE"] = histfile
        os.environ["TERM"] = "xterm-256color"
        os.environ["OSH_TERM_INTEGRATION"] = "0"
        os.environ.pop("ALACRITTY_SOCKET", None)
        os.execv(osh_bin, [osh_bin, "zsh"])
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    return pid, master

def read_until(master, buf, needle, timeout=5.0, start_pos=0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.15, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(
        f"timeout waiting for {needle!r} from {start_pos}; tail={bytes(buf[-2000:])!r}"
    )

def wait_and_drain(pid, master, buf, timeout=5.0):
    deadline = time.monotonic() + timeout
    status = None
    while time.monotonic() < deadline:
        if status is None:
            wpid, st = os.waitpid(pid, os.WNOHANG)
            if wpid == pid:
                status = st
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 8192)
                if chunk:
                    buf.extend(chunk)
                elif status is not None:
                    break
            except OSError:
                if status is not None:
                    break
        elif status is not None:
            break
    if status is None:
        try:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        except OSError:
            pass
        raise AssertionError(f"timeout waiting for osh exit; tail={bytes(buf[-2000:])!r}")
    return os.waitstatus_to_exitcode(status)
"#;
    let script = format!("{preamble}\n{body}");
    let mut cmd = Command::new("python3");
    cmd.args(["-c", &script, OSH_BIN]);
    cmd.args(args);
    let output = cmd.output().expect("execute python3 PTY harness");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn write_zshrc(zdotdir: &Path, body: &str) {
    fs::write(zdotdir.join(".zshrc"), body).expect("write .zshrc");
}

#[test]
fn startup_loads_plain_and_extended_histfile_and_honors_histsize() {
    // 1. Plain format + HISTSIZE trimming on MockWorld (never touches host FS).
    let mut world = mock_tty_world(b"\x04");
    world.add_file(
        "/home/u/.zsh_history",
        b"echo one\necho two\necho three\necho four\n".to_vec(),
    );
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(b"HISTFILE=/home/u/.zsh_history\nHISTSIZE=3\nSAVEHIST=0\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);
    assert_eq!(
        history_commands(&sess),
        vec!["echo two", "echo three", "echo four"]
    );
    // SAVEHIST=0 must leave `$HISTFILE` unmodified on exit.
    assert_eq!(
        sess.world.virtual_file("/home/u/.zsh_history"),
        Some(b"echo one\necho two\necho three\necho four\n".as_slice())
    );

    // 2. EXTENDED_HISTORY format preserves timestamps and parses commands cleanly.
    let mut ext_world = mock_tty_world(b"\x04");
    ext_world.add_file(
        "/home/u/.ext_history",
        b": 1700000100:0;git status\n: 1700000200:5;cargo test\n".to_vec(),
    );
    let mut ext_sess = ShellSession::new_fast(ext_world, DialectId::Zsh, true);
    assert_eq!(
        ext_sess.eval_source(b"HISTFILE=/home/u/.ext_history\nHISTSIZE=10\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(ext_sess.run_interactive_zle(), ExitStatus::SUCCESS);
    let entries = ext_sess.state.session.history.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].timestamp, 1_700_000_100);
    assert_eq!(entries[0].command.as_bytes(), b"git status");
    assert_eq!(entries[1].timestamp, 1_700_000_200);
    assert_eq!(entries[1].command.as_bytes(), b"cargo test");
}

#[test]
fn exit_persistence_honors_savehist_and_hist_save_no_dups() {
    // 1. SAVEHIST cap + HIST_SAVE_NO_DUPS (omits older duplicates, keeps newest).
    let mut world = mock_tty_world(b"echo dup\recho mid\recho dup\recho tail\r\x04");
    world.add_file("/hist", b"echo old\necho mid\n".to_vec());
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(b"HISTFILE=/hist\nHISTSIZE=50\nSAVEHIST=3\nsetopt hist_save_no_dups\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);
    // Merged chronological list: [old, mid, dup, mid, dup, tail]
    // After HIST_SAVE_NO_DUPS (keep latest): [old, mid, dup, tail]
    // After SAVEHIST=3: [mid, dup, tail]
    assert_eq!(
        sess.world.virtual_file("/hist"),
        Some(b"echo mid\necho dup\necho tail\n".as_slice())
    );

    // 2. NO_APPEND_HISTORY overwrites existing file with session entries only.
    let mut over_world = mock_tty_world(b"echo fresh1\recho fresh2\rexit 0\r");
    over_world.add_file("/over", b"echo stale\n".to_vec());
    let mut over_sess = ShellSession::new_fast(over_world, DialectId::Zsh, true);
    assert_eq!(
        over_sess
            .eval_source(b"HISTFILE=/over\nHISTSIZE=50\nSAVEHIST=2\nsetopt no_append_history\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(over_sess.run_interactive_zle(), ExitStatus::SUCCESS);
    // Session history: [stale, fresh1, fresh2, exit 0], capped to SAVEHIST=2.
    assert_eq!(
        over_sess.world.virtual_file("/over"),
        Some(b"echo fresh2\nexit 0\n".as_slice())
    );

    // 3. Unset SAVEHIST or empty HISTFILE never creates a file.
    let mut unset_world = mock_tty_world(b"echo nope\r\x04");
    unset_world.add_dir("/tmp");
    let mut unset_sess = ShellSession::new_fast(unset_world, DialectId::Zsh, true);
    assert_eq!(
        unset_sess.eval_source(b"HISTFILE=/tmp/should_not_exist\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(unset_sess.run_interactive_zle(), ExitStatus::SUCCESS);
    assert_eq!(unset_sess.world.virtual_file("/tmp/should_not_exist"), None);
}

#[test]
fn inc_append_history_persists_immediately_after_command() {
    let mut world = mock_tty_world(b"echo first_cmd\rread_hist\r\x04");
    world.add_dir("/work");
    world.set_realtime(1_710_000_042, 0);
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(
            br#"
HISTFILE=/work/hist
HISTSIZE=50
SAVEHIST=50
setopt inc_append_history extended_history
read_hist() {
    local line
    while IFS= read -r line; do
        print -r -- "DISK:$line"
    done < "$HISTFILE"
}
"#
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

    let stdout = String::from_utf8_lossy(sess.world.stdout_bytes());
    assert!(
        stdout.contains("DISK:: 1710000042:0;echo first_cmd\n"),
        "expected immediate append before exit; stdout={stdout:?}"
    );
    assert_eq!(
        sess.world.virtual_file("/work/hist"),
        Some(b": 1710000042:0;echo first_cmd\n: 1710000042:0;read_hist\n".as_slice())
    );
}

#[test]
fn multiline_command_round_trips_with_backslash_continuation() {
    // Session 1: execute a multiline `if` command and persist with EXTENDED_HISTORY.
    let mut w1 = mock_tty_world(b"if true; then\recho multi_ok\rfi\r\x04");
    w1.add_dir("/m");
    w1.set_realtime(1_720_000_007, 0);
    let mut s1 = ShellSession::new_fast(w1, DialectId::Zsh, true);
    assert_eq!(
        s1.eval_source(b"HISTFILE=/m/hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt extended_history\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(s1.run_interactive_zle(), ExitStatus::SUCCESS);
    let stdout1 = String::from_utf8_lossy(s1.world.stdout_bytes());
    assert!(stdout1.contains("multi_ok\n"), "stdout1={stdout1:?}");

    let raw_saved = s1
        .world
        .virtual_file("/m/hist")
        .expect("saved multiline histfile")
        .to_vec();
    assert_eq!(
        String::from_utf8_lossy(&raw_saved),
        ": 1720000007:0;if true; then\\\necho multi_ok\\\nfi\n"
    );

    // Session 2: reload saved `$HISTFILE` and verify exact multiline command restoration.
    let mut w2 = mock_tty_world(b"\x04");
    w2.add_file("/m/hist", raw_saved);
    let mut s2 = ShellSession::new_fast(w2, DialectId::Zsh, true);
    assert_eq!(
        s2.eval_source(b"HISTFILE=/m/hist\nHISTSIZE=50\nSAVEHIST=0\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(s2.run_interactive_zle(), ExitStatus::SUCCESS);
    let entries = s2.state.session.history.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].timestamp, 1_720_000_007);
    assert_eq!(
        entries[0].command.as_bytes(),
        b"if true; then\necho multi_ok\nfi"
    );
}

#[test]
fn pty_share_history_live_cross_session_sync_and_atomic_rewrite() {
    let root = make_temp_dir("share");
    let histfile = root.join("shared.hist");
    fs::write(&histfile, ": 1700000001:0;echo seed_entry\n").expect("seed histfile");
    write_zshrc(
        &root,
        "PROMPT='OSH> '\nHISTSIZE=100\nSAVEHIST=100\nsetopt share_history extended_history\n",
    );

    let body = r#"
osh_bin, zdotdir, histfile = sys.argv[1], sys.argv[2], sys.argv[3]
pid_a, m_a = spawn_osh_pty(osh_bin, zdotdir, histfile)
pid_b, m_b = spawn_osh_pty(osh_bin, zdotdir, histfile)
buf_a, buf_b = bytearray(), bytearray()
try:
    pos_a = read_until(m_a, buf_a, b"OSH> ")
    pos_b = read_until(m_b, buf_b, b"OSH> ")

    # Pane A executes a command -> wait for output AND next prompt (proves post-command ran).
    os.write(m_a, b"echo from_pane_a\r")
    pos_a = read_until(m_a, buf_a, b"\r\nfrom_pane_a\r\n", start_pos=pos_a)
    pos_a = read_until(m_a, buf_a, b"OSH> ", start_pos=pos_a)

    # Verify Pane A appended immediately while still running.
    with open(histfile, "rb") as f:
        mid_disk = f.read()
    assert b"echo from_pane_a\n" in mid_disk, f"pane A did not append immediately: {mid_disk!r}"

    # Pane B cycles prompt (empty Enter) -> pre-prompt SHARE_HISTORY imports Pane A's entry!
    os.write(m_b, b"\r")
    pos_b = read_until(m_b, buf_b, b"\r\n", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)
    os.write(m_b, b"fc -l -n 1; print -r -- MARK_B1\r")
    pos_b = read_until(m_b, buf_b, b"\r\nMARK_B1\r\n", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)

    # Pane B now runs its own command -> Pane A imports it before next prompt.
    os.write(m_b, b"echo from_pane_b\r")
    pos_b = read_until(m_b, buf_b, b"\r\nfrom_pane_b\r\n", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)

    os.write(m_a, b"\r")
    pos_a = read_until(m_a, buf_a, b"\r\n", start_pos=pos_a)
    pos_a = read_until(m_a, buf_a, b"OSH> ", start_pos=pos_a)
    os.write(m_a, b"fc -l -n 1; print -r -- MARK_A1\r")
    pos_a = read_until(m_a, buf_a, b"\r\nMARK_A1\r\n", start_pos=pos_a)
    pos_a = read_until(m_a, buf_a, b"OSH> ", start_pos=pos_a)

    # Pane A shrinks SAVEHIST=3 with HIST_SAVE_NO_DUPS and exits -> atomic temp-file rename (new inode).
    os.write(m_a, b"SAVEHIST=3; setopt hist_save_no_dups; exit 0\r")
    rc_a = wait_and_drain(pid_a, m_a, buf_a)
    assert rc_a == 0, f"pane A exited {rc_a}"
    with open(histfile, "rb") as f:
        after_a = f.read().splitlines()
    assert len(after_a) == 3, f"expected SAVEHIST=3 atomic rewrite after pane A exit, got {after_a!r}"

    # Pane B reloads across inode change without duplicating tail entries, then exits cleanly.
    os.write(m_b, b"\r")
    pos_b = read_until(m_b, buf_b, b"\r\n", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)
    os.write(m_b, b"print -r -- \"HIST_LEN:$(fc -l -n 1 | grep -cx 'echo from_pane_b')\"\r")
    pos_b = read_until(m_b, buf_b, b"\r\nHIST_LEN:", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)
    os.write(m_b, b"SAVEHIST=0; exit 0\r")
    rc_b = wait_and_drain(pid_b, m_b, buf_b)
    assert rc_b == 0, f"pane B exited {rc_b}"
finally:
    os.close(m_a)
    os.close(m_b)

sys.stdout.buffer.write(b"===A===\n" + bytes(buf_a) + b"\n===B===\n" + bytes(buf_b))
"#;

    let (ok, transcript, stderr) =
        run_pty_script(body, &[root.to_str().unwrap(), histfile.to_str().unwrap()]);

    let final_hist = fs::read_to_string(&histfile).unwrap_or_default();
    let leftovers: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".osh.tmp."))
        .collect();
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY SHARE_HISTORY sync failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    assert!(
        leftovers.is_empty(),
        "atomic rename leaked temp files: {leftovers:?}"
    );

    let (pane_a_out, pane_b_out) = transcript
        .split_once("===B===")
        .expect("split pane A and pane B transcripts");
    assert!(
        pane_b_out.contains("echo seed_entry") && pane_b_out.contains("echo from_pane_a"),
        "pane B did not import pane A's command via SHARE_HISTORY: {pane_b_out:?}"
    );
    assert!(
        pane_a_out.contains("echo from_pane_b"),
        "pane A did not import pane B's command via SHARE_HISTORY: {pane_a_out:?}"
    );
    assert!(
        pane_b_out.contains("HIST_LEN:1"),
        "pane B duplicated entry after inode replacement reload: {pane_b_out:?}"
    );
    // Pane A trimmed to 3 lines on exit, then Pane B appended its check command onto the new inode.
    let saved_lines: Vec<&str> = final_hist.lines().collect();
    assert_eq!(
        saved_lines.len(),
        4,
        "expected 3 rewritten lines + 1 post-rename append; final_hist={final_hist:?}"
    );
    assert!(
        saved_lines.iter().all(|l| l.starts_with(": ")),
        "expected EXTENDED_HISTORY timestamps in {saved_lines:?}"
    );
}

#[test]
fn pty_concurrent_share_history_append_and_exit_rewrite_preserves_all_entries() {
    let root = make_temp_dir("concurrent");
    let histfile = root.join("concurrent.hist");
    fs::write(&histfile, ": 1700000001:0;echo seed_concurrent\n").expect("seed histfile");
    write_zshrc(
        &root,
        "PROMPT='OSH> '\nHISTSIZE=200\nSAVEHIST=200\nsetopt share_history extended_history\n",
    );

    let body = r#"
osh_bin, zdotdir, histfile = sys.argv[1], sys.argv[2], sys.argv[3]
pid_a, m_a = spawn_osh_pty(osh_bin, zdotdir, histfile)
pid_b, m_b = spawn_osh_pty(osh_bin, zdotdir, histfile)
pid_c, m_c = spawn_osh_pty(osh_bin, zdotdir, histfile)
buf_a, buf_b, buf_c = bytearray(), bytearray(), bytearray()
try:
    pos_a = read_until(m_a, buf_a, b"OSH> ")
    pos_b = read_until(m_b, buf_b, b"OSH> ")
    pos_c = read_until(m_c, buf_c, b"OSH> ")

    # Fire interleaved commands simultaneously across A, B, and C without serializing prompts.
    for i in range(4):
        os.write(m_a, f"echo conc_a_{i}\r".encode())
        os.write(m_b, f"echo conc_b_{i}\r".encode())
        os.write(m_c, f"echo conc_c_{i}\r".encode())
        pos_a = read_until(m_a, buf_a, f"\r\nconc_a_{i}\r\n".encode(), start_pos=pos_a)
        pos_b = read_until(m_b, buf_b, f"\r\nconc_b_{i}\r\n".encode(), start_pos=pos_b)
        pos_c = read_until(m_c, buf_c, f"\r\nconc_c_{i}\r\n".encode(), start_pos=pos_c)
        pos_a = read_until(m_a, buf_a, b"OSH> ", start_pos=pos_a)
        pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)
        pos_c = read_until(m_c, buf_c, b"OSH> ", start_pos=pos_c)

    # Trigger concurrent exit-rewrite in A (with HIST_SAVE_NO_DUPS) while B appends and exits.
    os.write(m_a, b"setopt hist_save_no_dups; exit 0\r")
    os.write(m_b, b"echo conc_b_final\r")
    pos_b = read_until(m_b, buf_b, b"\r\nconc_b_final\r\n", start_pos=pos_b)
    pos_b = read_until(m_b, buf_b, b"OSH> ", start_pos=pos_b)
    os.write(m_b, b"exit 0\r")

    assert wait_and_drain(pid_a, m_a, buf_a) == 0
    assert wait_and_drain(pid_b, m_b, buf_b) == 0

    # Surviving session C cycles prompt and dumps its in-memory history.
    os.write(m_c, b"\r")
    pos_c = read_until(m_c, buf_c, b"\r\n", start_pos=pos_c)
    pos_c = read_until(m_c, buf_c, b"OSH> ", start_pos=pos_c)
    os.write(m_c, b"fc -l -n 1; print -r -- END_DUMP_C\r")
    pos_c = read_until(m_c, buf_c, b"\r\nEND_DUMP_C\r\n", start_pos=pos_c)
    pos_c = read_until(m_c, buf_c, b"OSH> ", start_pos=pos_c)
    os.write(m_c, b"exit 0\r")
    assert wait_and_drain(pid_c, m_c, buf_c) == 0
finally:
    os.close(m_a)
    os.close(m_b)
    os.close(m_c)

sys.stdout.buffer.write(bytes(buf_c))
"#;

    let (ok, pane_c_out, stderr) =
        run_pty_script(body, &[root.to_str().unwrap(), histfile.to_str().unwrap()]);
    let final_hist = fs::read_to_string(&histfile).unwrap_or_default();
    let leftovers: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".osh.tmp."))
        .collect();
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "concurrent SHARE_HISTORY PTY test failed\nstderr={stderr}\nout={pane_c_out:?}"
    );
    assert!(
        leftovers.is_empty(),
        "leaked temp files after concurrent rewrite: {leftovers:?}"
    );
    for prefix in ["conc_a_", "conc_b_", "conc_c_"] {
        for i in 0..4 {
            let needle = format!("echo {prefix}{i}");
            assert!(
                final_hist.contains(&needle),
                "disk $HISTFILE lost {needle:?}: {final_hist:?}"
            );
            assert!(
                pane_c_out.contains(&needle),
                "session C skipped foreign entry {needle:?}: {pane_c_out:?}"
            );
        }
    }
    assert!(
        final_hist.contains("echo conc_b_final"),
        "disk $HISTFILE lost concurrent append during exit rewrite: {final_hist:?}"
    );
    assert!(
        pane_c_out.contains("echo conc_b_final"),
        "session C missed conc_b_final after concurrent exit rewrite: {pane_c_out:?}"
    );
}

#[test]
fn unreadable_histfile_is_never_truncated_or_overwritten_on_exit() {
    // 1. MockWorld: unreadable symlink loop (`ELOOP`, not `ENOENT`) must never be clobbered
    //    under either `APPEND_HISTORY` or `NO_APPEND_HISTORY`.
    for opts in [
        b"HISTFILE=/loop_hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt hist_save_no_dups\n".as_slice(),
        b"HISTFILE=/loop_hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt no_append_history\n".as_slice(),
    ] {
        let mut mock_world = mock_tty_world(b"echo should_not_clobber\rexit 0\r");
        mock_world.add_symlink("/loop_hist", "/loop_hist");
        let mut sess = ShellSession::new_fast(mock_world, DialectId::Zsh, true);
        assert_eq!(sess.eval_source(opts), ExitStatus::SUCCESS);
        assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);
        let loop_path = NulFreeBytes::new("/loop_hist").expect("valid path");
        let meta = sess.world.lstat(&loop_path).expect("lstat loop_hist");
        assert!(
            meta.is_symlink,
            "unreadable $HISTFILE symlink loop was overwritten!"
        );
    }

    // 2. Real Unix filesystem: `chmod 000` $HISTFILE in a writable directory must stay
    //    completely untouched on exit under BOTH `APPEND_HISTORY` and `NO_APPEND_HISTORY`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let world_uid = osh_sys::UnixWorld::new().euid();
        if world_uid != 0 {
            let body = r#"
osh_bin, zdotdir, histfile = sys.argv[1], sys.argv[2], sys.argv[3]
pid, master = spawn_osh_pty(osh_bin, zdotdir, histfile)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    os.write(master, b"echo intruder_cmd\r")
    pos = read_until(master, buf, b"\r\nintruder_cmd\r\n", start_pos=pos)
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)
    os.write(master, b"exit 0\r")
    assert wait_and_drain(pid, master, buf) == 0
finally:
    os.close(master)
"#;
            for (tag, rc) in [
                (
                    "unreadable-append",
                    "PROMPT='OSH> '\nHISTSIZE=50\nSAVEHIST=50\nsetopt hist_save_no_dups extended_history\n",
                ),
                (
                    "unreadable-noappend",
                    "PROMPT='OSH> '\nHISTSIZE=50\nSAVEHIST=50\nsetopt no_append_history extended_history\n",
                ),
            ] {
                let root = make_temp_dir(tag);
                let histfile = root.join("protected.hist");
                let sentinel = ": 1700000001:0;echo precious_sentinel\n";
                fs::write(&histfile, sentinel).expect("write sentinel");
                fs::set_permissions(&histfile, fs::Permissions::from_mode(0o000))
                    .expect("chmod 000 histfile");
                write_zshrc(&root, rc);

                let (ok, out, stderr) =
                    run_pty_script(body, &[root.to_str().unwrap(), histfile.to_str().unwrap()]);
                fs::set_permissions(&histfile, fs::Permissions::from_mode(0o600))
                    .expect("restore histfile perms");
                let after = fs::read_to_string(&histfile).expect("read histfile after exit");
                let _ = fs::remove_dir_all(&root);

                assert!(ok, "{tag} PTY test failed\nstderr={stderr}\nout={out:?}");
                assert_eq!(
                    after, sentinel,
                    "{tag}: unreadable $HISTFILE was overwritten or truncated on exit!"
                );
            }
        }
    }
}

struct FaultHistWorld {
    inner: MockWorld,
    target: &'static [u8],
    read_fault: (usize, usize),  // (skip, fail)
    write_fault: (usize, usize), // (skip, fail)
}

fn check_fault(pair: &mut (usize, usize)) -> Result<(), SysError> {
    if pair.0 > 0 {
        pair.0 -= 1;
    } else if pair.1 > 0 {
        pair.1 -= 1;
        return Err(SysError::permission_denied("open"));
    }
    Ok(())
}

macro_rules! delegate_os_world {
    ($(fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&mut self $(, $arg: $ty)*) -> $ret { self.inner.$name($($arg),*) })*
    };
    ($(fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&self $(, $arg: $ty)*) -> $ret { self.inner.$name($($arg),*) })*
    };
}

impl FdIo for FaultHistWorld {
    fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
        if p.as_bytes() == self.target {
            if f.read && !f.write {
                check_fault(&mut self.read_fault)?;
            } else if f.write {
                check_fault(&mut self.write_fault)?;
            }
        }
        self.inner.open_fd(p, f, m)
    }
    delegate_os_world! {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    delegate_os_world! {
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;
    }
}
impl ProcessOps for FaultHistWorld {
    delegate_os_world! { fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>; fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>; fn exit_subshell(&mut self, status: ExitStatus) -> !; fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>; fn spawn_multio_tee(&mut self, i: Fd, o: &[Fd]) -> Result<Pid, SysError>; fn spawn_multio_cat(&mut self, i: &[Fd], o: Fd) -> Result<Pid, SysError>; }
}
impl SignalOps for FaultHistWorld {
    delegate_os_world! { fn send_signal(&mut self, t: KillTarget, s: Signal) -> Result<(), SysError>; fn set_signal_disposition(&mut self, s: Signal, d: SigDisp) -> Result<(), SysError>; fn take_pending_signals(&mut self) -> SignalSet; fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet; }
    delegate_os_world! { fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64; }
}
impl FsOps for FaultHistWorld {
    delegate_os_world! { fn chdir(&mut self, p: &NulFreeBytes) -> Result<(), SysError>; fn umask(&mut self, mask: Option<u32>) -> u32; }
    delegate_os_world! { fn getcwd(&self) -> Result<NulFreeBytes, SysError>; fn stat(&self, p: &NulFreeBytes) -> Result<FileMeta, SysError>; fn lstat(&self, p: &NulFreeBytes) -> Result<FileMeta, SysError>; fn read_dir(&self, p: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>; }
}
impl TtyOps for FaultHistWorld {
    delegate_os_world! { fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError>; fn raw_mode_restore(&mut self, fd: Fd, s: &SavedTermios) -> Result<(), SysError>; fn poll_readable(&mut self, fds: &[Fd], t: i32) -> Result<Vec<PollReady>, SysError>; }
    delegate_os_world! { fn isatty(&self, fd: Fd) -> bool; fn term_size(&self, fd: Fd) -> Option<(u16, u16)>; }
}
impl osh_sys::NetOps for FaultHistWorld {}
impl HostInfo for FaultHistWorld {
    delegate_os_world! { fn pid(&self) -> Pid; }
}

#[test]
fn share_history_failed_sync_preserves_cursor_and_failed_write_never_reemits_foreign() {
    // 1. Failed pre-append sync read must NOT advance `imported_file_size` past unread foreign entries.
    let cmd1 = "print -r -- 'echo foreign_unread' >> \"$HISTFILE\"";
    let mut inner = mock_tty_world(format!("{cmd1}\r\r\x04").as_bytes());
    inner.add_file("/shared.hist", b"echo init\n".to_vec());
    let world = FaultHistWorld {
        inner,
        target: b"/shared.hist",
        read_fault: (1, 1), // allow startup read; fail post-command sync read once
        write_fault: (0, 0),
    };
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(
            b"HISTFILE=/shared.hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt share_history\n"
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);
    let cmds = history_commands(&sess);
    assert!(
        cmds.iter().any(|c| c == "echo foreign_unread"),
        "failed sync advanced cursor past unread foreign entry; cmds={cmds:?}"
    );
    assert_eq!(cmds.iter().filter(|c| c.as_str() == cmd1).count(), 1);

    // 2. Foreign entries imported before a failed local append must NOT be re-emitted on exit.
    let cmd2 = "print -r -- 'echo foreign_once' >> \"$HISTFILE\"";
    let mut inner2 = mock_tty_world(format!("{cmd2}\r\x04").as_bytes());
    inner2.add_file("/shared2.hist", b"echo seed2\n".to_vec());
    let world2 = FaultHistWorld {
        inner: inner2,
        target: b"/shared2.hist",
        read_fault: (0, 0),
        write_fault: (1, 1), // allow redirect write; fail post-command history append once
    };
    let mut sess2 = ShellSession::new_fast(world2, DialectId::Zsh, true);
    assert_eq!(
        sess2.eval_source(
            b"HISTFILE=/shared2.hist\nHISTSIZE=50\nSAVEHIST=50\nsetopt share_history\n"
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(sess2.run_interactive_zle(), ExitStatus::SUCCESS);
    let disk = String::from_utf8_lossy(
        sess2
            .world
            .inner
            .virtual_file("/shared2.hist")
            .expect("saved shared2.hist"),
    );
    assert_eq!(
        disk.lines().filter(|&l| l == "echo foreign_once").count(),
        1,
        "imported foreign entry was re-emitted after failed local write: {disk:?}"
    );
    assert!(
        disk.contains(cmd2),
        "unsaved local entry lost after retry on exit: {disk:?}"
    );
}
