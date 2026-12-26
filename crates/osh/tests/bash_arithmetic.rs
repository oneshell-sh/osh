#![forbid(unsafe_code)]

//! Bash arithmetic, with results and error messages recorded from Bash 5.3.

use std::process::Command;

/// Runs `script` and returns its output, followed by its error messages without their prefix.
fn run(script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args(["bash", "-c", script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(std::env::temp_dir());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("run osh");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        text += line.split_once(": line ").map_or(line, |(_, rest)| rest);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

fn check(cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(script), *expected, "{script}");
    }
}

#[test]
fn integer_constants() {
    check(&[
        (
            "echo $((010)) $((0x1F)) $((2#101)) $((36#Z)) $((62#Z)) $((64#@)) $((64#_)) $((9223372036854775808))",
            r"8 31 5 35 61 62 63 -9223372036854775808
exit 0",
        ),
        (
            "a=010; echo $((a)) $((a+1)); ((b=a)); echo $b; ((a++)); echo $a; declare -i n=010; echo $n",
            r"8 9
8
9
8
exit 0",
        ),
        (
            r"for e in 08 3#3 1#1 65#1 2# 010#5 1_000 1.5 a.b; do echo $((e+1)); done; a=08
echo $((a))
echo $((3#3))
echo $((65#1))
echo $((2#))
echo $((010#5))
echo $((1.5))",
            r#"0
1: 08: value too great for base (error token is "08")
3: 3#3: value too great for base (error token is "3#3")
4: 65#1: invalid arithmetic base (error token is "65#1")
5: 2#: invalid integer constant (error token is "2#")
6: 010#5: invalid number (error token is "010#5")
7: 1.5: arithmetic syntax error: invalid arithmetic operator (error token is ".5")
exit 1"#,
        ),
        (
            "[[ 010 -eq 8 ]]; echo $?; [ 010 -eq 10 ]; echo $?; [[ 08 -eq 8 ]]; echo $?",
            r#"0
0
1
1: [[: 08: value too great for base (error token is "08")
exit 0"#,
        ),
        (
            r"x=abcdefghijkl; echo ${x:010}
echo ${x:08}
a=(1); echo ${a[08]}",
            r#"ijkl
2: x: 08: value too great for base (error token is "08")
3: 08: value too great for base (error token is "08")
exit 1"#,
        ),
        (
            "n=0100; for ((i=0;i<300;i++)); do ((n+=010)); done; echo $n; i=010; while ((i<012)); do echo $i; ((i++)); done",
            r"2464
010
9
exit 0",
        ),
    ]);
}

#[test]
fn syntax_errors() {
    check(&[
        (
            r"echo $((1 2))
echo $((1+))
echo $((5=3))
echo $((1?2))
echo $((x?))
echo $((a ? 3 : b=4))
echo $((4--))
echo $((--x--))
echo $(('a'))
echo $((a[1))",
            r#"1: 1 2: arithmetic syntax error in expression (error token is "2")
2: 1+: arithmetic syntax error: operand expected (error token is "+")
3: 5=3: attempted assignment to non-variable (error token is "=3")
4: 1?2: `:' expected for conditional expression (error token is "2")
5: x?: expression expected (error token is "?")
6: a ? 3 : b=4: attempted assignment to non-variable (error token is "=4")
7: 4--: arithmetic syntax error: operand expected (error token is "-")
8: --x--: --: assignment requires lvalue (error token is "--")
9: 'a': arithmetic syntax error: operand expected (error token is "'a'")
10: a[1: bad array subscript (error token is "a[1")
exit 1"#,
        ),
        (
            r"z='1 +'; echo $((z))
z=z; echo $((z))
a=b b=a; echo $((a))",
            r#"1: 1 +: arithmetic syntax error: operand expected (error token is "+")
2: z: expression recursion level exceeded (error token is "z")
3: b: expression recursion level exceeded (error token is "b")
exit 1"#,
        ),
        (
            "echo $((--3)) $((- -3)) $((2**3**2)) $((-2**2)) $((1,2)) $((1?0?4:5:6))",
            r"3 3 512 4 2 5
exit 0",
        ),
    ]);
}

#[test]
fn evaluation_errors() {
    check(&[
        (
            r"echo $((5/0)); echo same
echo $((5 % (1-1) + 2))
echo $((2**-1))
x=0; echo $((x/=x))",
            r#"1: 5/0: division by 0 (error token is "0")
2: 5 % (1-1) + 2: division by 0 (error token is "(1-1) + 2")
3: 2**-1: exponent less than 0 (error token is "1")
4: x/=x: division by 0 (error token is "x")
exit 1"#,
        ),
        (
            "((1/0)); echo $?; let 1/0 a=3; echo $? $a; let; echo $?; [[ 1/0 -eq 1 || 1 -eq 1 ]]; echo $?",
            r#"1
1
1
0
1: ((: 1/0: division by 0 (error token is "0")
1: let: 1/0: division by 0 (error token is "0")
1: let: expression expected
1: [[: 1/0: division by 0 (error token is "0")
exit 0"#,
        ),
        (
            "for ((i=1/0;i<2;i++)); do echo $i; done; echo $?; for ((i=0;i<1/0;i++)); do echo $i; done; echo $?; for ((i=0;i<2;i+=1/0)); do echo $i; done; echo $?",
            r#"1
1
0
1
1: ((: i=1/0: division by 0 (error token is "0")
1: ((: i<1/0: division by 0 (error token is "0")
1: ((: i+=1/0: division by 0 (error token is "0")
exit 0"#,
        ),
        (
            "echo $((1 || 1/0)) $((0 && 1/0)) $((1 ? 2 : 1/0))",
            r"1 0 2
exit 0",
        ),
        (
            r"readonly r=1; ((r=2)); echo $?; let r++; echo $?; echo $((r=4)); echo same
echo $r",
            r"1
1
1
1: r: readonly variable
1: r: readonly variable
1: r: readonly variable
exit 0",
        ),
        (
            "a=(1 2); a[1/0]=3; echo same",
            r#"1: 1/0: division by 0 (error token is "0")
exit 1"#,
        ),
        (
            "read 'a[08]' <<< x; echo same",
            r#"1: 08: value too great for base (error token is "08")
exit 1"#,
        ),
        (
            "declare -i n=1+; echo same",
            r#"1: declare: 1+: arithmetic syntax error: operand expected (error token is "+")
exit 1"#,
        ),
    ]);
}

#[test]
fn assignments() {
    check(&[
        (
            "a=(1 2 3); ((a+=4)); echo ${a[*]} $((a++)) ${a[*]}; declare -A h=([0]=5 [x]=1); ((h+=1)); echo ${h[0]} $((h))",
            r"5 2 3 5 6 2 3
6 6
exit 0",
        ),
        (
            r#"declare -A h; ((h[1+1]=3)); ((h[x y]=4)); echo "${h[1+1]}${h[x y]}""#,
            r"34
exit 0",
        ),
        (
            "c=3; ((c+=c++)); echo $c; a=(5); ((a[0]-=a[0]--)); echo ${a[0]}",
            r"6
0
exit 0",
        ),
        (
            "n=0; ((a[n]=++n)); declare -p a n; b=(); n=0; for ((i=0;i<300;i++)); do ((b[n%5]=++n)); done; echo ${b[*]}",
            r#"declare -a a=([1]="1")
declare -- n="1"
300 296 297 298 299
exit 0"#,
        ),
        (
            r#"a=(0 1); let 'a[" "]=5' 'a["1"]=7'; echo ${a[*]}; declare -A h; ((h['p q']++)); echo "${h[p q]}""#,
            r"5 7
1
exit 0",
        ),
        (
            "P=abcdefg; echo ${P:1 ? 4 : 2} ${P:1 ? 4 : 2:1} ${P: 5>4 ? 4 : 2:1}",
            r"efg e e
exit 0",
        ),
        (
            "set -u; b=(1); echo $((b[3]+1)); ((x[1]=2)); echo ${x[1]}; echo $((y[0]+1)); echo no",
            r"1
2
1: y: unbound variable
exit 127",
        ),
        (
            "set -u; declare -a x; echo $((x[2]+1)); echo no",
            r"1: x: unbound variable
exit 127",
        ),
        (
            "c=1; for ((i=0;i<300;i++)); do ((c+=c++%7)); done; echo $c; a=(1 2 3); for ((i=0;i<300;i++)); do ((a[i%3]+=a[i%3]++%7)); done; echo ${a[*]}",
            r"701
233 235 468
exit 0",
        ),
    ]);
}

#[test]
fn scalar_assigned_to_array() {
    check(&[
        (
            "a=(1 2); a='(x y)'; declare -p a; a+=z; declare -p a; for a in p q; do :; done; declare -p a; read a <<< r; declare -p a; printf -v a hi; declare -p a; declare a=3; declare -p a",
            r#"declare -a a=([0]="(x y)" [1]="2")
declare -a a=([0]="(x y)z" [1]="2")
declare -a a=([0]="q" [1]="2")
declare -a a=([0]="r" [1]="2")
declare -a a=([0]="hi" [1]="2")
declare -a a=([0]="3" [1]="2")
exit 0"#,
        ),
        (
            r#"declare -A h=([x]=1); h=3; h+=4; echo "${h[0]} ${h[x]}"; declare -A g; g+=5; declare -p g; declare -a c; : ${c:=4}; declare -p c"#,
            r#"34 1
declare -A g=([0]="5" )
declare -a c=([0]="4")
exit 0"#,
        ),
        (
            "a=(1 2); f() { local a=7; declare -p a; }; f; declare -p a; a=9 eval ':'; declare -p a",
            r#"declare -- a="7"
declare -a a=([0]="1" [1]="2")
declare -a a=([0]="1" [1]="2")
exit 0"#,
        ),
        (
            "a=(1 2); for ((i=0;i<300;i++)); do a=$i; ((a+=1)); done; declare -p a",
            r#"declare -a a=([0]="300" [1]="2")
exit 0"#,
        ),
    ]);
}

#[test]
fn count_arguments() {
    check(&[
        (
            "f() { return $1; }; f 010; echo $?; f -1; echo $?; f 1+1; echo $?; f 0x1; echo $?; (exit 010); echo $?; (exit x); echo $?",
            r"10
255
2
2
10
2
1: return: 1+1: numeric argument required
1: return: 0x1: numeric argument required
1: exit: x: numeric argument required
exit 0",
        ),
        (
            r"set -- a b c; shift 1+1; echo $?; shift -1; echo $?; shift 2; echo $1; shift 1 2; echo same
echo next",
            r"2
1
c
1: shift: 1+1: numeric argument required
1: shift: -1: shift count out of range
1: shift: too many arguments
exit 1",
        ),
        (
            r"for i in 1 2; do break x; echo in; done; echo same
echo next",
            r"1: break: x: numeric argument required
exit 2",
        ),
        (
            "for i in 1 2; do break 0; echo in; done; echo next",
            r"next
1: break: 0: loop count out of range
exit 0",
        ),
    ]);
}

#[test]
fn printf_numbers() {
    check(&[
        (
            r#"printf '%d|' 010 0x1f -010 ' 7' "'A"; echo; printf '%d\n' 08; echo $?; printf '%d\n' 12abc 0xg 1.5 9223372036854775808; printf '%u\n' -1 18446744073709551615"#,
            r"8|31|-8|7|65|
0
1
12
0
1
9223372036854775807
18446744073709551615
18446744073709551615
1: printf: 08: invalid octal number
1: printf: 12abc: invalid number
1: printf: 0xg: invalid hex number
1: printf: 1.5: invalid number
1: printf: 9223372036854775808: Numerical result out of range
exit 0",
        ),
        (
            r"printf '%.2f\n' 1.5x abc 0x10 1e3; printf '%*d|\n' 5 42 x 7",
            r"1.50
0.00
16.00
1000.00
   42|
7|
1: printf: 1.5x: invalid number
1: printf: abc: invalid number
1: printf: x: invalid number
exit 1",
        ),
    ]);
}
