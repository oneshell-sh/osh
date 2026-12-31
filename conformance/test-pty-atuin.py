#!/usr/bin/env python3
"""PTY regression and dogfood suite for Atuin history selection in `osh-blood zsh`.

Layer 1 (dependency-free, always runs):
  1. `bindkey_caret_dedup`: `bindkey -M emacs '^r'` / `'^[[A'` replace seeded keys
     without leaving duplicate entries, and `bindkey '^R'` reports `atuin-search`.
  2. `atuin_protocol_zle_i_reset_prompt_multiline_and_comptest`: immediate `zle -I`
     newline before external TUI output, multiline `zle reset-prompt` reclaim
     (`\x1b[3A\r\x1b[J`), `$zle_bracketed_paste[1]`, visible `accept-line` before
     OSC 133;C, and quiet `comptest`-style empty-BUFFER `zle -I` finish.
  3. `multiline_up_down_line_direct_and_inline`: direct `up-line`/`down-line`
     bindings and inline `zle up-line` from a `_atuin_up_search`-style widget.

Layer 2 (runs when `atuin` is installed on PATH):
  4. `real_atuin_inline_multiline_enter_accept`: compact inline mode (`inline_height=10`)
     with multiline prompt and `enter_accept=true`.
  5. `real_atuin_with_real_plugins_and_multiline_up_line`: real `zsh-autosuggestions`
     and `zsh-syntax-highlighting` (when present) + `atuin init zsh` + multiline
     command `Tab` + `Up` edit.
"""
from __future__ import annotations

import argparse
import errno
import fcntl
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

SGR_RE = re.compile(rb"\x1b\[[0-9;]*m")


def _strip_sgr(data: bytes) -> bytes:
    return SGR_RE.sub(b"", data)


def _spawn_pty(
    argv: list[str],
    env: dict[str, str],
    rows: int = 24,
    cols: int = 100,
    cwd: str | None = None,
) -> tuple[subprocess.Popen[bytes], int]:
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    def attach_ctty() -> None:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    proc = subprocess.Popen(
        argv,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=cwd,
        env=env,
        preexec_fn=attach_ctty,
        close_fds=True,
    )
    os.close(slave)
    return proc, master


def _drain(master: int, buf: bytearray, dur: float, dsr_row: int | None = None) -> None:
    end = time.monotonic() + dur
    while time.monotonic() < end:
        rem = max(0.005, min(0.04, end - time.monotonic()))
        r, _, _ = select.select([master], [], [], rem)
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            buf.extend(chunk)
            if dsr_row is not None and b"\x1b[6n" in chunk:
                os.write(master, f"\x1b[{dsr_row};3R".encode())


def _wait_for(
    master: int,
    buf: bytearray,
    needle: bytes,
    start: int = 0,
    timeout: float = 6.0,
    dsr_row: int | None = None,
) -> int:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        idx = buf.find(needle, start)
        if idx != -1:
            return idx + len(needle)
        _drain(master, buf, 0.04, dsr_row=dsr_row)
    idx = buf.find(needle, start)
    if idx != -1:
        return idx + len(needle)
    raise AssertionError(
        f"timeout waiting for {needle!r} from {start}; tail={bytes(buf[-1200:])!r}"
    )


