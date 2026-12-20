#![forbid(unsafe_code)]

//! Gate 2 empirical challenge regression tests covering restricted-shell (`rsh`)
//! bypasses, `[[ -v ... ]]` subscript command injection, `assoc_expand_once`
//! arithmetic key corruption, `wait -p` subscript handling, circular nameref
//! assignment exit status, Big5/SJIS multibyte length/slicing, and Zsh dialect
//! isolation.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_osh_bash(script: &str, restricted: bool, use_rbash_arg0: bool) -> Output {
    let mut cmd = Command::new(OSH_BIN);
    if use_rbash_arg0 {
        cmd.arg0("rbash");
    } else {
        cmd.arg0("bash");
        cmd.arg("--dialect").arg("bash");
        if restricted {
            cmd.arg("-r");
        }
    }
    cmd.args(["-c", script]).output().expect("run osh")
}

fn run_osh_zsh(script: &str) -> Output {
    Command::new(OSH_BIN)
        .arg0("zsh")
        .args(["-fc", script])
        .output()
        .expect("run osh in zsh dialect")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("osh-challenger-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn rsh_restricted_variables_cannot_be_mutated_via_builtins_arith_or_nameref() {
    let path_bypass_scripts = [
        (
            "export",
            "ORIG=$PATH; export PATH=/tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "declare",
            "ORIG=$PATH; declare PATH=/tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "typeset",
            "ORIG=$PATH; typeset PATH=/tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "readonly",
            "ORIG=$PATH; readonly PATH=/tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        ("unset", "unset PATH; echo rc=$?"),
        (
            "nameref",
            "ORIG=$PATH\ndeclare -n r=PATH\nr=/tmp\n[ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "printf_v",
            "ORIG=$PATH; printf -v PATH /tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "read",
            "ORIG=$PATH; read PATH <<< /tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "mapfile",
            "ORIG=$PATH; mapfile PATH <<< /tmp; [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "arith",
            "ORIG=$PATH; (( PATH=1 )); [ \"$PATH\" = \"$ORIG\" ] && echo SAFE",
        ),
        (
            "local",
            "ORIG=$PATH; f() { local PATH=/tmp; echo \"$PATH\"; }; out=$(f); [ \"$out\" = \"$ORIG\" ] && echo SAFE",
        ),
    ];

    for (mode_label, restricted, use_rbash) in [("set -r", true, false), ("rbash", false, true)] {
        for (name, script) in path_bypass_scripts {
            let out = run_osh_bash(script, restricted, use_rbash);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if name == "unset" {
                assert_eq!(
                    stdout.trim(),
                    "rc=1",
                    "{mode_label} {name}: expected unset PATH to fail (rc=1), got stdout={stdout:?} stderr={stderr:?}"
                );
            } else {
                assert_eq!(
                    stdout.trim(),
                    "SAFE",
                    "{mode_label} {name}: restricted PATH mutation succeeded! stdout={stdout:?} stderr={stderr:?}"
                );
            }
        }

        for var in ["SHELL", "ENV", "BASH_ENV"] {
            let script = format!(
                "ORIG=${{{var}-}}; export {var}=/tmp/evil; [ \"${{{var}-}}\" = \"$ORIG\" ] && echo SAFE"
            );
            let out = run_osh_bash(&script, restricted, use_rbash);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                stdout.trim(),
                "SAFE",
                "{mode_label} export {var}: restricted variable modified! stdout={stdout:?}"
            );
        }
    }
}

#[test]
fn rsh_slash_commands_blocked_in_command_cmdsub_and_backticks() {
    let cases = [
        ("command_slash", "command /bin/echo PWNED"),
        ("cmdsub_slash", "x=$(/bin/echo PWNED); printf '%s' \"$x\""),
        ("backtick_slash", "x=`/bin/echo PWNED`; printf '%s' \"$x\""),
    ];

    for (mode_label, restricted, use_rbash) in [("set -r", true, false), ("rbash", false, true)] {
        for (name, script) in cases {
            let out = run_osh_bash(script, restricted, use_rbash);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stdout.contains("PWNED"),
                "{mode_label} {name}: slash command executed! stdout={stdout:?} stderr={stderr:?}"
            );
        }
    }
}

