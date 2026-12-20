#![forbid(unsafe_code)]

//! Wave 9 regression tests for Bash `quote`, `rhs-exp`, `tilde`, `tilde2`, and hot-loop invariants.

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
fn bash_quote_and_rhs_exp_handle_escaped_replacements_and_inner_quotes() {
    let script = r#"
test="weferfds'dsfsdf"
printf "%s\n" "'${test//"'"/\'\\'\'}'"
x="a'b'c"
echo "${x//\'/\'}"
echo "${x//\'/\p}"
selvecs='&m68kcoff_vec'
echo "TDEFAULTS = ${selvecs:+-DSELECT_VECS="\p"}"
echo "TDEFAULTS = ${selvecs:+-DSELECT_VECS="\'$selvecs\'"}"
echo "TDEFAULTS = ${selvecs:+-DSELECT_VECS="\\$selvecs"}"
echo "TDEFAULTS = ${selvecs:+-DSELECT_VECS="\$selvecs"}"
echo "TDEFAULTS = ${selvecs:+-DSELECT_VECS=\'}"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "'weferfds'\\\\dsfsdf'\n",
            "a'b'c\n",
            "apbpc\n",
            "TDEFAULTS = -DSELECT_VECS=p\n",
            "TDEFAULTS = -DSELECT_VECS='&m68kcoff_vec'\n",
            "TDEFAULTS = -DSELECT_VECS=\\&m68kcoff_vec\n",
            "TDEFAULTS = -DSELECT_VECS=$selvecs\n",
            "TDEFAULTS = -DSELECT_VECS=\\'\n",
        )
    );
}

#[test]
fn bash_tilde_respects_posix_mode_and_segment_boundaries() {
    let script = r#"
HOME=/usr/xyz
XPATH=/bin:/usr/bin:.
USER=root
echo ~\chet/bar
echo ~$USER
unset ADDPATH
: ${ADDPATH:=PATH=~/bin:~/bin2:$XPATH}
echo "$ADDPATH"
echo foo=bar:~
echo foo=~:~
set -o posix
echo foo=bar:~
echo foo=~:~
h=HOME=~
echo "$h"
echo $h
eval echo $h
eval $h
echo "$HOME"
x=1234
HOME='/usr/$x/abc'
set +o posix
eval echo $h
echo "$HOME"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "~chet/bar\n",
            "~root\n",
            "PATH=~/bin:~/bin2:/bin:/usr/bin:.\n",
            "foo=bar:/usr/xyz\n",
            "foo=/usr/xyz:/usr/xyz\n",
            "foo=bar:~\n",
            "foo=~:~\n",
            "HOME=~\n",
            "HOME=~\n",
            "HOME=~\n",
            "/usr/xyz\n",
            "HOME=/usr/$x/abc\n",
            "/usr/$x/abc\n",
        )
    );
}

#[test]
fn hot_loop_reuses_pipestatus_and_preserves_builtin_exec_and_dash_precommand() {
    let bash_script = r#"
c=0
while IFS= read -r line; do
  c=$((c+1))
done
echo "c=$c ps=${PIPESTATUS[*]}"
false | true
echo "pipe=${PIPESTATUS[*]}"
true
echo "single=${PIPESTATUS[*]}"
(builtin exec /bin/sh -c 'echo exec_ok')
"#;
    let out = run_osh_with_stdin(&["--dialect=bash", "-c", bash_script], b"a\nb\nc\n");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "c=3 ps=0\npipe=1 0\nsingle=1 0\nexec_ok\n"
    );

    let zsh_out = run_osh(&["--dialect=zsh", "-c", "--", "- /bin/sh -c 'echo $0'"]);
    assert!(
        zsh_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&zsh_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&zsh_out.stdout), "-/bin/sh\n");
}
