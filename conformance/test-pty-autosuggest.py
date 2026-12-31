#!/usr/bin/env python3
"""PTY regression suite for zsh-autosuggestions / POSTDISPLAY / Ctrl+E / .. + autocd.

Covers:
  1. `wrapped_builtin_widgets_edit_the_live_line` (accept via raw Ctrl+E, kill+yank,
     word+kill, history, paste, vi db).
  2. `accept_line_clears_rendered_postdisplay_and_magic_space_slices_inline`.
  3. Ctrl-C (`SIGINT`) and Backspace / Ctrl-W to empty buffer clear rendered ghost text.
  4. Built-in ghost text accept via raw Ctrl+E (`\\x05`) and Kitty `CSI u` (`\\x1b[101;5u`).
  5. Live `..` command with `autocd` OFF and ON in both Zsh and Bash.
"""
from __future__ import annotations

import argparse
import errno
import fcntl
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time


def set_winsize(fd: int, rows: int = 24, cols: int = 100) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def _drain(master: int, buf: bytearray, dur: float) -> None:
    end = time.monotonic() + dur
    while time.monotonic() < end:
        r, _, _ = select.select([master], [], [], min(0.05, max(0.005, end - time.monotonic())))
        if r:
            try:
                data = os.read(master, 8192)
                if not data:
                    break
                buf.extend(data)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise


def _wait_for(master: int, buf: bytearray, needle: bytes, limit: float = 8.0, start: int = 0) -> bool:
    end = time.monotonic() + limit
    while time.monotonic() < end:
        if needle in buf[start:]:
            return True
        _drain(master, buf, 0.04)
    return needle in buf[start:]


def _spawn_pty(argv: list[str], env: dict[str, str], cwd: str | None = None) -> tuple[subprocess.Popen[bytes], int]:
    master, slave = pty.openpty()
    set_winsize(slave, 24, 100)
    proc = subprocess.Popen(
        argv,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=cwd,
        env=env,
        close_fds=True,
        start_new_session=True,
    )
    os.close(slave)
    return proc, master


def _close_pty(proc: subprocess.Popen[bytes] | None, master: int) -> None:
    if proc is not None:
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


WRAPPED_RC = r"""
PROMPT='P> '; HISTFILE=$ZDOTDIR/hist; HISTSIZE=50; KEYTIMEOUT=1
accept() { BUFFER="$BUFFER$POSTDISPLAY"; POSTDISPLAY=; zle orig-$WIDGET -- "$@" }
modify() { POSTDISPLAY=; zle orig-$WIDGET -- "$@"; [[ $BUFFER == *hel ]] && POSTDISPLAY='lo world' }
for w in end-of-line; do zle -A $w orig-$w; zle -N $w accept; done
for w in self-insert backward-kill-word backward-word up-line-or-history vi-delete vi-backward-word \
         bracketed-paste kill-line; do zle -A $w orig-$w; zle -N $w modify; done
"""


def test_wrapped_builtin_widgets(shell: str) -> list[str]:
    cases = [
        ("accept", [b"print -r hel", b"\x05"], "", "hello world"),
        ("kill+yank", [b"print -r a bb", b"\x17", b"\x19", b"c"], "", "a bbc"),
        ("word+kill", [b"print -r a bb", b"\x1bb", b"\x0b", b"c"], "", "a c"),
        ("history", [b"\x1b[A", b"\x1b[A"], "", "old"),
        ("paste", [b"print -r ", b"\x1b[200~x y\x1b[201~"], "", "x y"),
        ("vi db", [b"print -r aa bbc", b"\x1b", b"db", b"A"], "bindkey -v", "aa c"),
    ]
    failures: list[str] = []
    for name, steps, extra_rc, want in cases:
        d = tempfile.mkdtemp(prefix="osh-pty-wrapped-")
        proc = None
        master = -1
        try:
            with open(os.path.join(d, ".zshrc"), "w", encoding="utf-8") as f:
                f.write(WRAPPED_RC + extra_rc + "\n")
            with open(os.path.join(d, "hist"), "w", encoding="utf-8") as f:
                f.write("print -r old\nprint -r new\n")
            env = dict(os.environ, ZDOTDIR=d, TERM="xterm", OSH_NO_RCS="0")
            env.pop("OSH_NO_RCS", None)
            proc, master = _spawn_pty([shell, "zsh", "-i"], env)
            buf = bytearray()
            if not _wait_for(master, buf, b"P> ", 8.0):
                failures.append(f"wrapped[{name}]: prompt timeout: {bytes(buf)!r}")
                continue
            for step in steps + [b" > $ZDOTDIR/out\r"]:
                os.write(master, step)
                _drain(master, buf, 0.15)
            out_path = os.path.join(d, "out")
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and (not os.path.exists(out_path) or os.path.getsize(out_path) == 0):
                _drain(master, buf, 0.05)
            got = open(out_path, encoding="utf-8").read().strip() if os.path.exists(out_path) else None
            if got != want:
                failures.append(f"wrapped[{name}]: want {want!r} got {got!r} raw={bytes(buf[-300:])!r}")
            os.write(master, b"exit\r")
        finally:
            if master >= 0:
                _close_pty(proc, master)
            shutil.rmtree(d, ignore_errors=True)
    return failures


