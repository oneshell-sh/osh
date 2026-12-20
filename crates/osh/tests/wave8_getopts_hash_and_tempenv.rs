#![forbid(unsafe_code)]

//! Wave 8 regression tests for Bash `getopts`, `hash` hit counting, and fast literal `TempEnv`.

use std::io::Write;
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
fn bash_getopts_usage_flags_opterr_optind_and_invalid_ident() {
    let script = r#"
getopts; echo "usage0=$?"
getopts ab; echo "usage1=$?"
getopts -a; echo "flag=$?"
set -- -a -b
getopts ab opt; echo "opt1=$opt ind=$OPTIND"
getopts ab opt; echo "opt2=$opt ind=$OPTIND"
set -- -c
OPTIND=1
getopts ab opt; echo "ill=$opt ind=$OPTIND"
OPTERR=0
set -- -c
OPTIND=1
getopts ab opt; echo "sup=$opt ind=$OPTIND"
OPTERR=1
set -- -b
OPTIND=1
getopts "ab:" opt; echo "miss=$opt ind=$OPTIND"
set -- -a -z
OPTIND=1
getopts ab opt-var; echo "badvar=$? ind=$OPTIND"
shift $((OPTIND - 1))
echo "rem=$*"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script, "myscript"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stdout,
        "usage0=2\nusage1=2\nflag=2\nopt1=a ind=2\nopt2=b ind=3\nill=? ind=2\nsup=? ind=2\nmiss=? ind=2\nbadvar=1 ind=2\nrem=-z\n"
    );
    assert!(
        stderr.contains("getopts: usage: getopts optstring name [arg ...]\n"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("myscript: line 4: getopts: -a: invalid option\n"),
        "stderr={stderr:?}"
    );
    assert_eq!(
        stderr.matches("myscript: illegal option -- c\n").count(),
        1,
        "expected OPTERR=0 to suppress second illegal option message; stderr={stderr:?}"
    );
    assert!(
        stderr.contains("myscript: option requires an argument -- b\n"),
        "stderr={stderr:?}"
    );
    assert!(
        stderr.contains("getopts: `opt-var': not a valid identifier\n"),
        "stderr={stderr:?}"
    );
}

#[test]
fn bash_hash_table_tracks_hits_and_clears() {
    let script = r#"
hash -r
hash
echo "empty_rc=$?"
hash env
hash
type env >/dev/null
env >/dev/null
command -v env >/dev/null
hash
hash -d env
hash
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("hash: hash table empty\n").count(),
        2,
        "stderr={stderr:?}"
    );
    let env_path = stdout
        .lines()
        .find_map(|l| l.strip_prefix("   0\t"))
        .expect("expected 0-hit env entry")
        .to_owned();
    assert_eq!(
        stdout,
        format!("empty_rc=0\nhits\tcommand\n   0\t{env_path}\nhits\tcommand\n   3\t{env_path}\n")
    );
}

#[test]
fn fast_temp_env_preserves_restore_export_readonly_and_attrs() {
    let script = r#"
IFS=:
IFS= read -r line
echo "line=[$line] ifs=[$IFS]"
FOO=outer
FOO=inner printenv FOO
echo "foo_after=$FOO"
readonly RO=fixed
RO=bad : 2>/dev/null
echo "ro_rc=$? ro=$RO"
declare -u UP=init
UP=abc echo "up_ok=1"
echo "up_after=$UP"
"#;
    let out = run_osh_with_stdin(&["--dialect=bash", "-c", script], b"  a:b  \n");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "line=[  a:b  ] ifs=[:]\ninner\nfoo_after=outer\nro_rc=1 ro=fixed\nup_ok=1\nup_after=INIT\n"
    );
}
