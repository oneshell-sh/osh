#![forbid(unsafe_code)]

//! Regression tests for `expand_word_scalar` double-quoted and simple `[[ = ]]` fast paths.

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::MockWorld;

fn run(dialect: DialectId, script: &[u8]) -> (ExitStatus, String, String) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), dialect, false);
    let st = sess.eval_source(script);
    let out = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
    let err = String::from_utf8_lossy(sess.world.stderr_bytes()).into_owned();
    (st, out, err)
}

#[test]
fn simple_quoted_cond_patterns_handle_metachars_and_operators() {
    for dialect in [DialectId::Zsh, DialectId::Bash] {
        let (st, out, err) = run(
            dialect,
            br#"
rhs='a*?[(|)\^#~'
lhs='a*?[(|)\^#~'
[[ "$lhs" = "$rhs" ]] && echo EQ
[[ "$lhs" != "$rhs" ]] && echo BAD_NE
[[ "$lhs extra" = "$rhs "* ]] && echo PFX
[[ "$lhs" = "$rhs "* ]] && echo BAD_PFX
[[ "pre $lhs" = *"$rhs" ]] && echo SFX
[[ "pre $lhs post" = *"$rhs"* ]] && echo CON
[[ "aXYZ" = "$rhs"* ]] && echo BAD_GLOB
[[ "" = "" ]] && echo EMPTY
echo DONE
"#,
        );
        assert_eq!(st, ExitStatus::SUCCESS, "{dialect:?} err={err}");
        assert_eq!(out, "EQ\nPFX\nSFX\nCON\nEMPTY\nDONE\n", "{dialect:?}");
    }
}

#[test]
fn zsh_options_and_disable_pattern_bypass_fast_path() {
    let (st, out, err) = run(
        DialectId::Zsh,
        br#"
setopt GLOB_SUBST
p='a*'
[[ ab = "$p" ]] && echo BAD_GS || echo OK_GS
[[ ab = "${~p}" ]] && echo BAD_TILDE || echo OK_TILDE
setopt NO_CASE_GLOB
[[ FOO = "foo" ]] && echo OK_NC
[[ "FOO bar" = "foo "* ]] && echo OK_NC_PFX
[[ "xx FOO" = *"foo" ]] && echo OK_NC_SFX
[[ "x FOO y" = *"foo"* ]] && echo OK_NC_CON
unsetopt NO_CASE_GLOB
disable -p '*'
[[ "foo bar" = "foo"* ]] && echo BAD_DIS || echo OK_DIS
[[ "foo*" = "foo"* ]] && echo OK_DIS_LIT
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS, "err={err}");
    assert_eq!(
        out,
        "OK_GS\nOK_TILDE\nOK_NC\nOK_NC_PFX\nOK_NC_SFX\nOK_NC_CON\nOK_DIS\nOK_DIS_LIT\n"
    );
}

#[test]
fn zsh_xtrace_preserves_cond_term_output() {
    let (st, out, err) = run(
        DialectId::Zsh,
        br#"
a='git status'
b='git'
set -x
[[ "$a" = "$b "* ]] && echo YES
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, "YES\n");
    assert!(
        err.contains("[[ 'git status' = git\\ * ]]") || err.contains("[[ 'git status' = "),
        "err={err}"
    );
}

#[test]
fn bash_nocasematch_and_ifs_star_at_in_double_quoted_cond() {
    let (st, out, err) = run(
        DialectId::Bash,
        br#"
IFS=:
set -- a b
[[ "a:b" == "$*" ]] && echo STAR
[[ "a b" == "$@" ]] && echo AT
[[ "a:b tail" == "$*"* ]] && echo STAR_PFX
[[ "a b tail" == "$@ "* ]] && echo AT_PFX || echo BAD_AT_PFX
shopt -s nocasematch
[[ "ABC" == "abc" ]] && echo NC_EQ
[[ "ABC def" == "abc "* ]] && echo NC_PFX
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS, "err={err}");
    assert_eq!(out, "STAR\nAT\nSTAR_PFX\nAT_PFX\nNC_EQ\nNC_PFX\n");
}