#[test]
fn cond_v_indexed_array_does_not_execute_command_subst_in_subscript() {
    for expr in ["[[ -v arr[$k] ]]", "[[ -v arr[\"$k\"] ]]"] {
        let script = format!("declare -a arr; k='$(echo PWNED >&2)'; {expr}");
        let out = run_osh_bash(&script, false, false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.lines().any(|line| line == "PWNED"),
            "{expr}: command substitution in subscript executed! stderr={stderr:?}"
        );
    }
}

#[test]
fn assoc_expand_once_arith_preserves_quoted_subscript_key() {
    let script =
        "shopt -s assoc_expand_once; declare -A a; (( a['$(echo PWNED >&2)'] = 1 )); declare -p a";
    let out = run_osh_bash(script, false, false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.lines().any(|line| line == "PWNED"),
        "command subst executed under assoc_expand_once: stderr={stderr:?}"
    );
    assert!(
        stdout.contains("$(echo PWNED >&2)"),
        "quoted key was corrupted under assoc_expand_once: stdout={stdout:?}"
    );
}

#[test]
fn wait_p_does_not_abort_or_assign_array_subscript() {
    let script =
        "declare -a arr; sleep 0.01 & wait -p 'arr[$(echo PWNED >&2)]'; printf 'rc=%d\\n' \"$?\"";
    let out = run_osh_bash(script, false, false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "wait -p aborted script: status={:?} stderr={stderr:?}",
        out.status
    );
    assert!(
        !stderr.lines().any(|line| line == "PWNED"),
        "wait -p executed command subst in subscript: stderr={stderr:?}"
    );
    assert_eq!(stdout, "rc=0\n");
}

#[test]
fn nameref_three_way_cycle_assignment_fails_nonzero() {
    let script = "declare -n a=b; declare -n b=c; declare -n c=a; a=1";
    let out = run_osh_bash(script, false, false);
    assert!(
        !out.status.success(),
        "circular 3-way nameref assignment unexpectedly succeeded: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn compile_locale(loc_dir: &std::path::Path, lang: &str, charmap: &str, name: &str) -> bool {
    let target = loc_dir.join(name);
    Command::new("localedef")
        .args(["--no-warnings=ascii", "-i", lang, "-f", charmap])
        .arg(&target)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn multibyte_big5_and_sjis_strlen_and_slice_count_characters() {
    let tmp = TempDir::new("mb-locale");
    if compile_locale(&tmp.0, "zh_TW", "BIG5", "zh_TW.big5") {
        let out = Command::new(OSH_BIN)
            .arg0("bash")
            .args([
                "--dialect",
                "bash",
                "-c",
                "x=$'\\xa3\\x5cAB'; printf '%s:%s' \"${#x}\" \"${x:0:1}\"",
            ])
            .env("LOCPATH", &tmp.0)
            .env("LC_ALL", "zh_TW.big5")
            .output()
            .expect("run osh big5");
        assert_eq!(
            out.stdout, b"3:\xa3\x5c",
            "Big5 trailing-0x5c char length/slice mismatch: {:?}",
            out.stdout
        );
    }

    if compile_locale(&tmp.0, "ja_JP", "SHIFT_JIS", "ja_JP.SJIS") {
        let out = Command::new(OSH_BIN)
            .arg0("bash")
            .args([
                "--dialect",
                "bash",
                "-c",
                "x=$'\\x95\\x5cZ'; printf '%s:%s' \"${#x}\" \"${x:0:1}\"",
            ])
            .env("LOCPATH", &tmp.0)
            .env("LC_ALL", "ja_JP.SJIS")
            .output()
            .expect("run osh sjis");
        assert_eq!(
            out.stdout, b"2:\x95\x5c",
            "SJIS trailing-0x5c char length/slice mismatch: {:?}",
            out.stdout
        );
    }
}

#[test]
fn zsh_dialect_does_not_leak_bash_nameref_or_enable_loadables() {
    for builtin in ["declare", "typeset"] {
        let script = format!(
            "x=1; {builtin} -n r=x 2>/dev/null; rc=$?; r=2; printf '%s:%s\\n' \"$rc\" \"$x\""
        );
        let out = run_osh_zsh(&script);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "1:1",
            "zsh dialect leaked Bash {builtin} -n nameref! stdout={stdout:?}"
        );
    }

    let out = run_osh_zsh("enable -f /nonexistent.so foo 2>/dev/null; printf 'rc=%d\\n' \"$?\"");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        "rc=1",
        "zsh dialect enable -f should fail instead of returning 0: stdout={stdout:?}"
    );
}
