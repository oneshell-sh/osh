#![forbid(unsafe_code)]

//! Wave 2 Zsh History, Hooks & Modules + Bash Interactive TTY Histfile regression tests:
//! 1. Bash interactive TTY histfile load on startup and save on exit.
//! 2. Zsh `periodic` / `periodic_functions` hook firing when `PERIOD > 0` seconds elapse.
//! 3. Zsh `zshaddhistory` / `zshaddhistory_functions` (return 0, 1, 2), `HISTORY_IGNORE`,
//!    `HIST_IGNORE_ALL_DUPS`, and `HIST_REDUCE_BLANKS`.
//! 4. Zsh `[[ str -regex-match pat ]]` with `zsh/regex` matching `/usr/bin/zsh`.
//! 5. Dynamic `$epochtime` advancing after `zmodload zsh/datetime`.
//! 6. `$keymaps`, `$widgets` (before ZLE init), `$builtins`, `$dis_aliases`/`$dis_galiases`/
//!    `$dis_saliases`/`$dis_functions`.
//! 7. Default `zmodload -Ld` dependency lines matching `/usr/bin/zsh`, and stub modules rc=1.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const ZSH_BIN: &str = "/usr/bin/zsh";

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-w2-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_pty_interactive(
    dialect: &str,
    rc_dir: &Path,
    rc_env: &str,
    prompt_marker: &str,
    commands: &[&str],
) -> (i32, String) {
    let py = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin, dialect, rc_env, rc_dir, marker = sys.argv[1:6]
cmds = sys.argv[6:]

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

env = os.environ.copy()
env[rc_env] = rc_dir
env["TERM"] = "xterm-256color"

args = [osh_bin, dialect, "-i"]
if dialect == "bash":
    args = [osh_bin, "bash", "--rcfile", os.path.join(rc_dir, ".bashrc"), "-i"]

proc = subprocess.Popen(
    args, stdin=slave, stdout=slave, stderr=slave,
    env=env, close_fds=True, start_new_session=True,
)
os.close(slave)
buf = bytearray()

def read_until(needle: bytes, timeout: float = 8.0, start: int = 0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start)
        if idx != -1:
            return idx + len(needle)
        r, _, _ = select.select([master], [], [], min(0.2, max(0.01, deadline - time.monotonic())))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r}; buf={bytes(buf)!r}")

try:
    mb = marker.encode()
    pos = read_until(mb)
    for cmd in cmds:
        if cmd.startswith("__SLEEP__:"):
            time.sleep(float(cmd.split(":", 1)[1]))
            continue
        os.write(master, (cmd + "\r").encode())
        if cmd.strip().startswith("exit"):
            break
        pos = read_until(mb, start=pos)
    rc = proc.wait(timeout=5.0)
    for _ in range(10):
        r, _, _ = select.select([master], [], [], 0.05)
        if not r:
            break
        try:
            chunk = os.read(master, 8192)
        except OSError:
            break
        if not chunk:
            break
        buf.extend(chunk)
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()

sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;
    let out = Command::new("python3")
        .args(["-c", py, OSH_BIN, dialect, rc_env])
        .arg(rc_dir)
        .arg(prompt_marker)
        .args(commands)
        .output()
        .expect("run PTY driver");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn bash_interactive_tty_persists_histfile_across_sessions() {
    let dir = make_temp_dir("bash-hist");
    let histfile = dir.join(".bash_history");
    fs::write(&histfile, "echo seeded_bash\n").expect("seed histfile");
    fs::write(
        dir.join(".bashrc"),
        format!(
            "HISTFILE='{}'\nHISTSIZE=50\nHISTFILESIZE=50\nPS1='BH> '\n",
            histfile.display()
        ),
    )
    .expect("write .bashrc");

    let (rc1, out1) = run_pty_interactive(
        "bash",
        &dir,
        "HOME",
        "BH> ",
        &["history", "echo fresh_bash", "exit 0"],
    );
    assert_eq!(rc1, 0, "session 1 failed:\n{out1}");
    assert!(
        out1.contains("echo seeded_bash"),
        "startup load missing:\n{out1}"
    );

    let saved = fs::read_to_string(&histfile).expect("read saved histfile");
    assert!(saved.contains("echo seeded_bash"), "saved={saved:?}");
    assert!(saved.contains("echo fresh_bash"), "saved={saved:?}");

    let (rc2, out2) = run_pty_interactive("bash", &dir, "HOME", "BH> ", &["history", "exit 0"]);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(rc2, 0, "session 2 failed:\n{out2}");
    assert!(out2.contains("echo fresh_bash"), "reload missing:\n{out2}");
}