POSTDISPLAY_RC = r"""
PROMPT='P> '; KEYTIMEOUT=1
bindkey " " magic-space
_as_modify() {
    local orig_buffer="$BUFFER"
    local orig_postdisplay="$POSTDISPLAY"
    POSTDISPLAY=
    zle "$1" -- "${@:2}"
    local retval=$?
    if [[ "$BUFFER" = "$orig_buffer"* && "$orig_postdisplay" = "${BUFFER:$#orig_buffer}"* ]]; then
        POSTDISPLAY="${orig_postdisplay:$(($#BUFFER - $#orig_buffer))}"
        return $retval
    fi
    [[ "$BUFFER" = "echo" ]] && POSTDISPLAY=' hello'
    [[ "$BUFFER" = "print hi" ]] && POSTDISPLAY=' ghost_suffix'
    return $retval
}
_as_clear() {
    POSTDISPLAY=
    zle "$1" -- "${@:2}"
}
_w_si() { _as_modify orig-self-insert "$@"; }
_w_ms() { _as_modify orig-magic-space "$@"; }
_w_al() { _as_clear orig-accept-line "$@"; }
_w_bkw() { _as_modify orig-backward-kill-word "$@"; }
_w_bdc() { _as_modify orig-backward-delete-char "$@"; }
zle -A self-insert orig-self-insert; zle -N self-insert _w_si
zle -A magic-space orig-magic-space; zle -N magic-space _w_ms
zle -A accept-line orig-accept-line; zle -N accept-line _w_al
zle -A backward-kill-word orig-backward-kill-word; zle -N backward-kill-word _w_bkw
zle -A backward-delete-char orig-backward-delete-char; zle -N backward-delete-char _w_bdc
"""


def _run_postdisplay_session(shell: str, fn) -> str | None:
    d = tempfile.mkdtemp(prefix="osh-pty-as-")
    proc = None
    master = -1
    try:
        with open(os.path.join(d, ".zshrc"), "w", encoding="utf-8") as f:
            f.write(POSTDISPLAY_RC)
        env = dict(os.environ, ZDOTDIR=d, TERM="xterm-256color")
        env.pop("OSH_NO_RCS", None)
        proc, master = _spawn_pty([shell, "zsh", "-i"], env)
        buf = bytearray()
        if not _wait_for(master, buf, b"P> ", 8.0):
            return f"prompt timeout: {bytes(buf)!r}"
        err = fn(master, buf)
        os.write(master, b"\x03exit\r")
        _drain(master, buf, 0.3)
        return err
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)


def test_postdisplay_lifecycle(shell: str) -> list[str]:
    failures: list[str] = []

    def check_accept_clears(master: int, buf: bytearray) -> str | None:
        os.write(master, b"print hi")
        if not _wait_for(master, buf, b"\x1b[90m ghost_suffix\x1b[0m", 5.0):
            return f"accept-clear: ghost suffix did not render: {bytes(buf)!r}"
        before = len(buf)
        os.write(master, b"\r")
        if not _wait_for(master, buf, b"hi\r\n", 5.0):
            return f"accept-clear: hi output missing: {bytes(buf[before:])!r}"
        after = bytes(buf[before:])
        nl = after.find(b"\r\n")
        if nl == -1:
            return f"accept-clear: missing CRLF after Enter: {after!r}"
        pre_exec = after[:nl]
        if b"\x1b[J" not in pre_exec:
            return f"accept-clear: expected erase-below ESC[J before CRLF: {pre_exec!r}"
        if b"ghost_suffix" in pre_exec or b"\x1b[90m" in pre_exec:
            return f"accept-clear: stale gray POSTDISPLAY left in pre-exec redraw: {pre_exec!r}"
        return None

    def check_magic_space_slices(master: int, buf: bytearray) -> str | None:
        os.write(master, b"echo")
        if not _wait_for(master, buf, b"\x1b[90m hello\x1b[0m", 5.0):
            return f"magic-space: initial ghost did not render: {bytes(buf)!r}"
        before = len(buf)
        os.write(master, b" ")
        _drain(master, buf, 0.35)
        after = bytes(buf[before:])
        if b"\x1b[90mhello\x1b[0m" not in after:
            return f"magic-space: did not slice leading space from POSTDISPLAY: {after!r}"
        if b"\x1b[90m hello\x1b[0m" in after:
            return f"magic-space: leading space not sliced from POSTDISPLAY: {after!r}"
        return None

    def check_ctrl_c_clears(master: int, buf: bytearray) -> str | None:
        os.write(master, b"print hi")
        if not _wait_for(master, buf, b"\x1b[90m ghost_suffix\x1b[0m", 5.0):
            return f"ctrl-c: ghost suffix did not render: {bytes(buf)!r}"
        before = len(buf)
        os.write(master, b"\x03")
        _drain(master, buf, 0.4)
        after = bytes(buf[before:])
        nl = after.find(b"\r\n")
        if nl == -1:
            return f"ctrl-c: missing newline after SIGINT: {after!r}"
        pre_nl = after[:nl]
        if b"\x1b[J" not in pre_nl or b"ghost_suffix" in pre_nl or b"\x1b[90m" in pre_nl:
            return f"ctrl-c: stale POSTDISPLAY not erased before newline: {pre_nl!r}"
        if b"P> " not in after[nl:]:
            return f"ctrl-c: prompt did not reappear after SIGINT: {after!r}"
        if b"\x1b[90m" in after[nl:]:
            return f"ctrl-c: ghost text leaked onto fresh prompt: {after[nl:]!r}"
        return None

    def check_delete_to_empty_clears(master: int, buf: bytearray) -> str | None:
        # Ctrl-W to empty buffer
        os.write(master, b"echo")
        if not _wait_for(master, buf, b"\x1b[90m hello\x1b[0m", 5.0):
            return f"ctrl-w-empty: ghost did not render: {bytes(buf)!r}"
        before = len(buf)
        os.write(master, b"\x17")
        _drain(master, buf, 0.3)
        after = bytes(buf[before:])
        if b"\x1b[J" not in after:
            return f"ctrl-w-empty: buffer cleared to empty without erase redraw: {after!r}"
        if b"\x1b[90m hello\x1b[0m" in after:
            return f"ctrl-w-empty: stale ghost text re-rendered on empty buffer: {after!r}"

        # Backspace to empty buffer
        before_type = len(buf)
        os.write(master, b"echo")
        if not _wait_for(master, buf, b"\x1b[90m hello\x1b[0m", 5.0, start=before_type):
            return f"bs-empty: ghost did not render: {bytes(buf[before_type:])!r}"
        before_bs = len(buf)
        os.write(master, b"\x7f\x7f\x7f\x7f")
        _drain(master, buf, 0.3)
        after_bs = bytes(buf[before_bs:])
        if b"\x1b[J" not in after_bs:
            return f"bs-empty: backspace to empty missing erase redraw: {after_bs!r}"
        if b"\x1b[90m hello\x1b[0m" in after_bs:
            return f"bs-empty: stale ghost text left on empty buffer: {after_bs!r}"
        return None

    for fn in (
        check_accept_clears,
        check_magic_space_slices,
        check_ctrl_c_clears,
        check_delete_to_empty_clears,
    ):
        err = _run_postdisplay_session(shell, fn)
        if err:
            failures.append(err)
    return failures