def _close_pty(proc: subprocess.Popen[bytes] | None, master: int) -> None:
    if proc is not None:
        if proc.poll() is None:
            try:
                proc.wait(timeout=1.5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except OSError:
                    try:
                        proc.kill()
                    except OSError:
                        pass
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
    try:
        os.close(master)
    except OSError:
        pass


def _base_env(home: Path) -> dict[str, str]:
    env = os.environ.copy()
    env["HOME"] = str(home)
    env["ZDOTDIR"] = str(home)
    env["XDG_CONFIG_HOME"] = str(home / "cfg")
    env["XDG_DATA_HOME"] = str(home / "data")
    env["XDG_CACHE_HOME"] = str(home / "cache")
    env["XDG_STATE_HOME"] = str(home / "state")
    env["TERM"] = "xterm-256color"
    env.pop("OSH_TERM_INTEGRATION", None)
    env.pop("OSH_NO_RCS", None)
    return env


def test_bindkey_caret_dedup(shell: str) -> None:
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-bk-"))
    try:
        script = (
            "bindkey -M emacs '^r' atuin-search; "
            "bindkey -M emacs '^[[A' atuin-up-search; "
            "print -r -- \"QUERY_R=$(bindkey '^R')\"; "
            "print -r -- '---EMACS---'; "
            "bindkey -M emacs"
        )
        res = subprocess.run(
            [shell, "zsh", "-fc", script],
            env=_base_env(d),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=5.0,
            check=False,
        )
        assert res.returncode == 0, f"rc={res.returncode} out={res.stdout!r}"
        lines = res.stdout.splitlines()
        q_line = next((ln for ln in lines if ln.startswith("QUERY_R=")), "")
        assert q_line == 'QUERY_R="^R" atuin-search', (
            f"bindkey '^R' mismatch: got {q_line!r}; full={res.stdout!r}"
        )
        emacs_lines = lines[lines.index("---EMACS---") + 1 :]
        r_hits = [ln for ln in emacs_lines if ln.startswith(('"^R"', '"^r"'))]
        up_hits = [ln for ln in emacs_lines if ln.startswith('"^[[A"')]
        assert r_hits == ['"^R" atuin-search'], (
            f"expected single ^R binding in emacs map, got {r_hits!r}"
        )
        assert up_hits == ['"^[[A" atuin-up-search'], (
            f"expected single ^[[A binding in emacs map, got {up_hits!r}"
        )
    finally:
        shutil.rmtree(d, ignore_errors=True)


def test_atuin_protocol_zle_i_reset_prompt_multiline_and_comptest(shell: str) -> None:
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-proto-"))
    proc = None
    master = -1
    try:
        (d / ".zshrc").write_text(
            r"""
PROMPT=$'\nMP_LINE1\n> '

_pick_accept() {
    zle -I
    printf 'TUI_START\r\n' >/dev/tty
    zle reset-prompt
    RBUFFER=""
    LBUFFER="__atuin_accept__:echo BLOOD_PROTO_OK"
    LBUFFER="${LBUFFER#__atuin_accept__:}"
    printf '%s' "${zle_bracketed_paste[1]}" >/dev/tty
    zle accept-line
}
zle -N pick-accept _pick_accept
bindkey '^R' pick-accept

_quiet_finish() {
    zle -I
    printf 'QUIET_END' >/dev/tty
    BUFFER=""
    zle accept-line
}
zle -N quiet-finish _quiet_finish
bindkey '^Y' quiet-finish
""",
            encoding="utf-8",
        )
        proc, master = _spawn_pty([shell, "zsh", "-i"], _base_env(d))
        buf = bytearray()
        pos = _wait_for(master, buf, b"MP_LINE1")
        pos = _wait_for(master, buf, b"> ", start=pos)
        _drain(master, buf, 0.1)

        # 1. Immediate zle -I + multiline reset-prompt reclaim + ?2004h + visible accept-line.
        before = len(buf)
        os.write(master, b"\x12")
        pos = _wait_for(master, buf, b"BLOOD_PROTO_OK\r\n", start=before)
        pos = _wait_for(master, buf, b"> ", start=pos)
        pick_out = bytes(buf[before:])
        assert b"TUI_START" in pick_out, f"missing TUI_START: {pick_out!r}"
        pre_tui, after_tui = pick_out.split(b"TUI_START", 1)
        assert b"\n" in pre_tui, (
            f"zle -I did not emit newline before TUI output: {pre_tui!r}"
        )
        assert b"\x1b[3A\r\x1b[J" in after_tui, (
            f"reset-prompt did not reclaim 3 rows: {after_tui!r}"
        )
        assert b"\x1b[?2004h" in after_tui, (
            f"zle_bracketed_paste[1] missing ?2004h: {after_tui!r}"
        )
        plain = _strip_sgr(pick_out)
        cmd_idx = plain.find(b"echo BLOOD_PROTO_OK")
        osc_idx = plain.find(b"\x1b]133;C\x07")
        assert cmd_idx != -1 and osc_idx != -1 and cmd_idx < osc_idx, (
            f"selected cmd not visibly rendered before OSC 133;C: {pick_out!r}"
        )
        assert b"\x1b]133;C\x07BLOOD_PROTO_OK\r\n" in pick_out, (
            f"accept-line did not execute BLOOD_PROTO_OK: {pick_out!r}"
        )

        # 2. comptest-style empty BUFFER + zle -I + accept-line without reset-prompt stays quiet.
        before = len(buf)
        os.write(master, b"\x19")
        pos = _wait_for(master, buf, b"QUIET_END", start=before)
        pos = _wait_for(master, buf, b"MP_LINE1", start=pos)
        pos = _wait_for(master, buf, b"> ", start=pos)
        quiet_out = bytes(buf[before:])
        assert b"QUIET_END\x1b[?2004l" in quiet_out, (
            f"unexpected output between QUIET_END and raw restore: {quiet_out!r}"
        )

        os.write(master, b"exit 0\r")
        rc = proc.wait(timeout=4.0)
        assert rc == 0, f"osh exited {rc}; tail={bytes(buf[-800:])!r}"
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)


