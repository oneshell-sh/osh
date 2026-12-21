#![forbid(unsafe_code)]

//! Regression tests for zero-fork in-process subshell and `print -P` command-substitution paths.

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
fn zsh_flush_ysu_buffer_printf_stderr_variants() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
_YSU_BUFFER=""
( printf "$_YSU_BUFFER" >&2 ); _YSU_BUFFER=""
_YSU_BUFFER=$'Found existing alias\n'
( printf "$_YSU_BUFFER" >&2 ); _YSU_BUFFER=""
_YSU_BUFFER='100%% %s'
( printf "$_YSU_BUFFER" >&2 ); _YSU_BUFFER=""
_YSU_BUFFER='100% %n'
( printf "$_YSU_BUFFER" >&2 ); st_bad=$?; _YSU_BUFFER=""
printf '\nAFTER:%s' "$st_bad"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "\nAFTER:1");
    assert_eq!(
        err,
        "Found existing alias\n100% zsh:printf:9: % %: invalid directive\n100"
    );
}

#[test]
fn zsh_printf_mutations_stay_isolated_from_parent() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
x=orig
( printf -v x changed ) >/dev/null
echo "v:$x"
( printf '%s%n' hi x ) >/dev/null
echo "n:$x"
( printf '%d' 'x=9' ) >/dev/null
echo "d:$x"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "v:orig\nn:orig\nd:orig\n");
}

#[test]
fn zsh_subshell_redirections_and_bad_fd_preserve_parent_fds() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
( echo hi >&2 )
( echo hidden >/dev/null )
( echo closed >&- )
st_closed=$?
( printf hi >&99 ) 2>/dev/null
st_badfd=$?
echo "parent:$st_closed:$st_badfd"
echo "stderr_ok" >&2
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "parent:0:1\n");
    assert!(err.starts_with("hi\n"), "err={err}");
    assert!(err.ends_with("stderr_ok\n"), "err={err}");
}

#[test]
fn zsh_nounset_subshell_aborts_before_creating_redir_file() {
    let tmp = std::env::temp_dir().join(format!(
        "osh-subshell-nounset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&tmp);
    let script = format!(
        "set -u\n( printf \"$UNSET_VAR\" >&2 )\necho s1=$?\n( printf \"$UNSET_VAR\" > '{}' )\necho s2=$?\n",
        tmp.display()
    );
    let (code, out, _err) = run_osh("zsh", &script);
    let exists = tmp.exists();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(code, 0);
    assert_eq!(out, "s1=1\ns2=1\n");
    assert!(!exists, "redir file must not be created on nounset error");
}

#[test]
fn bash_bashpid_always_forks_distinct_child_pid() {
    let (code, out, err) = run_osh(
        "bash",
        r#"
p="$BASHPID"
sub=$( ( echo "$BASHPID" ) )
csubst=$(echo "$BASHPID")
[[ "$sub" != "$p" ]] && echo SUB_DIFF || echo SUB_SAME:$p:$sub
[[ "$csubst" != "$p" ]] && echo CSUBST_DIFF || echo CSUBST_SAME:$p:$csubst
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "SUB_DIFF\nCSUBST_DIFF\n");
}

#[test]
fn random_does_not_advance_in_subshell_or_cmd_subst() {
    for dialect in ["zsh", "bash"] {
        let (code, out, err) = run_osh(
            dialect,
            r#"
RANDOM=42
a=$RANDOM
RANDOM=42
( echo "$RANDOM" ) >/dev/null
b=$RANDOM
RANDOM=42
_=$(echo "$RANDOM")
c=$RANDOM
[[ "$a" = "$b" && "$a" = "$c" ]] && echo OK || echo MISMATCH:$a:$b:$c
"#,
        );
        assert_eq!(code, 0, "{dialect} err={err}");
        assert_eq!(out, "OK\n", "{dialect}");
    }
}

#[test]
fn zsh_print_p_cmd_subst_parity_and_prompt_subst_isolation() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
direct=$(print -P "%n@%m %~ > ")
ref_file=$(mktemp)
trap 'rm -f "$ref_file"' EXIT
print -P "%n@%m %~ > " > "$ref_file"
ref=$(<"$ref_file")
[[ "$direct" = "$ref" ]] && echo OFF_OK || echo OFF_BAD
setopt prompt_subst
direct2=$(print -P "%n@%m %~ > ")
[[ "$direct2" = "$ref" ]] && echo ON_OK || echo ON_BAD
x=0
mut=$(print -P '$((x=1))')
echo "$mut:$x"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "OFF_OK\nON_OK\n1:0\n");
}

#[test]
fn disabled_builtin_forced_via_builtin_fails_in_subshell_and_cmd_subst() {
    let (zcode, zout, _zerr) = run_osh(
        "zsh",
        r#"
disable echo
( builtin echo hi )
echo "sub=$?"
out=$(builtin echo hi)
echo "cs=$?:$out"
"#,
    );
    assert_eq!(zcode, 0);
    assert_eq!(zout, "sub=1\ncs=1:\n");

    let (bcode, bout, _berr) = run_osh(
        "bash",
        r#"
enable -n echo
( builtin echo hi )
echo "sub=$?"
out=$(builtin echo hi)
echo "cs=$?:$out"
"#,
    );
    assert_eq!(bcode, 0);
    assert_eq!(bout, "sub=1\ncs=1:\n");
}

#[test]
fn zsh_alias_g_cmd_subst_matches_direct_output() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
alias -g G='| grep'
alias -g L='| less'
got=$(alias -g)
ref_file=$(mktemp)
trap 'rm -f "$ref_file"' EXIT
alias -g > "$ref_file"
ref=$(<"$ref_file")
[[ "$got" = "$ref" ]] && echo OK || echo "MISMATCH:$got:$ref"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "OK\n");
}

#[test]
fn zsh_print_p_subshell_parity_and_prompt_subst_isolation() {
    let (code, out, err) = run_osh(
        "zsh",
        r#"
ref_file=$(mktemp)
sub_file=$(mktemp)
trap 'rm -f "$ref_file" "$sub_file"' EXIT
print -P "%n@%m" > "$ref_file"
( print -P "%n@%m" ) > "$sub_file"
[[ "$(<"$sub_file")" = "$(<"$ref_file")" ]] && echo PARITY_OK || echo PARITY_BAD
setopt prompt_subst
x=0
( print -P '$((x=1))' ) >/dev/null
echo "x=$x"
"#,
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(out, "PARITY_OK\nx=0\n");
}
