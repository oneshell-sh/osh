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