def test_multiline_up_down_line_direct_and_inline(shell: str) -> None:
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-ml-"))
    r1 = d / "ml1.txt"
    r2 = d / "ml2.txt"
    proc = None
    master = -1
    try:
        (d / ".zshrc").write_text(
            f"""
PROMPT='ML> '
ML1="{r1}"
ML2="{r2}"

_ml1_setup() {{
    BUFFER=$'echo L1\\necho L2'
    CURSOR=12
}}
_ml1_report() {{
    print -r -- "ML1:[$BUFFER]|C=[$CURSOR]" > "$ML1"
    BUFFER=""
    zle accept-line
}}
zle -N ml1-setup _ml1_setup
zle -N ml1-report _ml1_report
bindkey '^G' ml1-setup
bindkey '^P' up-line
bindkey '^N' down-line
bindkey '^T' ml1-report

_ml2_setup() {{
    BUFFER=$'echo LINE_A\\necho LINE_B'
    CURSOR=23
}}
_up_or_search() {{
    if [[ $BUFFER == *$'\\n'* ]]; then
        zle up-line
    fi
}}
_ml2_report() {{
    print -r -- "ML2:[$BUFFER]|C=[$CURSOR]" > "$ML2"
    BUFFER=""
    zle accept-line
}}
zle -N ml2-setup _ml2_setup
zle -N up-or-search _up_or_search
zle -N ml2-report _ml2_report
bindkey '^O' ml2-setup
bindkey '^[[A' up-or-search
bindkey '^K' ml2-report
""",
            encoding="utf-8",
        )
        proc, master = _spawn_pty([shell, "zsh", "-i"], _base_env(d))
        buf = bytearray()
        pos = _wait_for(master, buf, b"ML> ")
        _drain(master, buf, 0.1)

        # Direct up-line / down-line bindings.
        os.write(master, b"\x07")
        _drain(master, buf, 0.15)
        os.write(master, b"\x10X")
        _drain(master, buf, 0.1)
        os.write(master, b"\x0eY")
        _drain(master, buf, 0.1)
        os.write(master, b"\x14")
        end = time.monotonic() + 4.0
        while (not r1.exists() or r1.stat().st_size == 0) and time.monotonic() < end:
            _drain(master, buf, 0.05)
        got1 = r1.read_text(encoding="utf-8") if r1.exists() else ""
        assert got1 == "ML1:[echoX L1\necho YL2]|C=[15]\n", (
            f"direct up-line/down-line mismatch: got {got1!r}"
        )
        pos = _wait_for(master, buf, b"ML> ", start=pos)

        # Inline `zle up-line` from a _atuin_up_search-style user widget.
        os.write(master, b"\x0f")
        _drain(master, buf, 0.15)
        os.write(master, b"\x1b[A_ED")
        _drain(master, buf, 0.15)
        os.write(master, b"\x0b")
        end = time.monotonic() + 4.0
        while (not r2.exists() or r2.stat().st_size == 0) and time.monotonic() < end:
            _drain(master, buf, 0.05)
        got2 = r2.read_text(encoding="utf-8") if r2.exists() else ""
        assert got2 == "ML2:[echo LINE_A_ED\necho LINE_B]|C=[14]\n", (
            f"inline zle up-line mismatch: got {got2!r}"
        )

        os.write(master, b"exit 0\r")
        rc = proc.wait(timeout=4.0)
        assert rc == 0, f"osh exited {rc}; tail={bytes(buf[-800:])!r}"
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)


def _seed_atuin(env: dict[str, str], cmd: str) -> None:
    hid = subprocess.check_output(
        ["atuin", "history", "start", "--", cmd],
        env=env,
        text=True,
    ).strip()
    subprocess.run(
        ["atuin", "history", "end", "--exit", "0", "--duration", "1000", "--", hid],
        env=env,
        check=True,
    )


