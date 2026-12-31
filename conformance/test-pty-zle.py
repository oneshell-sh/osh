#!/usr/bin/env python3
"""Live PTY smoke test for `osh.zle` interactive prompt rendering and editing.

Verifies against `./osh-blood-release` (or `--shell <path>`):
  1. Runs `zsh -f -i` (with `OSH_NO_RCS=1`) so user rc files never block CI.
  2. Interactive prompt renders on a real PTY without emitting `\\x1b[2J` / `\\x1b[H`.
  3. Line-editing keys (arrows, backspace, Ctrl-A, Ctrl-E, Ctrl-U, Ctrl-L inline redisplay).
  4. Tab completion triggers cleanly without clearing the screen.
  5. Clean session exit via `exit`.
"""
from __future__ import annotations

import argparse
import fcntl
import os
import pty
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time


def set_winsize(fd: int, rows: int, cols: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def read_until_quiet(fd: int, timeout: float = 0.5, quiet: float = 0.15) -> bytes:
    buf = bytearray()
    deadline = time.monotonic() + timeout
    last_rx = time.monotonic()
    while time.monotonic() < deadline:
        wait = min(0.05, max(0.01, deadline - time.monotonic()))
        r, _, _ = select.select([fd], [], [], wait)
        if r:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
            last_rx = time.monotonic()
        elif buf and (time.monotonic() - last_rx) >= quiet:
            break
    return bytes(buf)


def wait_for_bytes(fd: int, needle: bytes, timeout: float = 2.0) -> bytes:
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if needle in buf:
            break
        wait = min(0.05, max(0.01, deadline - time.monotonic()))
        r, _, _ = select.select([fd], [], [], wait)
        if not r:
            continue
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def run_pty_zle_check(shell_path: str, mode: str, expect_ghost: bool = False) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix="osh-pty-zle-") as tmpdir:
        for name in ("alpha_one", "alpha_two", "beta_item"):
            with open(os.path.join(tmpdir, name), "w", encoding="utf-8") as fh:
                fh.write("x\n")

        master, slave = pty.openpty()
        set_winsize(slave, 24, 80)
        env = os.environ.copy()
        env["TERM"] = "xterm-256color"
        env["PS1"] = "ZLE> "
        env["HOME"] = tmpdir
        env["OSH_NO_RCS"] = "1"
        env["KEYTIMEOUT"] = "1"
        if mode == "zsh":
            args = [os.path.abspath(shell_path), "zsh", "-f", "-i"]
        elif mode == "bash":
            args = [os.path.abspath(shell_path), "bash", "--norc", "-i"]
        else:
            args = [os.path.abspath(shell_path), mode, "-i"]
        proc = subprocess.Popen(
            args,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=tmpdir,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave)
        transcript = bytearray()
        try:
            out0 = wait_for_bytes(master, b"ZLE>", timeout=3.0)
            transcript.extend(out0)
            if not out0:
                return False, "prompt did not render on PTY"

            # 1. Arrow-left edit: type `echo helo`, left, `l`, Ctrl-E, ` ok`, Enter
            os.write(master, b"echo helo\x1b[Dl\x05 ok\r")
            out1 = wait_for_bytes(master, b"hello ok", timeout=2.0)
            transcript.extend(out1)
            if b"hello ok" not in out1:
                return False, f"arrow/Ctrl-E edit failed: got {out1!r}"

            # 2. Backspace + Ctrl-U + Ctrl-L inline redisplay + echo after
            os.write(master, b"junk\x08\x15echo after\x0c\r")
            out2 = wait_for_bytes(master, b"after", timeout=2.0)
            transcript.extend(out2)
            if b"after" not in out2:
                return False, f"backspace/Ctrl-U/Ctrl-L edit failed: got {out2!r}"

            # 3. Live multi-column Tab completion menu: LCP -> highlight -> Right -> accept -> execute
            os.write(master, b"echo al\t")
            out3a = wait_for_bytes(master, b"alpha_two", timeout=2.0)
            transcript.extend(out3a)
            if b"alpha_" not in out3a or b"alpha_one" not in out3a or b"alpha_two" not in out3a:
                return False, f"Tab completion menu failed to render candidates: got {out3a!r}"

            os.write(master, b"\t")
            out3b = wait_for_bytes(master, b"\x1b[7malpha_one\x1b[0m", timeout=2.0)
            transcript.extend(out3b)
            if b"\x1b[7malpha_one\x1b[0m" not in out3b:
                return False, f"Tab menu did not highlight first candidate: got {out3b!r}"

            os.write(master, b"\x1b[C")
            out3c = wait_for_bytes(master, b"\x1b[7malpha_two\x1b[0m", timeout=2.0)
            transcript.extend(out3c)
            if b"\x1b[7malpha_two\x1b[0m" not in out3c:
                return False, f"Right arrow did not move menu highlight: got {out3c!r}"

            os.write(master, b"\r")
            out3d = read_until_quiet(master, timeout=0.6, quiet=0.15)
            transcript.extend(out3d)
            if b"echo alpha_two" not in out3d:
                return False, f"Enter did not accept selected candidate: got {out3d!r}"

            os.write(master, b"\r")
            out3e = wait_for_bytes(master, b"alpha_two\r\n", timeout=2.0)
            transcript.extend(out3e)
            if b"alpha_two" not in out3e:
                return False, f"second Enter did not execute accepted line: got {out3e!r}"

            # 4. Also verify explicit inline redisplay via Ctrl-L keeps prompt alive.
            os.write(master, b"echo redisplay_ok\x0c\r")
            out4a = wait_for_bytes(master, b"redisplay_ok", timeout=2.0)
            transcript.extend(out4a)
            if b"redisplay_ok" not in out4a:
                return False, f"inline Ctrl-L redisplay failed: got {out4a!r}"

            # 5. History ghost-text suggestion sanity (must stay inline, zero clear-screen).
            os.write(master, b"echo ghost_demo\r")
            out5a = wait_for_bytes(master, b"ghost_demo", timeout=2.0)
            transcript.extend(out5a)
            os.write(master, b"echo gh")
            out5g = read_until_quiet(master, timeout=0.6, quiet=0.15)
            transcript.extend(out5g)
            if expect_ghost and b"\x1b[90m" not in out5g:
                return False, f"expected dim ANSI ghost text ESC[90m after history prefix: got {out5g!r}"
            os.write(master, b"\x1b[C\r")
            out5b = read_until_quiet(master, timeout=0.6, quiet=0.15)
            transcript.extend(out5b)
            if expect_ghost and b"ghost_demo" not in out5b:
                return False, f"Right arrow did not accept ghost suggestion: got {out5b!r}"

            # 6. Live PTY KillRing: Ctrl-A, Ctrl-K, Ctrl-Y, execute.
            os.write(master, b"echo kill_yank_ok\x01\x0b\x19\r")
            out6 = wait_for_bytes(master, b"kill_yank_ok\r\n", timeout=2.0)
            transcript.extend(out6)
            if b"kill_yank_ok" not in out6:
                return False, f"live Ctrl-K/Ctrl-Y kill ring failed: got {out6!r}"

            # 7. Live PTY bracketed-paste: embedded newline must NOT submit early.
            os.write(master, b"\x1b[200~echo bp_one\n#bp_two\x1b[201~")
            out7a = read_until_quiet(master, timeout=0.5, quiet=0.15)
            transcript.extend(out7a)
            if b"echo bp_one\r\n#bp_two" not in out7a or b"\r\nbp_one\r\n" in out7a:
                return False, f"bracketed paste did not stay verbatim without executing: got {out7a!r}"
            os.write(master, b"\x15echo bp_safe_ok\r")
            out7b = wait_for_bytes(master, b"bp_safe_ok\r\n", timeout=2.0)
            transcript.extend(out7b)
            if b"bp_safe_ok" not in out7b:
                return False, f"shell did not recover after bracketed paste: got {out7b!r}"

            # 8. SSH/Mosh fragmented bracketed paste across keytimeout gaps + 1 MiB paste cap.
            for frag in (b"\x1b[200~echo frag_one", b"\n#frag_two", b"\x1b[", b"201~"):
                os.write(master, frag)
                time.sleep(0.06)
            out8a = read_until_quiet(master, timeout=0.5, quiet=0.15)
            transcript.extend(out8a)
            if b"echo frag_one\r\n#frag_two" not in out8a or b"\r\nfrag_one\r\n" in out8a:
                return False, f"fragmented bracketed paste flushed or executed early: got {out8a!r}"
            os.write(master, b"\r")
            out8b = wait_for_bytes(master, b"frag_one\r\n", timeout=2.0)
            transcript.extend(out8b)
            if b"frag_one\r\n" not in out8b:
                return False, f"fragmented bracketed paste did not submit cleanly: got {out8b!r}"

            payload = b"\x1b[200~pcap='" + (b"a" * (1_048_576 + 4096)) + b"\x1b[201~'"
            off = 0
            while off < len(payload):
                r, w, _ = select.select([master], [master], [], 0.05)
                if r:
                    try:
                        transcript.extend(os.read(master, 65536))
                    except OSError:
                        break
                if w:
                    off += os.write(master, payload[off:off + 16384])
            transcript.extend(read_until_quiet(master, timeout=0.6, quiet=0.15))
            os.write(master, b'\recho "PCAP_""LEN=${#pcap}"\r')
            out8c = wait_for_bytes(master, b"PCAP_LEN=", timeout=3.0)
            transcript.extend(out8c)
            out8c_tail = read_until_quiet(master, timeout=0.4, quiet=0.1)
            transcript.extend(out8c_tail)
            m_cap = re.search(rb"PCAP_LEN=(\d+)", out8c + out8c_tail)
            if not m_cap or int(m_cap.group(1)) > 1_048_576 or int(m_cap.group(1)) < 1_048_500:
                return False, f"1 MiB paste cap mismatch: got {(out8c + out8c_tail)[-200:]!r}"

            # 9. Long CSI (>= 64 bytes DA1) + OSC 11 + DCS drain without leaking into buffer.
            long_da1 = b"\x1b[?62;" + b";".join(str(i).encode("ascii") for i in range(1, 25)) + b"c"
            assert len(long_da1) >= 64
            os.write(
                master,
                long_da1 + b"\x1b]11;rgb:0000/0000/0000\x07\x1bP1+r5443=0\x1b\\echo csi_drain_ok\r",
            )
            out9 = wait_for_bytes(master, b"csi_drain_ok\r\n", timeout=2.0)
            transcript.extend(out9)
            if b"csi_drain_ok\r\n" not in out9:
                return False, f"long CSI/OSC/DCS drain leaked or corrupted input: got {out9!r}"

            # 10. Kitty CSI u and modifyOtherKeys matrix + :3 release ignore.
            kitty_cases = [
                (b"echo abc\x1b[D\x1b[D\x1b[D1\x1b[101;5u2\r", b"1abc2\r\n", "kitty Ctrl+E"),
                (b"echo abc\x1b[D\x1b[D\x1b[D1\x1b[27;5;101~2\r", b"1abc2\r\n", "modifyOtherKeys Ctrl+E"),
                (b"abc\x1b[97;5uecho X\r", b"Xabc\r\n", "kitty Ctrl+A"),
                (b"echo aa bb\x1b[98;3uX\r", b"aa Xbb\r\n", "kitty Alt+b"),
                (b"echo se_one\x1b[13;2u#se_two\r", b"se_one\r\n", "kitty Shift+Enter multiline"),
                (b"echo ce_ok\x1b[13;5u", b"ce_ok\r\n", "kitty Ctrl+Enter submit"),
                (b"echo rel_\x1b[120;1:3u\x1b[101;5:3uok\r", b"rel_ok\r\n", "kitty :3 release ignored"),
            ]
            for seq, want, label in kitty_cases:
                os.write(master, seq)
                out_k = wait_for_bytes(master, want, timeout=2.0)
                transcript.extend(out_k)
                if want not in out_k:
                    return False, f"{label} failed: want {want!r}, got {out_k!r}"

            # 11. Ctrl-O (operate-and-get-next) in zsh mode.
            if mode == "zsh":
                os.write(master, b"echo opn_one\r")
                transcript.extend(wait_for_bytes(master, b"opn_one\r\n", timeout=2.0))
                os.write(master, b"echo opn_two\r")
                transcript.extend(wait_for_bytes(master, b"opn_two\r\n", timeout=2.0))
                os.write(master, b"echo opn_three\r")
                transcript.extend(wait_for_bytes(master, b"opn_three\r\n", timeout=2.0))
                os.write(master, b"\x1b[A\x1b[A\x0f")
                out11a = wait_for_bytes(master, b"echo opn_three", timeout=2.0)
                transcript.extend(out11a)
                if b"opn_two\r\n" not in out11a:
                    return False, f"Ctrl-O did not submit recalled line: got {out11a!r}"
                if b"echo opn_three" not in out11a:
                    return False, f"Ctrl-O did not prefill next history line: got {out11a!r}"
                os.write(master, b"\r")
                out11c = wait_for_bytes(master, b"opn_three\r\n", timeout=2.0)
                transcript.extend(out11c)
                if b"opn_three\r\n" not in out11c:
                    return False, f"Ctrl-O prefilled line did not submit on Enter: got {out11c!r}"

            # 12. Clean exit
            os.write(master, b"exit\r")
            out4 = read_until_quiet(master, timeout=1.0, quiet=0.2)
            transcript.extend(out4)
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=1.0)
                return False, "shell did not exit cleanly after exit"

            raw = bytes(transcript)
            if b"\r\r\n" in raw:
                return False, "ONLCR regression: raw PTY transcript contains \\r\\r\\n"
            if b"\x1b[2J" in raw or b"\x1b[H" in raw:
                return False, "inline redisplay emitted forbidden clear-screen ESC[2J/ESC[H"
            return True, "ok (prompt, arrows, ctrl-a/e/u/l/k/y/o, backspace, fragmented/1MiB paste, long CSI/DA1, Kitty CSI u, ONLCR, tab menu)"
        finally:
            try:
                os.close(master)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=1.0)