def test_builtin_ghost_ctrl_e(shell: str) -> list[str]:
    failures: list[str] = []
    d = tempfile.mkdtemp(prefix="osh-pty-bghost-")
    proc = None
    master = -1
    try:
        env = dict(os.environ, HOME=d, TERM="xterm-256color", PS1="BG> ", OSH_NO_RCS="1")
        proc, master = _spawn_pty([shell, "zsh", "-f", "-i"], env, cwd=d)
        buf = bytearray()
        if not _wait_for(master, buf, b"BG> ", 5.0):
            return [f"builtin-ghost: prompt timeout: {bytes(buf)!r}"]

        # Seed history entry
        os.write(master, b"echo ghost_ctrl_e_target\r")
        if not _wait_for(master, buf, b"ghost_ctrl_e_target\r\n", 5.0):
            return [f"builtin-ghost: seed cmd failed: {bytes(buf)!r}"]
        _drain(master, buf, 0.15)

        # Raw Ctrl+E (\x05)
        before = len(buf)
        os.write(master, b"echo ghost_ctrl")
        _drain(master, buf, 0.25)
        if b"\x1b[90m" not in buf[before:]:
            failures.append(f"builtin-ghost: expected ESC[90m ghost before Ctrl+E: {bytes(buf[before:])!r}")
        os.write(master, b"\x05\r")
        if not _wait_for(master, buf, b"ghost_ctrl_e_target\r\n", 5.0):
            failures.append(f"builtin-ghost: raw Ctrl+E did not accept & run: {bytes(buf[before:])!r}")

        # Kitty CSI u Ctrl+E (\x1b[101;5u)
        _drain(master, buf, 0.15)
        before2 = len(buf)
        os.write(master, b"echo ghost_ctrl")
        _drain(master, buf, 0.25)
        os.write(master, b"\x1b[101;5u\r")
        if not _wait_for(master, buf, b"ghost_ctrl_e_target\r\n", 5.0):
            failures.append(f"builtin-ghost: Kitty CSI u Ctrl+E did not accept & run: {bytes(buf[before2:])!r}")

        os.write(master, b"exit\r")
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)
    return failures


