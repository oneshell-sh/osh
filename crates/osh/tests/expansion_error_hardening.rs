#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 4 hardening & parity regression tests:
//! 1. `try_combine_fragments` error propagation across brace, slice/fallback, and cond regex paths
//! 2. Cross-platform `libc`-backed `osh_sys::errno_from_name` via `syserror` and `sysseek`
//! 3. GNU Bash 5.3.20 unclosed `\D{fmt` prompt expansion parity
//! 4. Case-insensitive `EXECIGNORE` across `type -P`, `type -a`, `command -v`, and `path_table`

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("osh-wave4-{prefix}-{}-{id}", std::process::id()));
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

fn run_cmd(bin: &str, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(bin)
        .args(args)
        .env("OSH_NO_CACHE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run command");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn try_combine_fragments_propagates_errors_across_brace_slice_and_cond() {
    // 1. Brace alternation path (`expand/glob_ifs/brace.rs`)
    let (_, brace_err, brace_rc) = run_cmd(
        OSH_BIN,
        &[
            "zsh",
            "-fc",
            "setopt RC_EXPAND_PARAM; a=({1..1025}); echo {$a$a,x}",
        ],
    );
    assert_ne!(brace_rc, 0, "brace alternation overflow must fail");
    assert!(
        brace_err.contains("brace expansion limit exceeded"),
        "expected limit error from brace path, got stderr={brace_err:?}"
    );

    // 2. Fallback/slice word path (`expand/param/slice_ops.rs: expand_fallback_word_fragment_raw`)
    let (_, fallback_err, fallback_rc) = run_cmd(
        OSH_BIN,
        &[
            "zsh",
            "-fc",
            "setopt RC_EXPAND_PARAM; a=({1..1025}); echo ${unset_w4:-$a$a}",
        ],
    );
    assert_ne!(fallback_rc, 0, "fallback expansion overflow must fail");
    assert!(
        fallback_err.contains("brace expansion limit exceeded"),
        "expected limit error from fallback path, got stderr={fallback_err:?}"
    );

    // 3. Array-assign fallback path (`expand/param/slice_ops.rs: expand_assign_array_elems`)
    let (_, assign_err, assign_rc) = run_cmd(
        OSH_BIN,
        &[
            "zsh",
            "-fc",
            "setopt RC_EXPAND_PARAM; a=({1..1025}); echo ${(A)w4arr:=$a$a}",
        ],
    );
    assert_ne!(assign_rc, 0, "array-assign fallback overflow must fail");
    assert!(
        assign_err.contains("brace expansion limit exceeded"),
        "expected limit error from assign array path, got stderr={assign_err:?}"
    );

    // 4. Bash cond regex RHS expansion (`cond_regex.rs: expand_bash_regex_word`)
    let (cond_out, cond_err, cond_rc) = run_cmd(
        OSH_BIN,
        &[
            "bash",
            "--norc",
            "-c",
            r#"
lit='a.b'
if [[ 'axb' =~ "$lit" ]]; then echo BAD; else echo QUOTED_OK; fi
arr=('foo' 'bar')
if [[ 'foo bar' =~ "${arr[*]}" ]]; then echo ARR_OK; else echo BAD; fi
"#,
        ],
    );
    assert_eq!(cond_rc, 0, "stderr={cond_err}");
    assert_eq!(cond_out, "QUOTED_OK\nARR_OK\n");
}

#[test]
fn cross_platform_syserror_names_and_sysseek_ebadf() {
    let script = r#"
zmodload zsh/system
for name in EWOULDBLOCK EAGAIN EPIPE ENOSYS ENOENT EBADF EINVAL ERANGE ETIMEDOUT; do
    syserror -e msg "$name" || exit 1
    printf "%s=%s\n" "$name" "$msg"
done
if syserror NO_SUCH_WAVE4_ERR 2>/dev/null; then
    echo "BAD_UNKNOWN"
else
    echo "UNKNOWN_FAIL"
fi
sysseek -u 999 0 2>/dev/null
seek_rc=$?
syserror -e seek_msg "$ERRNO"
printf "seek_rc=%d\nseek_msg=%s\n" "$seek_rc" "$seek_msg"
"#;
    let (out, err, code) = run_cmd(OSH_BIN, &["zsh", "-fc", script]);
    assert_eq!(code, 0, "stderr={err}");

    let get = |key: &str| -> String {
        let prefix = format!("{key}=");
        out.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing {prefix} in:\n{out}"))
            .to_owned()
    };

    assert!(!get("ENOENT").is_empty());
    assert!(!get("EPIPE").is_empty());
    assert!(!get("ENOSYS").is_empty());
    assert!(!get("EWOULDBLOCK").is_empty());
    assert_eq!(
        get("EWOULDBLOCK"),
        get("EAGAIN"),
        "EWOULDBLOCK and EAGAIN should resolve consistently"
    );
    assert_eq!(get("seek_msg"), get("EBADF"));
    assert!(out.contains("UNKNOWN_FAIL\n"), "got:\n{out}");
    assert!(out.contains("seek_rc=1\n"), "got:\n{out}");
}

#[test]
fn bash_unclosed_prompt_d_brace_matches_gnu_bash() {
    let script = r#"TZ=UTC; x='\D{%Y'; printf "[%s]\n" "${x@P}"; y='\D'; printf "[%s]\n" "${y@P}""#;
    let (bash_out, bash_err, bash_rc) = run_cmd(BASH_BIN, &["--norc", "-c", script]);
    assert_eq!(bash_rc, 0, "bash stderr={bash_err}");
    let (osh_out, osh_err, osh_rc) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", script]);
    assert_eq!(osh_rc, 0, "osh stderr={osh_err}");
    assert_eq!(osh_out, bash_out);

    let (empty_out, empty_err, empty_rc) = run_cmd(
        OSH_BIN,
        &[
            "bash",
            "--norc",
            "-c",
            r#"TZ=UTC; x='\D{'; printf "%s" "${x@P}""#,
        ],
    );
    assert_eq!(empty_rc, 0, "stderr={empty_err}");
    assert!(!empty_out.is_empty(), "unclosed \\D{{ must format %X");
    assert_ne!(empty_out, r"\D{", "unclosed \\D{{ must not stay literal");
}

#[test]
fn bash_execignore_case_insensitive_in_type_command_v_and_path_table() {
    let tmp = TempDir::new("execignore");
    let d1 = tmp.0.join("dir1");
    let d2 = tmp.0.join("dir2");
    std::fs::create_dir_all(&d1).expect("create dir1");
    std::fs::create_dir_all(&d2).expect("create dir2");

    let write_exec = |path: &PathBuf, body: &str| {
        std::fs::write(path, format!("#!/bin/sh\necho {body}\n")).expect("write script");
        let mut perms = std::fs::metadata(path).expect("stat script").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod script");
    };
    let p1 = d1.join("mycmd");
    let p2 = d2.join("mycmd");
    let p_only = d1.join("onlyone");
    write_exec(&p1, "ONE");
    write_exec(&p2, "TWO");
    write_exec(&p_only, "ONLY");

    let path_env = format!("{}:{}", d1.display(), d2.display());
    let d1_upper = d1.display().to_string().to_ascii_uppercase();
    // 1. Direct GNU Bash 5.3.20 parity (unhashed lookup with FNM_CASEFOLD).
    let parity_script = format!(
        r#"
PATH='{path_env}'
EXECIGNORE='{d1_upper}/*'
echo "typeP=$(type -P mycmd)"
echo "typea=$(type -a mycmd)"
echo "cmdv=$(command -v mycmd)"
echo "only_typeP=$(type -P onlyone; echo rc=$?)"
echo "only_cmdv=$(command -v onlyone; echo rc=$?)"
echo "exec=$(mycmd)"
# Match basename pattern case-insensitively with nocaseglob off.
shopt -u nocaseglob
EXECIGNORE='*/MYCMD'
echo "all_ignored_typeP=$(type -P mycmd; echo rc=$?)"
echo "all_ignored_cmdv=$(command -v mycmd; echo rc=$?)"
"#,
    );
    let (bash_out, bash_err, bash_rc) = run_cmd(BASH_BIN, &["--norc", "-c", &parity_script]);
    assert_eq!(bash_rc, 0, "bash stderr={bash_err}");
    let (osh_out, osh_err, osh_rc) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", &parity_script]);
    assert_eq!(osh_rc, 0, "osh stderr={osh_err}");
    assert_eq!(osh_out, bash_out);
    assert!(
        osh_out.contains(&format!("typeP={}\n", p2.display())),
        "got:\n{osh_out}"
    );
    assert!(
        osh_out.contains(&format!("typea=mycmd is {}\n", p2.display())),
        "got:\n{osh_out}"
    );
    assert!(
        osh_out.contains(&format!("cmdv={}\n", p2.display())),
        "got:\n{osh_out}"
    );
    assert!(osh_out.contains("only_typeP=rc=1\n"), "got:\n{osh_out}");
    assert!(osh_out.contains("only_cmdv=rc=1\n"), "got:\n{osh_out}");
    assert!(osh_out.contains("exec=TWO\n"), "got:\n{osh_out}");
    assert!(
        osh_out.contains("all_ignored_typeP=rc=1\n"),
        "got:\n{osh_out}"
    );
    assert!(
        osh_out.contains("all_ignored_cmdv=rc=1\n"),
        "got:\n{osh_out}"
    );

    // 2. Verify `osh`'s `path_table` lookup guard skips hashed entries ignored by EXECIGNORE.
    let hash_guard_script = format!(
        r#"
PATH='{path_env}'
hash mycmd
hash onlyone
EXECIGNORE='{d1_upper}/*'
echo "typeP=$(type -P mycmd)"
echo "cmdv=$(command -v mycmd)"
echo "hashed_ignored=$(type -P onlyone; echo rc=$?)"
echo "cmdv_ignored=$(command -v onlyone; echo rc=$?)"
echo "exec=$(mycmd)"
"#,
    );
    let (hg_out, hg_err, hg_rc) = run_cmd(OSH_BIN, &["bash", "--norc", "-c", &hash_guard_script]);
    assert_eq!(hg_rc, 0, "osh stderr={hg_err}");
    assert_eq!(
        hg_out,
        format!(
            "typeP={}\ncmdv={}\nhashed_ignored=rc=1\ncmdv_ignored=rc=1\nexec=TWO\n",
            p2.display(),
            p2.display(),
        )
    );
    // Keep p1 referenced so the fixture intent stays explicit.
    assert!(p1.exists());
}
