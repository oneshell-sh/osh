#![forbid(unsafe_code)]

//! Where a command ends and what cannot be one, with results recorded from Bash 5.3 and Zsh 5.9.

use std::io::Write;
use std::process::{Command, Stdio};

/// Runs `text` as a script that the shell reads from its standard input.
fn run_stdin(options: &[&str], text: &str) -> String {
    let mut child = shell(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run osh");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // The shell may stop reading early.
    let _ = stdin.write_all(text.as_bytes());
    drop(stdin);
    report(&child.wait_with_output().expect("wait for osh"))
}

fn run_text(options: &[&str], text: &str) -> String {
    report(&shell(options).args(["-c", text]).output().expect("run osh"))
}

fn shell(options: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_osh"));
    command
        .args(options)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

/// Joins the output, the error messages without their prefix, and the status.
fn report(output: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        text += line.split_once(": line ").map_or(line, |(_, rest)| rest);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

#[test]
fn bash_reads_on_until_the_command_ends() {
    let cases = [
        (
            "echo a |
cat
echo next
",
            "a
next
exit 0",
        ),
        (
            "true &&
echo next
",
            "next
exit 0",
        ),
        (
            "false ||
echo next
",
            "next
exit 0",
        ),
        (
            "echo 'a
b'
echo next
",
            "a
b
next
exit 0",
        ),
        (
            "if true
then echo a
fi
echo next
",
            "a
next
exit 0",
        ),
        (
            "f()
{ echo f; }
f
echo next
",
            "f
next
exit 0",
        ),
        (
            "case a in
a) echo a;;
esac
echo next
",
            "a
next
exit 0",
        ),
        (
            "cat <<E
hi
E
echo next
",
            "hi
next
exit 0",
        ),
        (
            "a=(1
2); echo ${a[1]}
echo next
",
            "2
next
exit 0",
        ),
        (
            "echo $(echo a
)
echo next
",
            "a
next
exit 0",
        ),
        (
            "for i in a
do echo $i
done
echo next
",
            "a
next
exit 0",
        ),
        (
            "cat <<E
hi
",
            "hi
2: warning: here-document at line 1 delimited by end-of-file (wanted `E')
exit 0",
        ),
        (
            "cat <<E
hi",
            "hi
2: warning: here-document at line 1 delimited by end-of-file (wanted `E')
exit 0",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(run_stdin(&["bash"], text), expected, "{text}");
    }
}

#[test]
fn bash_stops_reading_after_a_syntax_error() {
    let cases = [
        (
            "echo a
echo )
echo next
",
            "a
2: syntax error near unexpected token `)'
2: `echo )'
exit 2",
        ),
        (
            "echo a
; ;
echo next
",
            "a
2: syntax error near unexpected token `;'
2: `; ;'
exit 2",
        ),
        (
            "echo a
a | | b
echo next
",
            "a
2: syntax error near unexpected token `|'
2: `a | | b'
exit 2",
        ),
        (
            "echo a
<
echo next
",
            "a
2: syntax error near unexpected token `newline'
2: `<'
exit 2",
        ),
        (
            "echo a
}
echo next
",
            "a
2: syntax error near unexpected token `}'
2: `}'
exit 2",
        ),
        (
            "echo a
done
echo next
",
            "a
2: syntax error near unexpected token `done'
2: `done'
exit 2",
        ),
        (
            "echo a
echo a;;
echo next
",
            "a
2: syntax error near unexpected token `;;'
2: `echo a;;'
exit 2",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(run_stdin(&["bash"], text), expected, "{text}");
    }
}

#[test]
fn bash_rejects_empty_lists_and_stray_reserved_words() {
    let cases = [
        (
            "if true; then fi",
            "1: syntax error near unexpected token `fi'
1: `if true; then fi'
exit 2",
        ),
        (
            "{ }",
            "1: syntax error near unexpected token `}'
1: `{ }'
exit 2",
        ),
        (
            "( )",
            "1: syntax error near unexpected token `)'
1: `( )'
exit 2",
        ),
        (
            "while do :; done",
            "1: syntax error near unexpected token `do'
1: `while do :; done'
exit 2",
        ),
        (
            "if then :; fi",
            "1: syntax error near unexpected token `then'
1: `if then :; fi'
exit 2",
        ),
        (
            "f() { }",
            "1: syntax error near unexpected token `}'
1: `f() { }'
exit 2",
        ),
        (
            "then",
            "1: syntax error near unexpected token `then'
1: `then'
exit 2",
        ),
        (
            "in",
            "1: syntax error near unexpected token `in'
1: `in'
exit 2",
        ),
        (
            "if ! then echo; fi",
            "1: syntax error near unexpected token `then'
1: `if ! then echo; fi'
exit 2",
        ),
        (
            "case a in a) ;; esac; echo k",
            "k
exit 0",
        ),
        (
            "echo $()x",
            "x
exit 0",
        ),
        (
            r#"x=$( # c
); echo "[$x]""#,
            "[]
exit 0",
        ),
        (
            "! ; echo $?",
            "1
exit 0",
        ),
        (
            "! ! true; echo $?",
            "0
exit 0",
        ),
        (
            "echo } done in; a=done; for done in do; do echo $done; done",
            "} done in
do
exit 0",
        ),
        (
            "case in in in) echo k;; esac",
            "k
exit 0",
        ),
        (
            "cat <<E
hi",
            "hi
2: warning: here-document at line 1 delimited by end-of-file (wanted `E')
exit 0",
        ),
        (
            r#"eval "cat <<E
hi"; echo $?"#,
            "hi
0
2: warning: here-document at line 1 delimited by end-of-file (wanted `E')
exit 0",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(run_text(&["bash"], text), expected, "{text}");
    }
}

#[test]
fn zsh_reads_on_until_the_command_ends() {
    let cases = [
        (
            "echo a |
cat
echo next
",
            "a
next
exit 0",
        ),
        (
            "a=(1
2); echo $a[2]
echo next
",
            "2
next
exit 0",
        ),
        (
            "cat <<E
hi
E
echo next
",
            "hi
next
exit 0",
        ),
        (
            "[[ a ==
a ]]; echo $?
echo next
",
            "0
next
exit 0",
        ),
        (
            r#"echo "a
b"
echo next
"#,
            "a
b
next
exit 0",
        ),
        (
            "cat <<E
hi
",
            "hi
exit 0",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(run_stdin(&["zsh", "-f"], text), expected, "{text}");
    }
}

#[test]
fn bash_goes_on_after_a_failed_read() {
    let cases = [
        (
            "read x </; echo $?; while read x; do :; done </; echo $?",
            "1
0
1: read: 0: read error: Is a directory
1: read: 0: read error: Is a directory
exit 0",
        ),
        (
            "coproc a-b { :; }; echo $?",
            "1
1: `a-b': not a valid identifier
exit 0",
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(run_text(&["bash"], text), expected, "{text}");
    }
}

#[test]
fn zsh_goes_on_after_a_failed_read() {
    let cases = [(
        r#"read x </ || echo "r $?"; while read x; do :; done </; echo $?"#,
        "r 1
0
exit 0",
    )];
    for (text, expected) in cases {
        assert_eq!(run_text(&["zsh", "-f"], text), expected, "{text}");
    }
}
