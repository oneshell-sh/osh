//! Real-PTY smoke matrix for popular interactive shell ecosystem tools:
//! `starship`, `zoxide`, `direnv`, `fzf`, `fzf-tab`, `atuin`, and `tmux`.
//!
//! Each check runs the compiled `osh` binary in a real Linux kernel PTY (`TERM=xterm-256color`)
//! and skips gracefully only when the external tool or plugin file is not installed on the host.

#[cfg(unix)]
mod unix_pty {
    use std::path::Path;
    use std::process::Command;

    fn has_cmd(name: &str) -> bool {
        Command::new("sh")
            .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
            .status()
            .is_ok_and(|s| s.success())
    }

    fn run_py_pty(script: &str, extra_args: &[&str]) {
        let bin = env!("CARGO_BIN_EXE_osh");
        let output = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(bin)
            .args(extra_args)
            .output()
            .expect("spawn python3 PTY harness");
        assert!(
            output.status.success(),
            "ecosystem PTY check failed\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    const PY_PRELUDE: &str = r#"
import errno, fcntl, os, pty, select, shutil, signal, struct, subprocess, sys, tempfile, termios, time
from pathlib import Path

OSH = sys.argv[1]

def _open_pty_proc(dialect, env_extra=None, cols=120, rows=24, cwd=None):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    env = os.environ.copy()
    env["TERM"] = "xterm-256color"
    env.pop("OSH_TERM_INTEGRATION", None)
    if env_extra:
        env.update(env_extra)

    def attach_ctty():
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    args = [OSH, dialect, "-fi"] if dialect == "zsh" else [OSH, dialect, "--norc", "--noprofile", "-i"]
    proc = subprocess.Popen(
        args, stdin=slave, stdout=slave, stderr=slave,
        cwd=str(cwd) if cwd else None, env=env, preexec_fn=attach_ctty, close_fds=True,
    )
    os.close(slave)
    return master, proc

def _drain(master, buf, dur):
    end = time.monotonic() + dur
    while time.monotonic() < end:
        r, _, _ = select.select([master], [], [], 0.04)
        if r:
            try:
                d = os.read(master, 4096)
                if not d:
                    break
                buf.extend(d)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise

def _read_until(master, buf, needle, start=0, tmo=6.0, label=""):
    deadline = time.monotonic() + tmo
    while True:
        idx = buf.find(needle, start)
        if idx != -1:
            return idx + len(needle)
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise AssertionError(f"{label}timeout waiting for {needle!r} from {start}; tail={bytes(buf[-1400:])!r}")
        r, _, _ = select.select([master], [], [], min(rem, 0.08))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError as e:
                if e.errno == errno.EIO:
                    raise AssertionError(f"{label}EOF waiting for {needle!r}; tail={bytes(buf[-1400:])!r}")
                raise
            if not chunk:
                raise AssertionError(f"{label}EOF waiting for {needle!r}; tail={bytes(buf[-1400:])!r}")
            buf.extend(chunk)

def run_pty(dialect, init_cmds, interactions, env_extra=None, timeout=6.0):
    master, proc = _open_pty_proc(dialect, env_extra=env_extra)
    buf = bytearray()
    try:
        _drain(master, buf, 0.2)
        pos = len(buf)
        for i, cmd in enumerate(init_cmds):
            mark = f"__ECO_INIT_{i}_{pos}__".encode()
            os.write(master, (cmd + "\r").encode())
            os.write(master, f"echo {mark.decode()}\r".encode())
            pos = _read_until(master, buf, mark, pos, timeout, f"{dialect}: ")
        for send_bytes, expect_bytes in interactions:
            if send_bytes:
                os.write(master, send_bytes)
            if expect_bytes:
                pos = _read_until(master, buf, expect_bytes, pos, timeout, f"{dialect}: ")
        os.write(master, b"exit 0\r")
        proc.wait(timeout=4.0)
        assert proc.returncode == 0, f"{dialect} exited {proc.returncode}; tail={bytes(buf[-1200:])!r}"
        return bytes(buf)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)

def run_tui_flow(dialect, init_cmds, steps, env_extra=None, cols=120, rows=24, cwd=None, timeout=6.0):
    master, proc = _open_pty_proc(dialect, env_extra=env_extra, cols=cols, rows=rows, cwd=cwd)
    buf = bytearray()
    try:
        _drain(master, buf, 0.35)
        pos = len(buf)
        for i, cmd in enumerate(init_cmds):
            mark = f"__TUI_INIT_{i}_{pos}__".encode()
            os.write(master, (cmd + "\r").encode())
            os.write(master, f"echo {mark.decode()}\r".encode())
            pos = _read_until(master, buf, mark, pos, timeout, f"{dialect}: ")
        _drain(master, buf, 0.15)
        for item in steps:
            if callable(item):
                item(master, proc)
                continue
            send_bytes, wait_sec, expect_bytes = item
            if send_bytes:
                os.write(master, send_bytes)
            if wait_sec:
                _drain(master, buf, wait_sec)
            if expect_bytes:
                pos = _read_until(master, buf, expect_bytes, pos, timeout, f"{dialect}: ")
        os.write(master, b"exit 0\r")
        proc.wait(timeout=4.0)
        assert proc.returncode == 0, f"{dialect} exited {proc.returncode}; tail={bytes(buf[-1400:])!r}"
        return bytes(buf)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)

tmp = Path(tempfile.mkdtemp(prefix="osh-eco-matrix-"))
home = tmp / "home"; home.mkdir()
cfg = tmp / "cfg"; cfg.mkdir()
data = tmp / "data"; data.mkdir()
cache = tmp / "cache"; cache.mkdir()
base_env = {
    "HOME": str(home),
    "XDG_CONFIG_HOME": str(cfg),
    "XDG_DATA_HOME": str(data),
    "XDG_CACHE_HOME": str(cache),
}
"#;