def run_starship_width_check(shell_path: str) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix="osh-pty-starship-") as tmpdir:
        master, slave = pty.openpty()
        set_winsize(slave, 24, 80)
        env = os.environ.copy()
        env["TERM"] = "xterm-256color"
        env["PS1"] = "❯ "
        env["HOME"] = tmpdir
        env["OSH_NO_RCS"] = "1"
        proc = subprocess.Popen(
            [os.path.abspath(shell_path), "zsh", "-f", "-i"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=tmpdir,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave)
        try:
            p0 = wait_for_bytes(master, "❯ ".encode("utf-8"), timeout=3.0)
            if "❯ ".encode("utf-8") not in p0:
                return False, f"Starship prompt did not render: {p0!r}"
            os.write(master, b"abc\x01")
            out_a = wait_for_bytes(master, b"\r\x1b[2C", timeout=2.0)
            if b"\r\x1b[3C" in out_a or b"\r\x1b[2C" not in out_a:
                return False, f"Starship U+276F Ctrl+A cursor col mismatch (expected ESC[2C): {out_a!r}"
            os.write(master, b"\x05")
            out_e = wait_for_bytes(master, b"\r\x1b[5C", timeout=2.0)
            if b"\r\x1b[5C" not in out_e:
                return False, f"Starship U+276F Ctrl+E cursor col mismatch (expected ESC[5C): {out_e!r}"
            os.write(master, b"\x15exit\r")
            proc.wait(timeout=2.0)
            return True, "ok (Starship U+276F Ctrl+A col 2, Ctrl+E col 5)"
        finally:
            try:
                os.close(master)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=1.0)


