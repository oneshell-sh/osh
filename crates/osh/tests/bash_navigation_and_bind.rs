#![forbid(unsafe_code)]

//! Wave 4 Bash navigation, `bash_source_fullpath`, interactive `autocd`, and `bind` tests.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("osh-wave4-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_osh(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> (String, String, i32) {
    let mut cmd = Command::new(OSH_BIN);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run osh");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn bash_cdable_vars_abs_rel_precedence_and_errors() {
    let tmp = TempDir::new("cdable");
    let sub = tmp.0.join("sub");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    let sub_s = sub.to_string_lossy();
    let script = format!(
        r#"
mydir='{sub_s}'
cd mydir 2>/dev/null; echo "off=$?"
shopt -s cdable_vars
out=$(cd mydir)
echo "abs_rc=$? abs_out=$out"
cd '{base}'
reldir=sub
rel_out=$(cd reldir)
echo "rel_rc=$? rel_out=$rel_out"
cd '{base}'
sub=/
cd sub
echo "existing=$(pwd)"
cd '{base}'
badvar=does_not_exist
cd badvar 2>/dev/null; echo "bad=$?"
"#,
        base = tmp.0.to_string_lossy()
    );
    let (out, err, code) = run_osh(&tmp.0, &["bash", "--norc", "-c", &script], &[]);
    assert_eq!(code, 0, "stderr={err}");
    assert_eq!(
        out,
        format!(
            "off=1\nabs_rc=0 abs_out={sub_s}\nrel_rc=0 rel_out={sub_s}\nexisting={sub_s}\nbad=1\n"
        )
    );
}

#[test]
fn bash_cdspell_interactive_only_and_single_edit_rules() {
    let tmp = TempDir::new("cdspell");
    let alpha_beta = tmp.0.join("alpha").join("beta");
    let sub = tmp.0.join("sub");
    std::fs::create_dir_all(&alpha_beta).expect("mkdir alpha/beta");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    let base = tmp.0.to_string_lossy();

    // Non-interactive must NOT spell-correct.
    let (ni_out, ni_err, ni_code) = run_osh(
        &tmp.0,
        &["bash", "--norc", "-c", "shopt -s cdspell; cd sbu; pwd"],
        &[],
    );
    assert_eq!(ni_code, 0);
    assert_eq!(ni_out.trim(), base.as_ref());
    assert!(ni_err.contains("No such file or directory"), "err={ni_err}");

    // Interactive corrects transposition, missing, extra, substitution, multi-component, and abs.
    let script = format!(
        r#"
shopt -s cdspell
o=$(cd sbu); echo "T:$o|$(pwd)"
cd sbu >/dev/null; echo "T_PWD=$(pwd)"; cd '{base}'
o=$(cd su); echo "M:$o"
o=$(cd subb); echo "E:$o"
o=$(cd sux); echo "S:$o"
cd alhpa/btea >/dev/null; echo "MC_PWD=$(pwd)"; cd '{base}'
o=$(cd '{base}/sbu'); echo "ABS:$o"
cd ahlpa/beta 2>/dev/null; echo "TWO=$?"
echo "STAY=$(pwd)"
"#
    );
    let (out, err, code) = run_osh(&tmp.0, &["bash", "--norc", "-ic", &script], &[]);
    assert_eq!(code, 0, "stderr={err}");
    let expected = [
        format!("T:sub|{base}"),
        format!("T_PWD={base}/sub"),
        "M:sub".to_owned(),
        "E:sub".to_owned(),
        "S:sub".to_owned(),
        format!("MC_PWD={base}/alpha/beta"),
        format!("ABS:{base}/sub"),
        "TWO=1".to_owned(),
        format!("STAY={base}"),
    ]
    .join("\n")
        + "\n";
    assert_eq!(out, expected);
}

#[test]
fn bash_source_fullpath_toggle_and_normalization() {
    let tmp = TempDir::new("fullpath");
    let sub = tmp.0.join("sub");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    let script_file = sub.join("s.sh");
    std::fs::write(&script_file, "echo \"SRC=${BASH_SOURCE[0]}\"\n").expect("write script");

    let (off_out, off_err, off_code) = run_osh(
        &tmp.0,
        &["bash", "--norc", "-c", "source sub/s.sh; . ./sub/s.sh"],
        &[],
    );
    assert_eq!(off_code, 0, "stderr={off_err}");
    assert_eq!(off_out, "SRC=sub/s.sh\nSRC=./sub/s.sh\n");

    let abs = script_file.to_string_lossy();
    let (on_out, on_err, on_code) = run_osh(
        &tmp.0,
        &[
            "bash",
            "--norc",
            "-c",
            "shopt -s bash_source_fullpath; source sub/s.sh; . sub/../sub/./s.sh",
        ],
        &[],
    );
    assert_eq!(on_code, 0, "stderr={on_err}");
    assert_eq!(on_out, format!("SRC={abs}\nSRC={abs}\n"));
}

