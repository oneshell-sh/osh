#![forbid(unsafe_code)]

//! Words, clauses and conditions of Bash, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn words_and_case() {
    check(
        "--dialect=bash",
        &[
            (
                r#"echo [a-]zz [^!]zz [a\]b]zz []a]zz [!]a]zz [a-c]zz [[:alpha:]]zz [a"b-c"]zz [\!a]zz [\^a]zz [a\-z]zz [-a]zz [a!^]zz"#,
                r#"[a-]zz [^!]zz [a]b]zz []a]zz [!]a]zz [a-c]zz [[:alpha:]]zz [ab-c]zz [!a]zz [^a]zz [a-z]zz [-a]zz [a!^]zz
exit 0"#,
            ),
            (
                r#"a=([!x]zz [a-]zz [a"-"c]zz [\a]zz); printf '<%s>' "${a[@]}""#,
                r#"<[!x]zz><[a-]zz><[a-c]zz><[a]zz>exit 0"#,
            ),
            (
                r#"echo [[.a.]]zz [[=a=]]zz [[:foo:]]zz [z-a]zz"#,
                r#"[[.a.]]zz [[=a=]]zz [[:foo:]]zz [z-a]zz
exit 0"#,
            ),
            (
                r#"echo [a[b]zz [[]zz [!]zz [^]zz []zz"#,
                r#"[a[b]zz [[]zz [!]zz [^]zz []zz
exit 0"#,
            ),
            (
                r#"for i in [!x]zz* [^x]zz; do echo "$i"; done"#,
                r#"[!x]zz*
[^x]zz
exit 0"#,
            ),
            (
                r#"case '!' in [!x]) echo 1;; esac; case ^ in [x^]) echo 2;; esac; case - in [a-]) echo 3;; esac; case b in [a"-"c]) echo 4;; *) echo 5;; esac; case x in [!x]) echo 6;; [^y]) echo 7;; esac"#,
                r#"1
2
3
5
7
exit 0"#,
            ),
            (
                r#"x=abc-^!; echo ${x//[!a-b]/_} ${x//[b-]/_} ${x//[\^!]/_} ${x//[^a]/_}"#,
                r#"ab____ a_c_^! abc-__ a_____
exit 0"#,
            ),
            (
                r#"shopt -s extglob; echo @([!x]|b)zz !([!x])zz"#,
                r#"syntax error near unexpected token `('
`shopt -s extglob; echo @([!x]|b)zz !([!x])zz'
exit 2"#,
            ),
            (
                r#"echo [$HOME]zz [a$(echo b)]zz ['a b']zz [a\ b]zz"#,
                r#"[]zz [ab]zz [a b]zz [a b]zz
exit 0"#,
            ),
            (
                r#"set -x; echo [!x]zz [a-]zz; a=([!x]zz)"#,
                r#"[!x]zz [a-]zz
+ echo '[!x]zz' '[a-]zz'
+ a=([!x]zz)
exit 0"#,
            ),
            (
                r#"echo ${x:-{} Z"#,
                r#"{ Z
exit 0"#,
            ),
            (
                r#"echo "${x:-{}" Z"#,
                r#"{ Z
exit 0"#,
            ),
            (
                r#"echo ${x:-{a}b} Z"#,
                r#"{ab} Z
exit 0"#,
            ),
            (
                r#"echo ${x:-{a,b}} Z"#,
                r#"{a,b} Z
exit 0"#,
            ),
            (
                r#"echo $[1+2] "$[3*2]" $[ (1+2)*3 ]"#,
                r#"3 6 9
exit 0"#,
            ),
            (
                r#"a=abcdef; echo ${a:1?2:3} ${a:1?2:3:1}"#,
                r#"cdef c
exit 0"#,
            ),
            (
                r#"echo $'a\0b' $'\x' $'\xzz' $'\u' $'\c?' | od -c | head -3"#,
                r#"0000000   a       \   x       \   x   z   z       \   u     177  \n
0000017
exit 0"#,
            ),
            (
                r#"x='a{,}b'; echo ${x//[{,\}]/_}"#,
                r#"a___b
exit 0"#,
            ),
            (
                r#"x=a,b; echo ${x//[{a,b}]/_}"#,
                r#"a,b]/_}
exit 0"#,
            ),
            (
                r#"case a in {a,b}) echo y;; *) echo n;; esac; case a in [{a,b}]) echo y;; *) echo n;; esac"#,
                r#"n
y
exit 0"#,
            ),
            (
                r#"echo [{a,b}]zz"#,
                r#"[a]zz [b]zz
exit 0"#,
            ),
            (
                r#"x=ab; echo ${x//{a,b}/_} ${x#{a,b}}"#,
                r#"ab/_} ab}
exit 0"#,
            ),
            (
                r#"echo $"hi" "$" $ "a$""#,
                r#"hi $ $ a$
exit 0"#,
            ),
            (
                r#"echo `echo \$x \\\\ "\""` "`echo \"q\"`""#,
                r#"\ " q
exit 0"#,
            ),
            (
                r#"echo $(case a in (a) echo 1;; b) echo 2; esac) $(echo ')' # )"#,
                r#"unexpected EOF while looking for matching `)'
exit 2"#,
            ),
            (
                r#")"#,
                r#"syntax error near unexpected token `)'
`)'
exit 2"#,
            ),
            (
                r#"echo $(for case in 1 2; do echo $case; done)"#,
                r#"1 2
exit 0"#,
            ),
            (
                r#"echo $(echo case in x) y"#,
                r#"case in x y
exit 0"#,
            ),
            (
                r#"echo $(echo $((1+2)) `echo ")"` ${x:-)}) z"#,
                r#"3 ) ) z
exit 0"#,
            ),
            (
                r#"echo $((`echo 1`+$(echo 2)+${x:-3}))"#,
                r#"6
exit 0"#,
            ),
            (
                r#"x=a/b/c; echo ${x//\//_} ${x/"/"/_} ${x//$'/'/-} "${x//'/'/-}""#,
                r#"a_b_c a_b/c a-b-c a-b-c
exit 0"#,
            ),
            (
                r#"cat <<< "a $'b' $x""#,
                r#"a $'b' 
exit 0"#,
            ),
            (
                r#"echo a[1]zz [a b [a] ] [[ ]]"#,
                r#"a[1]zz [a b [a] ] [[ ]]
exit 0"#,
            ),
        ],
    );
}

#[test]
fn words_without_blanks() {
    check(
        "--dialect=bash",
        &[
            (
                r#"[[ a<b ]] && echo y"#,
                r#"y
exit 0"#,
            ),
            (
                r#"[[ b>a && a<b ]] && echo y"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case a in (a) echo one;; (b) echo two;; esac"#,
                r#"one
exit 0"#,
            ),
            (
                r#"for x in a b; { echo $x; }"#,
                r#"a
b
exit 0"#,
            ),
            (
                r#"for ((i=0;i<2;i++)) { echo $i; }"#,
                r#"0
1
exit 0"#,
            ),
            (
                r#"for ((i=0;i<2;i++)); do echo $i; done"#,
                r#"0
1
exit 0"#,
            ),
            (r#"for x do echo $x; done"#, r#"exit 0"#),
            (r#"for x; do echo $x; done"#, r#"exit 0"#),
            (r#"echo 99999999999>/dev/null"#, r#"exit 0"#),
            (
                r#"declare -A a; a["]"]=x; echo "${a[@]}""#,
                r#"x
exit 0"#,
            ),
            (
                r#"declare -a a=([1]=x [3]+=y z); declare -p a"#,
                r#"declare -a a=([1]="x" [3]="y" [4]="z")
exit 0"#,
            ),
            (
                r#"echo `echo a\\`"#,
                r#"a\
exit 0"#,
            ),
            (
                r#"f (( 1 )); echo x"#,
                r#"syntax error near unexpected token `('
`f (( 1 )); echo x'
exit 2"#,
            ),
            (
                r#"function f (( 1 )); f; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"f() [[ a ]]; f; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"f (bar); echo x"#,
                r#"syntax error near unexpected token `bar'
`f (bar); echo x'
exit 2"#,
            ),
            (
                r#"time -p; ! ; echo $?"#,
                r#"1
real 0.00
user 0.00
sys 0.00
exit 0"#,
            ),
            (
                r#"echo $(echo \# a b)"#,
                r#"# a b
exit 0"#,
            ),
            (
                r#"echo $(echo \;# not)"#,
                r#";# not
exit 0"#,
            ),
            (r#"alias x=echo; shopt -s expand_aliases"#, r#"exit 0"#),
            (
                r#"a=1 b+=2; echo $a$b"#,
                r#"12
exit 0"#,
            ),
            (
                r#"export x=1 y+=2; echo $x$y"#,
                r#"12
exit 0"#,
            ),
            (
                r#"{ echo a; } >&2 2>&1"#,
                r#"a
exit 0"#,
            ),
            (
                r#"{v}>/dev/null; echo ok"#,
                r#"ok
exit 0"#,
            ),
            (
                r#"exec {v}>/dev/null; echo $((v>9))"#,
                r#"1
exit 0"#,
            ),
            (
                r#"echo a 1>&2-"#,
                r#"a
exit 0"#,
            ),
            (
                r#"cat <<<"a b""#,
                r#"a b
exit 0"#,
            ),
            (
                r#"echo a &>/dev/null; echo b"#,
                r#"b
exit 0"#,
            ),
            (
                r#"if true; then :; elif false; then :; else :; fi; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"while false; do :; done; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ -f /etc/passwd && ! -d /etc/passwd || x == y ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ abc =~ ^(a|b)c?(b) ]]; echo $? ${BASH_REMATCH[@]}"#,
                r#"0 ab a b
exit 0"#,
            ),
            (
                r#"[[ ( a == a ) ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"select x in; do :; done; echo $?"#,
                r#"0
exit 0"#,
            ),
        ],
    );
}

#[test]
fn conditions_and_names() {
    check(
        "--dialect=bash",
        &[
            (
                r#"case ";" in [;]) echo y;; esac"#,
                r#"syntax error near unexpected token `;'
`case ";" in [;]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ")" in [)]) echo y;; esac"#,
                r#"syntax error near unexpected token `)'
`case ")" in [)]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ")" in [)]|b) echo y;; esac"#,
                r#"syntax error near unexpected token `)'
`case ")" in [)]|b) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ")" in ([)]) echo y;; esac"#,
                r#"syntax error near unexpected token `)'
`case ")" in ([)]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "<" in [<]) echo y;; esac"#,
                r#"syntax error near unexpected token `<'
`case "<" in [<]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "<" in [a<b]) echo y;; esac"#,
                r#"syntax error near unexpected token `<'
`case "<" in [a<b]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "&" in [a&b]) echo y;; esac"#,
                r#"syntax error near unexpected token `&'
`case "&" in [a&b]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "a b" in [a b]) echo y;; esac"#,
                r#"syntax error near unexpected token `b]'