def run_default_bindkey_check(shell_path: str) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix="osh-pty-bindkey-") as tmpdir:
        with open(os.path.join(tmpdir, ".zshrc"), "w", encoding="utf-8") as f:
            f.write("PROMPT='BK> '\n")
        master, slave = pty.openpty()
        set_winsize(slave, 24, 100)
        env = os.environ.copy()
        env["TERM"] = "xterm-256color"
        env["ZDOTDIR"] = tmpdir
        env.pop("OSH_NO_RCS", None)
        proc = subprocess.Popen(
            [os.path.abspath(shell_path), "zsh", "-i"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=tmpdir,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave)
        try:
            p0 = wait_for_bytes(master, b"BK> ", timeout=3.0)
            if b"BK> " not in p0:
                return False, f"bindkey prompt timeout: {p0!r}"
            os.write(
                master,
                b'bindkey "^E"; bindkey "^A"; bindkey "^R"; bindkey "^K"; bindkey "^U"; bindkey "^W"; bindkey "^O"; echo __BK_DONE__\r',
            )
            out = wait_for_bytes(master, b"__BK_DONE__\r\n", timeout=3.0)
            out += read_until_quiet(master, timeout=0.3, quiet=0.1)
            text = out.decode("utf-8", errors="replace")
            if "undefined-key" in text:
                return False, f"default bindkey returned undefined-key: {text!r}"
            expected = [
                ('"^E"', "end-of-line"),
                ('"^A"', "beginning-of-line"),
                ('"^R"', "history-incremental-search-backward"),
                ('"^K"', "kill-line"),
                ('"^U"', "kill-whole-line"),
                ('"^W"', "backward-kill-word"),
            ]
            for key_label, widget in expected:
                if widget not in text:
                    return False, f"missing default binding {key_label} -> {widget}: {text!r}"
            if "accept-line-and-down-history" not in text and "operate-and-get-next" not in text:
                return False, f'missing default binding "^O" -> accept-line-and-down-history: {text!r}'
            os.write(master, b"exit\r")
            proc.wait(timeout=2.0)
            return True, "ok (default ^E/^A/^R/^K/^U/^W/^O bindkey queries)"
        finally:
            try:
                os.close(master)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=1.0)