    #[test]
    fn ecosystem_starship_pty_zsh_and_bash() {
        if !has_cmd("starship") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    sc = cfg / "starship.toml"
    sc.write_text('format = "STAR_OK $directory$character"\n')
    env = dict(base_env, STARSHIP_CONFIG=str(sc))
    for d in ("zsh", "bash"):
        raw = run_pty(d, [f'eval "$(starship init {d})"'], [(b"echo STAR_RUN\r", b"STAR_RUN"), (b"\r", b"STAR_OK")], env_extra=env)
        for seq in (b"\x1b[?2026h", b"\x1b[?2026l", b"\x1b]133;A\x07", b"\x1b]133;B\x07", b"\x1b]133;C\x07", b"\x1b]133;D;0\x07"):
            assert seq in raw, f"starship ({d}) missing {seq!r}"
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_zoxide_pty_zsh_and_bash() {
        if !has_cmd("zoxide") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    target = tmp / "alpha_target_dir"
    target.mkdir()
    for d in ("zsh", "bash"):
        env = dict(base_env, _ZO_DATA_DIR=str(tmp / f"zo_{d}"))
        run_pty(
            d,
            [f'eval "$(zoxide init {d})"', f'zoxide add "{target}"'],
            [(b"z alpha_target\r", None), (b'echo "PWD_NOW=$PWD"\r', f"PWD_NOW={target}".encode())],
            env_extra=env,
        )
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_direnv_pty_zsh_and_bash_load_and_unload() {
        if !has_cmd("direnv") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    proj = tmp / "direnv_proj"
    proj.mkdir()
    (proj / ".envrc").write_text("export DIRENV_PROBE_VAR=hello_direnv_ok\n")
    allow_env = dict(os.environ, **base_env)
    subprocess.run(["direnv", "allow", str(proj)], env=allow_env, check=True, capture_output=True)
    for d in ("zsh", "bash"):
        raw = run_pty(
            d,
            [f'eval "$(direnv hook {d})"'],
            [
                (f'cd "{proj}"\r'.encode(), b"direnv: loading"),
                (b'echo "V=$DIRENV_PROBE_VAR"\r', b"V=hello_direnv_ok"),
                (f'cd "{tmp}"\r'.encode(), None),
                (b'echo "U=[$DIRENV_PROBE_VAR]"\r', b"U=[]"),
            ],
            env_extra=base_env,
        )
        assert b"undefined signal" not in raw, f"direnv ({d}) hit trap signal error: {raw!r}"
        assert b":trap:" not in raw, f"direnv ({d}) hit trap error: {raw!r}"
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_fzf_and_fzf_tab_pty() {
        let fzf_zsh = Path::new("/usr/share/fzf/key-bindings.zsh");
        let fzf_bash = Path::new("/usr/share/fzf/key-bindings.bash");
        let fzf_tab = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .map(|h| h.join(".dotfiles/zsh-custom-plugins/fzf-tab/fzf-tab.plugin.zsh"));
        if !has_cmd("fzf") || !fzf_zsh.is_file() || !fzf_bash.is_file() {
            return;
        }
        let fzf_tab_str = fzf_tab
            .filter(|p| p.is_file())
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
fzf_tab_path = sys.argv[2]
try:
    run_pty(
        "zsh",
        ['source "/usr/share/fzf/key-bindings.zsh"'],
        [(b'echo "FZF_Z=${+functions[fzf-history-widget]}"\r', b"FZF_Z=1")],
        env_extra=base_env,
    )
    run_pty(
        "bash",
        ['source "/usr/share/fzf/key-bindings.bash"'],
        [(b'echo "FZF_B=$(type -t __fzf_history__)"\r', b"FZF_B=function")],
        env_extra=base_env,
    )
    if fzf_tab_path:
        run_pty(
            "zsh",
            [
                f'autoload -Uz compinit; compinit -u -d "{tmp}/zcomp"',
                f'source "{fzf_tab_path}"',
            ],
            [(b'echo "FZFTAB=${+functions[fzf-tab-complete]}"\r', b"FZFTAB=1")],
            env_extra=base_env,
        )
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[&fzf_tab_str]);
    }

    #[test]
    fn ecosystem_atuin_pty_zsh_and_bash() {
        if !has_cmd("atuin") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    ac = cfg / "atuin"
    ac.mkdir(parents=True, exist_ok=True)
    (ac / "config.toml").write_text("auto_sync = false\nupdate_check = false\n")
    env = dict(base_env, ATUIN_CONFIG_DIR=str(ac))
    for d in ("zsh", "bash"):
        run_pty(
            d,
            [f'eval "$(atuin init {d} --disable-up-arrow)"'],
            [(b'echo "ATUIN_RUN_OK"\r', b"ATUIN_RUN_OK")],
            env_extra=env,
        )
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_tmux_pty_zsh() {
        if !has_cmd("tmux") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
sock = tmp / "tmux.sock"
try:
    env = dict(os.environ, **base_env, PROMPT="TMUX_OSH> ")
    subprocess.run(
        ["tmux", "-S", str(sock), "-f", "/dev/null", "new-session", "-d", "-s", "osh_t", f"{OSH} zsh -fi"],
        env=env, check=True, capture_output=True, text=True,
    )
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        pane = subprocess.check_output(["tmux", "-S", str(sock), "capture-pane", "-t", "osh_t", "-p"], text=True)
        if "TMUX_OSH>" in pane:
            break
        time.sleep(0.05)
    subprocess.run(["tmux", "-S", str(sock), "send-keys", "-t", "osh_t", "echo TMUX_ECHO_OK", "Enter"], check=True)
    deadline = time.monotonic() + 3.0
    ok = False
    last_pane = ""
    while time.monotonic() < deadline:
        last_pane = subprocess.check_output(["tmux", "-S", str(sock), "capture-pane", "-t", "osh_t", "-p"], text=True)
        if "\nTMUX_ECHO_OK" in last_pane or last_pane.startswith("TMUX_ECHO_OK"):
            ok = True
            break
        time.sleep(0.05)
    assert ok, f"tmux pane did not echo TMUX_ECHO_OK: {last_pane!r}"
finally:
    if sock.exists():
        subprocess.run(["tmux", "-S", str(sock), "kill-server"], capture_output=True)
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_fzf_ctrl_r_interactive_zsh_and_bash() {
        let fzf_zsh = Path::new("/usr/share/fzf/key-bindings.zsh");
        let fzf_bash = Path::new("/usr/share/fzf/key-bindings.bash");
        if !has_cmd("fzf") || !fzf_zsh.is_file() || !fzf_bash.is_file() {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    z_hist = home / ".zsh_history"
    z_hist.write_text(": 1700000001:0;echo FZF_ZSH_HIT_42\n: 1700000002:0;echo other_zsh_entry\n")
    z_raw = run_tui_flow(
        "zsh",
        [f'HISTFILE="{z_hist}"; HISTSIZE=100; fc -R', 'source "/usr/share/fzf/key-bindings.zsh"'],
        [
            (b"\x12", 0.55, None),
            (b"FZF_ZSH_HIT_42", 0.35, None),
            (b"\r", 0.35, None),
            (b"\r", 0.25, b"\x1b]133;C\x07FZF_ZSH_HIT_42\r\n"),
        ],
        env_extra=dict(base_env, HISTFILE=str(z_hist)),
    )
    assert b"FZF_ZSH_HIT_42" in z_raw, f"zsh fzf Ctrl-R failed: {z_raw[-1200:]!r}"

    b_hist = home / ".bash_history"
    b_hist.write_text("echo FZF_BASH_HIT_99\necho other_bash_entry\n")
    b_raw = run_tui_flow(
        "bash",
        [f'HISTFILE="{b_hist}"; HISTSIZE=100; history -r', 'source "/usr/share/fzf/key-bindings.bash"'],
        [
            (b"\x12", 0.65, None),
            (b"FZF_BASH_HIT_99", 0.35, None),
            (b"\r", 0.35, None),
            (b"\r", 0.25, b"\x1b]133;C\x07FZF_BASH_HIT_99\r\n"),
        ],
        env_extra=dict(base_env, HISTFILE=str(b_hist)),
    )
    assert b"bck-i-search" not in b_raw, f"bash fzf Ctrl-R fell back to bck-i-search: {b_raw[-1200:]!r}"
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_fzf_tab_interactive_completion_zsh() {
        let fzf_tab = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .map(|h| h.join(".dotfiles/zsh-custom-plugins/fzf-tab/fzf-tab.plugin.zsh"));
        let Some(fzf_tab_path) = fzf_tab.filter(|p| p.is_file()) else {
            return;
        };
        if !has_cmd("fzf") {
            return;
        }
        let fzf_tab_str = fzf_tab_path.display().to_string();
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
fzf_tab_path = sys.argv[2]
try:
    work = tmp / "ftab_work"
    work.mkdir()
    (work / "needle_alpha_file.txt").write_text("alpha")
    (work / "other_beta_file.txt").write_text("beta")
    run_tui_flow(
        "zsh",
        [f'autoload -Uz compinit; compinit -u -d "{tmp}/zcomp"', f'source "{fzf_tab_path}"'],
        [
            (b"echo needle_", 0.2, None),
            (b"\t", 0.6, None),
            (b"\r", 0.35, None),
            (b"\r", 0.2, b"\x1b]133;C\x07needle_alpha_file.txt\r\n"),
        ],
        env_extra=base_env,
        cwd=work,
    )
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[&fzf_tab_str]);
    }

    #[test]
    fn ecosystem_atuin_ctrl_r_interactive_zsh_and_bash() {
        if !has_cmd("atuin") {
            return;
        }
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    ac = cfg / "atuin"
    ac.mkdir(parents=True, exist_ok=True)
    (ac / "config.toml").write_text("auto_sync = false\nupdate_check = false\n")
    env = dict(base_env, ATUIN_CONFIG_DIR=str(ac))
    for d in ("zsh", "bash"):
        expected = f"ATUIN_RECOVERED_{d}".encode()
        raw = run_tui_flow(
            d,
            [f'eval "$(atuin init {d} --disable-up-arrow)"'],
            [
                (b"\x12", 0.6, None),
                (b"\x1b", 0.35, None),
                (b'echo "' + expected + b'"\r', 0.2, b"\x1b]133;C\x07" + expected + b"\r\n"),
            ],
            env_extra=env,
        )
        assert b"bck-i-search" not in raw, f"atuin ({d}) fell back to bck-i-search: {raw[-1200:]!r}"
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }

    #[test]
    fn ecosystem_sigwinch_live_resize_zsh() {
        let script = format!(
            "{PY_PRELUDE}\n{}",
            r#"
try:
    prefix = "ABCDEFGHIJ_0123456789_KLMNOPQRST_9876543210_"
    def resize_pty(master, proc):
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
        os.kill(proc.pid, signal.SIGWINCH)
    run_tui_flow(
        "zsh",
        [],
        [
            (f"echo {prefix}".encode(), 0.25, None),
            resize_pty,
            (None, 0.25, None),
            (b"RESIZE_TAIL_OK\r", 0.2, f"\x1b]133;C\x07{prefix}RESIZE_TAIL_OK\r\n".encode()),
        ],
        env_extra=base_env,
        cols=40,
        rows=24,
    )
finally:
    shutil.rmtree(tmp, ignore_errors=True)
"#
        );
        run_py_pty(&script, &[]);
    }
}