`case "a b" in [a b]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "(" in [(]) echo y;; esac"#,
                r#"syntax error near unexpected token `('
`case "(" in [(]) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case "(" in [a(b]) echo y;; esac"#,
                r#"syntax error near unexpected token `('
`case "(" in [a(b]) echo y;; esac'
exit 2"#,
            ),
            (r#"case x in ([a|x]) echo y;; esac"#, r#"exit 0"#),
            (
                r#"case x in ([ax]|b) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case x in (a[|]b|x) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"[[ a == [[:alpha:]] ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ a =~ [|a] ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ a =~ a|b ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ a =~ (a|b) ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"[[ a =~ (a |b) ]]; echo $?"#,
                r#"1
exit 0"#,
            ),
            (
                r#"echo [a;b]"#,
                r#"[a
b]: command not found
exit 127"#,
            ),
            (
                r#"echo [a&b]"#,
                r#"[a
b]: command not found
exit 127"#,
            ),
            (
                r#"echo [a<b]"#,
                r#"b]: No such file or directory
exit 1"#,
            ),
            (
                r#"echo [a(b]"#,
                r#"syntax error near unexpected token `('
`echo [a(b]'
exit 2"#,
            ),
            (
                r#"echo [a)b]"#,
                r#"syntax error near unexpected token `)'
`echo [a)b]'
exit 2"#,
            ),
            (
                r#"echo [a|b]"#,
                r#"b]: command not found
exit 127"#,
            ),
            (
                r#"echo [(]"#,
                r#"syntax error near unexpected token `('
`echo [(]'
exit 2"#,
            ),
            (
                r#"case a in (a |b) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case a in ( a | b ) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case a in a | b ) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case "a b" in (a b) echo y;; esac"#,
                r#"syntax error near unexpected token `b'
`case "a b" in (a b) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ab in (a|b)b) echo y;; esac"#,
                r#"syntax error near unexpected token `)'
`case ab in (a|b)b) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ab in ((a|b)b) echo y;; esac"#,
                r#"syntax error near unexpected token `('
`case ab in ((a|b)b) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case ab in (a|b)b|c) echo y;; esac"#,
                r#"syntax error near unexpected token `)'
`case ab in (a|b)b|c) echo y;; esac'
exit 2"#,
            ),
        ],
    );
}