def test_builtin_autosuggest_preexec_clear(shell: str) -> list[str]:
    failures: list[str] = []
    d = tempfile.mkdtemp(prefix="osh-pty-basclear-")
    proc = None
    master = -1
    try:
        env = dict(os.environ, HOME=d, TERM="xterm-256color", PS1="AS> ", OSH_NO_RCS="1")
        proc, master = _spawn_pty([shell, "zsh", "-f", "-i"], env, cwd=d)
        buf = bytearray()
        if not _wait_for(master, buf, b"AS> ", 5.0):
            return [f"builtin-as-clear: prompt timeout: {bytes(buf)!r}"]

        os.write(master, b"echo alpha_ghost_line\r")
        if not _wait_for(master, buf, b"alpha_ghost_line\r\n", 5.0):
            return [f"builtin-as-clear: seed cmd failed: {bytes(buf)!r}"]
        _wait_for(master, buf, b"AS> ", 3.0, start=max(0, len(buf) - 16))
        _drain(master, buf, 0.15)

        # Case 1: Enter clears built-in auto_suggest ghost before CRLF + execution.
        before_type = len(buf)
        os.write(master, b"echo alp")
        if not _wait_for(master, buf, b"\x1b[90mha_ghost_line\x1b[0m", 5.0, start=before_type):
            failures.append(f"builtin-as-clear[enter]: ghost did not render: {bytes(buf[before_type:])!r}")
        before_enter = len(buf)
        os.write(master, b"\r")
        if not _wait_for(master, buf, b"alp\r\n", 5.0, start=before_enter):
            failures.append(f"builtin-as-clear[enter]: executed output missing: {bytes(buf[before_enter:])!r}")
        else:
            after = bytes(buf[before_enter:])
            nl = after.find(b"\r\n")
            if nl == -1:
                failures.append(f"builtin-as-clear[enter]: missing CRLF: {after!r}")
            else:
                pre_exec = after[:nl]
                if b"\x1b[90m" in pre_exec or b"ha_ghost_line" in pre_exec:
                    failures.append(f"builtin-as-clear[enter]: stale ghost left in pre-exec output: {pre_exec!r}")

        _drain(master, buf, 0.15)

        # Case 2: SIGINT (kill -INT) clears built-in auto_suggest ghost before ^C.
        before_sig_type = len(buf)
        os.write(master, b"echo alp")
        if not _wait_for(master, buf, b"\x1b[90mha_ghost_line\x1b[0m", 5.0, start=before_sig_type):
            failures.append(f"builtin-as-clear[sigint]: ghost did not render: {bytes(buf[before_sig_type:])!r}")
        before_sig = len(buf)
        if proc is not None:
            os.kill(proc.pid, signal.SIGINT)
        if not _wait_for(master, buf, b"^C", 5.0, start=before_sig):
            failures.append(f"builtin-as-clear[sigint]: missing ^C on SIGINT: {bytes(buf[before_sig:])!r}")
        else:
            _wait_for(master, buf, b"AS> ", 3.0, start=before_sig)
            _drain(master, buf, 0.1)
            after_sig = bytes(buf[before_sig:])
            caret = after_sig.find(b"^C")
            pre_sig = after_sig[:caret]
            if b"\x1b[90m" in pre_sig or b"ha_ghost_line" in pre_sig:
                failures.append(f"builtin-as-clear[sigint]: stale ghost left before ^C: {pre_sig!r}")
            if b"\x1b[90m" in after_sig[caret:]:
                failures.append(f"builtin-as-clear[sigint]: ghost leaked onto fresh prompt: {after_sig[caret:]!r}")

        os.write(master, b"exit\r")
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)
    return failures


def test_autocd_dotdot(shell: str) -> list[str]:
    failures: list[str] = []
    root = tempfile.mkdtemp(prefix="osh-pty-autocd-")
    parent = os.path.join(root, "parent")
    child = os.path.join(parent, "child")
    os.makedirs(child)
    try:
        for dialect in ("zsh", "bash"):
            for enabled in (False, True):
                proc = None
                master = -1
                try:
                    env = dict(os.environ, HOME=root, TERM="xterm-256color", PS1="ACD> ", OSH_NO_RCS="1")
                    args = (
                        [shell, "zsh", "-f", "-i"]
                        if dialect == "zsh"
                        else [shell, "bash", "--norc", "-i"]
                    )
                    proc, master = _spawn_pty(args, env, cwd=child)
                    buf = bytearray()
                    if not _wait_for(master, buf, b"ACD> ", 5.0):
                        failures.append(f"autocd[{dialect},on={enabled}]: prompt timeout: {bytes(buf)!r}")
                        continue
                    if dialect == "zsh":
                        setup = b"setopt autocd\r" if enabled else b"unsetopt autocd\r"
                    else:
                        setup = b"shopt -s autocd\r" if enabled else b"shopt -u autocd\r"
                    after_setup = len(buf)
                    os.write(master, setup)
                    _wait_for(master, buf, b"ACD> ", 3.0, start=after_setup)
                    before = len(buf)
                    os.write(master, b"..\r")
                    _drain(master, buf, 0.25)
                    after_cd = len(buf)
                    os.write(master, b'echo "RC=$? PWD=$PWD"\r')
                    if not _wait_for(master, buf, b"PWD=", 5.0, start=after_cd):
                        failures.append(f"autocd[{dialect},on={enabled}]: missing PWD output: {bytes(buf[before:])!r}")
                        continue
                    _drain(master, buf, 0.1)
                    out = bytes(buf[before:]).decode("utf-8", errors="replace")
                    if enabled:
                        if f"RC=0 PWD={parent}" not in out:
                            failures.append(f"autocd[{dialect},on=True]: expected cd to {parent}, got {out!r}")
                        if dialect == "bash" and "cd -- .." not in out:
                            failures.append(f"autocd[bash,on=True]: expected 'cd -- ..' echo, got {out!r}")
                    else:
                        if f"RC=127 PWD={child}" not in out:
                            failures.append(f"autocd[{dialect},on=False]: expected RC=127 at {child}, got {out!r}")
                        if "Is a directory" in out:
                            failures.append(f"autocd[{dialect},on=False]: leaked 'Is a directory': {out!r}")
                        if "command not found" not in out:
                            failures.append(f"autocd[{dialect},on=False]: expected 'command not found', got {out!r}")
                    os.write(master, b"exit\r")
                finally:
                    if master >= 0:
                        _close_pty(proc, master)
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return failures


