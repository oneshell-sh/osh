//! End-to-end regressions for Codex Wave 20-1 architectural fixes:
//! - High #1: `=(...)` tempfile exclusive creation (`O_CREAT | O_EXCL`), monotonic sequence counter,
//!   and `EEXIST` collision retry (safe across nested `eval` and preexisting files/symlinks).
//! - High #2: Relative `TMPPREFIX` cleanup anchored to creation-time `cwd` (immune to `cd` in
//!   callees and never deleting same-named decoy files in the new directory).
//! - High #5: `ARGV0` extraction/stripping strictly gated on Zsh dialect (preserving exported
//!   `ARGV0` in Bash and POSIX across external exec, explicit `exec`, cmd-subst, and pipeline fast
//!   paths while keeping `exec -a` working everywhere).
//! - Medium #7: Save/reset/restore `__osh_getopts_off` alongside `OPTIND` on Zsh named and
//!   anonymous function entry/exit (preserving mid-cluster and end-of-word cursors and `HIDE`).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};
const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};

fn fresh_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-w20-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_shell(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run shell");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn shell_vm_next_random(state: &mut u64) -> u16 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    ((x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 49) & 0x7fff) as u16
}

#[test]
fn wave20_high1_proc_subst_tempfile_nested_eval_and_collision_retry() {
    let dir = fresh_temp_dir("proc-subst-excl");
    let d = dir.to_str().expect("utf8 temp dir");

    // 1. Nested `eval` with overlapping `=(...)` tempfiles must never collide or clobber outer.
    let nested_script = format!(
        r#"
TMPPREFIX={d}/nest_
inner_fn() {{
    print -r -- "inner_path=$1"
    print -r -- "inner_val=$(cat "$1")"
}}
outer_fn() {{
    local outer_path="$1"
    print -r -- "outer_before=$(cat "$outer_path")"
    eval 'inner_fn =(print -n INNER_PAYLOAD)'
    print -r -- "outer_after=$(cat "$outer_path")"
    print -r -- "outer_path=$outer_path"
}}
outer_fn =(print -n OUTER_PAYLOAD)
"#
    );
    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &nested_script]);
    assert_eq!(
        rc,
        0,
        "nested eval =(..) failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out = String::from_utf8_lossy(&stdout);
    assert!(out.contains("outer_before=OUTER_PAYLOAD\n"), "out={out}");
    assert!(out.contains("inner_val=INNER_PAYLOAD\n"), "out={out}");
    assert!(out.contains("outer_after=OUTER_PAYLOAD\n"), "out={out}");
    let outer_path = out
        .lines()
        .find_map(|l| l.strip_prefix("outer_path="))
        .expect("outer_path line");
    let inner_path = out
        .lines()
        .find_map(|l| l.strip_prefix("inner_path="))
        .expect("inner_path line");
    assert_ne!(outer_path, inner_path, "nested eval tempfiles collided");
    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "leaked tempfiles after nested eval: {remaining:?}"
    );

    // 2. Preexisting files and dangling symlink at the exact deterministic first attempts must
    //    NOT be truncated, followed, or deleted; creation must retry past EEXIST cleanly.
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let r0 = shell_vm_next_random(&mut rng);
    let r1 = shell_vm_next_random(&mut rng);
    let r2 = shell_vm_next_random(&mut rng);
    let sym_target = dir.join("symlink_target_must_not_exist");
    let collision_script = format!(
        r#"
TMPPREFIX={d}/p
p0="{d}/p$$-0-{r0:04x}"
p1="{d}/p$$-1-{r1:04x}"
p2="{d}/p$$-2-{r2:04x}"
print -n "PRECIOUS_0" > "$p0"
print -n "PRECIOUS_1" > "$p1"
ln -s "{sym}" "$p2"
got=$(cat =(print -n "FRESH_TEMP"))
print -r -- "got=$got"
print -r -- "p0=$(cat "$p0")"
print -r -- "p1=$(cat "$p1")"
"#,
        sym = sym_target.display()
    );
    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &collision_script]);
    assert_eq!(
        rc,
        0,
        "collision retry failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out = String::from_utf8_lossy(&stdout);
    assert_eq!(out, "got=FRESH_TEMP\np0=PRECIOUS_0\np1=PRECIOUS_1\n");
    assert!(
        !sym_target.exists(),
        "O_EXCL must not follow dangling symlink"
    );
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(
        entries.len(),
        3,
        "only the 3 preexisting collision entries should remain, got {entries:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave20_high2_relative_tmpprefix_cleanup_anchored_across_cd() {
    for rel_prefix in ["a/p", "./a/p"] {
        let dir = fresh_temp_dir("rel-tmpprefix");
        let d = dir.to_str().expect("utf8 temp dir");
        std::fs::create_dir_all(dir.join("a")).expect("mkdir a");
        std::fs::create_dir_all(dir.join("b/a")).expect("mkdir b/a");

        let script = format!(
            r#"
cd "{d}"
TMPPREFIX={rel_prefix}
f() {{
    print -r -- "arg=$1"
    local base="${{1##*/}}"
    print -n "DECOY_KEEP" > "{d}/b/a/$base"
    cd "{d}/b"
    print -r -- "read=$(cat "{d}/a/$base")"
}}
f =(print -n "REAL_TEMP")
"#
        );
        let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &script]);
        assert_eq!(
            rc,
            0,
            "relative TMPPREFIX={rel_prefix} failed: stderr={}",
            String::from_utf8_lossy(&stderr)
        );
        let out = String::from_utf8_lossy(&stdout);
        let arg = out
            .lines()
            .find_map(|l| l.strip_prefix("arg="))
            .expect("arg line");
        assert!(
            arg.starts_with(rel_prefix),
            "expected relative arg starting with {rel_prefix:?}, got {arg:?}"
        );
        assert!(out.contains("read=REAL_TEMP\n"), "out={out}");

        // Real tempfile in `$d/a` must be removed.
        let a_entries: Vec<_> = std::fs::read_dir(dir.join("a"))
            .expect("read a")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert!(
            a_entries.is_empty(),
            "real tempfile in a/ was not cleaned up for {rel_prefix}: {a_entries:?}"
        );

        // Decoy file in `$d/b/a` must remain completely untouched.
        let base = arg.rsplit('/').next().expect("basename");
        let decoy = dir.join("b/a").join(base);
        let decoy_contents = std::fs::read_to_string(&decoy).expect("decoy file must still exist");
        assert_eq!(decoy_contents, "DECOY_KEEP");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn wave20_high5_argv0_gated_strictly_on_zsh_dialect() {
    let bash_cases = [
        r#"export ARGV0=foo_exp; env | grep '^ARGV0='; /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
        r#"ARGV0=foo_inline /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
        r#"out=$(ARGV0=foo_subst /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'); echo "$out""#,
        r#"export ARGV0=foo_pipe; env | grep '^ARGV0='"#,
        r#"ARGV0=foo_exec exec /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
        r#"export ARGV0=keep_env; exec -a custom_exec /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
    ];
    for script in bash_cases {
        let (b_out, _b_err, b_rc) = run_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let (o_out, o_err, o_rc) = run_shell(OSH_BIN, &["bash", "-c", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash ARGV0 mismatch for `{script}`:\n  osh={:?} ({o_rc}) err={:?}\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&o_err),
            String::from_utf8_lossy(&b_out),
        );
    }

    // Strict POSIX dialect must also preserve exported ARGV0 and leave argv[0] untouched,
    // while explicit `exec -a` still sets argv[0].
    let posix_cases = [
        (
            r#"export ARGV0=posix_val; env | grep '^ARGV0='; /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
            "ARGV0=posix_val\nzero=/bin/sh env=posix_val\n",
        ),
        (
            r#"out=$(ARGV0=posix_sub /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'); echo "$out""#,
            "zero=/bin/sh env=posix_sub\n",
        ),
        (
            r#"ARGV0=posix_exec exec /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
            "zero=/bin/sh env=posix_exec\n",
        ),
        (
            r#"export ARGV0=posix_keep; exec -a custom_posix /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
            "zero=custom_posix env=posix_keep\n",
        ),
    ];
    for (script, expected) in posix_cases {
        let (o_out, o_err, o_rc) = run_shell(OSH_BIN, &["dash", "-c", script]);
        assert_eq!(
            (String::from_utf8_lossy(&o_out).as_ref(), o_rc),
            (expected, 0),
            "posix ARGV0 mismatch for `{script}`: stderr={:?}",
            String::from_utf8_lossy(&o_err),
        );
    }

    // Zsh dialect (both native and `--emulate sh`) must continue stripping ARGV0 and setting argv[0].
    let zsh_cases = [
        r#"export ARGV0=zsh_val; env | grep '^ARGV0=' || echo stripped; /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
        r#"ARGV0=zsh_exec exec /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
        r#"export ARGV0=zsh_overridden; exec -a explicit_a /bin/sh -c 'echo "zero=$0 env=${ARGV0:-unset}"'"#,
    ];
    for flags in [&["-fc"][..], &["--emulate", "sh", "-fc"][..]] {
        for script in zsh_cases {
            let mut z_args = flags.to_vec();
            z_args.push(script);
            let (z_out, _z_err, z_rc) = run_shell(ZSH_BIN, &z_args);
            let mut o_args = vec!["zsh"];
            o_args.extend_from_slice(&z_args);
            let (o_out, o_err, o_rc) = run_shell(OSH_BIN, &o_args);
            assert_eq!(
                (o_out.clone(), o_rc),
                (z_out.clone(), z_rc),
                "zsh ARGV0 mismatch ({flags:?}) for `{script}`:\n  osh={:?} ({o_rc}) err={:?}\n  zsh={:?} ({z_rc})",
                String::from_utf8_lossy(&o_out),
                String::from_utf8_lossy(&o_err),
                String::from_utf8_lossy(&z_out),
            );
        }
    }
}

#[test]
fn wave20_medium7_nested_getopts_cluster_and_eow_cursor_isolation() {
    let cases = [
        // 2-level nested clustered getopts
        r#"f() { while getopts xy o -xy; do print "f:$o:$OPTIND"; done; }; while getopts ab o -ab; do print "m:$o:$OPTIND"; f; done; print "end:$OPTIND""#,
        // 3-level nested clustered getopts
        r#"g() { while getopts pq o -pq; do print "g:$o"; done; }; f() { while getopts xy o -xy; do print "f:$o"; g; done; }; while getopts ab o -ab; do print "m:$o"; f; done"#,
        // Anonymous function inside clustered getopts loop
        r#"while getopts ab o -ab; do print "m:$o"; () { while getopts xy o -xy; do print "a:$o"; done; }; done"#,
        // Early return inside nested function mid-cluster still restores caller cursor
        r#"f() { getopts xy o -xy; print "f:$o"; return 0; }; while getopts ab o -ab; do print "m:$o"; f; done"#,
        // End-of-word cursor (END_OF_WORD_OFF) restored across nested function call
        r#"f() { while getopts xy o -xy; do print "f:$o"; done; }; getopts a o -a; print "1:$o:$OPTIND"; f; getopts a o -a; print "2:$?:$OPTIND""#,
        // Callee using getopts when caller never used getopts must not leak cursor/OPTIND
        r#"f() { getopts ab o -ab; }; f; getopts ab o -ab; print "after:$o:$OPTIND""#,
    ];

    for script in cases {
        let (z_out, _z_err, z_rc) = run_shell(ZSH_BIN, &["-fc", script]);
        let (o_out, o_err, o_rc) = run_shell(OSH_BIN, &["zsh", "-fc", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (z_out.clone(), z_rc),
            "nested getopts mismatch for `{script}`:\n  osh={:?} ({o_rc}) err={:?}\n  zsh={:?} ({z_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&o_err),
            String::from_utf8_lossy(&z_out),
        );
    }

    // Verify internal `__osh_getopts_off` preserves `VarFlags::HIDE` after restore (omitted from
    // `set` and value-hidden in `typeset`).
    let hide_script = r#"f() { while getopts xy o -xy; do :; done; }; while getopts ab o -ab; do f; done; { set | grep __osh_getopts_off; typeset | grep '__osh_getopts_off='; } || echo clean"#;
    let (o_out, o_err, o_rc) = run_shell(OSH_BIN, &["zsh", "-fc", hide_script]);
    assert_eq!(
        (String::from_utf8_lossy(&o_out).as_ref(), o_rc),
        ("clean\n", 0),
        "__osh_getopts_off lost HIDE flag after restore: stderr={:?}",
        String::from_utf8_lossy(&o_err),
    );
}

#[test]
fn wave21_high2_proc_subst_dirfd_survives_parent_dir_rename_and_cd() {
    // 1. Relative `TMPPREFIX=a/p`: callee renames `a` -> `a_renamed`, creates a new `a` with a
    //    same-named decoy, and `cd`s away. Retained `dirfd` unlinks the real tempfile inside
    //    `a_renamed` and leaves the decoy in the new `a` untouched.
    let dir = fresh_temp_dir("dirfd-rename");
    let d = dir.to_str().expect("utf8 temp dir");
    std::fs::create_dir_all(dir.join("a")).expect("mkdir a");
    std::fs::create_dir_all(dir.join("other")).expect("mkdir other");

    let script = format!(
        r#"
cd "{d}"
TMPPREFIX=a/p
f() {{
    print -r -- "arg=$1"
    local base="${{1##*/}}"
    print -r -- "read=$(cat "$1")"
    mv "{d}/a" "{d}/a_renamed"
    mkdir "{d}/a"
    print -n "DECOY_NEW_A" > "{d}/a/$base"
    cd "{d}/other"
}}
f =(echo hi)
"#
    );
    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &script]);
    assert_eq!(
        rc,
        0,
        "dirfd rename test failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out = String::from_utf8_lossy(&stdout);
    let arg = out
        .lines()
        .find_map(|l| l.strip_prefix("arg="))
        .expect("arg line");
    assert!(arg.starts_with("a/p"), "expected a/p prefix, got {arg:?}");
    assert!(out.contains("read=hi\n"), "out={out}");

    let renamed_entries: Vec<_> = std::fs::read_dir(dir.join("a_renamed"))
        .expect("read a_renamed")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        renamed_entries.is_empty(),
        "real tempfile in a_renamed was not unlinked via dirfd: {renamed_entries:?}"
    );

    let base = arg.rsplit('/').next().expect("basename");
    let decoy = dir.join("a").join(base);
    let decoy_contents = std::fs::read_to_string(&decoy).expect("decoy in new a must survive");
    assert_eq!(decoy_contents, "DECOY_NEW_A");
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Bare relative `TMPPREFIX=p` (no slash, anchored to `.`): callee renames cwd `work` ->
    //    `work_renamed`, recreates `work` with a same-named decoy, and `cd`s away.
    let dir2 = fresh_temp_dir("dirfd-dot-rename");
    let d2 = dir2.to_str().expect("utf8 temp dir");
    std::fs::create_dir_all(dir2.join("work")).expect("mkdir work");
    std::fs::create_dir_all(dir2.join("other")).expect("mkdir other");

    let script2 = format!(
        r#"
cd "{d2}/work"
TMPPREFIX=p
f() {{
    print -r -- "arg=$1"
    print -r -- "read=$(cat "$1")"
    mv "{d2}/work" "{d2}/work_renamed"
    mkdir "{d2}/work"
    print -n "DECOY_DOT" > "{d2}/work/$1"
    cd "{d2}/other"
}}
f =(echo dot_ok)
"#
    );
    let (stdout2, stderr2, rc2) = run_shell(OSH_BIN, &["zsh", "-fc", &script2]);
    assert_eq!(
        rc2,
        0,
        "dirfd dot rename test failed: stderr={}",
        String::from_utf8_lossy(&stderr2)
    );
    let out2 = String::from_utf8_lossy(&stdout2);
    let arg2 = out2
        .lines()
        .find_map(|l| l.strip_prefix("arg="))
        .expect("arg line");
    assert!(arg2.starts_with('p'), "expected p prefix, got {arg2:?}");
    assert!(out2.contains("read=dot_ok\n"), "out={out2}");

    let renamed2: Vec<_> = std::fs::read_dir(dir2.join("work_renamed"))
        .expect("read work_renamed")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        renamed2.is_empty(),
        "real tempfile in work_renamed was not unlinked via dirfd: {renamed2:?}"
    );
    let decoy2 = dir2.join("work").join(arg2);
    assert_eq!(
        std::fs::read_to_string(&decoy2).expect("decoy in new work must survive"),
        "DECOY_DOT"
    );
    let _ = std::fs::remove_dir_all(&dir2);
}