def run_bash_read_e_tty_edit_check(shell_path: str) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix="osh-pty-reade-") as tmpdir:
        master, slave = pty.openpty()
        set_winsize(slave, 24, 100)
        env = os.environ.copy()
        env["TERM"] = "xterm-256color"
        env["PS1"] = "RE> "
        env["HOME"] = tmpdir
        proc = subprocess.Popen(
            [os.path.abspath(shell_path), "bash", "--norc", "-i"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=tmpdir,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave)
        try:
            p0 = wait_for_bytes(master, b"RE> ", timeout=3.0)
            if b"RE> " not in p0:
                return False, f"bash read -e prompt timeout: {p0!r}"

            cases = [
                (b"\x7f\x7fp!\r", b"VAL=help!\r\n", "read -e backspace+insert"),
                (b"\x08\x08\x1b[DX\r", b"VAL=heXl\r\n", "read -e BS+Left+insert"),
            ]
            for keys, want, label in cases:
                os.write(master, b'read -e -p "IN> " -i "hello" val; printf "VAL=%s\\n" "$val"\r')
                out_in = wait_for_bytes(master, b"IN> hello", timeout=3.0)
                if b"IN> hello" not in out_in:
                    return False, f"{label}: did not render 'IN> hello': {out_in!r}"
                os.write(master, keys)
                out_val = wait_for_bytes(master, want, timeout=3.0)
                if want not in out_val:
                    return False, f"{label}: want {want!r}, got {out_val!r}"
                p_next = wait_for_bytes(master, b"RE> ", timeout=2.0)
                if b"RE> " not in p_next and b"RE> " not in out_val:
                    return False, f"{label}: prompt did not return after read -e: {out_val + p_next!r}"

            os.write(master, b"exit\r")
            proc.wait(timeout=2.0)
            return True, "ok (bash read -e -p -i tty_edit cases 1 & 2)"
        finally:
            try:
                os.close(master)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=1.0)


