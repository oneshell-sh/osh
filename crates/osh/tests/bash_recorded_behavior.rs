#![forbid(unsafe_code)]

//! Scripts whose output, error messages and exit status were recorded from Bash 5.3: recovery
//! from errors, `set`, `$$`, field splitting and variable listings.

use std::io::Write as _;
use std::process::{Command, Stdio};

/// Runs `script` from standard input. Error messages are shortened to the line that they name.
fn run(script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.arg("bash")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let mut child = cmd.spawn().expect("run osh");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(script.as_bytes()).expect("write script");
    drop(stdin);
    let output = child.wait_with_output().expect("wait for osh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut text = stdout.into_owned();
    for line in stderr.lines() {
        if let Some((_, rest)) = line.split_once(": line ")
            && let Some((number, _)) = rest.split_once(':')
        {
            text += &format!("error in line {number}\n");
        }
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

fn check(cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(script), *expected, "{script}");
    }
}

#[test]
fn errors_discard_one_command() {
    check(&[
        (
            r"echo $((1/0)); echo same
echo next",
            r"next
error in line 1
exit 0",
        ),
        (
            r"f() { echo in; echo $((1/0)); echo after; }
f; echo same
echo next $?",
            r"in
next 1
error in line 1
exit 0",
        ),
        (
            r"eval 'echo $((1/0))
echo ev'; echo same
echo next",
            r"ev
same
next
error in line 1
exit 0",
        ),
        (
            r#"x=$(echo $((1/0)); echo sub); echo "[$x]"
echo next"#,
            r"[]
next
error in line 1
exit 0",
        ),
        (
            r#"( echo $((1/0)); echo sub
echo sub2 ); echo "st $?""#,
            r"st 1
error in line 1
exit 0",
        ),
        (
            r"readonly r=1
r=2; echo same
echo next $?",
            r"next 1
error in line 2
exit 0",
        ),
        (
            r"readonly r=1
for i in 1 2; do r=3; echo loop; done; echo same
echo next",
            r"next
error in line 2
exit 0",
        ),
        (
            r"echo ${a b}; echo same
echo next",
            r"next
error in line 1
exit 0",
        ),
        (
            r"x=(1 & 2); echo same
echo next $?",
            r"next 1
error in line 1
error in line 1
exit 0",
        ),
        (
            r"eval 'echo )
echo e'; echo same $?",
            r"same 2
error in line 1
error in line 1
exit 0",
        ),
        (
            r"if true; then
 echo $((1/0))
 echo body
fi
echo next",
            r"next
error in line 2
exit 0",
        ),
        (
            r"echo ${u?msg}; echo same
echo never",
            r"error in line 1
exit 1",
        ),
        (
            r"set -u
echo $q; echo same
echo never",
            r"error in line 2
exit 1",
        ),
    ]);
}

#[test]
fn shell_options() {
    check(&[
        (
            "echo $-; set -f; echo $-; set -Cu; echo $-; set +fCu; echo $-",
            r"hBs
fhBs
fhuBCs
hBs
exit 0",
        ),
        (
            "set -o | head -3; set +o | grep noglob; set -o noglob; set +o | grep noglob",
            r"allexport      	off
braceexpand    	on
emacs          	off
set +o noglob
set -o noglob
exit 0",
        ),
        (
            "set -o nosuch; echo $?",
            r"2
error in line 1
exit 0",
        ),
        (
            "set -Z; echo $?",
            r"2
error in line 1
exit 0",
        ),
        (
            "set -- a b; set -f; echo $#",
            r"2
exit 0",
        ),
    ]);
}

#[test]
fn process_ids() {
    check(&[
        (
            r"[ $$ = $BASHPID ] && echo same
( [ $$ = $BASHPID ] || echo differs )",
            r"same
differs
exit 0",
        ),
        (
            r"x=$(echo $$); [ $x = $$ ] && echo same
{ [ $$ = $x ] && echo background; } &
wait",
            r"same
background
exit 0",
        ),
    ]);
}