#[test]
fn interactive_autocd_bash_and_zsh_and_noninteractive_preserved() {
    let tmp = TempDir::new("autocd");
    let sub = tmp.0.join("sub");
    let bin = tmp.0.join("bin");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    let shadow = tmp.0.join("mytool");
    std::fs::create_dir_all(&shadow).expect("mkdir shadow");
    let shadow_exe = bin.join("mytool");
    std::fs::write(&shadow_exe, "#!/bin/sh\necho EXEC_WIN\n").expect("write mytool");
    let mut perms = std::fs::metadata(&shadow_exe).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&shadow_exe, perms).expect("chmod");

    let base = tmp.0.to_string_lossy();
    let sub_s = sub.to_string_lossy();

    // Non-interactive bash -c must still fail with Is a directory / 126.
    let (ni_out, ni_err, ni_code) = run_osh(
        &tmp.0,
        &["bash", "--norc", "-c", &format!("shopt -s autocd; {sub_s}")],
        &[],
    );
    assert_eq!(ni_code, 126, "out={ni_out} err={ni_err}");
    assert!(ni_err.contains("Is a directory"), "err={ni_err}");

    // Interactive bash -ic performs autocd and prints `cd -- <dir>` to stderr.
    let path_env = format!("{}:/usr/bin:/bin", bin.to_string_lossy());
    let bash_script = format!(
        "shopt -s autocd\n{sub_s}\necho \"P1=$PWD O1=$OLDPWD\"\n..\necho \"P2=$PWD\"\nmytool\n"
    );
    let (b_out, b_err, b_code) = run_osh(
        &tmp.0,
        &["bash", "--norc", "-ic", &bash_script],
        &[("PATH", &path_env)],
    );
    assert_eq!(b_code, 0, "stderr={b_err}");
    assert_eq!(
        b_out,
        format!("P1={sub_s} O1={base}\nP2={base}\nEXEC_WIN\n")
    );
    assert!(
        b_err.contains(&format!("cd -- {sub_s}\n")),
        "stderr={b_err}"
    );
    assert!(b_err.contains("cd -- ..\n"), "stderr={b_err}");

    // Interactive zsh -fic performs autocd silently (no bash `cd --` message).
    let zsh_script = format!("setopt autocd\n{sub_s}\necho \"ZP=$PWD ZO=$OLDPWD\"\n");
    let (z_out, z_err, z_code) = run_osh(&tmp.0, &["zsh", "-fic", &zsh_script], &[]);
    assert_eq!(z_code, 0, "stderr={z_err}");
    assert_eq!(z_out, format!("ZP={sub_s} ZO={base}\n"));
    assert!(!z_err.contains("cd --"), "stderr={z_err}");
}

#[test]
fn bash_bind_full_lifecycle_flags_and_init_file() {
    let tmp = TempDir::new("bind");
    let inputrc = tmp.0.join("inputrc");
    std::fs::write(
        &inputrc,
        "# comment\nset bell-style none\n\"\\C-y\":clear-screen\n",
    )
    .expect("write inputrc");

    let script = format!(
        r#"
bind -l | grep -qx accept-line && echo L_OK
bind -V | grep -q "editing-mode is set to \`emacs'" && echo V_DEF
bind 'set completion-ignore-case on'
bind -v | grep -qx "set completion-ignore-case on" && echo v_SET
bind -V | grep -q "completion-ignore-case is set to \`on'" && echo V_SET
bind 'set no-such-rl-var on' 2>&1 | grep -q "unknown variable name" && echo BAD_VAR_WARN
bind -x '"\C-t":"echo hi"'
bind -X | grep -qx '"\\C-t" "echo hi"' && echo X_OK
bind '"\C-t": forward-char'
bind -q forward-char | grep -q '"\\C-t"' && echo Q_ADDED
bind -p | grep -qx '"\\C-t": forward-char' && echo p_OK
bind -P | grep -q 'forward-char can be found on .*"\\C-t"' && echo P_OK
bind -r '\C-t'
bind -q forward-char | grep -q '"\\C-t"' || echo R_OK
bind '"\C-x\C-e": "echo macro"'
bind -s | grep -qx '"\\C-x\\C-e": "echo macro"' && echo s_OK
bind -S | grep -qx '\\C-x\\C-e outputs echo macro' && echo S_OK
bind -u accept-line
bind -q accept-line >/dev/null; echo "U_RC=$?"
bind -q no-such-fn 2>/dev/null; echo "BAD_Q=$?"
bind -m vi-command -q next-history | grep -q '"j"' && echo KM_OK
bind -m bogus-km 2>/dev/null; echo "BAD_KM=$?"
bind -f '{rc}'
bind -V | grep -q "bell-style is set to \`none'" && echo F_VAR
bind -q clear-screen | grep -q '"\\C-y"' && echo F_BIND
"#,
        rc = inputrc.to_string_lossy()
    );
    let (out, err, code) = run_osh(&tmp.0, &["bash", "--norc", "-c", &script], &[]);
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    for marker in [
        "L_OK",
        "V_DEF",
        "v_SET",
        "V_SET",
        "BAD_VAR_WARN",
        "X_OK",
        "Q_ADDED",
        "p_OK",
        "P_OK",
        "R_OK",
        "s_OK",
        "S_OK",
        "U_RC=1",
        "BAD_Q=1",
        "KM_OK",
        "BAD_KM=1",
        "F_VAR",
        "F_BIND",
    ] {
        assert!(
            out.lines().any(|l| l == marker),
            "missing {marker} in:\n{out}\nstderr={err}"
        );
    }
}