def run_prompt_interrupt_check(shell_path: str) -> tuple[bool, str]:
    """Interrupt a real foreground substitution, synchronized by its stderr marker."""
    shell = os.path.abspath(shell_path)
    fallback = b"# " if os.geteuid() == 0 else b"$ "
    with tempfile.TemporaryDirectory(prefix="osh-prompt-") as home:
        with open(os.path.join(home, "prompt"), "w") as f:
            f.write("""if test -f armed; then
    rm armed
    printf PARTIAL
    echo INTERRUPT_HERE >&2
    exec sleep 4
fi
printf READY
""")
        with open(os.path.join(home, "later"), "w") as f:
            f.write("echo called >> calls\n")
        for label, left, right, expected in (
            ("external", "$(sh ./prompt)$(sh ./later)", "$(sh ./later)", fallback),
            ("or-list", "$(sh ./prompt || sh ./later)", "", fallback),
            ("backticks", "`sh ./prompt`$(sh ./later)", "", fallback),
            ("compound", "$(printf prefix; sh ./prompt)$(sh ./later)", "", fallback),
            ("continuation", "READY", "", b"> "),
            ("right", "LEFT", "$(sh ./prompt)$(sh ./later)", b"LEFT"),
        ):
            with open(os.path.join(home, ".zshrc"), "w") as f:
                f.write("PS2='$(sh ./prompt)$(sh ./later)'\n")
                f.write(f"setopt promptsubst\nPROMPT='{left}'\nRPROMPT='{right}'\n")
            pid, fd = pty.fork()
            if pid == 0:
                os.chdir(home)
                set_winsize(0, 24, 80)
                os.execve(shell, [shell, "zsh", "-i"], {
                    "HOME": home, "ZDOTDIR": home, "TERM": "xterm-256color",
                    "PATH": "/usr/bin:/bin",
                })
            try:
                if b"READY" not in read_until_quiet(fd, 2):
                    return False, f"{label}: missing initial prompt"
                open(os.path.join(home, "calls"), "w").close()
                if label == "continuation":
                    open(os.path.join(home, "armed"), "w").close()
                    os.write(fd, b"if true; then\r")
                else:
                    os.write(fd, b"touch armed; false\r")
                if b"INTERRUPT_HERE" not in wait_for_bytes(fd, b"INTERRUPT_HERE"):
                    return False, f"{label}: substitution did not start"
                os.write(fd, b"\x03")
                frame = read_until_quiet(fd, 2)
                if expected not in frame or b"PARTIAL" in frame or b"prefix" in frame:
                    return False, f"{label}: expected {expected!r}, got {frame!r}"
                if os.stat(os.path.join(home, "calls")).st_size:
                    return False, f"{label}: later substitution ran after cancellation"
                if label == "continuation":
                    os.write(fd, b"echo STATUS=1 > proof; fi\r")
                else:
                    os.write(fd, b"echo STATUS=$? > proof\r")
                if b"READY" not in read_until_quiet(fd, 2):
                    return False, f"{label}: next prompt did not recover"
                with open(os.path.join(home, "proof")) as f:
                    if f.read().strip() != "STATUS=1":
                        return False, f"{label}: previous command status lost"
                if label == "external":
                    with open(os.path.join(home, "status"), "w") as f:
                        f.write("exit 130\n")
                    for raw in ("", "$(true)", "$(false)", "$(sh ./status)"):
                        os.write(fd, f"RPROMPT=''; PROMPT='{raw}'\r".encode())
                        result = read_until_quiet(fd, 1)
                        if not result or fallback in result or b"READY" in result:
                            return False, f"unexpected fallback for {raw!r}: {result!r}"
                    os.write(fd, b"echo done > checked\r")
                    read_until_quiet(fd, 1)
                    if not os.path.exists(os.path.join(home, "checked")):
                        return False, "empty prompts stopped accepting input"
            finally:
                os.write(fd, b"exit\r")
                os.close(fd)
                os.waitpid(pid, 0)
    return True, "cancelled partial prompts, skipped later substitutions and recovered"


def run_bash_prompt_parity_check(shell_path: str) -> tuple[bool, str]:
    """Verify Bash PS1 promptvars SIGINT cancellation, shopt -u promptvars, and Zsh var isolation."""
    shell = os.path.abspath(shell_path)
    fallback = b"# " if os.geteuid() == 0 else b"$ "
    with tempfile.TemporaryDirectory(prefix="osh-bash-prompt-") as home:
        with open(os.path.join(home, "prompt"), "w") as f:
            f.write(
                "if test -f armed; then\n"
                "  rm armed\n"
                "  touch check_later\n"
                "  echo INTERRUPT_HERE >&2\n"
                "  exec sleep 4\n"
                "fi\n"
                "rm -f check_later\n"
                "printf READY\n"
            )
        with open(os.path.join(home, "later"), "w") as f:
            f.write("test -f check_later && echo called >> calls\n")
        env = {
            "HOME": home,
            "TERM": "xterm-256color",
            "PATH": "/usr/bin:/bin",
            "PROMPT": "ZSH_PROMPT_LEAK",
            "RPROMPT": "ZSH_RPROMPT_LEAK",
        }
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(home)
            set_winsize(0, 24, 80)
            os.execve(shell, [shell, "bash", "--norc", "-i"], env)
        try:
            init = read_until_quiet(fd, 2)
            if b"ZSH_PROMPT_LEAK" in init or b"ZSH_RPROMPT_LEAK" in init:
                return False, f"bash leaked zsh PROMPT/RPROMPT: {init!r}"
            os.write(fd, b"PS1='$(sh ./prompt)$(sh ./later)> '\r")
            if b"READY>" not in wait_for_bytes(fd, b"READY>", timeout=3.0):
                return False, "bash missing READY> prompt"
            open(os.path.join(home, "calls"), "w").close()
            os.write(fd, b"touch armed; false\r")
            if b"INTERRUPT_HERE" not in wait_for_bytes(fd, b"INTERRUPT_HERE", timeout=3.0):
                return False, "bash prompt subst did not start"
            os.write(fd, b"\x03")
            after = read_until_quiet(fd, 1.5)
            if fallback not in after:
                return False, f"bash missing fallback prompt after SIGINT: {after!r}"
            with open(os.path.join(home, "calls")) as f:
                if f.read():
                    return False, "bash trailing $(sh ./later) ran after SIGINT"
            # Explicit shopt -u promptvars must keep $(...) literal.
            with open(os.path.join(home, "later"), "w") as f:
                f.write("echo called >> calls\n")
            open(os.path.join(home, "calls"), "w").close()
            os.write(fd, b"shopt -u promptvars; PS1='$(sh ./later)LIT> '\r")
            if b"LIT>" not in wait_for_bytes(fd, b"LIT>", timeout=3.0):
                return False, "bash missing LIT> prompt with promptvars off"
            with open(os.path.join(home, "calls")) as f:
                if f.read():
                    return False, "bash executed $(sh ./later) with promptvars off"
        finally:
            os.write(fd, b"exit\r")
            os.close(fd)
            os.waitpid(pid, 0)
    return True, "ok (bash promptvars SIGINT, shopt -u promptvars, Zsh var isolation)"