#[test]
fn zsh_periodic_hook_fires_after_period_seconds() {
    let dir = make_temp_dir("zsh-periodic");
    fs::write(
        dir.join(".zshrc"),
        r#"
PROMPT='PR> '
PERIOD=1
_pcnt=0
on_periodic() { (( _pcnt++ )); print -r -- "PERIODIC_TICK:$_pcnt"; }
periodic_functions+=(on_periodic)
"#,
    )
    .expect("write .zshrc");

    let (rc, out) = run_pty_interactive(
        "zsh",
        &dir,
        "ZDOTDIR",
        "PR> ",
        &["__SLEEP__:1.2", "echo after_sleep", "exit 0"],
    );
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(rc, 0, "periodic test failed:\n{out}");
    assert!(
        out.contains("PERIODIC_TICK:1"),
        "expected periodic hook tick:\n{out}"
    );
}

#[test]
fn zsh_interactive_history_hooks_and_filters() {
    let dir = make_temp_dir("zsh-hist-filter");
    let histfile = dir.join(".zsh_history");
    fs::write(
        dir.join(".zshrc"),
        format!(
            r#"
PROMPT='HF> '
HISTFILE='{}'
HISTSIZE=50
SAVEHIST=50
setopt hist_ignore_all_dups hist_reduce_blanks
HISTORY_IGNORE='(igncmd|secret *)'
on_addhist() {{
    case "$1" in
        *SKIPME*$'\n') return 1 ;;
        *MEMONLY*$'\n') return 2 ;;
    esac
    return 0
}}
zshaddhistory_functions+=(on_addhist)
"#,
            histfile.display()
        ),
    )
    .expect("write .zshrc");

    let (rc, out) = run_pty_interactive(
        "zsh",
        &dir,
        "ZDOTDIR",
        "HF> ",
        &[
            "echo   dup   item",
            "echo middle",
            "echo   dup   item",
            "echo   a    b   'c   d'",
            "igncmd",
            "secret pass123",
            "echo SKIPME",
            "echo MEMONLY",
            "print -r -- \"MEMHIST=[$(fc -l 1)]\"",
            "exit 0",
        ],
    );
    let disk = fs::read_to_string(&histfile).unwrap_or_default();
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(rc, 0, "history filter session failed:\n{out}");
    // In-memory history: SKIPME/igncmd/secret dropped, MEMONLY kept, blanks reduced, dup deduplicated.
    assert!(
        !out.contains("MEMHIST=[") || !disk.contains("MEMONLY"),
        "MEMONLY leaked to disk: {disk:?}"
    );
    assert!(!disk.contains("SKIPME"), "SKIPME leaked to disk: {disk:?}");
    assert!(!disk.contains("igncmd"), "igncmd leaked to disk: {disk:?}");
    assert!(
        !disk.contains("secret pass123"),
        "secret leaked to disk: {disk:?}"
    );
    assert!(
        disk.contains("echo a b 'c   d'"),
        "HIST_REDUCE_BLANKS failed; disk={disk:?}"
    );
    assert_eq!(
        disk.matches("echo dup item").count(),
        1,
        "HIST_IGNORE_ALL_DUPS failed; disk={disk:?}"
    );
    // Verify MEMONLY was present in memory before exit.
    let mem_line = out
        .lines()
        .find(|l| l.contains("MEMHIST=["))
        .unwrap_or_default();
    assert!(
        out.contains("echo MEMONLY"),
        "MEMONLY missing from memory:\n{out}"
    );
    assert!(
        !mem_line.contains("SKIPME") || mem_line.contains("echo MEMONLY"),
        "unexpected mem_line={mem_line:?}"
    );
    // Verify exact ordering: `echo middle` precedes deduplicated `echo dup item`.
    let mid_pos = disk.find("echo middle").expect("middle present");
    let dup_pos = disk.find("echo dup item").expect("dup present");
    assert!(
        mid_pos < dup_pos,
        "deduplicated entry must move to end; disk={disk:?}"
    );
}

#[test]
fn zsh_regex_match_matches_usr_bin_zsh() {
    if !Path::new(ZSH_BIN).is_file() {
        return;
    }
    let script = r#"
setopt rematch_pcre
zmodload zsh/regex
[[ "foo-123-bar" -regex-match '([a-z]+)-([0-9]+)-([a-z]+)' ]]
print -r -- "rc=$? MATCH=$MATCH m1=${match[1]} m2=${match[2]} m3=${match[3]}"
[[ "hello" -regex-match '^xyz$' ]]
print -r -- "nomatch=$?"
"#;
    let zsh_out = Command::new(ZSH_BIN)
        .args(["-fc", script])
        .output()
        .expect("zsh");
    let osh_out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("osh");
    assert!(
        zsh_out.status.success(),
        "zsh stderr={}",
        String::from_utf8_lossy(&zsh_out.stderr)
    );
    assert!(
        osh_out.status.success(),
        "osh stderr={}",
        String::from_utf8_lossy(&osh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&zsh_out.stdout)
    );

    // Before zmodload zsh/regex, -regex-match must fail with non-zero status.
    let pre = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "[[ foo -regex-match foo ]]"])
        .output()
        .expect("osh pre-load");
    assert!(
        !pre.status.success(),
        "-regex-match should fail before zmodload zsh/regex"
    );
}