def _run_dsr_session(
    shell: str,
    env: dict[str, str],
    init_cmds: list[str],
    steps: list[tuple[bytes, float]],
    dsr_row: int = 5,
) -> list[bytes]:
    proc, master = _spawn_pty([shell, "zsh", "-fi"], env, rows=24, cols=100)
    buf = bytearray()
    try:
        _drain(master, buf, 0.35, dsr_row=dsr_row)
        pos = len(buf)
        for i, cmd in enumerate(init_cmds):
            mark = f"__AT_BL_{i}_{pos}__".encode()
            os.write(master, (cmd + "\r").encode())
            os.write(master, f"print -r -- {mark.decode()}\r".encode())
            pos = _wait_for(master, buf, mark, start=pos, timeout=6.0, dsr_row=dsr_row)
        _drain(master, buf, 0.15, dsr_row=dsr_row)
        out: list[bytes] = []
        for send_bytes, wait_sec in steps:
            before = len(buf)
            os.write(master, send_bytes)
            _drain(master, buf, wait_sec, dsr_row=dsr_row)
            out.append(bytes(buf[before:]))
        os.write(master, b"exit 0\r")
        proc.wait(timeout=4.0)
        assert proc.returncode == 0, f"osh exited {proc.returncode}; tail={bytes(buf[-1200:])!r}"
        return out
    finally:
        _close_pty(proc, master)


def test_real_atuin_inline_multiline_enter_accept(shell: str) -> None:
    if shutil.which("atuin") is None:
        return
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-inline-"))
    try:
        ac = d / "cfg" / "atuin"
        ac.mkdir(parents=True)
        (ac / "config.toml").write_text(
            'auto_sync = false\nupdate_check = false\nenter_accept = true\n'
            'style = "compact"\ninline_height = 10\n',
            encoding="utf-8",
        )
        env = dict(
            _base_env(d),
            ATUIN_CONFIG_DIR=str(ac),
            ATUIN_SESSION="01900000000070008000000000000101",
        )
        _seed_atuin(dict(os.environ, **env), "echo BLOOD_ATUIN_SEL_1")
        s = _run_dsr_session(
            shell,
            env,
            [r"PROMPT=$'\nBL_LINE1\n> '", 'eval "$(atuin init zsh)"'],
            [(b"\x12", 0.7), (b"BLOOD_ATUIN_SEL_1", 0.4), (b"\r", 0.7)],
        )
        pre_dsr = s[0].split(b"\x1b[6n", 1)[0]
        assert b"\n" in pre_dsr, (
            f"zle -I did not move below prompt before inline atuin: {s[0][:80]!r}"
        )
        assert b"\x1b[3A\r\x1b[J" in s[2], (
            f"inline atuin reset-prompt did not reclaim 3 rows: {s[2]!r}"
        )
        assert b"\x1b[?2004h" in s[2], (
            f"inline atuin did not re-enable bracketed paste: {s[2]!r}"
        )
        plain = _strip_sgr(s[2])
        ci = plain.find(b"echo BLOOD_ATUIN_SEL_1")
        oi = plain.find(b"\x1b]133;C\x07")
        assert ci != -1 and oi != -1 and ci < oi, (
            f"enter_accept=true hid selected cmd before OSC 133;C: {s[2]!r}"
        )
        assert b"\x1b]133;C\x07BLOOD_ATUIN_SEL_1\r\n" in s[2], (
            f"inline atuin selection did not execute: {s[2]!r}"
        )
    finally:
        shutil.rmtree(d, ignore_errors=True)