def run_posix_prompt_parity_check(shell_path: str) -> tuple[bool, str]:
    """Verify POSIX sh PS1 $VAR expansion, literal %n, Zsh isolation, and SIGINT cancellation."""
    shell = os.path.abspath(shell_path)
    fallback = b"# " if os.geteuid() == 0 else b"$ "
    with tempfile.TemporaryDirectory(prefix="osh-sh-prompt-") as home:
        with open(os.path.join(home, "prompt"), "w") as f:
            f.write(
                "if test -f armed; then\n"
                "  rm armed\n"
                "  touch check_later\n"
                "  echo INTERRUPT_HERE >&2\n"
                "  exec sleep 4\n"
                "fi\n"
                "rm -f check_later\n"
                "printf READY\n"
            )
        with open(os.path.join(home, "later"), "w") as f:
            f.write("test -f check_later && echo called >> calls\n")
        env = {
            "HOME": home,
            "TERM": "xterm-256color",
            "PATH": "/usr/bin:/bin",
            "TAG": "POSIXTAG",
            "PROMPT": "ZSH_PROMPT_LEAK",
            "RPROMPT": "ZSH_RPROMPT_LEAK",
            "PROMPT2": "ZSH_PROMPT2_LEAK",
        }
        for applet in ("sh", "dash"):
            pid, fd = pty.fork()
            if pid == 0:
                os.chdir(home)
                set_winsize(0, 24, 80)
                os.execve(shell, [shell, applet, "-i"], env)
            try:
                init = read_until_quiet(fd, 2)
                if b"ZSH_PROMPT_LEAK" in init or b"ZSH_RPROMPT_LEAK" in init:
                    return False, f"{applet} leaked zsh PROMPT/RPROMPT: {init!r}"
                precmd_probe = os.path.join(home, "precmd_ran")
                if os.path.exists(precmd_probe):
                    os.remove(precmd_probe)
                os.write(fd, b"precmd() { touch precmd_ran; }; PS1='$TAG %n> '\r")
                if b"POSIXTAG %n> " not in wait_for_bytes(fd, b"POSIXTAG %n> ", timeout=3.0):
                    return False, f"{applet} missing expanded $TAG and literal %n prompt"
                if os.path.exists(precmd_probe):
                    return False, f"{applet} leaked zsh precmd hook"
                os.write(fd, b"PS1='$(sh ./prompt)$(sh ./later)> '\r")
                if b"READY>" not in wait_for_bytes(fd, b"READY>", timeout=3.0):
                    return False, f"{applet} missing READY> prompt"
                open(os.path.join(home, "calls"), "w").close()
                os.write(fd, b"touch armed; false\r")
                if b"INTERRUPT_HERE" not in wait_for_bytes(fd, b"INTERRUPT_HERE", timeout=3.0):
                    return False, f"{applet} prompt subst did not start"
                os.write(fd, b"\x03")
                after = read_until_quiet(fd, 1.5)
                if fallback not in after:
                    return False, f"{applet} missing fallback prompt after SIGINT: {after!r}"
                with open(os.path.join(home, "calls")) as f:
                    if f.read():
                        return False, f"{applet} trailing $(sh ./later) ran after SIGINT"
            finally:
                os.write(fd, b"exit\r")
                os.close(fd)
                os.waitpid(pid, 0)
    return True, "ok (sh+dash $VAR expansion, literal %n, Zsh isolation, SIGINT cancellation)"


