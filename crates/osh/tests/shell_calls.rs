#![forbid(unsafe_code)]

//! Functions that the shell itself calls, and bodies that run in the current shell, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn zsh_hooks_and_math_functions() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"functions -M h 0 0 nosuch; echo $(( h() )); echo after"#,
                r#"no such function: nosuch
exit 1"#,
            ),
            (
                r#"chpwd() { echo "chpwd $#"; return 3 }; cd /; echo $?; set -x; cd /usr; alias chpwd='echo AL'; cd /"#,
                r#"chpwd 0
0
chpwd 0
chpwd 0
+zsh:1> cd /usr
+chpwd:0> echo 'chpwd 0'
+chpwd:0> return 3
+zsh:1> alias 'chpwd=echo AL'
+zsh:1> cd /
+chpwd:0> echo 'chpwd 0'
+chpwd:0> return 3
exit 0"#,
            ),
            (
                r#"TRAPEXIT() { echo "bye $? $1" }; set -x; false"#,
                r#"bye 1 0
+zsh:1> false
+TRAPEXIT:0> echo 'bye 1 0'
exit 1"#,
            ),
            (
                r#"TRAPZERR() { echo "zerr $? $1 $funcstack" }; false; set -x; false; true"#,
                r#"zerr 1 32 TRAPZERR
zerr 1 32 TRAPZERR
+zsh:1> false
+TRAPZERR:0> echo 'zerr 1 32 TRAPZERR'
+zsh:1> true
exit 0"#,
            ),
            (
                r#"zshexit() { echo "zshexit $? $#" }; set -x; echo z"#,
                r#"z
zshexit 0 0
+zsh:1> echo z
+zshexit:0> echo 'zshexit 0 0'
exit 0"#,
            ),
            (
                r#"TRAPDEBUG() { echo "dbg $1" }; echo a; unfunction TRAPDEBUG"#,
                r#"dbg 33
a
dbg 33
exit 0"#,
            ),
            (
                r#"setopt promptsubst; x='a"b'; print -P '${x} "q" \"w\" $(echo "in ner") `echo bt` %% $((1+2))'"#,
                r#"a"b "q" "w" in ner bt % 3
exit 0"#,
            ),
            (
                r#"setopt promptsubst; print -P 'a\b \$x \\'"#,
                r#"a  \
exit 0"#,
            ),
            (
                r#"setopt promptsubst; print -P '"; echo hi; "'"#,
                r#""; echo hi; "
exit 0"#,
            ),
            (
                r#"setopt promptsubst; print -P '\"; echo hi; "'"#,
                r#""; echo hi; "
exit 0"#,
            ),
            (
                r#"setopt promptsubst; print -P '\"$(echo ok)'"#,
                r#""ok
exit 0"#,
            ),
            (
                r#"TRAPEXIT() { echo "bye"; exit 7 }; true"#,
                r#"bye
exit 7"#,
            ),
            (
                r#"f() { return 4 }; functions -M g 0 0 f; (( x = g() )); echo $x $?"#,
                r#"4 0
exit 0"#,
            ),
            (
                r#"f() { exit 4 }; functions -M g 0 0 f; (( x = g() )); echo $x $?"#,
                r#"exit 4"#,
            ),
            (
                r#"f() { (( 2.5 )) }; functions -M g 0 0 f; echo $(( g() + g() ))"#,
                r#"5.
exit 0"#,
            ),
            (
                r#"f() { (( n < 3 ? (n++, g()) : n )) }; functions -M g 0 0 f; n=0; echo $(( g() ))"#,
                r#"3
exit 0"#,
            ),
            (
                r#"functions[f]='echo a; }; echo injected; {'; echo "[$+functions[f]]""#,
                r#"[0]
parse error near `}'
invalid function definition
exit 0"#,
            ),
            (
                r#"functions[f]='echo hi $1'; f 2; functions[a b]='echo sp'; 'a b'"#,
                r#"hi 2
bad pattern: functions[a
exit 1"#,
            ),
            (
                r#"functions[f]=''; f; echo $?"#,
                r#"0
exit 0"#,
            ),
            (
                r#"x='$(echo "in ner")'; print -r ${(e)x}"#,
                r#"in ner
exit 0"#,
            ),
            (
                r#"x='a\'; print -r ${(e)x}"#,
                r#"a\
exit 0"#,
            ),
            (
                r#"x='a\'; print -r "${(e)x}""#,
                r#"a\
exit 0"#,
            ),
        ],
    );
}

#[test]
fn bash_function_substitution() {
    check(
        "--dialect=bash",
        &[
            (
                r#"x=${ local y=3; echo $y; }; echo "$x [$y]""#,
                r#"3 []
exit 0"#,
            ),
            (
                r#"f() { x=${ return 3; }; echo $? in; }; f"#,
                r#"3 in
exit 0"#,
            ),
            (r#"echo "${ exit 3; }"; echo next"#, r#"exit 3"#),
            (
                r#"f() { local a=1; x=${ a=2; b=3; echo $1; }; echo $x $a $b $?; }; f arg"#,
                r#"arg 2 3 0
exit 0"#,
            ),
            (
                r#"x=${ set -- p q; echo $#; }; echo $x $#"#,
                r#"2 2
exit 0"#,
            ),
            (
                r#"x=${ return 4; echo no; }; echo $? $x"#,
                r#"4
exit 0"#,
            ),
            (
                r#"x=${ shopt -s nullglob; }; shopt nullglob"#,
                r#"nullglob            	on
exit 0"#,
            ),
            (
                r#"x=${ f() { echo hi; }; trap 'echo bye' EXIT; }; f"#,
                r#"hi
bye
exit 0"#,
            ),
            (
                r#"for i in 1 2; do x=${ break; }; echo $i; done"#,
                r#"exit 0"#,
            ),
        ],
    );
}
