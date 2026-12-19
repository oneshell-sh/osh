#![forbid(unsafe_code)]

//! Subscripts in errors and in writes by commands, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn bash_reports_bad_subscripts() {
    check(
        "--dialect=bash",
        &[
            (
                r#"a=(1 2); echo "[${a[-5]}]"; echo $?"#,
                r#"[]
0
a: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); a[-5]=3; echo $?; declare -p a"#,
                r#"a[-5]: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 2); echo $((a[-5])); echo $?"#,
                r#"0
0
a: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); ((a[-5]=1)); echo $?"#,
                r#"0
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); echo ${#a[-5]}; echo $?"#,
                r#"[-5]: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 2); unset 'a[-5]'; echo $?"#,
                r#"1
unset: [-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); echo ${a[-5]:-u}; echo $?"#,
                r#"u
0
a: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); [[ -v a[-5] ]]; echo $?"#,
                r#"1
a: bad array subscript
exit 0"#,
            ),
            (
                r#"echo "[${zz[-1]}]"; echo $?"#,
                r#"[]
0
zz: bad array subscript
exit 0"#,
            ),
            (
                r#"zz[-1]=2; echo $?"#,
                r#"zz[-1]: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 [-5]=2 3); echo $?; declare -p a"#,
                r#"[-5]=2: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 2); a+=([-7]=2); echo $?; declare -p a"#,
                r#"[-7]=2: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 2); echo ${a[-5]/x/y} ${a[-5]#x} ${a[-5]+s}; echo $?"#,
                r#"
0
a: bad array subscript
a: bad array subscript
a: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); x=${a[-5]}; echo $?"#,
                r#"0
a: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); read 'a[-5]' <<< x; echo $?"#,
                r#"1
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); printf -v 'a[-5]' x; echo $?"#,
                r#"1
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); declare 'a[-5]=3'; echo $?"#,
                r#"1
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); echo ${a[]}; echo $?"#,
                r#"${a[]}: bad substitution
exit 1"#,
            ),
            (
                r#"a=(1 2); a[]=3; echo $?"#,
                r#"a[]: bad array subscript
exit 1"#,
            ),
            (
                r#"declare -A m; m[]=3; echo $?; echo ${m[]}; echo $?"#,
                r#"m[]: bad array subscript
exit 1"#,
            ),
            (
                r#"declare -A m; k=; m[$k]=3; echo $?; echo "${m[$k]}"; echo $?"#,
                r#"m[$k]: bad array subscript
exit 1"#,
            ),
            (
                r#"x=abc; echo "${x[-1]}" "${x[0]}" "${x[1]}"; echo $?"#,
                r#" abc 
0
x: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1 2); echo ${a[4]?msg}"#,
                r#"a[4]: msg
exit 127"#,
            ),
            (
                r#"a=(1 2); i=7; echo ${a[i]:?msg}"#,
                r#"a[i]: msg
exit 127"#,
            ),
            (
                r#"a=(1 2); i=7; echo ${a[$i]:?}"#,
                r#"a[$i]: parameter null or not set
exit 127"#,
            ),
            (
                r#"set -u; a=(1 2); i=7; echo ${a[i]}"#,
                r#"a[i]: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; a=(1 2); i=7; echo ${a[$i]}"#,
                r#"a[$i]: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; a=(1 2); i=7; echo "${a["$i"]}""#,
                r#"a["$i"]: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; declare -A m; k=q; echo ${m[$k]}"#,
                r#"m[$k]: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; declare -A m; echo ${m[a b]:?gone}"#,
                r#"m[a b]: gone
exit 127"#,
            ),
            (
                r#"set -u; a=(1); echo ${#a[3]}"#,
                r#"0
exit 0"#,
            ),
            (
                r#"set -u; a=(1); echo ${a[3]#x}"#,
                r#"a[3]: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; a=(); echo ${a[@]} ok; echo $a"#,
                r#"ok
a: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; echo $((zz+1)); echo no"#,
                r#"zz: unbound variable
exit 127"#,
            ),
            (
                r#"set -u; a=(1); echo $((a[3]+1)); echo no"#,
                r#"1
no
exit 0"#,
            ),
            (
                r#"set -u; echo ${!nope}"#,
                r#"nope: invalid indirect expansion
exit 1"#,
            ),
            (
                r#"set -u; n='a[3]'; a=(1); echo ${!n}"#,
                r#"!n: unbound variable
exit 127"#,
            ),
        ],
    );
}