ASYNC_AUTOSUGGEST_RC = r"""
PROMPT='AS> '; KEYTIMEOUT=1
precmd_functions=(_as_start _mise_hook_precmd)
_mise_hook_precmd() { :; }
_as_start() { :; }
add_zsh_hook_del() {
    local hook=precmd_functions fn="$1"
    set -A $hook ${(@P)hook:#$fn}
}
add_zsh_hook_del _mise_hook_precmd
print -rl -- "${precmd_functions[@]}" > "$ZDOTDIR/precmd.txt"

_as_suggest() {
    emulate -L zsh
    local suggestion="$1"
    if [[ -n "$suggestion" ]] && (( $#BUFFER )); then
        POSTDISPLAY="${suggestion#$BUFFER}"
    else
        POSTDISPLAY=
    fi
}
_as_widget_suggest() { _as_suggest "$@"; zle -R; }
zle -N autosuggest-suggest _as_widget_suggest

_as_async_response() {
    emulate -L zsh
    local suggestion
    if [[ -z "$2" || "$2" == "hup" ]]; then
        IFS='' read -rd '' -u $1 suggestion
        zle autosuggest-suggest -- "$suggestion"
        builtin exec {1}<&-
    fi
    zle -F "$1"
    _AS_FD=
}

_as_modify() {
    POSTDISPLAY=
    zle "$1" -- "${@:2}"
    if [[ "$BUFFER" == "git st" ]]; then
        builtin exec {_AS_FD}< <(echo -nE "git status -s")
        zle -F "$_AS_FD" _as_async_response
    fi
}
_as_accept() {
    BUFFER="$BUFFER$POSTDISPLAY"
    POSTDISPLAY=
    zle "$1" -- "${@:2}"
    CURSOR=$#BUFFER
}
_as_clear() {
    POSTDISPLAY=
    zle "$1" -- "${@:2}"
}
ignore_widgets=(.\* _\* autosuggest-\* orig-\* zle-\*)
print -r -- "$widgets[self-insert]" > "$ZDOTDIR/w_si.txt"
for w in ${${(f)"$(builtin zle -la)"}:#${(j:|:)~ignore_widgets}}; do
    if [[ "$w" == "end-of-line" || "$w" == "forward-char" ]]; then
        eval "_as_orig_$w() { zle .$w }"
        zle -N orig-$w _as_orig_$w
        eval "_as_b_$w() { _as_accept orig-$w \$@ }"
        zle -N -- $w _as_b_$w
    elif [[ "$w" == "accept-line" ]]; then
        eval "_as_orig_$w() { zle .$w }"
        zle -N orig-$w _as_orig_$w
        eval "_as_b_$w() { _as_clear orig-$w \$@ }"
        zle -N -- $w _as_b_$w
    elif [[ "$w" == "self-insert" ]]; then
        eval "_as_orig_$w() { zle .$w }"
        zle -N orig-$w _as_orig_$w
        eval "_as_b_$w() { _as_modify orig-$w \$@ }"
        zle -N -- $w _as_b_$w
    fi
done
"""


def test_async_autosuggest_pipeline(shell: str) -> list[str]:
    failures: list[str] = []
    for key_label, accept_bytes in (("ctrl_e", b"\x05"), ("right", b"\x1b[C")):
        d = tempfile.mkdtemp(prefix="osh-pty-async-as-")
        proc = None
        master = -1
        try:
            with open(os.path.join(d, ".zshrc"), "w", encoding="utf-8") as f:
                f.write(ASYNC_AUTOSUGGEST_RC)
            env = dict(os.environ, ZDOTDIR=d, TERM="xterm-256color")
            env.pop("OSH_NO_RCS", None)
            proc, master = _spawn_pty([shell, "zsh", "-i"], env, cwd=d)
            buf = bytearray()
            if not _wait_for(master, buf, b"AS> ", 8.0):
                failures.append(f"async[{key_label}]: prompt timeout: {bytes(buf)!r}")
                continue
            precmd = open(os.path.join(d, "precmd.txt"), encoding="utf-8").read().strip() if os.path.exists(os.path.join(d, "precmd.txt")) else ""
            if precmd != "_as_start":
                failures.append(f"async[{key_label}]: add-zsh-hook -d broke precmd_functions: {precmd!r}")
            w_si = open(os.path.join(d, "w_si.txt"), encoding="utf-8").read().strip() if os.path.exists(os.path.join(d, "w_si.txt")) else ""
            if w_si != "builtin":
                failures.append(f"async[{key_label}]: expected widgets[self-insert]=='builtin', got {w_si!r}")
            before = len(buf)
            os.write(master, b"git st")
            if not _wait_for(master, buf, b"\x1b[90matus -s\x1b[0m", 5.0, start=before):
                failures.append(f"async[{key_label}]: async ghost text missing: {bytes(buf[before:])!r}")
                continue
            raw_after = bytes(buf[before:])
            if b"command not found: {1}" in raw_after:
                failures.append(f"async[{key_label}]: leaked {{1}} error: {raw_after!r}")
            pre_enter = len(buf)
            os.write(master, accept_bytes)
            _drain(master, buf, 0.25)
            acc_raw = bytes(buf[pre_enter:])
            if b"git status -s" not in acc_raw:
                failures.append(f"async[{key_label}]: accept did not update buffer to 'git status -s': {acc_raw!r}")
            if b"\x1b[90m" in acc_raw:
                failures.append(f"async[{key_label}]: stale gray POSTDISPLAY remained after accept: {acc_raw!r}")
            # Verify async `<(...)` / `zle -F` children do not leak as zombies after prompt redraw.
            pre_chk = len(buf)
            os.write(master, b"\x03")
            _wait_for(master, buf, b"AS> ", 3.0, start=pre_chk)
            time.sleep(0.1)
            zombies: list[int] = []
            task_dir = f"/proc/{proc.pid}/task"
            if os.path.isdir(task_dir):
                seen_kids: set[int] = set()
                for tid in os.listdir(task_dir):
                    cpath = os.path.join(task_dir, tid, "children")
                    if not os.path.exists(cpath):
                        continue
                    try:
                        raw_kids = open(cpath, encoding="ascii").read().split()
                    except OSError:
                        continue
                    for ks in raw_kids:
                        kpid = int(ks)
                        if kpid in seen_kids:
                            continue
                        seen_kids.add(kpid)
                        try:
                            stat_s = open(f"/proc/{kpid}/stat", encoding="ascii").read()
                            rp = stat_s.rfind(")")
                            if rp != -1 and stat_s[rp + 2:rp + 3] == "Z":
                                zombies.append(kpid)
                        except OSError:
                            pass
            if zombies:
                failures.append(f"async[{key_label}]: leaked zombie children: {zombies}")
            os.write(master, b"\x03exit\r")
            _drain(master, buf, 0.25)
        finally:
            if master >= 0:
                _close_pty(proc, master)
            shutil.rmtree(d, ignore_errors=True)
    return failures