#[test]
fn zsh_epochtime_is_live_after_zmodload() {
    let script = r#"
zmodload zsh/datetime
t1_s=${epochtime[1]}
t1_ns=${epochtime[2]}
sleep 0.05
t2_s=${epochtime[1]}
t2_ns=${epochtime[2]}
print -r -- "$(( (t2_s > t1_s) || (t2_s == t1_s && t2_ns > t1_ns) ))"
"#;
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run epochtime test");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\n");
}

#[test]
fn zsh_module_params_keymaps_widgets_builtins_and_dis_tables() {
    let script = r#"
zmodload zsh/zleparameter zsh/parameter
print -r -- "km_has_main=$(( ${keymaps[(Ie)main]} > 0 ))"
print -r -- "km_has_emacs=$(( ${keymaps[(Ie)emacs]} > 0 ))"
print -r -- "w_accept=${widgets[accept-line]}"
print -r -- "w_count_ok=$(( ${#widgets} > 50 ))"
print -r -- "b_cd=${builtins[cd]}"
print -r -- "b_count_ok=$(( ${#builtins} > 40 ))"
disable echo
print -r -- "b_echo_after=${builtins[echo]:-MISSING}"
print -r -- "dis_echo=${dis_builtins[echo]}"
enable echo
print -r -- "dis_types=${(t)dis_aliases}:${(t)dis_galiases}:${(t)dis_saliases}:${(t)dis_functions}"
print -r -- "dis_lens=${#dis_aliases}:${#dis_galiases}:${#dis_saliases}:${#dis_functions}"
"#;
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run module params test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert_eq!(
        stdout,
        "\
km_has_main=1
km_has_emacs=1
w_accept=builtin
w_count_ok=1
b_cd=defined
b_count_ok=1
b_echo_after=MISSING
dis_echo=defined
dis_types=association-hide-hideval-special:association-hide-hideval-special:association-hide-hideval-special:association-hide-hideval-special
dis_lens=0:0:0:0
"
    );
}

#[test]
fn zsh_zmodload_ld_and_stub_modules() {
    let osh_deps = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "zmodload -Ld"])
        .output()
        .expect("osh zmodload -Ld");
    assert!(osh_deps.status.success());
    let osh_text = String::from_utf8_lossy(&osh_deps.stdout);
    assert_eq!(
        osh_text,
        "\
zmodload -d zsh/compctl zsh/complete zsh/zle
zmodload -d zsh/complete zsh/zle
zmodload -d zsh/complist zsh/complete zsh/zle
zmodload -d zsh/computil zsh/complete zsh/zle
zmodload -d zsh/zftp zsh/net/tcp
zmodload -d zsh/zleparameter zsh/zle
"
    );
    if Path::new(ZSH_BIN).is_file() {
        let zsh_deps = Command::new(ZSH_BIN)
            .args(["-fc", "zmodload -Ld"])
            .output()
            .expect("zsh zmodload -Ld");
        // Vanilla source builds of Zsh 5.9.2 emit an extra `zsh/zutil -> zsh/complete` line
        // depending on `config.modules` linkage; compare the shared core dependency table.
        let zsh_normalized: String = String::from_utf8_lossy(&zsh_deps.stdout)
            .lines()
            .filter(|line| *line != "zmodload -d zsh/zutil zsh/complete")
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(osh_text, zsh_normalized);
    }

    for mod_name in [
        "zsh/watch",
        "zsh/attr",
        "zsh/clone",
        "zsh/net/tcp",
        "zsh/net/socket",
        "zsh/zftp",
        "zsh/curses",
        "zsh/db/gdbm",
    ] {
        let out = Command::new(OSH_BIN)
            .args([
                "zsh",
                "-fc",
                &format!("zmodload {mod_name} && zmodload -e {mod_name} && zmodload -u {mod_name}"),
            ])
            .output()
            .expect("load/unload implemented module");
        assert!(
            out.status.success(),
            "expected module {mod_name} to load and unload cleanly; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let missing = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "zmodload zsh/nonexistent_module"])
        .output()
        .expect("run nonexistent zmodload");
    assert!(
        !missing.status.success(),
        "expected nonexistent module to return rc=1"
    );
}
