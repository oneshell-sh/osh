#![forbid(unsafe_code)]

//! Wave 7 regression tests for Bash `set -x` ANSI-C array tracing, `unset PATH` `type -p`,
//! and in-place plain-scalar store attribute/cursor invariants.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};

fn run_osh(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh")
}

fn run_osh_with_stdin(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn osh");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(input)
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait on osh")
}

#[test]
fn bash_xtrace_formats_ansi_c_array_elements_as_single_quoted_literals() {
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        "declare -a metas; set -x; metas=(\\| \\& $' ' $'\\t' $'\\n'); set +x",
    ]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("+ metas=(\\| \\& ' ' '\t' '\n')\n"),
        "stderr={stderr:?}"
    );
}

#[test]
fn bash_type_p_uses_physical_cwd_when_path_is_unset_and_dot_when_empty() {
    let dir = std::env::temp_dir().join(format!("osh-wave7-type-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let exe = dir.join("probe_bin");
    std::fs::write(&exe, b"#!/bin/sh\n").expect("write");
    let mut perms = std::fs::metadata(&exe).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&exe, perms).expect("chmod");
    let real_dir = std::fs::canonicalize(&dir).expect("canonicalize");

    let script = format!(
        "cd '{}' || exit 1\nPATH=\necho \"empty=$(type -p probe_bin)\"\nunset PATH\necho \"unset=$(type -p probe_bin)\"\n",
        dir.display()
    );
    let out = run_osh(&["--dialect=bash", "-c", &script]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout,
        format!(
            "empty=./probe_bin\nunset={}/probe_bin\n",
            real_dir.display()
        )
    );
}

#[test]
fn in_place_scalar_store_preserves_attrs_readonly_and_getopts_cursor() {
    let script = r#"
v=a
read -r v
echo "plain=$v"
declare -u u=init
read -r u
echo "upper=$u"
declare -i num=0
read -r num
echo "int=$num"
readonly ro=fixed
read -r ro 2>/dev/null
echo "ro_rc=$? ro=$ro"
set -- -ab
getopts "ab" opt; echo "opt1=$opt"
OPTIND=1
getopts "ab" opt; echo "opt2=$opt"
getopts "ab" opt; echo "opt3=$opt"
"#;
    let out = run_osh_with_stdin(&["--dialect=bash", "-c", script], b"hi\nworld\n2+3\nno\n");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "plain=hi\nupper=WORLD\nint=5\nro_rc=1 ro=fixed\nopt1=a\nopt2=a\nopt3=b\n"
    );
}