def test_wrapped_tab_completion_no_comptest_markers(shell: str) -> list[str]:
    failures: list[str] = []
    d = tempfile.mkdtemp(prefix="osh-pty-tab-wrap-")
    base = os.path.join(d, "fornirlabs")
    for sub in ("crates", "docs", "examples", "scripts"):
        os.makedirs(os.path.join(base, sub))
    rc = (
        "PROMPT='TB> '\n"
        "autoload -Uz compinit && compinit -u\n"
        "zstyle ':completion:*' list-colors 'di=01;34' 'ln=01;36'\n"
        "_wrap_eoc() { zle .expand-or-complete \"$@\" }\n"
        "zle -N expand-or-complete _wrap_eoc\n"
    )
    proc = None
    master = -1
    try:
        with open(os.path.join(d, ".zshrc"), "w", encoding="utf-8") as f:
            f.write(rc)
        env = dict(os.environ, ZDOTDIR=d, TERM="xterm-256color")
        env.pop("OSH_NO_RCS", None)
        proc, master = _spawn_pty([shell, "zsh", "-i"], env, cwd=d)
        buf = bytearray()
        if not _wait_for(master, buf, b"TB> ", 6.0):
            return [f"wrapped_tab: prompt timeout: {bytes(buf)!r}"]

        # 1st Tab: single directory match `fornirlabs/`
        mark1 = len(buf)
        os.write(master, b"cd fornir\t")
        if not _wait_for(master, buf, b"fornirlabs/", 4.0, start=mark1):
            return [f"wrapped_tab: 1st Tab did not complete fornirlabs/: {bytes(buf[mark1:])!r}"]

        # 2nd Tab: opens inline completion menu with ANSI list-colors and ZERO comptest markers.
        mark2 = len(buf)
        os.write(master, b"\t")
        _drain(master, buf, 0.5)
        menu_raw = bytes(buf[mark2:])
        for tok in (b"<LC>", b"<DI>", b"<FI>", b"<NO>", b"<RC>", b"<EC>", b"<LBUFFER>", b"<RBUFFER>", b"<DESCRIPTION>"):
            if tok in menu_raw:
                failures.append(f"wrapped_tab: leaked comptest token {tok!r} in {menu_raw!r}")
        for sub in (b"crates", b"docs", b"examples", b"scripts"):
            if sub not in menu_raw:
                failures.append(f"wrapped_tab: missing candidate {sub!r} in menu {menu_raw!r}")
        if b"\x1b[01;34m" not in menu_raw:
            failures.append(f"wrapped_tab: list-colors ANSI di=01;34 missing in {menu_raw!r}")

        # Navigate (Tab -> crates/, Right -> docs/), Enter to accept menu, Enter to run cd, then verify pwd.
        os.write(master, b"\t\x1b[C\r")
        _drain(master, buf, 0.25)
        mark3 = len(buf)
        os.write(master, b"\r")
        _wait_for(master, buf, b"TB> ", 3.0, start=mark3)
        mark4 = len(buf)
        os.write(master, b"pwd\r")
        if not _wait_for(master, buf, b"fornirlabs/docs", 3.0, start=mark4):
            failures.append(f"wrapped_tab: expected cd into fornirlabs/docs, got {bytes(buf[mark4:])!r}")

        os.write(master, b"exit 0\r")
        _drain(master, buf, 0.25)
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)
    return failures


