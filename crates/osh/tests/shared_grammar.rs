#![forbid(unsafe_code)]

//! Patterns, clauses and here-documents, which the dialects share, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn zsh_patterns_and_groups() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"[[ p=3 = *p=([0-9])(|x*) ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"setopt extendedglob; [[ p=3 = *p=(#b)([0-9]##)(|x*) ]]; echo $? $match"#,
                r#"0 3
exit 0"#,
            ),
            (
                r#"case p=x in p=(x|y)) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"case p=x in (p=(x|y)) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"setopt extendedglob; case p=x in p=(#i)(X|y)) echo y;; esac"#,
                r#"y
exit 0"#,
            ),
            (
                r#"echo p=(x|y)"#,
                r#"no matches found: p=(x|y)
exit 1"#,
            ),
            (
                r#"echo q(x|y)"#,
                r#"no matches found: q(x|y)
exit 1"#,
            ),
            (
                r#"echo (x|y)q"#,
                r#"no matches found: (x|y)q
exit 1"#,
            ),
            (
                r#"echo x > (tm|et)x"#,
                r#"no matches found: (tm|et)x
exit 1"#,
            ),
            (
                r#"typeset -a a=(1 2) b=(3); echo $a $b; b=2 a=(3 4); echo $a$b"#,
                r#"1 2 3
3 42
exit 0"#,
            ),
            (
                r#"a[1]=(1 2); echo $a; a[2]+=(3); echo $a"#,
                r#"1 2
1 2 3
exit 0"#,
            ),
            (
                r#"cd /; echo (et|us)(c|r)"#,
                r#"etc usr
exit 0"#,
            ),
            (
                r#"cd /; a=((et|us)(c|r) x); echo $a"#,
                r#"etc usr x
exit 0"#,
            ),
            (
                r#"cd /; typeset -a b=((et|us)(c|r)); echo $b"#,
                r#"etc usr
exit 0"#,
            ),
            (
                r#"cd /; for i in (et|us)(c|r); do echo $i; done"#,
                r#"etc
usr
exit 0"#,
            ),
            (
                r#"cd /; for x ((et|us)(c|r)) echo $x"#,
                r#"etc
usr
exit 0"#,
            ),
            (
                r#"foreach x y (a b c d); echo $x$y; end"#,
                r#"ab
cd
exit 0"#,
            ),
            (
                r#"f() { echo F; }; f; f () { echo G; }; f; f2 f3 () echo H; f3"#,
                r#"F
G
H
exit 0"#,
            ),
            (
                r#"() { echo $1 } q"#,
                r#"q
exit 0"#,
            ),
            (
                r#"echo f<1-3>"#,
                r#"no matches found: f<1-3>
exit 1"#,
            ),
            (
                r#"a="q(x)"; echo $a "q(x)" q\(x\) q"("x")""#,
                r#"q(x) q(x) q(x) q(x)
exit 0"#,
            ),
            (
                r#"case a in (a|b) echo y;; esac; case "a b" in (a b) echo z;; esac"#,
                r#"y
z
exit 0"#,
            ),
            (
                r#"[[ a = a ]] && [[ ( b = b && 1 -lt 2 ) || x = y ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_arithmetic_operators() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"echo $((1 ^^ 1)) $((1 ^^ 0)) $((0 ^^ 0 )) $((1 || 0 ^^ 1)) $((1 && 0 ^^ 1))"#,
                r#"0 1 0 0 1
exit 0"#,
            ),
            (
                r#"echo $((2 ** 3 ** 2)) $((-2 ** 2)) $((2 ** -1)) $((0 ** -1)) $((-2 ** -1))"#,
                r#"512 4 0.5 Inf -0.5
exit 0"#,
            ),
            (
                r#"a=0 b=1; ((a &&= (b=5))); echo $a $b; ((a ||= (b=7))); echo $a $b; c=(1 3); ((c[2] **= 2)); echo $c"#,
                r#"0 1
1 7
1 9
exit 0"#,
            ),
            (
                r#"x=0; for ((i=0;i<3000;i++)); do ((x += i ^^ (i % 2))); done; echo $x"#,
                r#"1499
exit 0"#,
            ),
            (
                r#"echo $((1 < 2 == 1)) $((1 | 2 * 3)) $((1 << 2 + 1)); setopt cprecedences;  echo $((1 | 2 * 3)) $((1 << 2 + 1)) $(( 1 && 0 || 1 ^^ 1))"#,
                r#"1 9 5
7 8 0
exit 0"#,
            ),
        ],
    );
}