#[cfg(target_os = "linux")]
#[test]
fn wave22_medium3_fork_discard_closes_frame_owned_temp_dirfds() {
    let dir = fresh_temp_dir("fork-discard-dirfd");
    let d = dir.to_str().expect("utf8 temp dir");

    // Verify both (a) function argument `=(...)` (`CallFrame.caller_temp_files`) and
    // (b) compound redirection `< =(...)` (`CallFrame.redir_temp_files`) close their inherited
    // directory descriptors in forked children BEFORE any external `exec` (using pure shell
    // builtins only to inspect `/proc/self/fd/*`), while the parent still holds the dirfd open
    // and cleanly unlinks both tempfiles upon scope/frame exit.
    let script = format!(
        r#"
TMPPREFIX={d}/fn_
f() {{
    local p parent_hits=0
    for p in /proc/self/fd/*(N); do
        [[ "$p" -ef "{d}" ]] && ((parent_hits++))
    done
    print -r -- "fn_parent_pid=$$"
    print -r -- "fn_parent_hits=$parent_hits"
    (
        local cpid rest child_hits=0 p
        read -r cpid rest < /proc/self/stat
        for p in /proc/self/fd/*(N); do
            [[ "$p" -ef "{d}" ]] && ((child_hits++))
        done
        print -r -- "fn_child_pid=$cpid"
        print -r -- "fn_child_hits=$child_hits"
    )
    print -r -- "fn_payload=$(cat "$1")"
}}
f =(print -n ARG_OK)

TMPPREFIX={d}/rd_
{{
    local p parent_hits=0
    for p in /proc/self/fd/*(N); do
        [[ "$p" -ef "{d}" ]] && ((parent_hits++))
    done
    print -r -- "redir_parent_pid=$$"
    print -r -- "redir_parent_hits=$parent_hits"
    (
        local cpid rest child_hits=0 p
        read -r cpid rest < /proc/self/stat
        for p in /proc/self/fd/*(N); do
            [[ "$p" -ef "{d}" ]] && ((child_hits++))
        done
        print -r -- "redir_child_pid=$cpid"
        print -r -- "redir_child_hits=$child_hits"
    )
    local payload
    read -r payload
    print -r -- "redir_payload=$payload"
}} < =(print -n REDIR_OK)
"#
    );

    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &script]);
    assert_eq!(
        rc,
        0,
        "fork discard dirfd test failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out = String::from_utf8_lossy(&stdout);
    let field = |key: &str| -> String {
        let prefix = format!("{key}=");
        out.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing {key}= in output:\n{out}"))
            .to_owned()
    };

    // Case (a): function CallFrame.caller_temp_files
    assert_eq!(
        field("fn_parent_hits"),
        "1",
        "parent probe must detect active O_PATH dirfd:\n{out}"
    );
    assert_ne!(
        field("fn_child_pid"),
        field("fn_parent_pid"),
        "subshell must execute in a real forked child:\n{out}"
    );
    assert_eq!(
        field("fn_child_hits"),
        "0",
        "forked child leaked caller_temp_files dirfd before exec:\n{out}"
    );
    assert_eq!(field("fn_payload"), "ARG_OK");

    // Case (b): compound redirection CallFrame.redir_temp_files
    assert_eq!(
        field("redir_parent_hits"),
        "1",
        "parent probe must detect active redir O_PATH dirfd:\n{out}"
    );
    assert_ne!(
        field("redir_child_pid"),
        field("redir_parent_pid"),
        "redir subshell must execute in a real forked child:\n{out}"
    );
    assert_eq!(
        field("redir_child_hits"),
        "0",
        "forked child leaked redir_temp_files dirfd before exec:\n{out}"
    );
    assert_eq!(field("redir_payload"), "REDIR_OK");

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "parent did not clean up tempfiles: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn wave22_medium4_open_dir_fd_o_path_on_write_search_only_0300_dir() {
    use std::os::unix::fs::PermissionsExt;

    let id_out = Command::new("id").arg("-u").output().expect("run id -u");
    if String::from_utf8_lossy(&id_out.stdout).trim() == "0" {
        return;
    }

    let dir = fresh_temp_dir("dirfd-0300");
    let d = dir.to_str().expect("utf8 temp dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).expect("chmod 0300");
    assert!(
        std::fs::read_dir(&dir).is_err(),
        "0300 directory must deny read_dir for non-root user"
    );

    let script = format!(
        r#"
TMPPREFIX={d}/p
f() {{ cat "$1"; }}
f =(echo write-only-ok)
"#
    );
    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &script]);

    // Always restore 0700 before asserting so temp cleanup succeeds even on test failure.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    assert_eq!(
        rc,
        0,
        "=(...) in 0300 write+search-only dir failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(String::from_utf8_lossy(&stdout), "write-only-ok\n");
    assert!(
        stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir after 0700 restore")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "tempfile in 0300 dir was not unlinked cleanly: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn wave23_zpty_and_large_heredoc_forks_discard_inherited_temp_dirfds() {
    let dir = fresh_temp_dir("zpty-heredoc-dirfd");
    let d = dir.to_str().expect("utf8 temp dir");
    let big_line = "X".repeat(256);
    let mut big_heredoc = String::with_capacity(140 * 1024);
    for _ in 0..520 {
        big_heredoc.push_str(&big_line);
        big_heredoc.push('\n');
    }

    // 1. zpty child launched from a function with =(...) arg must not inherit parent dirfd.
    let zpty_script = format!(
        r#"
zmodload zsh/zpty
TMPPREFIX={d}/zp
run_zpty() {{
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  zpty pcheck eval 'n=0; for p in /proc/self/fd/*(N); do [[ "$p" -ef {d} ]] && (( n++ )); done; print -r -- "ZPTY_HITS=$n"'
  local out="" line=""
  while zpty -r pcheck line; do
    out+="$line"
  done
  zpty -d pcheck
  local payload=$(<"$1")
  print -r -- "parent=$phits|${{out//$'\r'/}}|payload=$payload"
}}
run_zpty =(print -n ZPTY_ARG_OK)
"#
    );
    let (stdout, stderr, rc) = run_shell(OSH_BIN, &["zsh", "-fc", &zpty_script]);
    assert_eq!(
        rc,
        0,
        "zpty script failed: stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out_s = String::from_utf8_lossy(&stdout);
    assert!(
        out_s.contains("parent=1|")
            && out_s.contains("ZPTY_HITS=0")
            && out_s.contains("payload=ZPTY_ARG_OK"),
        "unexpected zpty dirfd probe output: {out_s:?} (stderr={})",
        String::from_utf8_lossy(&stderr)
    );

    // 2. Large (>64 KiB) heredoc writer child blocked on pipe write must not retain parent dirfd.
    let heredoc_script = format!(
        r#"
TMPPREFIX={d}/hd
run_hd() {{
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  local mypid=$$
  local writer_hits=-1
  local found=0
  local cpid statline cppid
  for p in /proc/[0-9]*(N); do
    cpid=${{p#/proc/}}
    [[ $cpid == $mypid ]] && continue
    [[ -r $p/stat ]] || continue
    read -r statline < $p/stat 2>/dev/null || continue
    statline=${{statline##*\) }}
    cppid=${{${{=statline}}[2]}}
    if [[ $cppid == $mypid ]]; then
      found=1
      writer_hits=0
      for fdpath in $p/fd/*(N); do
        [[ "$fdpath" -ef {d} ]] && (( writer_hits++ ))
      done
      break
    fi
  done
  local bytes=$(wc -c)
  local payload=$(<"$1")
  print -r -- "parent=$phits|found=$found|writer_hits=$writer_hits|bytes=${{bytes//[[:space:]]/}}|payload=$payload"
}}
run_hd =(print -n HEREDOC_ARG_OK) <<'BIGEOF'
{big_heredoc}BIGEOF
"#
    );
    let script_dir = fresh_temp_dir("zpty-heredoc-script");
    let script_file = script_dir.join("hd.zsh");
    std::fs::write(&script_file, &heredoc_script).expect("write heredoc script");
    let (h_out, h_err, h_rc) =
        run_shell(OSH_BIN, &["zsh", "-f", script_file.to_str().expect("utf8")]);
    let _ = std::fs::remove_dir_all(&script_dir);
    assert_eq!(
        h_rc,
        0,
        "heredoc script failed: stderr={}",
        String::from_utf8_lossy(&h_err)
    );
    let hs = String::from_utf8_lossy(&h_out);
    assert!(
        hs.contains("parent=1|found=1|writer_hits=0|") && hs.contains("|payload=HEREDOC_ARG_OK"),
        "unexpected large-heredoc dirfd probe output: {hs:?} (stderr={})",
        String::from_utf8_lossy(&h_err)
    );

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "parent tempfiles leaked after zpty/heredoc tests: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