def test_real_atuin_with_real_plugins_and_multiline_up_line(shell: str) -> None:
    if shutil.which("atuin") is None:
        return
    home = Path.home()
    as_path = home / ".dotfiles/zsh-custom-plugins/zsh-autosuggestions/zsh-autosuggestions.zsh"
    sh_path = home / ".dotfiles/zsh-custom-plugins/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh"
    if not as_path.is_file() or not sh_path.is_file():
        return
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-plug-"))
    try:
        ac = d / "cfg" / "atuin"
        ac.mkdir(parents=True)
        (ac / "config.toml").write_text(
            "auto_sync = false\nupdate_check = false\nenter_accept = false\n",
            encoding="utf-8",
        )
        hist = d / "zsh_history"
        hist.write_text("echo BLOOD_ATUIN_SEL_1\n", encoding="utf-8")
        env = dict(
            _base_env(d),
            ATUIN_CONFIG_DIR=str(ac),
            ATUIN_SESSION="01900000000070008000000000000102",
        )
        senv = dict(os.environ, **env)
        _seed_atuin(senv, "echo BLOOD_ML_A\necho BLOOD_ML_B")
        _seed_atuin(senv, "echo BLOOD_ATUIN_SEL_1")
        init = [
            r"PROMPT=$'\nRP1\n> '",
            f'HISTFILE="{hist}"; HISTSIZE=50; SAVEHIST=50; fc -R',
            f'source "{as_path}"',
            f'source "{sh_path}"',
            'eval "$(atuin init zsh)"',
        ]
        # Test A: ghost text + Ctrl-R + Tab + Right + Enter.
        s = _run_dsr_session(
            shell,
            env,
            init,
            [
                (b"echo ", 0.45),
                (b"\x12", 0.7),
                (b"BLOOD_ATUIN_SEL_1", 0.4),
                (b"\t", 0.5),
                (b"\x1b[C", 0.35),
                (b"\r", 0.5),
            ],
        )
        assert b"BLOOD_ATUIN_SEL_1" in s[0], (
            f"real autosuggest ghost text missing: {s[0]!r}"
        )
        assert b"\x1b[3A\r\x1b[J" in s[3], (
            f"Tab return did not reclaim 3 multiline prompt rows: {s[3]!r}"
        )
        assert b"BLOOD_ATUIN_SEL_1BLOOD_ATUIN_SEL_1" not in s[5], (
            f"duplicated ghost suffix after atuin Tab+Right: {s[5]!r}"
        )
        assert b"\x1b]133;C\x07BLOOD_ATUIN_SEL_1\r\n" in s[5], (
            f"real-plugin atuin selection did not execute: {s[5]!r}"
        )

        # Test B: multiline command Tab + Up arrow (wrapped _atuin_up_search -> zle up-line) + edit.
        s = _run_dsr_session(
            shell,
            env,
            init,
            [
                (b"\x12", 0.7),
                (b"BLOOD_ML_A", 0.4),
                (b"\t", 0.5),
                (b"\x1b[A", 0.35),
                (b"_ED", 0.25),
                (b"\r", 0.6),
            ],
        )
        assert b"BLOOD_ML_A_ED\r\nBLOOD_ML_B\r\n" in s[5], (
            f"multiline Up arrow did not edit line 1: {s[5]!r}"
        )
    finally:
        shutil.rmtree(d, ignore_errors=True)


def _list_proc_fds(pid: int) -> dict[str, str]:
    try:
        return {
            fd: os.readlink(f"/proc/{pid}/fd/{fd}")
            for fd in sorted(os.listdir(f"/proc/{pid}/fd"))
        }
    except OSError:
        return {}


