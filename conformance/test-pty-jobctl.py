#!/usr/bin/env python3
"""Live PTY foreground job-control verification for osh-blood.

Spawns an interactive shell on a real PTY slave (controlling terminal via
setsid + TIOCSCTTY) and checks `/proc/<shell_pid>/stat` `tpgid` across:
  1. normal external command
  2. `command <ext>`
  3. `(exec <ext>)`
verifying that the foreground child receives a distinct process group as
controlling-TTY owner while running, and that the shell reclaims `tpgid`
back to its own PID afterward.
"""

import argparse
import fcntl
import os
import pty
import resource
import select
import shutil
import subprocess
import sys
import tempfile
import termios
import time


def read_tpgid(pid: int) -> int:
    with open(f"/proc/{pid}/stat", "r", encoding="utf-8") as f:
        data = f.read()
    rest = data.rsplit(")", 1)[1].split()
    # Field index 5 after comm: state(0), ppid(1), pgrp(2), session(3), tty_nr(4), tpgid(5)
    return int(rest[5])


def drain_until(master_fd: int, marker: bytes, timeout: float = 5.0) -> bytes:
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while marker not in buf:
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise TimeoutError(
                f"timed out waiting for {marker!r}; got={bytes(buf)!r}"
            )
        rlist, _, _ = select.select([master_fd], [], [], min(rem, 0.2))
        if rlist:
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    return bytes(buf)


def wait_file(path: str, timeout: float = 5.0) -> str:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if os.path.exists(path):
            with open(path, "r", encoding="utf-8") as f:
                content = f.read().strip()
            if content:
                return content
        time.sleep(0.01)
    raise TimeoutError(f"timed out waiting for file {path}")


