#![forbid(unsafe_code)]

//! Attributes of variables that change what is stored, with results recorded from Bash 5.3 and
//! Zsh 5.9.

use std::process::Command;

/// Runs `script` and returns its output, followed by its error messages without their prefix.
fn run(dialect: &str, script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args([dialect, "-f", "-c", script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(std::env::temp_dir());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("run osh");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let rest = line.split_once(": line ").map_or(line, |(_, rest)| rest);
        text += rest.split_once(": ").map_or(rest, |(_, message)| message);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

fn check(dialect: &str, cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(dialect, script), *expected, "{script}");
    }
}

#[test]
fn every_command_evaluates_integers() {
    check(
        "bash",
        &[
            (
                r#"declare -i x; for x in 3+3 4; do echo $x; done"#,
                r#"6
4
exit 0"#,
            ),
            (
                r#"declare -i x y; read x y <<< "1+1 2*3"; echo $x $y; read <<< 1; declare -i REPLY; read <<< 4+4; echo $REPLY"#,
                r#"2 6
8
exit 0"#,
            ),
            (
                r#"declare -i x; printf -v x 2+3; echo $x; printf -v 'a[1]' 1+1; echo ${a[1]}"#,
                r#"5
1+1
exit 0"#,
            ),
            (
                r#"declare -i x; export x=2+2; echo $x; readonly x=3+3; echo $x"#,
                r#"4
6
exit 0"#,
            ),
            (
                r#"declare -i x; echo ${x:=2+3}; declare -i x=3; declare +i x=1+1; echo $x"#,
                r#"5
1+1
exit 0"#,
            ),
            (
                r#"x=1+1; declare -i x; declare -p x; x+=1; echo $x"#,
                r#"declare -i x="1+1"
3
exit 0"#,
            ),
            (
                r#"declare -i x=1; f() { local x=2+2; echo $x; }; f"#,
                r#"2+2
exit 0"#,
            ),
        ],
    );
}

#[test]
fn integer_arrays() {
    check(
        "bash",
        &[
            (
                r#"declare -ai a=(1+1 2*3); declare -p a; a[2]+=4; a[2]+=4; a+=(3+3); declare -p a"#,
                r#"declare -ai a=([0]="2" [1]="6")
declare -ai a=([0]="2" [1]="6" [2]="8" [3]="6")
exit 0"#,
            ),
            (
                r#"declare -ai a=(1 2); a=7+1; a+=5; declare -p a"#,
                r#"declare -ai a=([0]="13" [1]="2")
exit 0"#,
            ),
            (
                r#"declare -ai a=([3]=1+1 [5]+=2 9/3); declare -p a; ((a[3]+=5, a[9]=3)); echo ${a[3]} ${a[9]}"#,
                r#"declare -ai a=([3]="2" [5]="2" [6]="3")
7 3
exit 0"#,
            ),
            (
                r#"declare -Ai m; m+=([q]=4+4); m+=([q]+=1); m[q]+=1; declare -p m"#,
                r#"declare -Ai m=([q]="10" )
exit 0"#,
            ),
            (
                r#"f() { local -ai a=(1+1 2); a[2]=3+3; declare -p a; }; f"#,
                r#"declare -ai a=([0]="2" [1]="2" [2]="6")
exit 0"#,
            ),
            (
                r#"declare -i x=5; declare -a x; x[1]=2+2; declare -p x"#,
                r#"declare -ai x=([0]="5" [1]="4")
exit 0"#,
            ),
            (
                r#"declare -ai a; read -a a <<< "1+1 2"; declare -p a; mapfile -t a <<< "3+3"; declare -p a"#,
                r#"declare -ai a=([0]="2" [1]="2")
declare -ai a=([0]="6")
exit 0"#,
            ),
            (
                r#"declare -i 'a[2]=1+1'; declare -p a"#,
                r#"declare -ai a=([2]="2")
exit 0"#,
            ),
            (
                r#"declare -ai a=(1 2); declare +i a; a[0]=1+1; declare -p a"#,
                r#"declare -a a=([0]="1+1" [1]="2")
exit 0"#,
            ),
        ],
    );
}

#[test]
fn case_attributes() {
    check(
        "bash",
        &[
            (
                r#"x=ab; declare -u x; echo $x; x=cd; echo $x; x+=ef; declare -p x; declare +u x; echo $x"#,
                r#"ab
CD
declare -u x="CDEF"
CDEF
exit 0"#,
            ),
            (
                r#"declare -c x="hello WORLD"; echo "$x"; declare -p x; declare -lu x; declare -p x"#,
                r#"Hello world
declare -c x="Hello world"
declare -- x="Hello world"
exit 0"#,
            ),
            (
                r#"declare -l x=aB; declare -u x; x=cD; declare -p x; echo ${x@a}"#,
                r#"declare -u x="CD"
u
exit 0"#,
            ),
            (
                r#"declare -au a=(ab cd); a+=(ef); a[0]+=x; declare -p a"#,
                r#"declare -au a=([0]="ABX" [1]="CD" [2]="EF")
exit 0"#,
            ),
        ],
    );
}

#[test]
fn array_kinds_do_not_change() {
    check(
        "bash",
        &[
            (
                r#"a=(1 2); declare -A a; echo $?; declare -p a"#,
                r#"1
declare -a a=([0]="1" [1]="2")
declare: a: cannot convert indexed to associative array
exit 0"#,
            ),
            (
                r#"declare -A m=([a]=1); declare -a m; echo $?; declare +A m; echo $?"#,
                r#"1
1
declare: m: cannot convert associative to indexed array
declare: m: cannot destroy array variables in this way
exit 0"#,
            ),
            (
                r#"a=(1 2); declare -a a=5; declare -p a; x=5; declare -A x; declare -p x"#,
                r#"declare -a a=([0]="5" [1]="2")
declare -A x=([0]="5" )
exit 0"#,
            ),
            (
                r#"export 'a[1]=x'; echo $?"#,
                r#"1
export: `a[1]': not a valid identifier
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_evaluates_numbers_and_leaves_arrays_alone() {
    check(
        "zsh",
        &[
            (
                r#"integer i; for i in 3+3 4; do echo $i; done; read i <<< 1+1; echo $i; printf -v i 2+3; echo $i; print -v i 1+1; echo $i"#,
                r#"6
4
2
5
2
exit 0"#,
            ),
            (
                r#"integer i; echo ${i::=2+3}; export i=2+2; echo $i; readonly i=3+3; echo $i"#,
                r#"2+3
4
6
exit 0"#,
            ),
            (
                r#"float f; read f <<< 1+1.5; echo $f"#,
                r#"2.500000000e+00
exit 0"#,
            ),
            (
                r#"integer i; read -A i <<< "a b"; typeset -p i; a=(1 2); typeset -i a; typeset -p a"#,
                r#"typeset -a i=( a b )
typeset -i a=0
exit 0"#,
            ),
            (
                r#"typeset -u a; a=(ab cd); echo $a; typeset -u s=ab; echo $s"#,
                r#"ab cd
AB
exit 0"#,
            ),
        ],
    );
}