#[test]
fn bash_elements_as_operands() {
    check(
        "--dialect=bash",
        &[
            (
                r#"a=(1+1); declare -i a; a[0]+=1; declare -p a"#,
                r#"declare -ai a=([0]="3")
exit 0"#,
            ),
            (
                r#"a=(1+1); declare -i a; a+=1; declare -p a"#,
                r#"declare -ai a=([0]="3")
exit 0"#,
            ),
            (
                r#"declare -A m=([k]=1+1); declare -i m; m[k]+=1; declare -p m"#,
                r#"declare -Ai m=([k]="3" )
exit 0"#,
            ),
            (
                r#"x=1+1; declare -i x; x+=1; echo $x"#,
                r#"3
exit 0"#,
            ),
            (
                r#"a=(1);i=1;((a[i-9]=1)); echo $?"#,
                r#"0
a[i-9]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1);i=1;echo $((a[i-9]+=1)) $((a[ i - 9 ]++)); echo $?"#,
                r#"1 0
0
a: bad array subscript
a[i-9]: bad array subscript
a: bad array subscript
a[ i - 9 ]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1); let "a[-9]=3" b=2; echo $b"#,
                r#"2
a[-9]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1); for((a[-7]=1;0;)); do :; done; echo x"#,
                r#"x
a[-7]: bad array subscript
exit 0"#,
            ),
            (
                r#"echo ${a[-5]:=x}; echo $?"#,
                r#"a: bad array subscript
a[-5]: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1); a[-5]+=2; echo $?"#,
                r#"a[-5]: bad array subscript
exit 1"#,
            ),
            (
                r#"f() { a=(1); a[-5]=3; echo in; }; f; echo out"#,
                r#"a[-5]: bad array subscript
exit 1"#,
            ),
            (
                r#"x=1; x[-1]=2; declare -p x"#,
                r#"declare -a x=([0]="2")
exit 0"#,
            ),
            (
                r#"x=1; x[-2]=2; echo $?"#,
                r#"x[-2]: bad array subscript
exit 1"#,
            ),
            (
                r#"a=(1 2); unset "a[-1]"; declare -p a; unset "a[9]"; echo $?"#,
                r#"declare -a a=([0]="1")
0
exit 0"#,
            ),
            (
                r#"x=1; unset "x[0]"; echo $? $x; x=1; unset "x[1]"; echo $?"#,
                r#"0
1
unset: x: not an array variable
exit 0"#,
            ),
            (
                r#"x=57; echo $((x[0])) $((x[1])) $((x[-1]))"#,
                r#"57 0 0
x: bad array subscript
exit 0"#,
            ),
            (
                r#"x=ab; declare x[1]=q; declare -p x"#,
                r#"declare -a x=([0]="ab" [1]="q")
exit 0"#,
            ),
            (
                r#"a=(1 [1 + 1]=3 [$(echo 3)]=4); declare -p a"#,
                r#"declare -a a=([0]="1" [2]="3" [3]="4")
exit 0"#,
            ),
            (
                r#"declare -A m=([a b]+=1 [$(echo 1 2)]=3 ["]"]=4); echo "${m[a b]} ${m[1 2]} ${m["]"]}""#,
                r#"1 3 4
exit 0"#,
            ),
            (
                r#"a=(x[1 + 1]=3); declare -p a"#,
                r#"declare -a a=([0]="x[1" [1]="+" [2]="1]=3")
exit 0"#,
            ),
            (
                r#"a=(1 2 3); echo ${a[-1]} ${a[ 1 ]} ${a["1"]} $((a[-1]))"#,
                r#"3 2 2 3
exit 0"#,
            ),
            (
                r#"readonly x=1; a=(1); a[-4]=2; echo no"#,
                r#"a[-4]: bad array subscript
exit 1"#,
            ),
            (
                r#"s=abc; echo "${s[0]}" "${s[@]}" "${#s[0]}" "${s[0]:1}""#,
                r#"abc abc 3 bc
exit 0"#,
            ),
            (
                r#"declare a; echo "${a[0]-unset}"; declare -A m; echo "${m[x]-unset}""#,
                r#"unset
unset
exit 0"#,
            ),
        ],
    );
}

