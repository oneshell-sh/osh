#![forbid(unsafe_code)]

//! Parameter references held in values: `${(P)ref}`, `${!ref}`, the operand of `-v`, and element
//! targets of `${name[i]:=word}`, `read` and `printf -v`. Expected output was recorded from
//! Zsh 5.9.2 and Bash 5.3.

use std::process::Command;

fn check(args: &[&str], cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        let output = Command::new(env!("CARGO_BIN_EXE_osh"))
            .args(args)
            .arg(script)
            .current_dir(std::env::temp_dir())
            .output()
            .expect("run osh");
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(text.trim_end_matches('\n'), *expected, "{script}");
    }
}

#[test]
fn zsh_references() {
    check(
        &["-fc"],
        &[
            ("x='a[1,2]'; a=(q r); echo ${(P)x}", "q r"),
            ("x='a[(r)r]'; a=(q r); echo ${(P)x}", "r"),
            ("x='a[$i]'; a=(q r); i=2; echo ${(P)x}", "r"),
            ("x='a[1][2]'; a=(qz r); echo ${(P)x}", "qz"),
            ("x='a[-1]'; a=(q r); echo ${(P)x}", "r"),
            ("x='1'; set -- p q; echo ${(P)x}", "p"),
            (
                r#"x='a[@]'; a=(q r); print -rl -- "${(@P)x}" "${(P)x}" ${(P)x}"#,
                r"q
r
q
r
q
r",
            ),
            (
                r#"x='a'; a=(q r); print -rl -- "${(@P)x}" "${(P)x}" ${(P)x}"#,
                r"q
r
q r
q
r",
            ),
            ("x='a b'; a=1; echo ${(P)x}", "1"),
            ("x='a[1]z'; a=1; echo ${(P)x}", "1"),
            ("x='@'; set -- p q; echo ${(P)x}", "p q"),
            ("x='#'; set -- p q; echo ${(P)x}", "2"),
            ("x='?'; echo ${(P)x}", "0"),
            ("x='a#b'; a=bc; echo ${(P)x}", "bc"),
            ("x='a:u'; a=bc; echo ${(P)x}", "bc"),
            ("x='10'; set -- 1 2 3 4 5 6 7 8 9 ten; echo ${(P)x}", "ten"),
            (
                "x='a'; a=(q rs); echo ${(P)x[1]} ${${(P)x}[2]} ${#${(P)x}}",
                "q rs rs 2",
            ),
            ("x='h[a b]'; typeset -A h=('a b' v); echo ${(P)x}", "v"),
            (
                "x='h[$k]'; k=z; typeset -A h=(z v '$k' w); echo ${(P)x}",
                "v",
            ),
            ("x='h[(i)z*]'; typeset -A h=(zz v); echo ${(P)x}", "zz"),
            (r#"x=''; echo "[${(P)x}]""#, "[]"),
            (
                r#"x='nope'; echo "[${(P)x}]" "[${(P)x:-d}]" "${(P)x+set}""#,
                "[] [d] ",
            ),
            (r#"x='nope[1]'; echo "[${(P)x}]" "[${(P)x:-d}]""#, "[] [d]"),
            (
                "x='a[2]'; a=(q r); echo ${(Pt)x} ${(PU)x} ${(P)x:-d}",
                "array R r",
            ),
            (
                r#"x='a[9]'; a=(q r); echo "[${(P)x}]" "${(P)x:-d}""#,
                "[] d",
            ),
            (r#"x='a]'; a=(q r); echo "[${(P)x}]""#, "[q r]"),
            ("x='s[2]'; s=hello; echo ${(P)x}", "e"),
            ("x='s[2,3]'; s=hello; echo ${(P)x}", "el"),
            ("x='s[(i)l]'; s=hello; echo ${(P)x}", "3"),
            ("x='a[b[1]]'; a=(q r); b=(2); echo ${(P)x}", "r"),
            ("x='a[i+1]'; a=(q r); i=1; echo ${(P)x}", "r"),
            ("x='a[$(echo 2)]'; a=(q r); echo ${(P)x}", "r"),
            ("x='a[${i}]'; a=(q r); i=2; echo ${(P)x}", "r"),
            ("x='commands[ls]'; echo ${${(P)x}:t}", "ls"),
            ("x=a; a=(1 2); : ${(P)x::=new}; echo $a $x", "new a"),
            (
                "x='a[1]'; a=(1 2); : ${(P)x::=new}; echo $a $x",
                "new 2 a[1]",
            ),
            ("x=y; y=z; z=w; echo ${(P)${(P)x}}", "w"),
            (
                r#"x='a[*]'; a=(q r); IFS=-; echo "${(P)x}" "${(@P)x}""#,
                "q-r q r",
            ),
            ("x='-'; echo ${(P)x} | wc -l | tr -d ' '", "1"),
            (r#"x='*'; set -- p q; echo "${(P)x}""#, "p q"),
            (
                "a=(q r); [[ -v a ]]; echo $?; [[ -v a[1] ]]; echo $?; [[ -v a[3] ]]; echo $?; [[ -v 'a[(r)r]' ]]; echo $?; [[ -v 'a[(r)zz]' ]]; echo $?",
                r"0
0
1
0
1",
            ),
            (
                "a=(q r); i=2; [[ -v 'a[$i]' ]]; echo $?; [[ -v 'a[i]' ]]; echo $?; [[ -v 'a[i+1]' ]]; echo $?; [[ -v 'a[0]' ]]; echo $?",
                r"0
0
1
1",
            ),
            (
                "a=(q r); [[ -v 'a[1,2]' ]]; echo $?; [[ -v 'a[@]' ]]; echo $?; [[ -v 'a[5,6]' ]]; echo $?; [[ -v 'a[1][1]' ]]; echo $?; [[ -v 'a[1]x' ]]; echo $?",
                r"0
1
1
1
1",
            ),
            (
                "set -- p; [[ -v 1 ]]; echo $?; [[ -v 2 ]]; echo $?; [[ -v @ ]]; echo $?; [[ -v '#' ]]; echo $?; [[ -v '?' ]]; echo $?; [[ -v '' ]]; echo $?",
                r"0
1
1
0
0
1",
            ),
            (
                "s=abc; [[ -v s[2] ]]; echo $?; [[ -v s[9] ]]; echo $?; [[ -v s[2,3] ]]; echo $?; [[ -v 's[(i)b]' ]]; echo $?",
                r"1
1
1
1",
            ),
            (
                "typeset -A h=(k v 'a b' c); [[ -v 'h[k]' ]]; echo $?; [[ -v 'h[a b]' ]]; echo $?; [[ -v 'h[zz]' ]]; echo $?; [[ -v 'h[(i)k*]' ]]; echo $?; [[ -v 'h[(i)z*]' ]]; echo $?; [[ -v 'h[(r)v]' ]]; echo $?; [[ -v 'h[(R)z]' ]]; echo $?; [[ -v 'h[(e)k]' ]]; echo $?",
                r"0
0
1
0
1
0
1
0",
            ),
            (
                "typeset -A h=(k v); k=zz; [[ -v 'h[$k]' ]]; echo $?; h[zz]=1; [[ -v 'h[$k]' ]]; echo $?",
                r"1
0",
            ),
            (
                "typeset u; [[ -v u ]]; echo $?; typeset -a ua; [[ -v ua ]]; echo $?; [[ -v ua[1] ]]; echo $?; unset nv; [[ -v nv ]]; echo $?; [[ -v nv[1] ]]; echo $?",
                r"0
0
1
1
1",
            ),
            (
                "[[ -v 'commands[ls]' ]]; echo $?; [[ -v 'commands[nopex]' ]]; echo $?; [[ -v PWD ]]; echo $?; [[ -v path ]]; echo $?; [[ -v 'options[xtrace]' ]]; echo $?",
                r"0
1
0
0
0",
            ),
            (
                "a=1; [ -v a ]; echo $?; [ -v nope ]; echo $?; test -v 'a[1]'; echo $?; [ -v a -a 1 = 1 ]; echo $?",
                r"0
1
1
0",
            ),
            (
                "printf '%*s|' 5 x; printf '%-5s|' x; printf '%.3f' 1.5",
                "    x|x    |1.500",
            ),
            (
                "a=(q r); i=2; echo ${+a[1]} ${+a[3]} ${+a[0]} ${+a[(r)r]} ${+a[(r)zz]} ${+a[1,2]} ${+a[@]} ${+a[5,6]} ${+a[$i]} ${+a[i+1]}",
                "1 0 0 1 0 1 1 1 1 0",
            ),
            (
                "s=abc; echo ${+s[2]} ${+s[9]} ${+s[2,3]} ${+s[(i)b]} ${+s[@]}",
                "1 1 1 1 1",
            ),
            (
                "typeset -A h=(k v); echo ${+h[k]} ${+h[z]} ${+h[(i)k*]} ${+h[(i)z*]} ${+h[(r)v]} ${+h[(R)z]} ${+h[(e)k]} ${+h[@]}",
                "1 0 1 1 1 1 1 1",
            ),
            ("typeset -a ua; echo ${+ua} ${+ua[1]} ${+nv[1]}", "1 0 0"),
            (
                "x=a; a=1; echo ${(P)+x}; x=nope; echo ${(P)+x}; x='a[1]'; a=(1 2); echo ${(P)+x}; x='a[9]'; echo ${(P)+x}",
                r"1
0
1
0",
            ),
            (
                "x='a[1]'; a=(1 2); : ${(P)x::=new}; echo $a; : ${(P)x:=no}; echo $a; a=(); : ${(P)x:=def}; echo $a; x=q; : ${(P)x:=def}; echo $q",
                r"new 2
new 2
def
def",
            ),
            (
                "x='h[k]'; typeset -A h; : ${(P)x::=v}; typeset -p h",
                "typeset -A h=( [k]=v )",
            ),
            (
                r#"x=a; a=(1 2 3); print -rl -- "${(P)x:1:1}" "${(@P)x:1:2}" ${(P)x:#1} "${(Pj:,:)x}" ${(P)#x}"#,
                r"2
2
3
2
3
1,2,3
3",
            ),
            (
                r#"x=a; a=(b a); print -rl -- ${(oP)x} "${(oP)x}" ${(Pu)x} ${(Pk)x}"#,
                r"a
b
b a
b
a
b
a",
            ),
            (
                r#"x=h; typeset -A h=(k v); print -rl -- ${(Pk)x} ${(Pkv)x} "${(@Pkv)x}" ${(kP)x}"#,
                r"k
k
v
k
v
k",
            ),
            ("x=(a b); echo ${(P)x}", ""),
            ("x=(a b); a=1 b=2; echo ${(P)x[2]} ${(P)${x[1]}}", "2 1"),
            (
                "typeset -A m=(k a); a=ok; echo ${(P)m[k]} ${(P)${m[k]}}",
                "ok ok",
            ),
            (
                "a=ok; echo ${(P):-a} ${(P)${:-a}} ${(P)$(echo a)}",
                "a ok ok",
            ),
            ("x=a; a=b; b=c; echo ${(P)${(P)x}} ${(PP)x}", "c b"),
            ("x=1; f() { echo ${(P)x}; }; f arg", "arg"),
            (": ${a[2]:=v}; typeset -p a", "typeset -a a=( '' v )"),
            ("s=abc; : ${s[9]:=v}; typeset -p s", "typeset s=abcv"),
            ("s=abc; : ${s[2]::=XY}; typeset -p s", "typeset s=aXYc"),
            (
                "a=(1 2 3); : ${a[5]:=v}; typeset -p a",
                "typeset -a a=( 1 2 3 '' v )",
            ),
            (
                r#"a=(1 "" 3); : ${a[2]:=v}; typeset -p a"#,
                "typeset -a a=( 1 v 3 )",
            ),
            (
                "a=(1 2 3); : ${a[2]::=v}; typeset -p a",
                "typeset -a a=( 1 v 3 )",
            ),
            (
                "a=(1 2 3); : ${a[-1]::=v}; typeset -p a",
                "typeset -a a=( 1 2 v )",
            ),
            (
                "typeset -A h; : ${h[k]:=v}; typeset -p h",
                "typeset -A h=( [k]=v )",
            ),
            (
                r"typeset -A h; : ${h[a b]:=v} ${h[1]:=w}; typeset -p h | tr ' ' '\n' | LC_ALL=C sort",
                r")
-A
['a
[1]=w
b']=v
h=(
typeset",
            ),
            (
                "a=(1 2 3); : ${a[1,2]::=v}; typeset -p a",
                "typeset -a a=( v 3 )",
            ),
            (
                "a=(1 2 3); i=2; : ${a[i+1]::=v}; typeset -p a",
                "typeset -a a=( 1 2 v )",
            ),
            (
                "a=(1 2 3); : ${a[(r)2]::=v}; typeset -p a",
                "typeset -a a=( 1 v 3 )",
            ),
            (
                "a=(1 2 3); print ${a[7]:=v}; print ${#a}",
                r"v
7",
            ),
            (
                "a=(1 2 3); : ${a[@]::=v}; typeset -p a",
                "typeset -a a=( v )",
            ),
            (
                "r='q[2]'; : ${(P)r:=v}; typeset -p q",
                "typeset -a q=( '' v )",
            ),
            (
                "a=(x y); [[ -v a[(i)x] ]]; print $?; [[ -v a[(i)q] ]]; print $?; [[ -v a[(I)q] ]]; print $?; [[ -v a[(r)q] ]]; print $?",
                r"0
1
0
1",
            ),
            (
                "a=(x y); print ${+a[(i)q]} ${+a[(I)q]} ${+a[(r)q]}",
                "1 1 0",
            ),
            ("a=(u v); u=1 v=2; print ${(P)a}", "1"),
            ("a=(u); u=hello; print ${${(P)a}[1,3]}", "hel"),
        ],
    );
}

#[test]
fn bash_references() {
    check(
        &["--dialect=bash", "-c"],
        &[
            (r#"r='a[1]'; a=(q r s); echo "${!r}""#, "r"),
            (
                r#"r='a[@]'; a=(q r s); printf '<%s>' "${!r}" ${!r}"#,
                "<q><r><s><q><r><s>",
            ),
            (
                r#"r='a[*]'; a=(q r s); IFS=-; printf '<%s>' "${!r}" ${!r}"#,
                "<q-r-s><q><r><s>",
            ),
            (r#"r='a[i+1]'; i=1; a=(q r s); echo "${!r}""#, "s"),
            (r#"r='a[$i]'; i=1; a=(q r s); echo "${!r}""#, "r"),
            (r#"r='a[-1]'; a=(q r s); echo "${!r}""#, "s"),
            (r#"r='a[b[0]]'; a=(q r s); b=(2); echo "${!r}""#, "s"),
            (r#"r='a[$(echo 2)]'; a=(q r s); echo "${!r}""#, "s"),
            (r#"r=a; a=(q r s); echo "${!r}""#, "q"),
            (r#"r=1; set -- p q; echo "${!r}""#, "p"),
            (
                r#"r=@; set -- p q; printf '<%s>' "${!r}" ${!r}"#,
                "<p><q><p><q>",
            ),
            (
                r#"r='*'; set -- p q; printf '<%s>' "${!r}" ${!r}"#,
                "<p q><p><q>",
            ),
            (r#"r='#'; set -- p q; echo "${!r}""#, "2"),
            (r#"r='?'; echo "${!r}""#, "0"),
            (r#"r=10; set -- 1 2 3 4 5 6 7 8 9 ten; echo "${!r}""#, "ten"),
            (
                r#"declare -A h=([k]=v ['a b']=w ['$k']=x); r='h[k]'; echo "${!r}"; r='h[a b]'; echo "${!r}"; k=k; r='h[$k]'; echo "${!r}""#,
                r"v
w
v",
            ),
            (
                r#"declare -A h=([k]=v); r="h['k']"; echo "${!r}"; r='h["k"]'; echo "${!r}""#,
                r"v
v",
            ),
            (r#"r=nope; echo "[${!r}]" "${!r:-d}" "${!r+s}""#, "[] d "),
            (r#"r='nope[1]'; echo "[${!r}]" "${!r:-d}""#, "[] d"),
            (r#"r='a[9]'; a=(1 2); echo "[${!r}]" "${!r:-d}""#, "[] d"),
            (
                r#"r='a[1]'; a=(hello world); echo "${!r:1:2}" "${!r#w}" "${#r}" "${!r^^}" "${!r/o/0}""#,
                "or orld 4 WORLD w0rld",
            ),
            (
                r#"r='a[@]'; a=(hello world); printf '<%s>' "${!r:1:1}" "${!r#h}" "${!r^^}""#,
                "<world><ello><world><HELLO><WORLD>",
            ),
            (r#"r=s; s=abc; echo "${!r}" "${!r@Q}""#, "abc 'abc'"),
            (
                r#"r='s[0]'; s=abc; echo "${!r}"; r='s[1]'; echo "[${!r}]""#,
                r"abc
[]",
            ),
            ("r=RANDOM; [[ -n ${!r} ]]; echo $?", "0"),
            ("f() { local r='FUNCNAME[0]'; echo ${!r}; }; f", "f"),
            (
                "r=x; x=y; y=z; echo ${!r} ; declare -n n=x; echo ${!n}",
                r"y
x",
            ),
            (
                "a=([3]=x); [[ -v a ]]; echo $?; [[ -v a[0] ]]; echo $?; [[ -v a[3] ]]; echo $?; [[ -v a[@] ]]; echo $?; [[ -v 'a[1+2]' ]]; echo $?",
                r"1
1
0
0
0",
            ),
            (
                "a=(q r); i=1; [[ -v 'a[$i]' ]]; echo $?; [[ -v 'a[i]' ]]; echo $?; [[ -v 'a[0][1]' ]]; echo $?; [[ -v 'a[1]x' ]]; echo $?",
                r"0
0
1
1",
            ),
            (
                "set -- p; [[ -v 1 ]]; echo $?; [[ -v 2 ]]; echo $?; [[ -v @ ]]; echo $?; [[ -v '#' ]]; echo $?; [[ -v '?' ]]; echo $?; [[ -v '' ]]; echo $?",
                r"0
1
1
1
1
1",
            ),
            (
                "s=abc; [[ -v s[0] ]]; echo $?; [[ -v s[1] ]]; echo $?; [[ -v s[@] ]]; echo $?",
                r"0
1
0",
            ),
            (
                "declare -A h=([k]=v ['a b']=c); [[ -v 'h[k]' ]]; echo $?; [[ -v 'h[a b]' ]]; echo $?; [[ -v h[zz] ]]; echo $?; [[ -v h ]]; echo $?; [[ -v h[@] ]]; echo $?; k=k; [[ -v 'h[$k]' ]]; echo $?",
                r"0
0
1
1
1
0",
            ),
            (
                "declare u; [[ -v u ]]; echo $?; declare -a ua; [[ -v ua ]]; echo $?; [[ -v ua[0] ]]; echo $?; [[ -v ua[@] ]]; echo $?; [[ -v nv[1] ]]; echo $?",
                r"1
1
1
1
1",
            ),
            (
                "a=1; [[ -v 'a b' ]]; echo $?; [[ -v 'a[' ]]; echo $?; [[ -v '$a' ]]; echo $?",
                r"1
1
1",
            ),
            (
                "[[ -v RANDOM ]]; echo $?; [[ -v BASH_VERSINFO[0] ]]; echo $?; [[ -v PWD ]]; echo $?; [[ -v FUNCNAME ]]; echo $?",
                r"0
0
0
1",
            ),
            (
                "a=1; [ -v a ]; echo $?; [ -v nope ]; echo $?; test -v 'a[0]'; echo $?; [ -v a -a 1 = 1 ]; echo $?",
                r"0
1
0
0",
            ),
            (
                "[ -o errexit ]; echo $?; set -e; [ -o errexit ] && echo on; [ -o nosuch ] || echo off; [[ -o errexit ]] && echo on",
                r"1
on
off
on",
            ),
            (
                "declare -n n=x; [ -R n ] && echo y; [ -R x ] || echo no; [[ -R n ]] && echo y",
                r"y
no
y",
            ),
            (
                "a=(1 2 3); printf -v 'a[1]' %s X; declare -p a; printf -v 'a[1+1]' %s Y; declare -p a; printf -v 'b[2]' z; declare -p b",
                r#"declare -a a=([0]="1" [1]="X" [2]="3")
declare -a a=([0]="1" [1]="X" [2]="Y")
declare -a b=([2]="z")"#,
            ),
            (
                "a=(1 2 3); unset 'a[1]'; declare -p a; unset 'a[-1]'; declare -p a; i=0; unset 'a[i]'; declare -p a",
                r#"declare -a a=([0]="1" [2]="3")
declare -a a=([0]="1")
declare -a a=()"#,
            ),
            (
                "declare 'a[1]=x' 'a[i+2]=y'; declare -p a",
                r#"declare -a a=([1]="x" [2]="y")"#,
            ),
            (
                "a=1; read -r 'b[2]' <<< hi; declare -p b",
                r#"declare -a b=([2]="hi")"#,
            ),
            (
                r#"r=a; a=(1 2); echo "${!r:-d}" "${!r+set}" "${!r:+set}" "${!r-d}""#,
                "1 set set 1",
            ),
            (r#"r=q; echo "${!r:=val}" $q"#, "val val"),
            (
                r#"r='a[@]'; a=(x y); printf '<%s>' "${!r/x/z}" "${!r:0:1}" "${!r@Q}" "${!r:-d}" "${!r+s}""#,
                "<z><y><x><'x'><'y'><x><y><s>",
            ),
            (
                r#"r='a[*]'; a=(x y); printf '<%s>' "${!r/x/z}" "${!r:0:1}" "${!r@Q}" "${!r:-d}""#,
                "<z y><x><'x' 'y'><x y>",
            ),
            (
                r#"r=a; a=(xx yy); echo "${!r:1}" "${!r#x}" "${!r@a}""#,
                "x x a",
            ),
            (
                r#"r=s; declare -i s=5; echo "${!r@a}" "${!r@A}""#,
                "i declare -i s='5'",
            ),
            (
                r#"declare -n n=x; x=abc; echo "${!n:1}" "${!n#x}" "${!n}""#,
                "  x",
            ),
            (
                r#"declare -n n='a[1]'; a=(p q); echo "${!n}" "$n""#,
                "a[1] q",
            ),
            (
                r#"arr=(x y); x=1 y=2; echo "${!arr[1]}" "${!arr[0]}""#,
                "2 1",
            ),
            (r#"declare -A m=([k]=x); x=1; echo "${!m[k]}""#, "1"),
            (
                r#"set -- a b; echo "${!#}" "${!1}"; a=A; echo "${!1}"; n=2; echo "${!n}""#,
                r"b 
A
b",
            ),
            (
                r#"r=@; set -- p q; printf '<%s>' "${!r:1}" "${!r#p}""#,
                "<p><q><><q>",
            ),
            (r#"r=-; echo "${!r}" | wc -l | tr -d ' '"#, "1"),
            (": ${a[2]:=v}; declare -p a", r#"declare -a a=([2]="v")"#),
            (
                "s=abc; : ${s[9]:=v}; declare -p s",
                r#"declare -a s=([0]="abc" [9]="v")"#,
            ),
            (
                "s=; : ${s[0]:=v}; declare -p s",
                r#"declare -a s=([0]="v")"#,
            ),
            (
                "declare -A h; : ${h[k]:=v}; declare -p h",
                r#"declare -A h=([k]="v" )"#,
            ),
            (
                "a=(1 2 3); : ${a[5]:=v}; declare -p a",
                r#"declare -a a=([0]="1" [1]="2" [2]="3" [5]="v")"#,
            ),
            (
                "a=(1 2 3); i=2; : ${a[i+2]:=v}; declare -p a",
                r#"declare -a a=([0]="1" [1]="2" [2]="3" [4]="v")"#,
            ),
            (
                "declare -a a; : ${a[1]=v}; declare -p a; echo ${a[1]}",
                r#"declare -a a=([1]="v")
v"#,
            ),
            (
                "a=(1 2); : ${a[@]:=v}; declare -p a",
                r#"declare -a a=([0]="1" [1]="2")"#,
            ),
        ],
    );
}

#[test]
fn references_that_fail() {
    for (args, script, message) in [
        (
            &["-fc"][..],
            "a=(u v); u=1; print ${${(P)a}}",
            "parameter name reference used with array",
        ),
        (
            &["--dialect=bash", "-c"][..],
            "r='a b'; echo ${!r}",
            "a b: invalid variable name",
        ),
        (
            &["--dialect=bash", "-c"][..],
            "echo ${!r}",
            "r: invalid indirect expansion",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_osh"))
            .args(args)
            .arg(script)
            .output()
            .expect("run osh");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(message), "{script}: {text}");
        assert!(!output.status.success(), "{script}");
    }
}