def test_atuin_survives_sigchld_and_sigwinch_while_open(shell: str) -> None:
    # Layer 1 (dependency-free): SIGCHLD + SIGWINCH arrive while widget is blocked in $(...).
    d = Path(tempfile.mkdtemp(prefix="osh-blood-atuin-sig-"))
    proc = None
    master = -1
    try:
        (d / ".zshrc").write_text(
            r"""
PROMPT='SIG> '

_sig_pick() {
    zle -I
    local output rc
    output=$(sleep 0.55; printf '__atuin_accept__:echo SIG_CMDSUBST_OK')
    rc=$?
    zle reset-prompt
    if (( rc == 0 )) && [[ -n $output ]]; then
        RBUFFER=""
        LBUFFER="${output#__atuin_accept__:}"
        zle accept-line
    else
        printf 'SIG_FAIL rc=%d out=%s\r\n' "$rc" "$output" >/dev/tty
    fi
}
zle -N sig-pick _sig_pick
bindkey '^R' sig-pick
""",
            encoding="utf-8",
        )
        proc, master = _spawn_pty([shell, "zsh", "-i"], _base_env(d))
        buf = bytearray()
        pos = _wait_for(master, buf, b"SIG> ")
        _drain(master, buf, 0.1)

        os.write(master, b"(sleep 0.2) &\r")
        pos = _wait_for(master, buf, b"SIG> ", start=pos)
        before = len(buf)
        os.write(master, b"\x12")
        _drain(master, buf, 0.3)
        os.kill(proc.pid, signal.SIGWINCH)
        _drain(master, buf, 0.6)
        seg = bytes(buf[before:])
        assert b"SIG_CMDSUBST_OK\r\n" in seg, (
            f"Layer 1 $(...) widget lost selection or status under SIGCHLD+SIGWINCH: {seg!r}"
        )
        os.write(master, b"exit 0\r")
        rc = proc.wait(timeout=4.0)
        assert rc == 0, f"osh exited {rc}; tail={bytes(buf[-800:])!r}"
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)

    # Layer 2 (when atuin is installed): real atuin Enter + Tab under SIGCHLD + SIGWINCH.
    if shutil.which("atuin") is None:
        return
    for enter_accept, label in ((True, "enter"), (False, "tab")):
        d2 = Path(tempfile.mkdtemp(prefix=f"osh-blood-atuin-sig-{label}-"))
        proc2 = None
        master2 = -1
        try:
            ac = d2 / "cfg" / "atuin"
            ac.mkdir(parents=True)
            (ac / "config.toml").write_text(
                f"auto_sync = false\nupdate_check = false\nenter_accept = {str(enter_accept).lower()}\n",
                encoding="utf-8",
            )
            env = dict(
                _base_env(d2),
                ATUIN_CONFIG_DIR=str(ac),
                ATUIN_SESSION=f"0190000000007000800000000000020{'1' if enter_accept else '2'}",
            )
            _seed_atuin(dict(os.environ, **env), "echo BLOOD_ATUIN_SIG_OK")
            proc2, master2 = _spawn_pty([shell, "zsh", "-fi"], env, rows=24, cols=100)
            buf2 = bytearray()
            _drain(master2, buf2, 0.35, dsr_row=5)
            os.write(master2, b'eval "$(atuin init zsh)"\r')
            _drain(master2, buf2, 0.45, dsr_row=5)
            os.write(master2, b"(sleep 0.25) &\r")
            _drain(master2, buf2, 0.08, dsr_row=5)
            before2 = len(buf2)
            os.write(master2, b"\x12")
            _drain(master2, buf2, 0.15, dsr_row=5)
            fds_before = _list_proc_fds(proc2.pid)
            assert "3" in fds_before and fds_before["3"].startswith("pipe:"), (
                f"[{label}] expected cmdsubst pipe on fd 3 before signals, got {fds_before!r}"
            )
            os.kill(proc2.pid, signal.SIGWINCH)
            _drain(master2, buf2, 0.35, dsr_row=5)
            fds_after = _list_proc_fds(proc2.pid)
            assert "3" in fds_after and fds_after["3"].startswith("pipe:"), (
                f"[{label}] cmdsubst pipe fd 3 closed after SIGCHLD+SIGWINCH: before={fds_before!r} after={fds_after!r}"
            )
            os.write(master2, b"BLOOD_ATUIN_SIG_OK")
            _drain(master2, buf2, 0.3, dsr_row=5)
            if enter_accept:
                os.write(master2, b"\r")
            else:
                os.write(master2, b"\t")
                _drain(master2, buf2, 0.4, dsr_row=5)
                os.write(master2, b"\r")
            _drain(master2, buf2, 0.6, dsr_row=5)
            seg2 = bytes(buf2[before2:])
            assert b"\x1b]133;C\x07BLOOD_ATUIN_SIG_OK\r\n" in seg2 or b"\r\nBLOOD_ATUIN_SIG_OK\r\n" in seg2, (
                f"[{label}] real atuin selection failed under SIGCHLD+SIGWINCH: {seg2[-800:]!r}"
            )
            os.write(master2, b"exit 0\r")
            rc2 = proc2.wait(timeout=4.0)
            assert rc2 == 0, f"[{label}] osh exited {rc2}; tail={bytes(buf2[-800:])!r}"
        finally:
            if master2 >= 0:
                _close_pty(proc2, master2)
            shutil.rmtree(d2, ignore_errors=True)