def test_bash_interactive_progcomp_and_bind_x(shell: str) -> list[str]:
    failures: list[str] = []
    d = tempfile.mkdtemp(prefix="osh-pty-bash-comp-")
    os.makedirs(os.path.join(d, "home_dir"))
    with open(os.path.join(d, "def_file.txt"), "w", encoding="utf-8") as f:
        f.write("ok\n")
    rc = (
        "PS1='BP> '\n"
        "export LS_COLORS='di=01;34:fi=00'\n"
        "complete -W 'alpha alps beta' mycmd\n"
        "myfn() { echo \"ARG=[$1]\"; }\n"
        "_myfn() { compopt -o nospace; COMPREPLY=(foo_item); }\n"
        "complete -F _myfn myfn\n"
        "_lazy() { complete -W 'lazy_ok' lazycmd; return 124; }\n"
        "complete -F _lazy lazycmd\n"
        "_def_fb() { compopt -o default; COMPREPLY=(); }\n"
        "complete -F _def_fb defcmd\n"
        "my_uniq_fn() { echo FUN_OK; }\n"
        "bind -x '\"\\C-g\": READLINE_LINE=\"echo BINDX_OK\"; READLINE_POINT=13'\n"
    )
    proc = None
    master = -1
    try:
        rc_path = os.path.join(d, ".bashrc")
        with open(rc_path, "w", encoding="utf-8") as f:
            f.write(rc)
        env = dict(os.environ, HOME=d, TERM="xterm-256color")
        proc, master = _spawn_pty([shell, "bash", "--norc", "-i"], env, cwd=d)
        buf = bytearray()
        if not _wait_for(master, buf, b"$ ", 6.0) and not _wait_for(master, buf, b"BP> ", 2.0):
            return [f"bash_progcomp: initial prompt timeout: {bytes(buf)!r}"]

        # Source rc inside live interactive bash session.
        m_src = len(buf)
        os.write(master, f"source {rc_path}\r".encode("utf-8"))
        if not _wait_for(master, buf, b"BP> ", 4.0, start=m_src):
            return [f"bash_progcomp: BP> prompt timeout after source: {bytes(buf[m_src:])!r}"]

        # 1. complete -W LCP + menu without <LC> tokens.
        m1 = len(buf)
        os.write(master, b"mycmd a\t")
        if not _wait_for(master, buf, b"mycmd alp", 3.0, start=m1):
            failures.append(f"bash_progcomp[-W]: expected LCP 'mycmd alp', got {bytes(buf[m1:])!r}")
        m1b = len(buf)
        os.write(master, b"\t")
        _drain(master, buf, 0.3)
        menu1 = bytes(buf[m1b:])
        if b"alpha" not in menu1 or b"alps" not in menu1:
            failures.append(f"bash_progcomp[-W menu]: missing alpha/alps in {menu1!r}")
        if b"<LC>" in menu1:
            failures.append(f"bash_progcomp[-W menu]: leaked <LC> in {menu1!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m1b)

        # 1c. Compound-line completion after `;` uses active command segment.
        m1c = len(buf)
        os.write(master, b"echo ok; mycmd a\t")
        if not _wait_for(master, buf, b"mycmd alp", 3.0, start=m1c):
            failures.append(f"bash_progcomp[compound]: expected 'mycmd alp', got {bytes(buf[m1c:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m1c)

        # 2. complete -F + bare compopt -o nospace (appending 'Z' yields executed argv 'foo_itemZ', no space).
        m2 = len(buf)
        os.write(master, b"myfn f\tZ\r")
        if not _wait_for(master, buf, b"ARG=[foo_itemZ]", 3.0, start=m2):
            failures.append(f"bash_progcomp[nospace]: expected 'ARG=[foo_itemZ]', got {bytes(buf[m2:])!r}")
        _wait_for(master, buf, b"BP> ", 3.0, start=m2)

        # 3. complete -F returning 124 lazy-reloads and completes 'lazy_ok'.
        m3 = len(buf)
        os.write(master, b"lazycmd l\t")
        if not _wait_for(master, buf, b"lazy_ok", 3.0, start=m3):
            failures.append(f"bash_progcomp[rc124]: expected 'lazy_ok', got {bytes(buf[m3:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m3)

        # 4. compopt -o default fallback completes filesystem def_file.txt.
        m4 = len(buf)
        os.write(master, b"defcmd def_\t")
        if not _wait_for(master, buf, b"def_file.txt", 3.0, start=m4):
            failures.append(f"bash_progcomp[default]: expected 'def_file.txt', got {bytes(buf[m4:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m4)

        # 5. Command-position Tab completes builtins and shell functions.
        m5 = len(buf)
        os.write(master, b"my_uniq_f\t")
        if not _wait_for(master, buf, b"my_uniq_fn", 3.0, start=m5):
            failures.append(f"bash_progcomp[cmd fn]: expected 'my_uniq_fn', got {bytes(buf[m5:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m5)

        m5b = len(buf)
        os.write(master, b"compge\t")
        if not _wait_for(master, buf, b"compgen", 3.0, start=m5b):
            failures.append(f"bash_progcomp[cmd builtin]: expected 'compgen', got {bytes(buf[m5b:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m5b)

        # 6. ~/ tilde completion + LS_COLORS blue ANSI directory check.
        m6 = len(buf)
        os.write(master, b"ls ~/hom\t")
        if not _wait_for(master, buf, b"~/home_dir/", 3.0, start=m6):
            failures.append(f"bash_progcomp[tilde]: expected '~/home_dir/', got {bytes(buf[m6:])!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m6)

        m6b = len(buf)
        os.write(master, b"ls \t")
        _drain(master, buf, 0.35)
        ls_menu = bytes(buf[m6b:])
        if b"\x1b[01;34m" not in ls_menu:
            failures.append(f"bash_progcomp[LS_COLORS]: missing ESC[01;34m in {ls_menu!r}")
        if b"<LC>" in ls_menu:
            failures.append(f"bash_progcomp[LS_COLORS]: leaked <LC> in {ls_menu!r}")
        os.write(master, b"\x03")
        _wait_for(master, buf, b"BP> ", 3.0, start=m6b)

        # 7. bind -x executes and sets READLINE_LINE/POINT, then unsets them afterward.
        m7 = len(buf)
        os.write(master, b"\x07\r")
        if not _wait_for(master, buf, b"BINDX_OK\r\n", 4.0, start=m7):
            failures.append(f"bash_bind_x: expected BINDX_OK output, got {bytes(buf[m7:])!r}")
        m7b = len(buf)
        os.write(master, b'echo "RL=[${READLINE_LINE-UNSET}][${READLINE_POINT-UNSET}]"\r')
        if not _wait_for(master, buf, b"RL=[UNSET][UNSET]", 3.0, start=m7b):
            failures.append(f"bash_bind_x[cleanup]: READLINE_* leaked: {bytes(buf[m7b:])!r}")

        # 8. bind -r removes the bind -x entry.
        m8 = len(buf)
        os.write(master, b'bind -r "\\C-g"; echo "X=[$(bind -X)]"\r')
        if not _wait_for(master, buf, b"X=[]", 3.0, start=m8):
            failures.append(f"bash_bind_r: expected empty bind -X, got {bytes(buf[m8:])!r}")

        # 9. atuin-style multi-byte macro + bind -x + dynamic accept-line chord.
        m9_setup = len(buf)
        os.write(
            master,
            b'bind \'"\\C-r": "\\C-x\\C-_A1\\a\\C-x\\C-_A0\\a"\'; '
            b'bind \'"\\C-x\\C-_A0\\a": ""\'; '
            b'bind -x \'"\\C-x\\C-_A1\\a": READLINE_LINE="echo CHORD_ACCEPT_OK"; READLINE_POINT=20; bind "\\"\\C-x\\C-_A0\\a\\": accept-line"\'\r',
        )
        _wait_for(master, buf, b"BP> ", 4.0, start=m9_setup)
        _drain(master, buf, 0.1)
        m9a = len(buf)
        os.write(master, b"\x12")
        if not _wait_for(master, buf, b"CHORD_ACCEPT_OK\r\n", 4.0, start=m9a):
            failures.append(f"bash_chord[accept]: expected CHORD_ACCEPT_OK, got {bytes(buf[m9a:])!r}")
        m9_noop = len(buf)
        os.write(
            master,
            b'bind \'"\\C-x\\C-_A0\\a": ""\'; '
            b'bind -x \'"\\C-x\\C-_A1\\a": READLINE_LINE="echo CHORD_NOOP_OK"; READLINE_POINT=18\'\r',
        )
        _wait_for(master, buf, b"BP> ", 4.0, start=m9_noop)
        _drain(master, buf, 0.1)
        m9b = len(buf)
        os.write(master, b"\x12")
        _drain(master, buf, 0.35)
        raw9b = bytes(buf[m9b:])
        if b"CHORD_NOOP_OK" not in raw9b:
            failures.append(f"bash_chord[noop]: expected CHORD_NOOP_OK in buffer, got {raw9b!r}")
        if b"CHORD_NOOP_OK\r\n" in raw9b:
            failures.append(f"bash_chord[noop]: unexpectedly executed before Enter: {raw9b!r}")
        os.write(master, b"\r")
        if not _wait_for(master, buf, b"CHORD_NOOP_OK\r\n", 3.0, start=m9b):
            failures.append(f"bash_chord[noop]: Enter did not execute CHORD_NOOP_OK: {bytes(buf[m9b:])!r}")

        os.write(master, b"exit 0\r")
        _drain(master, buf, 0.25)
    finally:
        if master >= 0:
            _close_pty(proc, master)
        shutil.rmtree(d, ignore_errors=True)
    return failures


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--shell", default="./osh-blood-release")
    args = ap.parse_args()
    if not os.path.exists(args.shell):
        print(f"FAIL: shell binary not found: {args.shell}")
        return 1
    shell = os.path.abspath(args.shell)

    all_failures: list[str] = []
    suites = [
        ("wrapped_widgets", test_wrapped_builtin_widgets),
        ("postdisplay_lifecycle", test_postdisplay_lifecycle),
        ("builtin_ghost_ctrl_e", test_builtin_ghost_ctrl_e),
        ("builtin_autosuggest_preexec_clear", test_builtin_autosuggest_preexec_clear),
        ("async_autosuggest_pipeline", test_async_autosuggest_pipeline),
        ("autocd_dotdot", test_autocd_dotdot),
        ("wrapped_tab_completion_no_comptest_markers", test_wrapped_tab_completion_no_comptest_markers),
        ("bash_interactive_progcomp_and_bind_x", test_bash_interactive_progcomp_and_bind_x),
    ]
    for label, fn in suites:
        errs = fn(shell)
        if errs:
            print(f"FAIL [{label}]: {len(errs)} error(s)")
            for e in errs:
                print(f"  - {e}")
            all_failures.extend(errs)
        else:
            print(f"PASS [{label}]")

    if all_failures:
        return 1
    print("PASS: all PTY autosuggest / POSTDISPLAY / Ctrl+E / autocd regressions passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
