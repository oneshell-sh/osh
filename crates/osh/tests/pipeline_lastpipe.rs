#![forbid(unsafe_code)]

//! Regression tests for `lastpipe` `posix_spawn` pipelines and in-process Zsh `alias` listing.

use std::process::Command;

fn run_osh(dialect: &str, script: &str) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_osh"))
        .arg(format!("--dialect={dialect}"))
        .arg("-c")
        .arg(script)
        .output()
        .expect("spawn osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn zsh_alias_g_sort_while_read_persists_parent_state() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
alias -g L='| less'
alias -g G='| grep'
alias -g H='| head'
seen=()
alias -g | sort | while IFS="=" read -r k v; do
    seen+=("$k=${(Q)v}")
done
echo "${(j:;:)seen}"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "G=| grep;H=| head;L=| less\n");
}

#[test]
fn zsh_lastpipe_two_and_three_stage_status_and_pipefail() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
res=""
echo hi | while read -r x; do res=$x; done
echo "two:$res:${pipestatus[*]}"
lines=()
printf 'b\na\n' | sort | while read -r line; do lines+=("$line"); done
echo "three:${(j:,:)lines}:${pipestatus[*]}"
setopt pipefail
false | while read -r x; do :; done
echo "pf:$?:${pipestatus[*]}"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "two:hi:0 0\nthree:a,b:0 0 0\npf:1:1 0\n");
}

#[test]
fn zsh_lastpipe_early_return_restores_stdin_and_status() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
res=""
f() {
    printf 'first\nsecond\nthird\n' | /bin/cat | while read -r line; do
        res=$line
        return 7
    done
}
echo "outside" | {
    f
    rc=$?
    read -r after
    echo "rc=$rc res=$res after=$after"
}
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "rc=7 res=first after=outside\n");
}

#[test]
fn zsh_alias_definition_in_pipeline_stays_isolated() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
alias osh_tmp_alias=1 | /bin/cat
alias osh_tmp_alias >/dev/null 2>&1 && echo LEAKED || echo ISOLATED
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "ISOLATED\n");
}

#[test]
fn bash_lastpipe_preserves_bashpid_and_random_isolation() {
    let (code, out, err) = run_osh(
        "bash",
        r#"
shopt -s lastpipe
set +m
p="$BASHPID"
child=""
echo "$BASHPID" | while read -r v; do child=$v; done
[[ -n "$child" && "$child" != "$p" ]] && echo PID_DIFF || echo PID_SAME:$p:$child
RANDOM=42
a=$RANDOM
RANDOM=42
echo "$RANDOM" | while read -r _; do :; done
b=$RANDOM
[[ "$a" = "$b" ]] && echo RNG_OK || echo RNG_BAD:$a:$b
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "PID_DIFF\nRNG_OK\n");
}

#[test]
fn zsh_lastpipe_pipe_stderr_captures_stderr() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
got=""
print -u2 "errline" |& while read -r line; do got=$line; done
echo "inproc:$got"
got2=""
/bin/sh -c 'echo ext_err >&2' |& while read -r line; do got2=$line; done
echo "ext:$got2"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "inproc:errline\next:ext_err\n");
}

#[test]
fn zsh_printf_sort_while_read_with_lastpipe() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
lines=()
printf 'b\na\n' | sort | while read -r line; do
    lines+=("$line")
done
echo "${(j:,:)lines}"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "a,b\n");
}

#[test]
fn bash_non_lastpipe_inproc_stage0_external_last_pipestatus() {
    let (code, out, err) = run_osh(
        "bash",
        r#"
echo hi | /bin/cat
echo "ps:${PIPESTATUS[*]}"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "hi\nps:0 0\n");
}

#[test]
fn zsh_false_external_last_pipefail_and_pipestatus() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
setopt pipefail
false | /bin/cat
rc=$?
echo "rc=$rc ps:${pipestatus[*]}"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "rc=1 ps:1 0\n");
}