def test_zle_review_regressions(shell: str) -> None:
    # 1. bindkey ^^ -> 0x1e (^\^), \^ -> literal ^, ^  -> 0x00 (^@).
    bk = subprocess.run(
        [
            shell, "zsh", "-fc",
            'bindkey "^^" foo; bindkey "\\^" lit; bindkey "^ " mark; '
            'print -r -- "C=$(bindkey \\\\C-^)"; '
            'print -r -- "L=$(bindkey \\\\^)"; '
            'print -r -- "S=$(bindkey ^@)"',
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=5.0,
        check=False,
    )
    assert bk.returncode == 0, bk.stderr
    assert 'C="^\\^" foo' in bk.stdout, f"^^ decode mismatch: {bk.stdout!r}"
    assert 'L="\\^" lit' in bk.stdout, f"\\^ decode mismatch: {bk.stdout!r}"
    assert 'S="^@" mark' in bk.stdout, f"^  decode mismatch: {bk.stdout!r}"

    # 2. Stale trashed_rows cleared by intervening redisplay + inline NUMERIC/-n/boundary rc.
    d = Path(tempfile.mkdtemp(prefix="osh-blood-zle-rev-"))
    proc = None
    master = -1
    try:
        (d / ".zshrc").write_text(
            r"""
PROMPT='R> '
_inv_only() { zle -I; }
_inv_reset() { zle -I; zle reset-prompt; }
_num_probe() {
    BUFFER=$'abc\ndef\nghi'
    CURSOR=10
    NUMERIC=2
    zle up-line
    local c1=$CURSOR
    zle up-line -n 5
    local r2=$? c2=$CURSOR
    BUFFER=''
    zle up-line
    local r3=$?
    print -r -- "NP:${c1}:${r2}:${c2}:${r3}" >/dev/tty
    BUFFER=''
    zle accept-line
}
zle -N inv-only _inv_only
zle -N inv-reset _inv_reset
zle -N num-probe _num_probe
bindkey '^G' inv-only
bindkey '^T' inv-reset
bindkey '^Y' num-probe
""",
            encoding="utf-8",
        )
        proc, master = _spawn_pty([shell, "zsh", "-i"], _base_env(d))
        buf = bytearray()
        _wait_for(master, buf, b"R> ")
        _drain(master, buf, 0.1)

        os.write(master, b"\x07")
        _drain(master, buf, 0.15)
        os.write(master, b"\x1b[200~aaa\nbbb\nccc\x1b[201~")
        _drain(master, buf, 0.2)
        b1 = len(buf)
        os.write(master, b"\x14")
        _drain(master, buf, 0.2)
        seg1 = bytes(buf[b1:])
        assert b"\x1b[3A" in seg1, f"stale trashed_rows caused wrong reclaim: {seg1!r}"

        os.write(master, b"\x03")
        _drain(master, buf, 0.15)
        b2 = len(buf)
        os.write(master, b"\x19")
        _wait_for(master, buf, b"NP:", start=b2)
        _drain(master, buf, 0.15)
        seg2 = bytes(buf[b2:])
        assert b"NP:2:1:0:1" in seg2, f"inline up-line NUMERIC/-n/boundary mismatch: {seg2!r}"

        os.write(master, b"exit 0\r")
        proc.wait(timeout=4.0)
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--shell", default="./osh-blood-release")
    args = ap.parse_args()
    if not os.path.exists(args.shell):
        print(f"FAIL: shell binary not found: {args.shell}")
        return 1
    shell = os.path.abspath(args.shell)

    tests = [
        ("bindkey_caret_dedup", test_bindkey_caret_dedup),
        (
            "atuin_protocol_zle_i_reset_prompt_multiline_and_comptest",
            test_atuin_protocol_zle_i_reset_prompt_multiline_and_comptest,
        ),
        (
            "multiline_up_down_line_direct_and_inline",
            test_multiline_up_down_line_direct_and_inline,
        ),
        (
            "real_atuin_inline_multiline_enter_accept",
            test_real_atuin_inline_multiline_enter_accept,
        ),
        (
            "real_atuin_with_real_plugins_and_multiline_up_line",
            test_real_atuin_with_real_plugins_and_multiline_up_line,
        ),
        (
            "atuin_survives_sigchld_and_sigwinch_while_open",
            test_atuin_survives_sigchld_and_sigwinch_while_open,
        ),
        (
            "zle_review_regressions",
            test_zle_review_regressions,
        ),
    ]
    failed = 0
    for name, fn in tests:
        try:
            fn(shell)
            print(f"PASS [{name}]")
        except Exception as exc:
            failed += 1
            print(f"FAIL [{name}]: {exc}")
    if failed:
        print(f"FAIL: {failed}/{len(tests)} atuin PTY test(s) failed")
        return 1
    print(f"PASS: all {len(tests)} atuin PTY regressions passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