def run_preexec_title_check(shell_path: str) -> tuple[bool, str]:
    """Verify interactive Zsh preexec passes 3 args and print -Pn strips :q escapes."""
    shell = os.path.abspath(shell_path)
    with tempfile.TemporaryDirectory(prefix="osh-preexec-") as home:
        env = {
            "HOME": home,
            "ZDOTDIR": home,
            "TERM": "xterm-256color",
            "PATH": "/usr/bin:/bin",
        }
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(home)
            set_winsize(0, 24, 80)
            os.execve(shell, [shell, "zsh", "-f", "-i"], env)
        try:
            read_until_quiet(fd, 1.5)
            os.write(fd, b'preexec() { printf "P:%s|%s|%s\\n" "$1" "$2" "$3" > pre; }\r')
            read_until_quiet(fd, 1.0)
            os.write(fd, b'echo ok_title\r')
            if b"ok_title" not in wait_for_bytes(fd, b"ok_title", timeout=3.0):
                return False, "preexec command did not run"
            time.sleep(0.15)
            with open(os.path.join(home, "pre")) as f:
                got = f.read().strip()
            if got != "P:echo ok_title|echo ok_title|echo ok_title":
                return False, f"expected 3-arg preexec, got {got!r}"
            os.write(fd, b'alias ll="echo ALIAS_OK"; alias -g G="GLOB_OK"\r')
            read_until_quiet(fd, 0.8)
            os.write(fd, b"ll G\r")
            if b"ALIAS_OK GLOB_OK" not in wait_for_bytes(fd, b"ALIAS_OK GLOB_OK", timeout=3.0):
                return False, "alias ll G did not run"
            time.sleep(0.15)
            with open(os.path.join(home, "pre")) as f:
                got_alias = f.read().strip()
            if got_alias != "P:ll G|echo ALIAS_OK GLOB_OK|echo ALIAS_OK GLOB_OK":
                return False, f"expected alias-expanded preexec args, got {got_alias!r}"
            os.write(fd, b"if true; then\rll\rfi\r")
            if b"ALIAS_OK" not in wait_for_bytes(fd, b"ALIAS_OK", timeout=3.0):
                return False, "multiline alias command did not run"
            time.sleep(0.15)
            with open(os.path.join(home, "pre")) as f:
                got_ml = f.read().strip()
            if not got_ml.startswith("P:if true; then\nll\nfi") or "|if true; then echo ALIAS_OK; fi|if true; then\necho ALIAS_OK\nfi" not in got_ml:
                return False, f"expected raw $1 and expanded $2/$3 for multiline preexec, got {got_ml!r}"
            os.write(fd, b't() { print -Pn "\\e]2;${2:q}\\a"; }; t agy "%100>...>agy --foo%<<" > osc\r')
            read_until_quiet(fd, 1.0)
            with open(os.path.join(home, "osc"), "rb") as f:
                osc = f.read()
            if osc != b"\x1b]2;agy --foo\x07":
                return False, f"expected clean OSC 2 title, got {osc!r}"
        finally:
            os.write(fd, b"exit\r")
            os.close(fd)
            os.waitpid(pid, 0)
    return True, "ok (3-arg preexec and clean OSC 2 :q prompt title)"


def run_multiline_redraw_and_paste_check(shell: str) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory() as home:
        env = os.environ.copy()
        env["HOME"] = home
        env["ZDOTDIR"] = home
        env["TERM"] = "xterm-256color"
        env["PS1"] = "\nheader-line\n> "
        pid, fd = pty.fork()
        if pid == 0:
            os.execve(shell, [shell, "zsh", "-f", "-i"], env)
        try:
            set_winsize(fd, 24, 80)
            init = read_until_quiet(fd, 1.0)
            if init.count(b"\x1b]133;A\x07") != 1:
                return False, f"expected 1 initial OSC 133;A, got {init.count(b'\x1b]133;A\x07')}: {init!r}"
            # Paste 3-line command using \r (macOS style), move to line 1, Backspace x2, Enter.
            os.write(fd, b"\x1b[200~echo one\recho two\recho three\x1b[201~")
            p_out = read_until_quiet(fd, 0.5)
            os.write(fd, b"\x1b[D" * 24)
            read_until_quiet(fd, 0.4)
            os.write(fd, b"\x7f\x7f")
            bs_out = read_until_quiet(fd, 0.5)
            if b"\x1b]133;A\x07" in bs_out:
                return False, f"Backspace re-emitted OSC 133;A on multiline prompt: {bs_out!r}"
            if b"header-line" in bs_out:
                return False, f"Backspace re-printed multiline prompt header: {bs_out!r}"
            if b"\x1b]133;A\x07" in p_out or b"header-line" in p_out:
                return False, f"Paste re-emitted multiline prompt: {p_out!r}"
            os.write(fd, b"\r")
            run_out = read_until_quiet(fd, 0.8)
            if b"two" not in run_out or b"three" not in run_out or b"^M" in run_out:
                return False, f"Expected clean multiline CR-paste execution, got {run_out!r}"
            # Paste command with "$(echo ok)", move cursor into the middle, type chars -> no OSC 133;A / stderr.
            os.write(fd, b'\x1b[200~echo "$(echo ok)" tail-text\x1b[201~')
            read_until_quiet(fd, 0.4)
            os.write(fd, b"\x1b[D" * 12 + b"xyz")
            mid_out = read_until_quiet(fd, 0.5)
            if b"\x1b]133;A\x07" in mid_out or b"header-line" in mid_out:
                return False, f"Mid-line edit re-emitted prompt header: {mid_out!r}"
            if b"float value" in mid_out or b"readonly variable" in mid_out:
                return False, f"Mid-line edit emitted stderr error: {mid_out!r}"
        finally:
            try:
                os.write(fd, b"exit\r")
            except OSError:
                pass
            os.close(fd)
            os.waitpid(pid, 0)
    return True, "ok (multiline prompt reused without OSC 133;A; CR paste normalized)"