#[test]
fn bash_declarations_append() {
    check(
        "--dialect=bash",
        &[
            (
                r#"n=1; declare n+=3; declare -p n"#,
                r#"declare -- n="13"
exit 0"#,
            ),
            (
                r#"n=1; declare -i n+=3; declare -p n"#,
                r#"declare -i n="4"
exit 0"#,
            ),
            (
                r#"n=2+2; declare -i n+=3; declare -p n"#,
                r#"declare -i n="7"
exit 0"#,
            ),
            (
                r#"declare -i n=1; declare n+=3*2; declare -p n"#,
                r#"declare -i n="7"
exit 0"#,
            ),
            (
                r#"x=a; f() { local x+=b; declare -p x; }; f; echo $x"#,
                r#"declare -- x="b"
a
exit 0"#,
            ),
            (
                r#"x=a; f() { local x=z; local x+=b; declare -p x; }; f; echo $x"#,
                r#"declare -- x="zb"
a
exit 0"#,
            ),
            (
                r#"x=a; export x+=b; declare -p x"#,
                r#"declare -x x="ab"
exit 0"#,
            ),
            (
                r#"x=a; readonly x+=b; declare -p x"#,
                r#"declare -r x="ab"
exit 0"#,
            ),
            (
                r#"a=(1 2); declare a+=b; declare -p a"#,
                r#"declare -a a=([0]="1b" [1]="2")
exit 0"#,
            ),
            (
                r#"a=(1 2); declare a[1]+=b; declare -p a"#,
                r#"declare -a a=([0]="1" [1]="2b")
exit 0"#,
            ),
            (
                r#"a=(1 2); declare -i a[1]+=5; declare -p a"#,
                r#"declare -ai a=([0]="1" [1]="7")
exit 0"#,
            ),
            (
                r#"declare -A m=([k]=v); declare m[k]+=b; declare -p m"#,
                r#"declare -A m=([k]="vb" )
exit 0"#,
            ),
            (
                r#"declare -u x=ab; declare x+=cd; declare -p x"#,
                r#"declare -u x="ABCD"
exit 0"#,
            ),
            (
                r#"declare y+=b; declare -p y"#,
                r#"declare -- y="b"
exit 0"#,
            ),
            (
                r#"declare 'a[2]+=b'; declare -p a"#,
                r#"declare -a a=([2]="b")
exit 0"#,
            ),
            (
                r#"declare 'a[-5]=1'; echo $?"#,
                r#"1
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"a=(1); declare 'a[-5]=1' b=2; echo $? $b; declare -p a"#,
                r#"1 2
declare -a a=([0]="1")
a[-5]: bad array subscript
exit 0"#,
            ),
            (
                r#"(trap 'echo e' EXIT; set -x; :)"#,
                r#"e
+ :
++ echo e
exit 0"#,
            ),
            (
                r#"set -x; f() { local x+=b; }; f"#,
                r#"+ f
+ local x+=b
exit 0"#,
            ),
            (
                r#"export PATH+=:/x; echo "$PATH""#,
                r#"/usr/bin:/bin:/x
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_names_the_element() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"a=(1); echo ${a[4]?msg}"#,
                r#"a[4]: msg
exit 1"#,
            ),
            (
                r#"set -u; a=(1); echo ${a[4]}"#,
                r#"a[4]: parameter not set
exit 1"#,
            ),
            (
                r#"typeset -A m; i=3; echo ${m[$i]?gone}"#,
                r#"m[$i]: gone
exit 1"#,
            ),
            (
                r#"x=1;n=q; echo ${(P)n?gone}"#,
                r#"q: gone
exit 1"#,
            ),
            (
                r#"set -u; a=(1); i=4; echo $a[i]"#,
                r#"a[i]: parameter not set
exit 1"#,
            ),
            (
                r#"set -u; a=(1); i=4; echo $a[$i]"#,
                r#"a[$i]: parameter not set
exit 1"#,
            ),
            (
                r#"set -u; a=(1); i=4; echo "${a[$i+1]}""#,
                r#"a[$i+1]: parameter not set
exit 1"#,
            ),
            (
                r#"typeset -A m; echo ${m["x y"]?gone}"#,
                r#"m["x y"]: gone
exit 1"#,
            ),
            (
                r#"a=(1); echo ${a[(r)x*]?msg}"#,
                r#"a[(r)x*]: msg
exit 1"#,
            ),
            (
                r#"set -u; a=(1); i=4; echo ${a[i]#x}"#,
                r#"a[i]: parameter not set
exit 1"#,
            ),
            (
                r#"a=(1); print ${a[3]:?}"#,
                r#"a[3]: parameter not set
exit 1"#,
            ),
            (
                r#"set -u; echo ${zz[3]}"#,
                r#"zz[3]: parameter not set
exit 1"#,
            ),
            (
                r#"a=(1);n="a[7]"; print ${(P)n:?x}"#,
                r#"a[7]: x
exit 1"#,
            ),
            (
                r#"x=; echo ${x:?}"#,
                r#"x: parameter not set
exit 1"#,
            ),
            (
                r#"echo ${x?}"#,
                r#"x: parameter not set
exit 1"#,
            ),
            (
                r#"echo ${1?}"#,
                r#"1: parameter not set
exit 1"#,
            ),
            (
                r#"echo ${1:?no}"#,
                r#"1: no
exit 1"#,
            ),
            (
                r#"set -u; echo $((a[3]))"#,
                r#"a[3]: parameter not set
exit 1"#,
            ),
            (r#"TIMEFMT='%*E' ; time :"#, r#"exit 0"#),
            (
                r#"select x in a b c; do :; done"#,
                r#"1) a  2) b  3) c  
?# 
exit 0"#,
            ),
        ],
    );
}
