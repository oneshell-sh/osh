#![forbid(unsafe_code)]

//! Generative runtime property tests covering historical `fix(...)` commits in `osh`:
//! multiline completeness & async `exec < <(cmd)`, three-way Forge OSR JIT differential
//! testing, upstream VM/subshell/TRAPEXIT/`rand48`/`wait`, `printf` & command-substitution
//! pipe/FD safety, randomized 2-session `HistFileTracker` state-machine invariants, and
//! login RC lifecycle parity vs `/usr/bin/zsh`.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, Signal};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, WaitOpts, WaitStatus,
};
use proptest::prelude::*;

const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn prop_cfg(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn run_shell_args(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bin} {args:?}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn sq(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn build_batch_script(snippets: &[String]) -> String {
    let mut script = String::new();
    for (idx, body) in snippets.iter().enumerate() {
        script.push_str(&format!("print -r -- '@@CASE:{idx}@@'\n() {{\n{body}"));
        if !body.ends_with('\n') {
            script.push('\n');
        }
        script.push_str("}\nprint -r -- \"@@RC:$?@@\"\n");
    }
    script
}

fn assert_zsh_batch_parity(tag: &str, snippets: &[String]) -> Result<(), TestCaseError> {
    let script = build_batch_script(snippets);
    let (z_out, z_err, z_rc) = run_shell_args(ZSH_BIN, &["-fc", &script]);
    let (o_out, o_err, o_rc) = run_shell_args(OSH_BIN, &["zsh", "-fc", &script]);
    prop_assert_eq!(
        (o_rc, o_out.as_slice()),
        (z_rc, z_out.as_slice()),
        "[{}] mismatch\nscript:\n{}\nzsh({}): out={:?} err={:?}\nosh({}): out={:?} err={:?}",
        tag,
        script,
        z_rc,
        String::from_utf8_lossy(&z_out),
        String::from_utf8_lossy(&z_err),
        o_rc,
        String::from_utf8_lossy(&o_out),
        String::from_utf8_lossy(&o_err),
    );
    Ok(())
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-rprop-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn mock_tty_world(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_stdin(stdin);
    world
}

// ---------------------------------------------------------------------------
// 12. Commits b2f1bbd & d53a308: multiline completeness & exec < <(cmd)
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(prop_cfg(24))]

    #[test]
    fn prop_12_multiline_completeness_and_exec_proc_subst(
        lines in prop::collection::vec("[a-zA-Z0-9_-]{1,12}", 1..=20),
        cond_val in any::<bool>(),
        tag in "[a-z]{2,8}",
    ) {
        // Part A: multiline interactive ZLE completeness on MockWorld (`if`/`for`/quoted).
        let branch = if cond_val { "true" } else { "false" };
        let ml_input = format!(
            "if {branch}; then\rprint -r -- \"yes_{tag}\"\relse\rprint -r -- \"no_{tag}\"\rfi\r\x04"
        );
        let mut sess = ShellSession::new_fast(mock_tty_world(ml_input.as_bytes()), DialectId::Zsh, true);
        prop_assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);
        let expected_line = if cond_val { format!("yes_{tag}\n") } else { format!("no_{tag}\n") };
        let out_str = String::from_utf8_lossy(sess.world.stdout_bytes());
        prop_assert!(out_str.contains(&expected_line), "missing {expected_line:?} in {out_str:?}");

        // Part B: async `exec < <(printf ...)` with generated multi-line payload vs /usr/bin/zsh.
        let qargs: Vec<String> = lines.iter().map(|l| sq(l)).collect();
        let script = format!(
            "exec < <(printf '%s\\n' {})\nlocal -a got=(); local line\nwhile IFS= read -r line; do got+=(\"$line\"); done\nprint -r -- \"${{#got}}|${{(j:,:)got}}\"\n",
            qargs.join(" ")
        );
        let start = Instant::now();
        let (z_out, z_err, z_rc) = run_shell_args(ZSH_BIN, &["-fc", &script]);
        let (o_out, o_err, o_rc) = run_shell_args(OSH_BIN, &["zsh", "-fc", &script]);
        prop_assert!(start.elapsed() < Duration::from_secs(5), "exec proc-subst hung");
        prop_assert_eq!(
            (o_rc, o_out.as_slice()),
            (z_rc, z_out.as_slice()),
            "d53a308 mismatch\nzsh({}): {:?} {:?}\nosh({}): {:?} {:?}",
            z_rc,
            String::from_utf8_lossy(&z_out),
            String::from_utf8_lossy(&z_err),
            o_rc,
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&o_err),
        );
    }
}

