#![forbid(unsafe_code)]

//! Wave 3 Bash compatibility tests:
//! 1. `PS1`/`@P` date/time, `\#`, `\l`, and `\u` UID fallback escapes
//! 2. Linux `ulimit` `-e`, `-i`, `-q`, `-r`, `-x`, `-R` flags
//! 3. `EXECIGNORE` in Bash `$PATH` resolution (including `FNM_CASEFOLD` and hash cache bypass)
//! 4. Bash negative `SHLVL` clamping to `0` (while Zsh preserves `-5 -> -4`)
//! 5. Bash `help` exact-match priority

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
#[cfg(target_os = "linux")]
const BASH_BIN: &str = "/usr/bin/bash";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("osh-wave3-{prefix}-{}-{id}", std::process::id()));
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

fn run_cmd(
    bin: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    unset: &[&str],
) -> (String, String, i32) {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in unset {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run command");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn bash_prompt_date_time_hash_tty_and_user_fallback() {
    let script = r#"
TZ=UTC
d='\d'; t='\t'; T='\T'; at='\@'; A='\A'
dfmt='\D{%Y-%m-%d}'; dempty='\D{}'; dunclosed='\D{%Y'; dplain='\D'
h='\#'; tty='\l'
printf "d=%s\n" "${d@P}"
printf "t=%s\n" "${t@P}"
printf "T=%s\n" "${T@P}"
printf "at=%s\n" "${at@P}"
printf "A=%s\n" "${A@P}"
printf "dfmt=%s\n" "${dfmt@P}"
printf "dempty=%s\n" "${dempty@P}"
printf "dunclosed=%s\n" "${dunclosed@P}"
printf "dplain=%s\n" "${dplain@P}"
printf "h=%s\n" "${h@P}"
printf "tty=%s\n" "${tty@P}"
TZ=Asia/Tokyo
jfmt='\D{%z}'
printf "tz_tokyo=%s\n" "${jfmt@P}"
TZ=UTC
ufmt='\D{%z}'
printf "tz_utc=%s\n" "${ufmt@P}"
"#;
    let (out, err, code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", script], &[], &[]);
    assert_eq!(code, 0, "stderr={err}");
    let lines: Vec<&str> = out.lines().collect();
    let get = |prefix: &str| {
        lines
            .iter()
            .find_map(|l| l.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("missing {prefix} in output:\n{out}"))
    };

    // \d -> "Mon Dec 21" (3-char weekday, space, 3-char month, space, 2-char day)
    let d = get("d=");
    let d_parts: Vec<&str> = d.split_whitespace().collect();
    assert_eq!(d_parts.len(), 3, "unexpected \\d output: {d:?}");
    assert_eq!(d_parts[0].len(), 3);
    assert_eq!(d_parts[1].len(), 3);
    assert!(d_parts[2].chars().all(|c| c.is_ascii_digit()), "d={d:?}");

    // \t, \T -> HH:MM:SS
    for key in ["t=", "T="] {
        let v = get(key);
        let b = v.as_bytes();
        assert!(
            b.len() == 8
                && b[2] == b':'
                && b[5] == b':'
                && b.iter()
                    .enumerate()
                    .all(|(i, c)| i == 2 || i == 5 || c.is_ascii_digit()),
            "unexpected {key} value: {v:?}"
        );
    }
    // \@ -> HH:MM AM/PM
    let at = get("at=");
    assert!(
        at.len() == 8 && (at.ends_with(" AM") || at.ends_with(" PM")) && &at[2..3] == ":",
        "unexpected \\@ output: {at:?}"
    );
    // \A -> HH:MM
    let a = get("A=");
    assert!(
        a.len() == 5
            && &a[2..3] == ":"
            && a.bytes()
                .enumerate()
                .all(|(i, c)| i == 2 || c.is_ascii_digit()),
        "unexpected \\A output: {a:?}"
    );
    // \D{%Y-%m-%d} -> YYYY-MM-DD
    let dfmt = get("dfmt=");
    assert!(
        dfmt.len() == 10 && &dfmt[4..5] == "-" && &dfmt[7..8] == "-",
        "unexpected \\D{{%Y-%m-%d}} output: {dfmt:?}"
    );
    assert!(!get("dempty=").is_empty(), "\\D{{}} must expand %X");
    let dunclosed = get("dunclosed=");
    assert!(
        dunclosed.len() == 4 && dunclosed.bytes().all(|b| b.is_ascii_digit()),
        "unexpected unclosed \\D{{%Y output: {dunclosed:?}"
    );
    assert_eq!(get("dplain="), r"\D");
    assert_eq!(get("h="), "1");
    assert_eq!(get("tty="), "tty");
    assert_eq!(get("tz_tokyo="), "+0900");
    assert_eq!(get("tz_utc="), "+0000");

    // \u fallback when USER is unset or empty, vs explicit USER.
    let (expected_user, _, id_code) = run_cmd("id", &["-un"], &[], &[]);
    assert_eq!(id_code, 0);
    let expected_user = expected_user.trim();
    let user_script = r#"
x='\u'
unset USER
printf "unset=%s\n" "${x@P}"
USER=''
printf "empty=%s\n" "${x@P}"
USER=custom_wave3
printf "set=%s\n" "${x@P}"
"#;
    let (u_out, u_err, u_code) = run_cmd(
        OSH_BIN,
        &["bash", "--norc", "-c", user_script],
        &[],
        &["USER"],
    );
    assert_eq!(u_code, 0, "stderr={u_err}");
    assert_eq!(
        u_out,
        format!("unset={expected_user}\nempty={expected_user}\nset=custom_wave3\n")
    );
}

#[test]
fn bash_prompt_tty_basename_under_pty() {
    let py = r#"
import errno, os, pty, select, signal, subprocess, sys, time
osh = sys.argv[1]
master, slave = pty.openpty()
expected = os.path.basename(os.ttyname(slave))
p = subprocess.Popen(
    [osh, "bash", "--norc", "-c", r'x="\l"; printf "TTY=%s\n" "${x@P}"'],
    stdin=slave, stdout=slave, stderr=slave,
    close_fds=True, start_new_session=True,
)
os.close(slave)
buf = bytearray()
t0 = time.monotonic()
while time.monotonic() - t0 < 5.0:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            d = os.read(master, 4096)
        except OSError as e:
            if e.errno == errno.EIO:
                break
            raise
        if not d:
            break
        buf.extend(d)
    if p.poll() is not None and not r:
        break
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
text = buf.decode("utf-8", errors="replace")
assert p.returncode == 0, f"rc={p.returncode} text={text!r}"
assert f"TTY={expected}" in text, f"expected TTY={expected!r} in {text!r}"
"#;
    let (out, err, code) = run_cmd("python3", &["-c", py, OSH_BIN], &[], &[]);
    assert_eq!(code, 0, "stdout={out} stderr={err}");
}

#[cfg(target_os = "linux")]
#[test]
fn bash_linux_ulimit_extra_flags_match_bash() {
    let script = "ulimit -e; ulimit -i; ulimit -q; ulimit -r; ulimit -x; ulimit -R";
    let (bash_out, bash_err, bash_code) = run_cmd(BASH_BIN, &["--norc", "-c", script], &[], &[]);
    assert_eq!(bash_code, 0, "bash stderr={bash_err}");
    let (osh_out, osh_err, osh_code) =
        run_cmd(OSH_BIN, &["bash", "--norc", "-c", script], &[], &[]);
    assert_eq!(osh_code, 0, "osh stderr={osh_err}");
    assert_eq!(osh_out, bash_out);

    let sh_script = "ulimit -Se; ulimit -He; ulimit -Sx; ulimit -Hx";
    let (b_sh, _, b_rc) = run_cmd(BASH_BIN, &["--norc", "-c", sh_script], &[], &[]);
    assert_eq!(b_rc, 0);
    let (o_sh, o_err, o_rc) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", sh_script], &[], &[]);
    assert_eq!(o_rc, 0, "stderr={o_err}");
    assert_eq!(o_sh, b_sh);

    let (all_out, all_err, all_rc) =
        run_cmd(OSH_BIN, &["bash", "--norc", "-c", "ulimit -a"], &[], &[]);
    assert_eq!(all_rc, 0, "stderr={all_err}");
    assert!(
        all_out.contains("-t:"),
        "missing -t in ulimit -a: {all_out}"
    );
    assert!(
        all_out.contains("-n:"),
        "missing -n in ulimit -a: {all_out}"
    );
}

#[test]
fn bash_execignore_skips_matching_candidates_and_cache() {
    let tmp = TempDir::new("execignore");
    let d1 = tmp.0.join("dir1");
    let d2 = tmp.0.join("dir2");
    std::fs::create_dir_all(&d1).expect("create dir1");
    std::fs::create_dir_all(&d2).expect("create dir2");

    let write_exec = |path: PathBuf, body: &str| {
        std::fs::write(&path, format!("#!/bin/sh\necho {body}\n")).expect("write script");
        let mut perms = std::fs::metadata(&path).expect("stat script").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod script");
    };
    write_exec(d1.join("w3probe"), "ONE");
    write_exec(d2.join("w3probe"), "TWO");

    let path_env = format!("{}:{}", d1.display(), d2.display());
    let script = format!(
        r#"
PATH='{path_env}'
echo "default=$(w3probe)"
EXECIGNORE='{d1}/*'
echo "ignored=$(w3probe)"
EXECIGNORE='*.bak:{d1}/*'
echo "multi=$(w3probe)"
EXECIGNORE='{d1_upper}/*'
echo "case_sens=$(w3probe)"
shopt -s nocaseglob
echo "case_insens=$(w3probe)"
shopt -u nocaseglob
EXECIGNORE=''
echo "empty=$(w3probe)"
EXECIGNORE='::'
echo "colons=$(w3probe)"
"#,
        d1 = d1.display(),
        d1_upper = d1.display().to_string().to_ascii_uppercase(),
    );
    let (out, err, code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", &script], &[], &[]);
    assert_eq!(code, 0, "stderr={err}");
    assert_eq!(
        out,
        "default=ONE\nignored=TWO\nmulti=TWO\ncase_sens=TWO\ncase_insens=TWO\nempty=ONE\ncolons=ONE\n"
    );

    // Verify Zsh ignores EXECIGNORE.
    let zsh_script = format!(
        "PATH='{path_env}'; EXECIGNORE='{d1}/*'; w3probe",
        d1 = d1.display()
    );
    let (z_out, z_err, z_code) = run_cmd(OSH_BIN, &["zsh", "-fc", &zsh_script], &[], &[]);
    assert_eq!(z_code, 0, "stderr={z_err}");
    assert_eq!(z_out, "ONE\n");
}

#[test]
fn bash_negative_shlvl_clamps_to_zero_while_zsh_preserves() {
    let (b_neg, b_err, b_code) = run_cmd(
        OSH_BIN,
        &["bash", "--norc", "-c", "echo $SHLVL"],
        &[("SHLVL", "-5")],
        &[],
    );
    assert_eq!(b_code, 0, "stderr={b_err}");
    assert_eq!(b_neg, "0\n");

    let (b_m1, _, b_m1_code) = run_cmd(
        OSH_BIN,
        &["bash", "--norc", "-c", "echo $SHLVL"],
        &[("SHLVL", "-1")],
        &[],
    );
    assert_eq!(b_m1_code, 0);
    assert_eq!(b_m1, "0\n");

    let (b_zero, _, b_z_code) = run_cmd(
        OSH_BIN,
        &["bash", "--norc", "-c", "echo $SHLVL"],
        &[("SHLVL", "0")],
        &[],
    );
    assert_eq!(b_z_code, 0);
    assert_eq!(b_zero, "1\n");

    let (z_neg, z_err, z_code) = run_cmd(
        OSH_BIN,
        &["zsh", "-fc", "echo $SHLVL"],
        &[("SHLVL", "-5")],
        &[],
    );
    assert_eq!(z_code, 0, "stderr={z_err}");
    assert_eq!(z_neg, "-4\n");
}

#[test]
fn bash_help_exact_match_priority() {
    let (out, err, code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", "help read"], &[], &[]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.starts_with("read: read "), "got: {out:?}");
    assert!(
        !out.contains("Shell commands matching keyword"),
        "got: {out:?}"
    );
    assert!(!out.contains("readonly"), "got: {out:?}");

    let (s_out, _, s_code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", "help -s read"], &[], &[]);
    assert_eq!(s_code, 0);
    assert_eq!(s_out.lines().count(), 1, "got: {s_out:?}");
    assert!(s_out.starts_with("read: read "), "got: {s_out:?}");

    let (d_out, _, d_code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", "help -d read"], &[], &[]);
    assert_eq!(d_code, 0);
    assert_eq!(d_out.lines().count(), 1, "got: {d_out:?}");
    assert!(d_out.starts_with("read - "), "got: {d_out:?}");

    let (pre_out, _, pre_code) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", "help re"], &[], &[]);
    assert_eq!(pre_code, 0);
    assert!(
        pre_out.contains("Shell commands matching keyword `re'"),
        "got: {pre_out:?}"
    );
    assert!(pre_out.contains("read:"), "got: {pre_out:?}");
    assert!(pre_out.contains("readonly:"), "got: {pre_out:?}");

    let (glob_out, _, glob_code) =
        run_cmd(OSH_BIN, &["bash", "--norc", "-c", "help 'read*'"], &[], &[]);
    assert_eq!(glob_code, 0);
    assert!(glob_out.contains("read:"), "got: {glob_out:?}");
    assert!(glob_out.contains("readarray:"), "got: {glob_out:?}");
    assert!(glob_out.contains("readonly:"), "got: {glob_out:?}");
}