def run_obc1_cold_warm_parity_check(shell: str) -> tuple[bool, str]:
    """Verify OBC1 cold vs warm runs match byte-for-byte on indirect recursion, anon fns, which, and $functions[k]."""
    with tempfile.TemporaryDirectory(prefix="osh-obc1-parity-") as tmp:
        cache_dir = os.path.join(tmp, "cache")
        os.makedirs(cache_dir)
        lib_path = os.path.join(tmp, "lib.zsh")
        with open(lib_path, "w") as f:
            f.write(
                "outer() {\n"
                "  readonly pat='([a-z]+)'\n"
                "  if (( $1 > 0 )); then\n"
                "    () { :; }\n"
                "    helper $(( $1 - 1 ))\n"
                "  fi\n"
                "  REPLY=$1\n"
                "}\n"
                "helper() { outer $1; }\n"
            )
        driver = (
            f"source '{lib_path}'\n"
            "wlines=$(which outer | wc -l | tr -d ' ')\n"
            "flen=${#functions[outer]}\n"
            "outer 2\n"
            "in_alias=(2); (( in_alias[1]-- )); in_alias=(${in_alias[${in_alias[(i)<1->]},-1]})\n"
            "echo \"REPLY=$REPLY wlines=$wlines flen=$flen al=${#in_alias}\"\n"
        )
        env = os.environ.copy()
        env["XDG_CACHE_HOME"] = cache_dir
        runs = []
        for idx in (1, 2):
            r = subprocess.run(
                [shell, "zsh", "-c", driver],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            if r.returncode != 0:
                return False, f"run {idx} rc={r.returncode} stderr={r.stderr!r} stdout={r.stdout!r}"
            if r.stderr:
                return False, f"run {idx} unexpected stderr: {r.stderr!r}"
            runs.append(r.stdout)
        if runs[0] != runs[1]:
            return False, f"cold vs warm stdout mismatch: cold={runs[0]!r} warm={runs[1]!r}"
        parts = dict(kv.split("=", 1) for kv in runs[1].strip().split() if "=" in kv)
        if parts.get("REPLY") != "2":
            return False, f"unexpected REPLY: {runs[1]!r}"
        if int(parts.get("wlines", "0")) < 5:
            return False, f"warm which outer too short: {runs[1]!r}"
        if int(parts.get("flen", "0")) < 30:
            return False, f"warm $functions[outer] too short: {runs[1]!r}"
        if parts.get("al") != "1":
            return False, f"indexed (i)<1-> subscript mismatch: {runs[1]!r}"
    return True, "ok (cold==warm stdout, empty stderr, indirect recursion+anon fn, which & $functions[k] hydrated)"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--shell", default="./osh-blood-release")
    ap.add_argument("--mode", default="zsh")
    ap.add_argument("--expect-ghost", action="store_true")
    args = ap.parse_args()
    if not os.path.exists(args.shell):
        print(f"SKIP: shell binary not found: {args.shell}")
        return 1
    ok, msg = run_pty_zle_check(args.shell, args.mode, expect_ghost=args.expect_ghost)
    tag = "PASS" if ok else "FAIL"
    print(f"{tag} [pty-zle {args.mode}]: {msg}")
    if not ok:
        return 1
    if args.mode == "zsh":
        for label, fn in (
            ("prompt-interrupt", run_prompt_interrupt_check),
            ("starship-width", run_starship_width_check),
            ("default-bindkey", run_default_bindkey_check),
            ("preexec-title", run_preexec_title_check),
            ("multiline-redraw", run_multiline_redraw_and_paste_check),
            ("obc1-cold-warm-parity", run_obc1_cold_warm_parity_check),
        ):
            ok2, msg2 = fn(args.shell)
            tag2 = "PASS" if ok2 else "FAIL"
            print(f"{tag2} [pty-zle {label}]: {msg2}")
            if not ok2:
                return 1
    elif args.mode == "bash":
        for label, fn in (
            ("bash-read-e", run_bash_read_e_tty_edit_check),
            ("bash-prompt-parity", run_bash_prompt_parity_check),
        ):
            ok2, msg2 = fn(args.shell)
            tag2 = "PASS" if ok2 else "FAIL"
            print(f"{tag2} [pty-zle {label}]: {msg2}")
            if not ok2:
                return 1
    elif args.mode == "sh":
        ok2, msg2 = run_posix_prompt_parity_check(args.shell)
        tag2 = "PASS" if ok2 else "FAIL"
        print(f"{tag2} [pty-zle sh-prompt-parity]: {msg2}")
        if not ok2:
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