// ---------------------------------------------------------------------------
// 13. Commits f51c973, 4b7aec5, 817989c: Three-Way OSR JIT Differential Property
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct OsrLoopSpec {
    start: i64,
    limit: i64,
    step: i64,
    d1: i64,
    d2: i64,
    cont_div: i64,
    brk_at: i64,
    write_at: i64,
    payload: String,
    div_zero_iter: Option<i64>,
}

fn osr_loop_spec() -> impl Strategy<Value = OsrLoopSpec> {
    (
        0i64..=8,
        120i64..=240,
        1i64..=3,
        2i64..=7,
        2i64..=7,
        4i64..=11,
        110i64..=280,
        prop_oneof![Just(-1i64), 0i64..=200],
        "[a-z]{4,14}",
        prop_oneof![Just(None), (85i64..=130).prop_map(Some)],
    )
        .prop_map(|t| OsrLoopSpec {
            start: t.0,
            limit: t.1,
            step: t.2,
            d1: t.3,
            d2: t.4,
            cont_div: t.5,
            brk_at: t.6,
            write_at: t.7,
            payload: t.8,
            div_zero_iter: t.9,
        })
}

fn render_osr_script(spec: &OsrLoopSpec) -> String {
    let full = format!("pre_{}_suf", spec.payload);
    // Track `${(t)sc}` when conditional write is never taken (OSR dirty writeback invariant);
    // when taken, `(( sc = 9 ))` changing scalar->integer is tracked as a KNOWN_GAP test below.
    let sc_type_fmt = if spec.write_at < 0 { "|${(t)sc}" } else { "" };
    let mut s = format!(
        "unset cond_i cond_s\n\
         typeset sc='042'\n\
         typeset raw={}\n\
         typeset a='' b=''\n\
         integer i={} acc=0 hits=0\n\
         while (( i < {} )); do\n\
           (( i += {} ))\n\
           if (( i >= {} )); then break; fi\n\
           if (( i % {} == 0 )); then continue; fi\n\
           a=\"${{raw#pre_}}\"\n\
           b=\"${{a%_suf}}\"\n\
           if (( i % {} == 0 )); then\n\
             (( acc += i + ${{#b}} ))\n\
           elif (( i % {} == 0 )); then\n\
             (( acc += i / {} ))\n\
           else\n\
             (( acc -= 1 ))\n\
           fi\n\
           if (( i == {} )); then\n\
             (( cond_i = i * 3 )); cond_s=\"$b\"; (( sc = 9 )); (( hits += 1 ))\n\
           fi\n\
         done\n\
         print -r -- \"$i|$acc|$hits|${{+cond_i}}:$cond_i|${{+cond_s}}:$cond_s|$sc{sc_type_fmt}|$b\"\n",
        sq(&full),
        spec.start,
        spec.limit,
        spec.step,
        spec.brk_at,
        spec.cont_div,
        spec.d1,
        spec.d2,
        spec.d2,
        spec.write_at,
    );
    if let Some(dz) = spec.div_zero_iter {
        s.push_str(&format!(
            "integer j=0 dsum=0 denom=1\n\
             {{ while (( j < {} )); do (( j += 1 )); (( denom = {} - j )); (( dsum += 1000 / denom )); done }} always {{\n\
               print -r -- \"dz:$j:$denom:$dsum:$TRY_BLOCK_ERROR\"; TRY_BLOCK_ERROR=0\n\
             }}\n",
            dz + 20,
            dz,
        ));
    }
    s
}