def test_zsh_disown_and_pre_prompt_reap(shell_path: str) -> None:
    # 1. Non-interactive Zsh `-fc`: `&|` and `&!` set `$!`, leave `jobstates` & `jobs` empty, no `[1] pid`.
    script = (
        "zmodload zsh/parameter; "
        "sleep 0.2 &|; p1=$!; "
        "sleep 0.2 &!; p2=$!; "
        "echo \"P1=${p1:+ok} P2=${p2:+ok} COUNT=${#jobstates[*]} JOBS=$(jobs | wc -l | tr -d ' ')\""
    )
    res = subprocess.run(
        [shell_path, "zsh", "-fc", script],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert res.returncode == 0, f"rc={res.returncode} stderr={res.stderr!r}"
    assert res.stdout.strip() == "P1=ok P2=ok COUNT=0 JOBS=0", (
        f"disown -fc mismatch: stdout={res.stdout!r} stderr={res.stderr!r}"
    )
    assert "[1]" not in res.stderr, f"unexpected [1] notice for &|/&!: {res.stderr!r}"

    # 2. Interactive PTY: `.zshrc` `&|` stays silent with jobstates=0; regular `&` reaped pre-prompt.
    d = tempfile.mkdtemp(prefix="osh_pty_reap_")
    m_fd, s_fd = pty.openpty()
    p = None
    try:
        with open(os.path.join(d, ".zshrc"), "w", encoding="utf-8") as f:
            f.write(
                "zmodload zsh/parameter\n"
                "PROMPT='JC> '\n"
                "sleep 0.05 &|\n"
                "sleep 0.08\n"
            )
        env = dict(os.environ, HOME=d, ZDOTDIR=d, TERM="xterm-256color")

        def pre() -> None:
            os.setsid()
            fcntl.ioctl(s_fd, termios.TIOCSCTTY, 0)

        p = subprocess.Popen(
            [shell_path, "zsh", "-i"],
            stdin=s_fd,
            stdout=s_fd,
            stderr=s_fd,
            env=env,
            close_fds=True,
            preexec_fn=pre,
        )
        os.close(s_fd)
        s_fd = -1
        out = drain_until(m_fd, b"JC> ", timeout=5.0)
        assert b"[1]" not in out, f"disowned &| in .zshrc printed job notice: {out!r}"

        os.write(m_fd, b'echo INIT_C"="${#jobstates[*]}\r')
        out2 = drain_until(m_fd, b"INIT_C=", timeout=5.0)
        if b"JC> " not in out2:
            out2 += drain_until(m_fd, b"JC> ", timeout=5.0)
        assert b"INIT_C=0" in out2, f"disowned &| stayed in jobstates: {out2!r}"

        os.write(m_fd, b"sleep 0.05 &\r")
        drain_until(m_fd, b"JC> ", timeout=5.0)
        time.sleep(0.25)
        os.write(m_fd, b"\r")
        drain_until(m_fd, b"JC> ", timeout=5.0)
        os.write(m_fd, b'echo REAP_C"="${#jobstates[*]}\r')
        out3 = drain_until(m_fd, b"REAP_C=", timeout=5.0)
        if b"JC> " not in out3:
            out3 += drain_until(m_fd, b"JC> ", timeout=5.0)
        assert b"REAP_C=0" in out3, f"finished & job was not reaped before prompt: {out3!r}"

        # Confirm zero zombie children under the interactive shell.
        zombies = []
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                st = open(f"/proc/{entry}/stat", "r", encoding="utf-8").read()
            except OSError:
                continue
            rest = st.rsplit(")", 1)[1].split()
            if rest[1] == str(p.pid) and rest[0] == "Z":
                zombies.append(entry)
        assert not zombies, f"found defunct zombie children: {zombies}"

        os.write(m_fd, b"exit 0\r")
        rc = p.wait(timeout=4.0)
        assert rc == 0, f"shell exited rc={rc}"
        print("ok [zsh_disown_and_pre_prompt_reap]: &|/&! untracked, & reaped pre-prompt, 0 zombies")
    finally:
        if s_fd >= 0:
            try:
                os.close(s_fd)
            except OSError:
                pass
        try:
            os.close(m_fd)
        except OSError:
            pass
        if p is not None and p.poll() is None:
            p.kill()
            p.wait(timeout=3.0)
        shutil.rmtree(d, ignore_errors=True)

    # 3. Non-interactive disowned children leave 0 zombies and Zsh `wait $!` rejects them with 127.
    r_z = subprocess.run(
        [shell_path, "zsh", "-fc", "true &| true &! true &| sleep 0.1; ps -o stat= --ppid $$ | grep -c Z || true"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert r_z.returncode == 0 and r_z.stdout.strip() == "0", (
        f"non-interactive disowned zombies: rc={r_z.returncode} out={r_z.stdout!r} err={r_z.stderr!r}"
    )
    r_w = subprocess.run(
        [shell_path, "zsh", "-fc", "false &| wait $!; echo rc=$?"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert r_w.stdout.strip() == "rc=127", f"wait on disowned child should be 127: out={r_w.stdout!r} err={r_w.stderr!r}"

    # 4. `&!` child survives shell exit and PTY close.
    import signal
    d_h = tempfile.mkdtemp(prefix="osh_pty_hup_")
    pidf = os.path.join(d_h, "child.pid")
    m_h, s_h = pty.openpty()
    p_h = None
    cpid = -1
    try:
        p_h = subprocess.Popen(
            [shell_path, "zsh", "-fi"],
            stdin=s_h,
            stdout=s_h,
            stderr=s_h,
            env=dict(os.environ, HOME=d_h, ZDOTDIR=d_h, TERM="xterm-256color"),
            close_fds=True,
            preexec_fn=lambda: (os.setsid(), fcntl.ioctl(s_h, termios.TIOCSCTTY, 0)),
        )
        os.close(s_h)
        s_h = -1
        time.sleep(0.2)
        os.write(m_h, f"sleep 15 &!; echo $! > {pidf}; exit 0\r".encode())
        wait_file(pidf, timeout=3.0)
        cpid = int(open(pidf, encoding="utf-8").read().strip())
        time.sleep(0.15)
        os.close(m_h)
        m_h = -1
        p_h.wait(timeout=3.0)
        time.sleep(0.25)
        st_code = open(f"/proc/{cpid}/stat", encoding="utf-8").read().rsplit(")", 1)[1].split()[0]
        assert st_code != "Z", f"&! child {cpid} died on PTY close (stat={st_code})"
    finally:
        if cpid > 0:
            try:
                os.kill(cpid, signal.SIGKILL)
            except OSError:
                pass
        if s_h >= 0:
            try:
                os.close(s_h)
            except OSError:
                pass
        if m_h >= 0:
            try:
                os.close(m_h)
            except OSError:
                pass
        if p_h is not None and p_h.poll() is None:
            p_h.kill()
            p_h.wait(timeout=2.0)
        shutil.rmtree(d_h, ignore_errors=True)

    # 5. Cross-prompt wait $! preserves exit status & multi-stage pipeline stays running.
    d_p = tempfile.mkdtemp(prefix="osh_pty_wait_")
    m_p, s_p = pty.openpty()
    p_p = None
    try:
        p_p = subprocess.Popen(
            [shell_path, "zsh", "-fi"],
            stdin=s_p,
            stdout=s_p,
            stderr=s_p,
            env=dict(os.environ, HOME=d_p, ZDOTDIR=d_p, TERM="xterm-256color"),
            close_fds=True,
            preexec_fn=lambda: (os.setsid(), fcntl.ioctl(s_p, termios.TIOCSCTTY, 0)),
        )
        os.close(s_p)
        s_p = -1
        time.sleep(0.25)
        os.write(m_p, b"false & sleep 0.1\r")
        time.sleep(0.35)
        os.write(m_p, b'wait $!; echo WAIT_RC"="$?\r')
        out_w = drain_until(m_p, b"WAIT_RC=", timeout=5.0)
        assert b"WAIT_RC=1" in out_w, f"cross-prompt wait $! lost exit code: {out_w!r}"

        os.write(m_p, b"sleep 0.6 | true & sleep 0.1\r")
        time.sleep(0.25)
        os.write(m_p, b'jobs; echo JEND"_"OK\r')
        out_j = drain_until(m_p, b"JEND_OK", timeout=5.0)
        assert b"running" in out_j.lower(), f"pipeline reported done while stage 1 still running: {out_j!r}"

        # 6. Ctrl-C in subshell and $(...) aborts enclosing list; (exit 130) does NOT.
        os.write(m_p, b'(sleep 0.6); echo AFTER"_"SUB\r')
        time.sleep(0.15)
        os.write(m_p, b"\x03")
        time.sleep(0.45)
        os.write(m_p, b'echo SUB"_"DONE\r')
        out_s = drain_until(m_p, b"SUB_DONE", timeout=5.0)
        assert b"AFTER_SUB" not in out_s, f"Ctrl-C in subshell ran AFTER_SUB: {out_s!r}"

        os.write(m_p, b'x=$(sleep 0.6); echo AFTER"_"CS\r')
        time.sleep(0.15)
        os.write(m_p, b"\x03")
        time.sleep(0.45)
        os.write(m_p, b'echo CS"_"DONE\r')
        out_c = drain_until(m_p, b"CS_DONE", timeout=5.0)
        assert b"AFTER_CS" not in out_c, f"Ctrl-C in $(...) ran AFTER_CS: {out_c!r}"

        os.write(m_p, b'(exit 130); echo AFTER"_"130\r')
        out_130 = drain_until(m_p, b"AFTER_130", timeout=5.0)
        assert b"AFTER_130" in out_130

        # 7. Zero zombies while a foreground command is running after disowned &! exits.
        os.write(m_p, b'(sleep 0.05) &! sleep 1.4; echo FG_REAP"_"OK\r')
        time.sleep(0.25)
        _wait_zombies_zero(p_p.pid)
        out_z = drain_until(m_p, b"FG_REAP_OK", timeout=5.0)
        assert b"FG_REAP_OK" in out_z

        os.write(m_p, b"exit 0\r")
        p_p.wait(timeout=4.0)
    finally:
        if s_p >= 0:
            try:
                os.close(s_p)
            except OSError:
                pass
        if m_p >= 0:
            try:
                os.close(m_p)
            except OSError:
                pass
        if p_p is not None and p_p.poll() is None:
            p_p.kill()
            p_p.wait(timeout=2.0)
        shutil.rmtree(d_p, ignore_errors=True)

    # 7. Bash `read -t` with CHLD trap and `while read` with USR1 trap preserve data.
    r_rt = subprocess.run(
        [shell_path, "bash", "--norc", "-c", 'trap "echo C >/dev/null" CHLD; (sleep 0.2) & read -t 2 x < <(sleep 0.4; echo hello); echo "rc=$? x=[$x]"'],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert r_rt.stdout.strip() == "rc=0 x=[hello]", f"read -t CHLD failed: out={r_rt.stdout!r} err={r_rt.stderr!r}"
    r_ru = subprocess.run(
        [shell_path, "bash", "--norc", "-c", 'trap "echo T" USR1; (sleep 0.2; kill -USR1 $$) & while read l; do echo "got $l"; done < <(echo a; sleep 0.5; echo b)'],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert "got a" in r_ru.stdout and "got b" in r_ru.stdout, f"read USR1 dropped line: out={r_ru.stdout!r}"
    print("ok [review_regressions]: &! HUP, non-int 0 zombies, wait 127, cross-prompt wait, pipeline stages, Ctrl-C abort, read EINTR")


def _pty_session(shell_path: str, args: list[str], env_extra: dict[str, str] | None = None):
    d = tempfile.mkdtemp(prefix="osh_pty_res_")
    m_fd, s_fd = pty.openpty()
    env = dict(os.environ, HOME=d, ZDOTDIR=d, TERM="xterm-256color")
    if env_extra:
        env.update(env_extra)

    def pre() -> None:
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        os.setsid()
        fcntl.ioctl(s_fd, termios.TIOCSCTTY, 0)

    p = subprocess.Popen(
        [shell_path, *args],
        stdin=s_fd,
        stdout=s_fd,
        stderr=s_fd,
        env=env,
        close_fds=True,
        preexec_fn=pre,
    )
    os.close(s_fd)
    return d, m_fd, p


def _wait_zombies_zero(ppid: int) -> None:
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline:
        zs = []
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                st = open(f"/proc/{entry}/stat", "r", encoding="utf-8").read()
            except OSError:
                continue
            rest = st.rsplit(")", 1)[1].split()
            if rest[1] == str(ppid) and rest[0] == "Z":
                zs.append(entry)
        if not zs:
            return
        time.sleep(0.05)
    raise AssertionError(f"found defunct zombie children under {ppid}")


def test_parity_residuals(shell_path: str) -> None:
    # 1. CHLD trap must NOT leak stdout into $(...) while $(trap) still shows it in Bash.
    r_c1 = subprocess.run(
        [shell_path, "bash", "-c", "trap 'echo C' CHLD; x=$(sleep 0.1; echo v); echo [$x]"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_c1.returncode == 0 and r_c1.stdout == "C\n[v]\n", f"bash CHLD $(...) leak: rc={r_c1.returncode} out={r_c1.stdout!r} err={r_c1.stderr!r}"
    r_c2 = subprocess.run(
        [shell_path, "bash", "-c", 'trap \'echo C\' CHLD; x=$(trap); echo "[$x]"'],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_c2.returncode == 0 and r_c2.stdout == "C\n[trap -- 'echo C' SIGCHLD]\n", f"bash CHLD $(trap): rc={r_c2.returncode} out={r_c2.stdout!r} err={r_c2.stderr!r}"
    r_c3 = subprocess.run(
        [shell_path, "zsh", "-fc", 'trap \'echo C\' CHLD; x=$(sleep 0.1; echo v); print -r -- "[$x]"'],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_c3.returncode == 0 and r_c3.stdout == "[v]\n", f"zsh CHLD $(...): rc={r_c3.returncode} out={r_c3.stdout!r} err={r_c3.stderr!r}"

    # 1b. Exact Zsh (bg-only) vs Bash (fg subshell + pipeline) CHLD trap parity.
    chld_cases = [
        ("zsh", 'trap "echo C" CHLD; /bin/true; echo D', "D\n"),
        ("zsh", 'TRAPCHLD() { echo C; }; x=$(sleep 0.05; echo v); print -r -- "[$x]"', "[v]\n"),
        ("zsh", 'trap "echo C" CHLD; /bin/true & /bin/true & wait; echo D', "C\nC\nD\n"),
        ("zsh", 'TRAPCHLD() { echo C; }; /bin/true; /bin/true & wait; echo D', "C\nD\n"),
        ("bash", 'trap "echo C" CHLD; (sleep 0.05); echo D', "C\nD\n"),
        ("bash", 'trap "echo C" CHLD; (:); echo D', "C\nD\n"),
        ("bash", 'trap "echo C" CHLD; sleep 0.05 | /bin/true; echo D', "C\nC\nD\n"),
        ("bash", 'trap "echo C" CHLD; echo hi | cat >/dev/null; echo D', "C\nC\nD\n"),
    ]
    for d_name, code, want_out in chld_cases:
        flag = "-fc" if d_name == "zsh" else "-c"
        r = subprocess.run(
            [shell_path, d_name, flag, code],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
        )
        assert r.returncode == 0 and r.stdout == want_out, (
            f"{d_name} CHLD mismatch for {code!r}: rc={r.returncode} got={r.stdout!r} want={want_out!r} err={r.stderr!r}"
        )

    # 2. Zsh time true &| is silent; time /bin/true &| and multi-stage pipeline timing emit reports.
    r_t1 = subprocess.run(
        [shell_path, "zsh", "-fc", "time true &|; sleep 0.05"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_t1.returncode == 0 and r_t1.stderr == "", f"zsh time true &| printed timing: err={r_t1.stderr!r}"
    r_t2 = subprocess.run(
        [shell_path, "zsh", "-fc", "time /bin/true &|; sleep 0.05"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_t2.returncode == 0 and r_t2.stderr.strip() != "", f"zsh time /bin/true &| missing timing: out={r_t2.stdout!r} err={r_t2.stderr!r}"
    r_t3 = subprocess.run(
        [shell_path, "bash", "--norc", "-c", "TIMEFORMAT='T=%1R'; time sleep 0.05 | sleep 0.2"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_t3.returncode == 0 and "T=0.2" in r_t3.stderr, (
        f"bash pipeline time measured wrong stage: rc={r_t3.returncode} out={r_t3.stdout!r} err={r_t3.stderr!r}"
    )
    r_t4 = subprocess.run(
        [shell_path, "zsh", "-fc", "TIMEFMT='%E'; time echo hi | cat >/dev/null"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=5.0, check=False,
    )
    assert r_t4.returncode == 0 and r_t4.stderr.strip() != "", (
        f"zsh pipeline time missing output: rc={r_t4.returncode} out={r_t4.stdout!r} err={r_t4.stderr!r}"
    )

    # 3. Interactive Ctrl-Z + jobs + fg + second Ctrl-Z + bg + pipeline/subshell Ctrl-Z + signal labels + coproc text (Zsh & Bash).
    for dialect, args, prompt, stop_kw, sig_words, coproc_cmd, coproc_expect in [
        ("zsh", ["zsh", "-fi"], b"ZP> ", b"suspended", (b"terminated", b"killed", b"hangup", b"segmentation fault"), b"coproc sleep 5\r", b"sleep 5"),
        ("bash", ["bash", "--norc", "-i"], b"BP> ", b"Stopped", (b"Terminated", b"Killed", b"Hangup", b"Segmentation fault"), b"coproc myco { sleep 5; }\r", b"coproc myco { sleep 5; }"),
    ]:
        d, m_fd, p = _pty_session(shell_path, args, {"PS1": prompt.decode(), "PROMPT": prompt.decode()})
        try:
            drain_until(m_fd, prompt, 5.0)
            # 3a. Simple foreground Ctrl-Z -> AFTER=148 -> jobs -> fg -> Ctrl-Z -> bg -> kill
            os.write(m_fd, b'sleep 9; echo AFTER"="$?\r')
            time.sleep(0.25)
            os.write(m_fd, b"\x1a")
            out_s = drain_until(m_fd, b"AFTER=148", 5.0)
            if prompt not in out_s:
                out_s += drain_until(m_fd, prompt, 5.0)
            assert stop_kw in out_s, f"{dialect} Ctrl-Z missing {stop_kw!r}: {out_s!r}"

            os.write(m_fd, b"jobs\r")
            out_j = drain_until(m_fd, prompt, 5.0)
            assert stop_kw in out_j, f"{dialect} jobs missing {stop_kw!r}: {out_j!r}"

            os.write(m_fd, b"fg\r")
            time.sleep(0.2)
            os.write(m_fd, b"\x1a")
            out_s2 = drain_until(m_fd, prompt, 5.0)
            assert stop_kw in out_s2, f"{dialect} 2nd Ctrl-Z after fg missing {stop_kw!r}: {out_s2!r}"

            os.write(m_fd, b"bg\r")
            out_bg = drain_until(m_fd, prompt, 5.0)
            assert b"[" in out_bg, f"{dialect} bg missing job notice: {out_bg!r}"

            os.write(m_fd, b"kill -KILL %1 2>/dev/null; sleep 0.15\r")
            drain_until(m_fd, prompt, 5.0)
            os.write(m_fd, b"\r")
            drain_until(m_fd, prompt, 5.0)

            # 3b. Multi-stage pipeline Ctrl-Z and subshell Ctrl-Z
            os.write(m_fd, b"sleep 9 | cat\r")
            time.sleep(0.25)
            os.write(m_fd, b"\x1a")
            out_p = drain_until(m_fd, prompt, 5.0)
            assert stop_kw in out_p, f"{dialect} pipeline Ctrl-Z failed: {out_p!r}"
            os.write(m_fd, b"kill -KILL %1 2>/dev/null; sleep 0.15\r")
            drain_until(m_fd, prompt, 5.0)
            os.write(m_fd, b"\r")
            drain_until(m_fd, prompt, 5.0)

            os.write(m_fd, b"(sleep 9)\r")
            time.sleep(0.25)
            os.write(m_fd, b"\x1a")
            out_sub = drain_until(m_fd, prompt, 5.0)
            assert stop_kw in out_sub, f"{dialect} subshell Ctrl-Z failed: {out_sub!r}"
            if dialect == "zsh":
                os.write(m_fd, b"dp=$(jobs -l | awk 'NR==1{print $3}'); disown %1; kill -KILL $dp 2>/dev/null; sleep 0.1\r")
                out_dw = drain_until(m_fd, prompt, 5.0)
                assert b"job is suspended" in out_dw, f"zsh disown stopped job missing warning: {out_dw!r}"
            else:
                os.write(m_fd, b"kill -KILL %1 2>/dev/null; sleep 0.15\r")
                drain_until(m_fd, prompt, 5.0)
            os.write(m_fd, b"\r")
            drain_until(m_fd, prompt, 5.0)

            # 3c. Signal notification labels
            os.write(m_fd, b"sleep 5 & p1=$!; sleep 5 & p2=$!; sleep 5 & p3=$!; sleep 5 & p4=$!; kill -TERM $p1; kill -KILL $p2; kill -HUP $p3; kill -SEGV $p4; sleep 0.25\r")
            out_sig = drain_until(m_fd, prompt, 5.0)
            if not all(sw in out_sig for sw in sig_words):
                os.write(m_fd, b"\r")
                out_sig += drain_until(m_fd, prompt, 5.0)
            for sw in sig_words:
                assert sw in out_sig, f"{dialect} signal label {sw!r} missing in {out_sig!r}"

            # 3d. coproc job text
            os.write(m_fd, coproc_cmd)
            drain_until(m_fd, prompt, 5.0)
            os.write(m_fd, b"jobs\r")
            out_cp = drain_until(m_fd, prompt, 5.0)
            assert coproc_expect in out_cp, f"{dialect} coproc jobs missing {coproc_expect!r}: {out_cp!r}"
            os.write(m_fd, b"kill -KILL %1 2>/dev/null; sleep 0.15\r")
            drain_until(m_fd, prompt, 5.0)
            os.write(m_fd, b"\r")
            drain_until(m_fd, prompt, 5.0)
            _wait_zombies_zero(p.pid)
            os.write(m_fd, b"exit 0\r")
            assert p.wait(timeout=4.0) == 0
        finally:
            os.close(m_fd)
            if p.poll() is None:
                p.kill()
                p.wait(timeout=3.0)
            shutil.rmtree(d, ignore_errors=True)

    # 4. bash --noediting -i reaps completed background jobs before next prompt.
    d, m_fd, p = _pty_session(shell_path, ["bash", "--norc", "--noediting", "-i"], {"PS1": "NE> "})
    try:
        drain_until(m_fd, b"NE> ", 5.0)
        os.write(m_fd, b"sleep 0.05 &\n")
        drain_until(m_fd, b"NE> ", 5.0)
        time.sleep(0.25)
        os.write(m_fd, b"\n")
        out_ne = drain_until(m_fd, b"NE> ", 5.0)
        assert b"Done" in out_ne, f"bash --noediting -i missed Done reap notice: {out_ne!r}"
        os.write(m_fd, b'echo JC"="$(jobs | wc -l | tr -d " ")\n')
        out_jc = drain_until(m_fd, b"JC=0", 5.0)
        assert b"JC=0" in out_jc, f"bash --noediting -i jobs not empty: {out_jc!r}"
        _wait_zombies_zero(p.pid)
        os.write(m_fd, b"exit 0\n")
        assert p.wait(timeout=4.0) == 0
    finally:
        os.close(m_fd)
        if p.poll() is None:
            p.kill()
            p.wait(timeout=3.0)
        shutil.rmtree(d, ignore_errors=True)

    # 5. Zsh zle -F callback calling zle -I prints line and redraws prompt cleanly below it.
    d, m_fd, p = _pty_session(shell_path, ["zsh", "-fi"], {"PS1": "ZF> ", "PROMPT": "ZF> "})
    try:
        drain_until(m_fd, b"ZF> ", 5.0)
        os.write(m_fd, b"exec 3< <(sleep 0.15; echo PING)\r")
        drain_until(m_fd, b"ZF> ", 5.0)
        os.write(m_fd, b'cb() { local l; read -r l <&$1; zle -F $1; zle -I; print -r -- "GOT:$l"; }\r')
        drain_until(m_fd, b"ZF> ", 5.0)
        os.write(m_fd, b"zle -F 3 cb\r")
        out_zf = drain_until(m_fd, b"GOT:PING", 5.0)
        idx_got = out_zf.find(b"GOT:PING")
        if b"ZF> " not in out_zf[idx_got + 8:]:
            out_zf += drain_until(m_fd, b"ZF> ", 5.0)
        idx_pmt = out_zf.find(b"ZF> ", idx_got + 8)
        assert idx_got >= 0 and idx_pmt > idx_got, f"zle -F zle -I lost prompt redraw: {out_zf!r}"
        os.write(m_fd, b"echo AFTER_CB\r")
        out_ac = drain_until(m_fd, b"AFTER_CB", 5.0)
        assert b"AFTER_CB" in out_ac
        os.write(m_fd, b"exit 0\r")
        assert p.wait(timeout=4.0) == 0
    finally:
        os.close(m_fd)
        if p.poll() is None:
            p.kill()
            p.wait(timeout=3.0)
        shutil.rmtree(d, ignore_errors=True)

    print("ok [parity_residuals]: Ctrl-Z/fg/bg (simple+pipe+subshell), zle -F+zle -I, CHLD $(...), --noediting reap, signal labels, coproc, time")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--shell",
        default="./osh-blood-release",
        help="Path to osh-blood binary",
    )
    args = parser.parse_args()
    shell_path = os.path.abspath(args.shell)
    if not os.path.exists(shell_path):
        print(f"SKIP/ERR: shell binary not found: {shell_path}", file=sys.stderr)
        return 2
    if not os.path.exists("/proc/self/stat"):
        print("SKIP: /proc not available on this OS")
        return 0

    tmpdir = tempfile.mkdtemp(prefix="osh_pty_jobctl_")
    master_fd, slave_fd = pty.openpty()
    proc = None
    try:
        def preexec() -> None:
            os.setsid()
            fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

        proc = subprocess.Popen(
            [shell_path, "sh", "-i"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            close_fds=True,
            preexec_fn=preexec,
        )
        os.close(slave_fd)
        slave_fd = -1
        shell_pid = proc.pid

        os.write(master_fd, b'echo READY"_"INIT\n')
        drain_until(master_fd, b"READY_INIT")

        idle_tpgid = read_tpgid(shell_pid)
        if idle_tpgid != shell_pid:
            raise AssertionError(
                f"idle shell tpgid={idle_tpgid} != shell_pid={shell_pid}"
            )
        print(f"ok [idle]: tpgid={idle_tpgid} == shell_pid={shell_pid}")

        probe_path = os.path.join(tmpdir, "probe.py")
        with open(probe_path, "w", encoding="utf-8") as f:
            f.write(
                "import os, sys, time\n"
                "info_path, go_path = sys.argv[1], sys.argv[2]\n"
                "with open(info_path, 'w', encoding='utf-8') as out:\n"
                "    out.write(f'{os.getpid()} {os.getpgrp()} {os.tcgetpgrp(0)}\\n')\n"
                "deadline = time.monotonic() + 5.0\n"
                "while not os.path.exists(go_path) and time.monotonic() < deadline:\n"
                "    time.sleep(0.01)\n"
            )

        cases = [
            ("normal_ext", "python3"),
            ("command_ext", "command python3"),
            ("exec_ext", "exec python3"),
        ]

        for label, prefix in cases:
            info_path = os.path.join(tmpdir, f"{label}.info")
            go_path = os.path.join(tmpdir, f"{label}.go")
            done_tag = f"DONE_{label}".encode("ascii")

            if label == "exec_ext":
                cmd = f'({prefix} {probe_path} {info_path} {go_path}); echo DONE"_{label}"\n'
            else:
                cmd = f'{prefix} {probe_path} {info_path} {go_path}; echo DONE"_{label}"\n'

            os.write(master_fd, cmd.encode("ascii"))
            raw_info = wait_file(info_path)
            fg_pid_s, fg_pgrp_s, fg_tcgetpgrp_s = raw_info.split()
            fg_pid, fg_pgrp, fg_tcgetpgrp = (
                int(fg_pid_s),
                int(fg_pgrp_s),
                int(fg_tcgetpgrp_s),
            )
            live_tpgid = read_tpgid(shell_pid)

            with open(go_path, "w", encoding="utf-8") as f:
                f.write("go\n")

            drain_until(master_fd, done_tag)
            after_tpgid = read_tpgid(shell_pid)
            reclaim_deadline = time.monotonic() + 0.5
            while after_tpgid != shell_pid and time.monotonic() < reclaim_deadline:
                time.sleep(0.01)
                after_tpgid = read_tpgid(shell_pid)

            if fg_pgrp == shell_pid:
                raise AssertionError(
                    f"[{label}] fg child stayed in shell pgrp {shell_pid}"
                )
            if live_tpgid != fg_pgrp:
                raise AssertionError(
                    f"[{label}] /proc tpgid={live_tpgid} != fg_pgrp={fg_pgrp} "
                    f"(fg_pid={fg_pid}, fg_tcgetpgrp={fg_tcgetpgrp}, shell_pid={shell_pid})"
                )
            if fg_tcgetpgrp != fg_pgrp:
                raise AssertionError(
                    f"[{label}] child tcgetpgrp(0)={fg_tcgetpgrp} != fg_pgrp={fg_pgrp}"
                )
            if after_tpgid != shell_pid:
                raise AssertionError(
                    f"[{label}] reclaimed tpgid={after_tpgid} != shell_pid={shell_pid}"
                )
            print(
                f"ok [{label}]: fg_pid={fg_pid} fg_pgrp={fg_pgrp} "
                f"live_tpgid={live_tpgid} reclaimed_tpgid={after_tpgid}"
            )

        os.write(master_fd, b"exit\n")
        rc = proc.wait(timeout=5)
        if rc != 0:
            raise AssertionError(f"shell exited with non-zero rc={rc}")
        test_zsh_disown_and_pre_prompt_reap(shell_path)
        test_parity_residuals(shell_path)
        print("PASS: 3/3 live PTY foreground tpgid checks + zsh disown/reap + parity residuals passed")
        return 0
    finally:
        if slave_fd >= 0:
            try:
                os.close(slave_fd)
            except OSError:
                pass
        try:
            os.close(master_fd)
        except OSError:
            pass
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