#[test]
fn bash_arithmetic_operators() {
    check(
        "--dialect=bash",
        &[
            (
                r#"echo $((1 ^^ 1)) $((1 ^^ 0)) $((0 ^^ 0 )) $((1 || 0 ^^ 1)) $((1 && 0 ^^ 1))"#,
                r#"1 ^^ 1: arithmetic syntax error: operand expected (error token is "^ 1")
exit 1"#,
            ),
            (
                r#"a=3; echo $((a **= 2)) $a; echo $((a &&= 0)) $a; echo $((a ||= 5)) $a; echo $((a ^^= 1)) $a"#,
                r#"a **= 2: arithmetic syntax error: operand expected (error token is "= 2")
exit 1"#,
            ),
            (
                r#"echo $((2 ** 3 ** 2)) $((-2 ** 2)) $((2 ** -1)) $((0 ** -1)) $((-2 ** -1))"#,
                r#"2 ** -1: exponent less than 0 (error token is "1")
exit 1"#,
            ),
            (
                r#"a=0 b=1; ((a &&= (b=5))); echo $a $b; ((a ||= (b=7))); echo $a $b; a[2]=3; ((a[2] **= 2)); echo $a"#,
                r#"0 1
0 1
0
((: a &&= (b=5): arithmetic syntax error: operand expected (error token is "= (b=5)")
((: a ||= (b=7): arithmetic syntax error: operand expected (error token is "= (b=7)")
((: a[2] **= 2: arithmetic syntax error: operand expected (error token is "= 2")
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_clauses() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"setopt nonomatch; print -r -- [a-]zz [^!]zz [a\]b]zz []a]zz [!]a]zz [a-c]zz [[:alpha:]]zz [\!a]zz [\^a]zz [a\-z]zz [-a]zz"#,
                r#"[a-]zz [^!]zz [a]b]zz []a]zz [!]a]zz [a-c]zz [[:alpha:]]zz [!a]zz [^a]zz [a-z]zz [-a]zz
exit 0"#,
            ),
            (
                r#"echo [!x]zz*"#,
                r#"no matches found: [!x]zz*
exit 1"#,
            ),
            (
                r#"echo [^x]zz*"#,
                r#"no matches found: [^x]zz*
exit 1"#,
            ),
            (
                r#"setopt nonomatch; a=([!x]zz [a"-"c]zz [\a]zz); print -rl -- "${a[@]}""#,
                r#"[!x]zz
[a-c]zz
[a]zz
exit 0"#,
            ),
            (
                r#"setopt nonomatch; for i in [!x]zz* [^x]zz; do echo "$i"; done"#,
                r#"[!x]zz*
[^x]zz
exit 0"#,
            ),
            (
                r#"case '!' in [!x]) echo 1;; esac; case ^ in [x^]) echo 2;; esac; case - in [a-]) echo 3;; esac; case b in [a"-"c]) echo 4;; *) echo 5;; esac"#,
                r#"1
2
3
5
exit 0"#,
            ),
            (
                r#"x='abc-^!'; echo ${x//[!a-b]/_} ${x//[b-]/_} ${x//[\^!]/_} ${x//[^a]/_}"#,
                r#"ab____ a_c_^! abc-__ a_____
exit 0"#,
            ),
            (
                r#"set -x; case a in [!x]) echo 1;; esac; [[ a == [!x] ]]"#,
                r#"1
+zsh:1> case a ([!x])
+zsh:1> echo 1
+zsh:1> [[ a == [!x] ]]
exit 0"#,
            ),
            (
                r#"echo ${x:-{} Z"#,
                r#"closing brace expected
exit 1"#,
            ),
            (
                r#"echo "${x:-{}" Z"#,
                r#"{ Z
exit 0"#,
            ),
            (
                r#"echo ${x:-{a}b} Z"#,
                r#"{a}b Z
exit 0"#,
            ),
            (
                r#"echo ${x:-{a,b}} Z"#,
                r#"a b Z
exit 0"#,
            ),
            (
                r#"echo $[1+2] "$[3*2]" $[ (1+2)*3 ]"#,
                r#"3 6 9
exit 0"#,
            ),
            (
                r#"a=abcdef; echo ${a:1?2:3} ${a:1?2:3:1}"#,
                r#"bad math expression: ':' expected
exit 1"#,
            ),
            (
                r#"x='a{,}b'; echo ${x//[{,\}]/_}"#,
                r#"closing brace expected
exit 1"#,
            ),
            (
                r#"case a in {a,b}) echo y;; *) echo n;; esac; case a in [{a,b}]) echo y;; *) echo n;; esac"#,
                r#"n
y
exit 0"#,
            ),
            (
                r#"echo [{a,b}]zz"#,
                r#"no matches found: [a]zz
exit 1"#,
            ),
            (
                r#"x=ab; echo ${x//{a,b}/_} ${x#{a,b}}"#,
                r#"ab ab
exit 0"#,
            ),
            (
                r#"echo $"hi" "$" $ "a$""#,
                r#"$hi $ $ a$
exit 0"#,
            ),
            (
                r#"echo `echo \$x \\\\ "\""` "`echo \"q\"`""#,
                r#"\ " q
exit 0"#,
            ),
            (
                r#")"#,
                r#"parse error near `)'
exit 1"#,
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
                r#"x='it'; echo "${x:+it's}" "${y:-'q'}" ${y:-'q'} "${y:-"a b"}""#,
                r#"it's 'q' q a b
exit 0"#,
            ),
            (
                r#"cat <<< "a $'b' $x""#,
                r#"a $'b' 
exit 0"#,
            ),
            (
                r#"echo a[1]zz [a b [a] ] [[ ]]"#,
                r#"no matches found: a[1]zz
exit 1"#,
            ),
        ],
    );
}

#[test]
fn bash_patterns() {
    check(
        "--dialect=bash",
        &[
            (
                r#"p="(a|b)"; case "(a|b)" in $p) echo y;; *) echo n;; esac; case a in $p) echo y;; *) echo n;; esac"#,
                r#"y
n
exit 0"#,
            ),
            (
                r#"p="(a|b)"; [[ a == $p ]]; echo $?; v="x(a|b)y"; echo "${v#x$p}" "${v/$p/Z}""#,
                r#"1
y xZy
exit 0"#,
            ),
            (
                r#"p="<1-3>"; [[ 2 == $p ]]; echo $?"#,
                r#"1
exit 0"#,
            ),
            (
                r#"p="@(a|b)"; [[ a == $p ]]; echo $?; case a in $p) echo y;; *) echo n;; esac"#,
                r#"0
n
exit 0"#,
            ),
            (
                r#"shopt -s extglob; p="@(a|b)"; case a in $p) echo y;; esac; v=aab; echo ${v##+($p)} ${v//@(a)/-}"#,
                r#"y
--b
exit 0"#,
            ),
            (
                r#"a="/(et)c"; echo $a*"#,
                r#"/(et)c*
exit 0"#,
            ),
            (
                r#"compgen -W "ab ac" -X '@(ab)'; shopt -s extglob; compgen -W "ab ac" -X '@(ab)'"#,
                r#"ab
ac
ac
exit 0"#,
            ),
            (
                r#"[[ ab == @(ab|c) && ab == a* ]]; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"case ab in @(ab)) echo y;; esac"#,
                r#"syntax error near unexpected token `('
`case ab in @(ab)) echo y;; esac'
exit 2"#,
            ),
            (
                r#"case 'a)' in a\)) echo y;; esac; case '(' in '(') echo p;; esac"#,
                r#"y
p
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_here_documents_in_substitutions() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"x=$(cat <<EOF
don't
EOF
)
echo "1 $x""#,
                r#"1 don't
exit 0"#,
            ),
            (
                r#"x=$(cat <<EOF
a) foo ( "
EOF
)
echo "2 $x""#,
                r#"2 a) foo ( "
exit 0"#,
            ),
            (
                r#"x="$(cat <<'EOF'
it's `a) $(
EOF
)"
echo "3 $x""#,
                r#"3 it's `a) $(
exit 0"#,
            ),
            (
                r#"x=$(cat <<-EOF; echo after
	tab ' )
	EOF
echo in
)
echo "4 $x""#,
                r#"4 tab ' )
after
in
exit 0"#,
            ),
            (
                r#"x=$(cat <<A <<"B C"
a ) '
A
b ' )
B C
echo z $((1<<2)) ; cat <<<"x")
echo "5 $x""#,
                r#"5 a ) '
b ' )
z 4
x
exit 0"#,
            ),
            (
                r#"x=`cat <<EOF
bt )
EOF
`
echo "6 $x""#,
                r#"6 bt )
exit 0"#,
            ),
            (
                r#"x=$(echo $((1<<2)); (( y = 1 << 3 )); echo $y; echo a)
echo "8 $x""#,
                r#"8 4
8
a
exit 0"#,
            ),
            (
                r#"x="${y:-$(cat <<EOF
it's
EOF
)}"
echo "9 $x""#,
                r#"9 it's
exit 0"#,
            ),
        ],
    );
}

#[test]
fn bash_here_documents_in_substitutions() {
    check(
        "--dialect=bash",
        &[
            (
                r#"x=$(cat <<EOF
don't
EOF
)
echo "1 $x""#,
                r#"1 don't
exit 0"#,
            ),
            (
                r#"x=$(cat <<EOF
a) foo ( "
EOF
)
echo "2 $x""#,
                r#"2 a) foo ( "
exit 0"#,
            ),
            (
                r#"x="$(cat <<'EOF'
it's `a) $(
EOF
)"
echo "3 $x""#,
                r#"3 it's `a) $(
exit 0"#,
            ),
            (
                r#"x=$(cat <<-EOF; echo after
	tab ' )
	EOF
echo in
)
echo "4 $x""#,
                r#"4 tab ' )
after
in
exit 0"#,
            ),
            (
                r#"x=`cat <<EOF
bt )
EOF
`
echo "6 $x""#,
                r#"6 bt )
exit 0"#,
            ),
            (
                r#"x=$(echo $((1<<2)); (( y = 1 << 3 )); echo $y; echo a)
echo "8 $x""#,
                r#"8 4
8
a
exit 0"#,
            ),
            (
                r#"x="${y:-$(cat <<EOF
it's
EOF
)}"
echo "9 $x""#,
                r#"9 it's
exit 0"#,
            ),
        ],
    );
}
