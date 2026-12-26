#![forbid(unsafe_code)]

//! Regressions behind `zsh-autosuggestions` not working: `{1}` descriptors, `$history`,
//! `typeset -g` through an enclosing local, and `zle <builtin>` inside wrapped widgets.
//! Expected values were recorded from Zsh 5.9.

use std::process::{Command, Stdio};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn osh(args: &[&str]) -> String {
    let out = Command::new(OSH_BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run osh");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn positional_brace_descriptor_closes_the_stored_fd() {
    let script = "f() { exec {1}<&-; echo rc=$?; }; exec 7</dev/null; f 7; \
                  { true <&7 } 2>/dev/null || echo closed; echo {1} {a}";
    assert_eq!(osh(&["zsh", "-fc", script]), "rc=0\nclosed\n{1} {a}\n");
}

#[test]
fn typeset_g_assigns_the_innermost_visible_parameter() {
    let script = r#"
set1() { typeset -g s=v; typeset -gi n=3+4; typeset -ga arr=(x y); typeset -gA map=(k v); }
outer() { local s=o n=1; local -a arr; local -A map; set1; print -r -- "$s $n $#arr ${map[k]}"; }
s=G; outer; print -r -- "$s ${n-unset} ${#arr} ${map[k]-unset}"
set1; print -r -- "$s $n $#arr ${map[k]}"
"#;
    assert_eq!(
        osh(&["zsh", "-fc", script]),
        "v 7 2 v\nG unset 0 unset\nv 7 2 v\n"
    );
}

#[test]
fn bash_declare_g_still_targets_the_global_scope() {
    let script = "g() { declare -g s=v; declare -ga a=(1 2); }; \
                  f() { local s=o; local -a a=(z); g; echo \"$s ${a[*]}\"; }; f; echo \"$s ${a[*]}\"";
    assert_eq!(osh(&["bash", "-c", script]), "o z\nv 1 2\n");
}

#[test]
fn history_parameters_list_past_events_newest_first() {
    let dir = std::env::temp_dir().join(format!("osh-histparam-{}", std::process::id()));
    std::fs::write(&dir, "echo one two\nls -la\nlast\n").expect("write history file");
    let script = format!(
        "HISTFILE={}; HISTSIZE=50; fc -R; print -r -- \"$HISTCMD ${{#history}} ${{(k)history}}\"; \
         print -r -- \"$historywords\"; print -r -- \"${{history[(r)ec*]}}|${{history[3]}}\"",
        dir.display()
    );
    let out = osh(&["zsh", "-fc", &script]);
    let _ = std::fs::remove_file(&dir);
    assert_eq!(out, "3 2 2 1\n-la ls two one echo\necho one two|last\n");
}

/// Wraps built-in widgets the way `zsh-autosuggestions` does and types at a real PTY.
#[test]
fn wrapped_builtin_widgets_edit_the_live_line() {
    let driver = r#"
import os, pty, select, shutil, sys, tempfile, time
RC = r'''
PROMPT='P> '; HISTFILE=$ZDOTDIR/hist; HISTSIZE=50; KEYTIMEOUT=1
accept() { BUFFER="$BUFFER$POSTDISPLAY"; POSTDISPLAY=; zle orig-$WIDGET -- "$@" }
modify() { POSTDISPLAY=; zle orig-$WIDGET -- "$@"; [[ $BUFFER == *hel ]] && POSTDISPLAY='lo world' }
for w in end-of-line; do zle -A $w orig-$w; zle -N $w accept; done
for w in self-insert backward-kill-word backward-word up-line-or-history vi-delete vi-backward-word \
         bracketed-paste kill-line; do zle -A $w orig-$w; zle -N $w modify; done
'''
def run(steps, rc=""):
    d = tempfile.mkdtemp(prefix="osh-wrapped-")
    open(d + "/.zshrc", "w").write(RC + rc)
    open(d + "/hist", "w").write("print -r old\nprint -r new\n")
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe(sys.argv[1], [sys.argv[1], "zsh", "-i"], dict(os.environ, ZDOTDIR=d, TERM="xterm"))
    seen = bytearray()
    def wait(pred, limit):
        end = time.monotonic() + limit
        while time.monotonic() < end and not pred():
            if select.select([fd], [], [], 0.02)[0]:
                try: seen.extend(os.read(fd, 65536))
                except OSError: return
    wait(lambda: b"P> " in seen, 10)
    for s in steps + [b" > $ZDOTDIR/out\r"]:
        os.write(fd, s)
        wait(lambda: False, 0.15)
    out = d + "/out"
    wait(lambda: os.path.exists(out) and os.path.getsize(out) > 0, 10)
    os.kill(pid, 9); os.waitpid(pid, 0); os.close(fd)
    text = open(out).read().strip() if os.path.exists(out) else None
    shutil.rmtree(d, ignore_errors=True)
    return text, bytes(seen)
CASES = [
    ("accept", [b"print -r hel", b"\x05"], "", "hello world"),
    ("kill+yank", [b"print -r a bb", b"\x17", b"\x19", b"c"], "", "a bbc"),
    ("word+kill", [b"print -r a bb", b"\x1bb", b"\x0b", b"c"], "", "a c"),
    ("history", [b"\x1b[A", b"\x1b[A"], "", "old"),
    ("paste", [b"print -r ", b"\x1b[200~x y\x1b[201~"], "", "x y"),
    ("vi db", [b"print -r aa bbc", b"\x1b", b"db", b"A"], "bindkey -v", "aa c"),
]
failed = False
for name, steps, rc, want in CASES:
    got, raw = run(steps, rc)
    if got != want:
        failed = True
        print(f"{name}: want {want!r} got {got!r} raw {raw[-300:]!r}")
sys.exit(failed)
"#;
    let out = Command::new("python3")
        .args(["-c", driver, OSH_BIN])
        .output()
        .expect("run PTY driver");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn accept_line_clears_rendered_postdisplay_and_magic_space_slices_inline() {
    let driver = r#"
import errno, os, pty, select, shutil, signal, subprocess, sys, tempfile, time

osh = sys.argv[1]
RC = r'''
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
zle -A self-insert orig-self-insert; zle -N self-insert _w_si
zle -A magic-space orig-magic-space; zle -N magic-space _w_ms
zle -A accept-line orig-accept-line; zle -N accept-line _w_al
'''

def run_session(action):
    d = tempfile.mkdtemp(prefix="osh-as-fix-")
    open(d + "/.zshrc", "w").write(RC)
    master, slave = pty.openpty()
    env = dict(os.environ, ZDOTDIR=d, TERM="xterm-256color")
    p = subprocess.Popen(
        [osh, "zsh", "-i"], stdin=slave, stdout=slave, stderr=slave,
        env=env, close_fds=True, start_new_session=True,
    )
    os.close(slave)
    buf = bytearray()
    def drain(dur):
        end = time.monotonic() + dur
        while time.monotonic() < end:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                try:
                    data = os.read(master, 8192)
                    if not data: break
                    buf.extend(data)
                except OSError as e:
                    if e.errno == errno.EIO: break
                    raise
    def wait_for(needle, limit=8.0):
        end = time.monotonic() + limit
        while time.monotonic() < end and needle not in buf:
            drain(0.05)
    try:
        wait_for(b"P> ")
        action(master, buf, drain, wait_for)
        os.write(master, b"\x03exit\r")
        drain(0.4)
    finally:
        try:
            p.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except OSError:
                try:
                    p.kill()
                except OSError:
                    pass
            try:
                p.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        os.close(master)
        shutil.rmtree(d, ignore_errors=True)

def check_accept_clears(master, buf, drain, wait_for):
    os.write(master, b"print hi")
    wait_for(b"\x1b[90m ghost_suffix\x1b[0m")
    before = len(buf)
    os.write(master, b"\r")
    wait_for(b"hi\r\n")
    after = bytes(buf[before:])
    nl = after.find(b"\r\n")
    assert nl != -1, f"missing CRLF after Enter: {after!r}"
    pre_exec = after[:nl]
    assert b"\x1b[J" in pre_exec, f"expected erase-below before CRLF: {pre_exec!r}"
    assert b"ghost_suffix" not in pre_exec and b"\x1b[90m" not in pre_exec, (
        f"stale gray POSTDISPLAY left in pre-exec redraw: {pre_exec!r}"
    )

def check_magic_space_slices(master, buf, drain, wait_for):
    os.write(master, b"echo")
    wait_for(b"\x1b[90m hello\x1b[0m")
    before = len(buf)
    os.write(master, b" ")
    drain(0.4)
    after = bytes(buf[before:])
    assert b"\x1b[90mhello\x1b[0m" in after, (
        f"expected magic-space to slice leading space from POSTDISPLAY: {after!r}"
    )
    assert b"\x1b[90m hello\x1b[0m" not in after, (
        f"leading space was not sliced from POSTDISPLAY: {after!r}"
    )

run_session(check_accept_clears)
run_session(check_magic_space_slices)
"#;
    let out = Command::new("python3")
        .args(["-c", driver, OSH_BIN])
        .output()
        .expect("run PTY regression driver");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn lbuffer_and_rbuffer_writes_sync_buffer_and_cursor_live_inside_wrapped_widgets() {
    let script = r#"
REPORT="$1"
_inner_pick() {
    RBUFFER=""
    LBUFFER="echo SELECTED_CMD"
    print -r -- "INNER:B=[$BUFFER]|L=[$LBUFFER]|R=[$RBUFFER]|C=[$CURSOR]" >> "$REPORT"
}
_outer_wrap() {
    local orig="$BUFFER"
    _inner_pick
    print -r -- "OUTER:O=[$orig]|B=[$BUFFER]|L=[$LBUFFER]|R=[$RBUFFER]|C=[$CURSOR]" >> "$REPORT"
    BUFFER+="_OK"
    (( CURSOR = $#BUFFER - 3 ))
    print -r -- "AFTER:B=[$BUFFER]|L=[$LBUFFER]|R=[$RBUFFER]|C=[$CURSOR]" >> "$REPORT"
}
zle -N outer-wrap _outer_wrap
bindkey '^R' outer-wrap
"#;
    let dir = std::env::temp_dir().join(format!("osh-zle-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let report = dir.join("report.txt");
    std::fs::write(
        dir.join(".zshrc"),
        format!(
            "PROMPT='P> '\n{}",
            script.replace("$1", &report.display().to_string())
        ),
    )
    .expect("write .zshrc");

    let driver = r#"
import errno, os, pty, select, subprocess, sys, time
osh, zdot, report = sys.argv[1], sys.argv[2], sys.argv[3]
master, slave = pty.openpty()
p = subprocess.Popen(
    [osh, "zsh", "-i"], stdin=slave, stdout=slave, stderr=slave,
    env=dict(os.environ, ZDOTDIR=zdot, TERM="xterm-256color"),
    close_fds=True, start_new_session=True,
)
os.close(slave)
buf = bytearray()
def wait_for(pred, limit=6.0):
    end = time.monotonic() + limit
    while time.monotonic() < end and not pred():
        r, _, _ = select.select([master], [], [], 0.04)
        if r:
            try:
                d = os.read(master, 8192)
                if not d: break
                buf.extend(d)
            except OSError as e:
                if e.errno == errno.EIO: break
                raise
try:
    wait_for(lambda: b"P> " in buf)
    os.write(master, b"echo TAIL\x1b[D\x1b[D\x1b[D\x1b[D")
    wait_for(lambda: b"TAIL" in buf)
    os.write(master, b"\x12")
    wait_for(lambda: os.path.exists(report) and os.path.getsize(report) >= 120)
    os.write(master, b"\x03exit\r")
    p.wait(timeout=3)
finally:
    if p.poll() is None:
        p.kill(); p.wait()
    os.close(master)
"#;
    let out = Command::new("python3")
        .args(["-c", driver, OSH_BIN])
        .arg(&dir)
        .arg(&report)
        .output()
        .expect("run live sync PTY driver");
    let got = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        got,
        "INNER:B=[echo SELECTED_CMD]|L=[echo SELECTED_CMD]|R=[]|C=[17]\n\
OUTER:O=[echo TAIL]|B=[echo SELECTED_CMD]|L=[echo SELECTED_CMD]|R=[]|C=[17]\n\
AFTER:B=[echo SELECTED_CMD_OK]|L=[echo SELECTED_CMD]|R=[_OK]|C=[17]\n"
    );
}