#[test]
fn field_splitting() {
    check(&[
        (
            r"n() { echo $#; }; IFS=': '
for s in ' :' : :: a: ' a : b ' ': a' ' : : ' a::b; do n $s; done",
            r"1
1
2
1
2
2
2
3
exit 0",
        ),
        (
            r#"n() { echo $#; }; IFS=': '
x='a '; y=:b; n $x$y; n "$x"$y; x=a: y=' :b'; n $x$y"#,
            r"2
2
3
exit 0",
        ),
        (
            r#"IFS=': '
for s in :: a:b: 'a:b: ' 'a b:' a:b:: a:b:c: 'a:b c:' 'a: :' ' a : '; do
 read x y <<< "$s"; echo "($x)($y)"; read x <<< "$s"; echo "($x)"; done"#,
            r"()()
(::)
(a)(b)
(a:b:)
(a)(b)
(a:b:)
(a)(b)
(a b:)
(a)(b::)
(a:b::)
(a)(b:c:)
(a:b:c:)
(a)(b c:)
(a:b c:)
(a)()
(a: :)
(a)()
(a)
exit 0",
        ),
    ]);
}

#[test]
fn variable_listings() {
    check(&[
        (
            r#"a=(1 2); declare -A h=([y\ z]="q'r"); declare -i n=3; readonly ro='v w'; declare -r un; declare -a ua
declare -p a h n ro un ua nosuch"#,
            r#"declare -a a=([0]="1" [1]="2")
declare -A h=(["y z"]="q'r" )
declare -i n="3"
declare -r ro="v w"
declare -r un
declare -a ua
error in line 2
exit 1"#,
        ),
        (
            r"a=(1 2); declare -a ua; declare -i n=3; readonly ro=v un; declare -n r=n
declare -a | grep ' u\?a'; declare -i | grep ' n='; declare -r | grep ' [ru][on]'; declare -n; readonly | grep ro=; readonly -a | grep ' a'",
            r#"declare -a a=([0]="1" [1]="2")
declare -a ua
declare -i n="3"
declare -r ro="v"
declare -r un
declare -n r="n"
declare -r ro="v"
exit 1"#,
        ),
        (
            "f() { local q=1 w; local -a l=(x); local; }; f",
            r#"declare -a l=([0]="x")
declare -- q="1"
declare -- w
exit 0"#,
        ),
        (
            r"a=(1 2); b='q r'; c=$'t\tn'; e=; i=plain; set | grep '^[abcei]='",
            r#"a=([0]="1" [1]="2")
b='q r'
c=$'t\tn'
e=
i=plain
exit 0"#,
        ),
        (
            "b=5; declare -n r=b; declare -a un; echo $r; declare -p r",
            r#"5
declare -n r="b"
exit 0"#,
        ),
    ]);
}

/// The statuses that each command leaves after `true|false`.
#[test]
fn pipestatus_after_each_command() {
    for (command, statuses) in [
        ("true", "0"),
        ("false", "1"),
        ("x=1", "0"),
        ("x=$(exit 3)", "3"),
        ("x=$(true|true|false)", "1"),
        ("[[ a = b ]]", "1"),
        ("(( 0 ))", "1"),
        ("if true; then :; fi", "0"),
        ("if false; then :; fi", "1"),
        ("for i in 1 2; do false; done", "1"),
        ("for i in 1 2; do true|false; done", "0 1"),
        ("for i in; do :; done", "0 1"),
        ("{ true|false; }", "0 1"),
        ("{ false; }", "1"),
        ("{ x=1; }", "0"),
        ("case a in a) false;; esac", "1"),
        ("case a in b) false;; esac", "0 1"),
        ("(exit 4)", "4"),
        ("(true|false)", "1"),
        ("f() { return 3; }; f", "3"),
        ("f() { true|false|true; }; f", "0"),
        ("while false; do :; done", "1"),
        ("i=0; while ((i++<2)); do true|false; done", "1"),
        (r#"eval ":""#, "0"),
        (r#"eval "true|true|false""#, "1"),
        ("true && false", "1"),
        ("false || true", "0"),
        ("! true", "0"),
        ("! true|false", "0 1"),
        ("typeset y=1", "0"),
        ("f() { :; }", "0 1"),
        ("x=1 true", "0"),
        ("true|(exit 4)|{ exit 5; }", "0 4 5"),
        ("if true|false|false; then :; fi", "0 1 1"),
        ("if false; then :; else true|true|true; fi", "0 0 0"),
        ("((1)) && [[ a ]]", "0"),
        ("x=1 && y=2", "0"),
        ("until true|false|true; do :; done", "0 1 0"),
        ("export Z=1", "0"),
        ("for ((i=0;i<1;i++)); do true|true; done", "0 0"),
        ("{ true|false; } 2>/dev/null", "0 1"),
    ] {
        let script = format!("true|false; {command}\necho \"${{PIPESTATUS[@]}}\"");
        assert_eq!(run(&script), format!("{statuses}\nexit 0"), "{command}");
    }
}