proptest! {
    #![proptest_config(prop_cfg(24))]

    #[test]
    fn prop_13_three_way_osr_jit_differential(spec in osr_loop_spec()) {
        let script = render_osr_script(&spec);

        // 1. In-process check: verify Forge OSR actually compiled >= 1 loop and matches Tier-1 VM.
        let mut sess_jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        let st_jit = sess_jit.eval_source(script.as_bytes());
        let compiled = sess_jit.osr_compiled_count();
        let mut sess_vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        sess_vm.set_jit_enabled(false);
        let st_vm = sess_vm.eval_source(script.as_bytes());
        prop_assert_eq!(st_jit, st_vm, "in-process JIT vs VM exit status mismatch");
        prop_assert_eq!(
            sess_jit.world.stdout_bytes(),
            sess_vm.world.stdout_bytes(),
            "in-process JIT vs VM stdout mismatch\nscript:\n{}",
            script
        );
        let est_iters = (spec.limit.min(spec.brk_at) - spec.start) / spec.step;
        if est_iters >= 80 {
            prop_assert!(
                compiled >= 1,
                "expected Forge OSR compilation (est_iters={}, compiled={})\nscript:\n{}",
                est_iters,
                compiled,
                script
            );
        }

        // 2. Subprocess 3-way check: Tier-1 (`osh --no-jit`) == Tier-2 (`osh`) == `/usr/bin/zsh`.
        let (j_out, j_err, j_rc) = run_shell_args(OSH_BIN, &["zsh", "-fc", &script]);
        let (t1_out, t1_err, t1_rc) = run_shell_args(OSH_BIN, &["--no-jit", "zsh", "-fc", &script]);
        prop_assert_eq!(
            (j_rc, j_out.as_slice(), j_err.as_slice()),
            (t1_rc, t1_out.as_slice(), t1_err.as_slice()),
            "Tier-2 Forge OSR vs Tier-1 --no-jit mismatch\nscript:\n{}",
            script
        );
        // Compare stdout & exit code against /usr/bin/zsh (for div-by-zero deopt, stderr wording
        // differs by binary name, so compare stdout & exit status).
        let (z_out, z_err, z_rc) = run_shell_args(ZSH_BIN, &["-fc", &script]);
        prop_assert_eq!(
            (j_rc, j_out.as_slice()),
            (z_rc, z_out.as_slice()),
            "Forge OSR vs /usr/bin/zsh mismatch\nscript:\n{}\n  zsh rc={} out={:?} err={:?}\n  osh rc={} out={:?} err={:?}",
            script,
            z_rc,
            String::from_utf8_lossy(&z_out),
            String::from_utf8_lossy(&z_err),
            j_rc,
            String::from_utf8_lossy(&j_out),
            String::from_utf8_lossy(&j_err),
        );
    }

    // -----------------------------------------------------------------------
    // 14. Commit a7b273d: ZSH_SUBSHELL, TRAPEXIT, rand48(seed), wait exit codes
    // -----------------------------------------------------------------------

    #[test]
    fn prop_14_upstream_vm_subshell_trapexit_rand48_wait(
        cases in prop::collection::vec(
            (
                1usize..=4,               // nested $(...) depth
                0u8..=12,                 // TRAPEXIT exit status
                "[0-9a-f]{12}",           // 12-hex-digit rand48 seed
                0u8..=15,                 // background subshell exit code for wait
            ),
            2..=4,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (depth, trap_rc, seed, bg_rc) in cases {
            let mut nested = String::from("print -r -- \"$ZSH_SUBSHELL\"");
            for _ in 0..depth {
                nested = format!("print -r -- \"$ZSH_SUBSHELL:$({nested})\"");
            }
            let snippet = format!(
                "zmodload zsh/mathfunc\n\
                 local ns=$({nested})\n\
                 local s={seed}\n\
                 local r1=$(printf '%.12f' $(( rand48(s) )))\n\
                 local s1=$s\n\
                 local r2=$(printf '%.12f' $(( rand48(s) )))\n\
                 local s2=$s\n\
                 local te=$( () {{ TRAPEXIT() {{ print -r -- \"te:$?\"; }}; return {trap_rc}; }} )\n\
                 ( exit {bg_rc} ) & local pid=$!; wait $pid; local wrc=$?\n\
                 print -r -- \"$ns|$r1|$s1|$r2|$s2|$te|$wrc\""
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("a7b273d_vm_subshell_trap_rand48_wait", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 15. Commits ac432e2 & 696b314: printf formatting & cmd_subst pipe/FD safety
    // -----------------------------------------------------------------------

    #[test]
    fn prop_15_printf_format_and_cmd_subst_pipe_safety(
        cases in prop::collection::vec(
            (
                0usize..=28,
                any::<bool>(),
                -999i64..=999,
                "[a-zA-Z0-9_-]{0,10}",
                prop::collection::vec("[a-z0-9]{1,5}", 1..=5),
                any::<bool>(),
            ),
            3..=5,
        ),
        large_width in 66_000usize..=72_000,
    ) {
        let mut snippets = Vec::with_capacity(cases.len() + 1);
        for (width, left, num, txt, multi, close_stdin) in cases {
            let align = if left { "-" } else { "" };
            let qmulti: Vec<String> = multi.iter().map(|m| sq(m)).collect();
            let fd_prefix = if close_stdin { "( exec 0<&-; " } else { "( " };
            let snippet = format!(
                "local x=42\n\
                 local pn=$(printf 'abc%n' x)\n\
                 local out={fd_prefix}printf '%{align}{width}s|%{align}{width}d|%06x|%o' {} {num} $(( {num} < 0 ? 0 : {num} )) $(( {num} < 0 ? 0 : {num} )) )\n\
                 local rep=$(printf '[%s]' {})\n\
                 print -r -- \"$x|$pn|$out|$rep\"",
                sq(&txt),
                qmulti.join(" "),
            );
            snippets.push(snippet);
        }
        // Also assert large (>64 KiB pipe buffer) command substitution completes rapidly without deadlock.
        snippets.push(format!(
            "local big=$(printf '%*s' {large_width} x); print -r -- \"${{#big}}\""
        ));
        let start = Instant::now();
        assert_zsh_batch_parity("ac432e2_696b314_printf_cmdsubst", &snippets)?;
        prop_assert!(
            start.elapsed() < Duration::from_secs(5),
            "printf/cmd_subst batch exceeded latency bound: {:?}",
            start.elapsed()
        );
    }
}

// ---------------------------------------------------------------------------
// 16. Commits 5a2262e & 505e77e: HistFileTracker 2-session state-machine property
// ---------------------------------------------------------------------------

struct FaultHistWorld {
    inner: MockWorld,
    target: Vec<u8>,
    read_faults: Vec<bool>,
    write_faults: Vec<bool>,
    read_cursor: usize,
    write_cursor: usize,
}

impl FaultHistWorld {
    fn new(
        inner: MockWorld,
        target: &[u8],
        read_faults: Vec<bool>,
        write_faults: Vec<bool>,
    ) -> Self {
        Self {
            inner,
            target: target.to_vec(),
            read_faults,
            write_faults,
            read_cursor: 0,
            write_cursor: 0,
        }
    }
}

macro_rules! delegate_world {
    ($(fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&mut self $(, $arg: $ty)*) -> $ret { self.inner.$name($($arg),*) })*
    };
    ($(fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&self $(, $arg: $ty)*) -> $ret { self.inner.$name($($arg),*) })*
    };
}

impl FdIo for FaultHistWorld {
    fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
        if p.as_bytes() == self.target.as_slice() {
            if f.read && !f.write {
                let idx = self.read_cursor;
                self.read_cursor += 1;
                if self.read_faults.get(idx).copied().unwrap_or(false) {
                    return Err(SysError::permission_denied("open"));
                }
            } else if f.write {
                let idx = self.write_cursor;
                self.write_cursor += 1;
                if self.write_faults.get(idx).copied().unwrap_or(false) {
                    return Err(SysError::permission_denied("open"));
                }
            }
        }
        self.inner.open_fd(p, f, m)
    }

    delegate_world! {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    delegate_world! {
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;
    }
}

impl ProcessOps for FaultHistWorld {
    delegate_world! { fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>; fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>; fn exit_subshell(&mut self, status: ExitStatus) -> !; fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>; fn spawn_multio_tee(&mut self, i: Fd, o: &[Fd]) -> Result<Pid, SysError>; fn spawn_multio_cat(&mut self, i: &[Fd], o: Fd) -> Result<Pid, SysError>; }
}
impl SignalOps for FaultHistWorld {
    delegate_world! { fn send_signal(&mut self, t: KillTarget, s: Signal) -> Result<(), SysError>; fn set_signal_disposition(&mut self, s: Signal, d: SigDisp) -> Result<(), SysError>; fn take_pending_signals(&mut self) -> SignalSet; fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet; }
    delegate_world! { fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64; }
}
impl FsOps for FaultHistWorld {
    delegate_world! { fn chdir(&mut self, p: &NulFreeBytes) -> Result<(), SysError>; fn umask(&mut self, mask: Option<u32>) -> u32; }
    delegate_world! { fn getcwd(&self) -> Result<NulFreeBytes, SysError>; fn stat(&self, p: &NulFreeBytes) -> Result<FileMeta, SysError>; fn lstat(&self, p: &NulFreeBytes) -> Result<FileMeta, SysError>; fn read_dir(&self, p: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>; }
}
impl TtyOps for FaultHistWorld {
    delegate_world! { fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError>; fn raw_mode_restore(&mut self, fd: Fd, s: &SavedTermios) -> Result<(), SysError>; fn poll_readable(&mut self, fds: &[Fd], t: i32) -> Result<Vec<PollReady>, SysError>; }
    delegate_world! { fn isatty(&self, fd: Fd) -> bool; fn term_size(&self, fd: Fd) -> Option<(u16, u16)>; }
}
impl osh_sys::NetOps for FaultHistWorld {}
impl HostInfo for FaultHistWorld {
    delegate_world! { fn pid(&self) -> Pid; }
}

#[derive(Clone, Debug)]
enum HistAction {
    LocalCmd,
    ForeignAppend,
    PromptSync,
}

fn hist_action_strat() -> impl Strategy<Value = HistAction> {
    prop_oneof![
        Just(HistAction::LocalCmd),
        Just(HistAction::ForeignAppend),
        Just(HistAction::PromptSync),
    ]
}

proptest! {
    #![proptest_config(prop_cfg(128))]

    #[test]
    fn prop_16_histfile_tracker_state_machine(
        actions in prop::collection::vec(hist_action_strat(), 1..=10),
        extended in any::<bool>(),
        save_no_dups in any::<bool>(),
        transient_read_fault_idx in prop_oneof![Just(None), (1usize..=6).prop_map(Some)],
        transient_write_fault_idx in prop_oneof![Just(None), (1usize..=6).prop_map(Some)],
        unreadable_no_append in any::<bool>(),
    ) {
        // Part A: Readable shared `$HISTFILE` with interleaved local commands, foreign appends,
        // SHARE_HISTORY syncs, and optional transient read/write EACCES faults.
        let mut stdin_buf = String::new();
        let mut expected_local = Vec::new();
        let mut expected_foreign = Vec::new();
        let mut local_n = 0usize;
        let mut foreign_n = 0usize;

        for act in &actions {
            match act {
                HistAction::LocalCmd => {
                    let cmd = format!("print -r -- local_{local_n}");
                    stdin_buf.push_str(&cmd);
                    stdin_buf.push('\r');
                    expected_local.push(cmd);
                    local_n += 1;
                }
                HistAction::ForeignAppend => {
                    let fcmd = format!("echo foreign_{foreign_n}");
                    let line = if extended {
                        format!(": 170000010{foreign_n}:0;{fcmd}")
                    } else {
                        fcmd.clone()
                    };
                    // Record marker only when Session B's redirection write actually committed.
                    let driver = format!(
                        "{{ print -r -- {} >> \"$HISTFILE\" && print -r -- FOK_{foreign_n}; }} || true",
                        sq(&line)
                    );
                    stdin_buf.push_str(&driver);
                    stdin_buf.push('\r');
                    expected_local.push(driver);
                    expected_foreign.push((foreign_n, fcmd));
                    foreign_n += 1;
                }
                HistAction::PromptSync => {
                    stdin_buf.push('\r');
                }
            }
        }
        // Final empty prompt sync before clean EOF so any previously faulted sync completes.
        stdin_buf.push_str("\r\x04");

        let mut inner = mock_tty_world(stdin_buf.as_bytes());
        let seed_line = if extended { b": 1700000001:0;echo seed_0\n".to_vec() } else { b"echo seed_0\n".to_vec() };
        inner.add_file("/sm.hist", seed_line);
        inner.set_realtime(1_700_000_500, 0);
        let mut rf = vec![false; 12];
        if let Some(i) = transient_read_fault_idx { rf[i] = true; }
        let mut wf = vec![false; 12];
        if let Some(i) = transient_write_fault_idx && i < expected_local.len() { wf[i] = true; }

        let mut sess = ShellSession::new_fast(FaultHistWorld::new(inner, b"/sm.hist", rf, wf), DialectId::Zsh, true);
        let mut setup = String::from("HISTFILE=/sm.hist\nHISTSIZE=200\nSAVEHIST=200\nsetopt share_history\n");
        if extended { setup.push_str("setopt extended_history\n"); }
        if save_no_dups { setup.push_str("setopt hist_save_no_dups\n"); }
        prop_assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
        prop_assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

        let stdout_str = String::from_utf8_lossy(sess.world.inner.stdout_bytes());
        let committed_foreign: Vec<&str> = expected_foreign
            .iter()
            .filter(|(idx, _)| stdout_str.contains(&format!("FOK_{idx}\n")))
            .map(|(_, cmd)| cmd.as_str())
            .collect();

        let disk_bytes = sess
            .world
            .inner
            .virtual_file("/sm.hist")
            .expect("disk /sm.hist must exist");
        let disk_str = String::from_utf8_lossy(disk_bytes);

        prop_assert!(disk_str.contains("echo seed_0"), "lost seed_0 in {disk_str:?}");
        for cmd in &expected_local {
            prop_assert!(disk_str.contains(cmd.as_str()), "lost local {:?} in {:?}", cmd, disk_str);
        }
        let mut verify_store = osh_state::HistoryStore::new();
        let _ = verify_store.load_from_bytes(disk_bytes);
        let parsed_cmds: Vec<String> = verify_store
            .entries()
            .iter()
            .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
            .collect();
        for fcmd in &committed_foreign {
            let count = parsed_cmds.iter().filter(|c| c.as_str() == *fcmd).count();
            prop_assert_eq!(count, 1, "foreign {:?} count={}; parsed={:?}", fcmd, count, parsed_cmds);
        }

        // Part B: Unreadable `$HISTFILE` (symlink loop ELOOP) must NEVER be clobbered or truncated.
        let mut un_world = mock_tty_world(b"echo touch_unreadable\rexit 0\r");
        un_world.add_symlink("/eloop.hist", "/eloop.hist");
        let mut un_sess = ShellSession::new_fast(un_world, DialectId::Zsh, true);
        let no_app = if unreadable_no_append { "setopt no_append_history\n" } else { "setopt hist_save_no_dups\n" };
        let un_setup = format!("HISTFILE=/eloop.hist\nHISTSIZE=50\nSAVEHIST=50\n{no_app}");
        prop_assert_eq!(un_sess.eval_source(un_setup.as_bytes()), ExitStatus::SUCCESS);
        prop_assert_eq!(un_sess.run_interactive_zle(), ExitStatus::SUCCESS);
        let p = NulFreeBytes::new("/eloop.hist").expect("valid path");
        prop_assert!(un_sess.world.lstat(&p).expect("lstat").is_symlink);
    }
}

// ---------------------------------------------------------------------------
// 17. Commit 505e77e: Login RC lifecycle differential property vs /usr/bin/zsh
// ---------------------------------------------------------------------------

fn run_login_shell(bin: &str, arg0: &str, home: &Path, args: &[&str]) -> Output {
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let mut cmd = Command::new(bin);
    cmd.arg0(arg0)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path_env)
        .stdin(Stdio::null());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    cmd.output().expect("execute login shell")
}

proptest! {
    #![proptest_config(prop_cfg(24))]

    #[test]
    fn prop_17_login_rc_lifecycle_differential(
        is_login in any::<bool>(),
        is_interactive in any::<bool>(),
        dash_f in any::<bool>(),
        no_rcs_stage in 0u8..=3,
        dynamic_zdotdir in any::<bool>(),
        exit_code in 0u8..=7,
        failing_zlogout in any::<bool>(),
    ) {
        let root = make_temp_dir("login-rc");
        let home = root.join("home");
        let zdot = root.join("zdot");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&zdot).expect("create zdot");

        let mut zshenv = String::from("echo zshenv\n");
        if dynamic_zdotdir { zshenv.push_str(&format!("ZDOTDIR=\"{}\"\n", zdot.display())); }
        if no_rcs_stage == 1 { zshenv.push_str("setopt NO_RCS\n"); }
        fs::write(home.join(".zshenv"), &zshenv).expect("write .zshenv");

        let rc_dir = if dynamic_zdotdir { &zdot } else { &home };
        let zprofile = if no_rcs_stage == 2 { "echo zprofile\nsetopt NO_RCS\n" } else { "echo zprofile\n" };
        let zshrc = if no_rcs_stage == 3 { "echo zshrc\nsetopt NO_RCS\n" } else { "echo zshrc\n" };
        let zlogout = if failing_zlogout { "echo zlogout\nfalse\n" } else { "echo zlogout\n" };
        fs::write(rc_dir.join(".zprofile"), zprofile).expect("write .zprofile");
        fs::write(rc_dir.join(".zshrc"), zshrc).expect("write .zshrc");
        fs::write(rc_dir.join(".zlogin"), "echo zlogin\n").expect("write .zlogin");
        fs::write(rc_dir.join(".zlogout"), zlogout).expect("write .zlogout");

        let cmd_str = format!("echo cmd; exit {exit_code}");
        let mut args: Vec<&str> = Vec::new();
        if dash_f { args.push("-f"); }
        if is_interactive { args.push("-i"); }
        args.extend(["-c", &cmd_str]);

        let osh_out = run_login_shell(OSH_BIN, if is_login { "-zsh" } else { "zsh" }, &home, &args);
        let zsh_out = run_login_shell(ZSH_BIN, if is_login { "-zsh" } else { "zsh" }, &home, &args);
        let _ = fs::remove_dir_all(&root);

        prop_assert_eq!(
            (osh_out.status.code(), osh_out.stdout.as_slice()),
            (zsh_out.status.code(), zsh_out.stdout.as_slice()),
            "505e77e login RC mismatch (login={}, i={}, f={}, no_rcs={}, dyn={}, rc={}, fail={})\nzsh={:?} osh={:?}",
            is_login, is_interactive, dash_f, no_rcs_stage, dynamic_zdotdir, exit_code, failing_zlogout,
            String::from_utf8_lossy(&zsh_out.stdout),
            String::from_utf8_lossy(&osh_out.stdout),
        );
    }
}

// ===========================================================================
// Confirmed real `osh` runtime gaps discovered by property testing (verifiable
// via `cargo nextest run -p osh --test bug_properties_runtime --run-ignored only`)
// ===========================================================================

#[test]
fn known_gap_arith_assign_preserves_scalar_type() {
    let script = "typeset sc='042'; (( sc = 9 )); print -r -- \"$sc|${(t)sc}\"";
    let (z_out, _, z_rc) = run_shell_args(ZSH_BIN, &["-fc", script]);
    let (o_out, _, o_rc) = run_shell_args(OSH_BIN, &["zsh", "-fc", script]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}

#[test]
fn known_gap_float_17g_formatting() {
    let script = "zmodload zsh/mathfunc; s=aa0a0aaaaaaa; print -r -- \"$(( rand48(s) ))|$s\"";
    let (z_out, _, z_rc) = run_shell_args(ZSH_BIN, &["-fc", script]);
    let (o_out, _, o_rc) = run_shell_args(OSH_BIN, &["zsh", "-fc", script]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}

#[test]
fn known_gap_noninteractive_login_c_zlogout() {
    let root = make_temp_dir("gap-zlogout");
    fs::write(root.join(".zshenv"), "echo env\n").expect("write");
    fs::write(root.join(".zprofile"), "echo prof\n").expect("write");
    fs::write(root.join(".zlogin"), "echo login\n").expect("write");
    fs::write(root.join(".zlogout"), "echo logout\n").expect("write");
    let osh_out = run_login_shell(OSH_BIN, "-zsh", &root, &["-c", "echo cmd"]);
    let zsh_out = run_login_shell(ZSH_BIN, "-zsh", &root, &["-c", "echo cmd"]);
    let _ = fs::remove_dir_all(&root);
    assert_eq!(osh_out.stdout, zsh_out.stdout);
}
