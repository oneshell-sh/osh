#![forbid(unsafe_code)]

//! Traces of `set -x`, with results recorded from Bash 5.3 and
//! Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn bash_traces_commands() {
    check(
        "--dialect=bash",
        &[
            (
                r#"set -x; x=1; y='a b'; z=; x=1 y='q r' echo hi; x+=5; echo $x"#,
                r#"hi
15
+ x=1
+ y='a b'
+ z=
+ x=1
+ y='q r'
+ echo hi
+ x+=5
+ echo 15
exit 0"#,
            ),
            (
                r#"set -x; a=(1 "b c"); a+=(3); a[1]=z; a[4]+='q w'; declare -A m=([k v]=1); m[x y]=2"#,
                r#"+ a=(1 "b c")
+ a+=(3)
+ a[1]=z
+ a[4]+='q w'
+ m=(['k v']='1')
+ declare -A m
+ m[x y]=2
exit 0"#,
            ),
            (
                r#"set -x; a=([3]=x [5]='y z'); b=(); c=($a "$y" '')"#,
                r#"+ a=([3]=x [5]='y z')
+ b=()
+ c=($a "$y" '')
exit 0"#,
            ),
            (
                r#"set -x; for i in 1 "2 3"; do echo $i; done"#,
                r#"1
2 3
+ for i in 1 "2 3"
+ echo 1
+ for i in 1 "2 3"
+ echo 2 3
exit 0"#,
            ),
            (
                r#"set -x; for ((i=0;i<2;i++)); do :; done"#,
                r#"+ (( i=0 ))
+ (( i<2 ))
+ :
+ (( i++ ))
+ (( i<2 ))
+ :
+ (( i++ ))
+ (( i<2 ))
exit 0"#,
            ),
            (
                r#"set -x; case "a b" in a*) echo y;; esac; case x in "x") ;; esac"#,
                r#"y
+ case "a b" in
+ echo y
+ case x in
exit 0"#,
            ),
            (
                r#"set -x; if [[ a == a* && -n "x y" ]]; then :; fi; [[ ! -f /nope || 1 -lt 2 ]]"#,
                r#"+ [[ a == a* ]]
+ [[ -n x y ]]
+ :
+ [[ ! -f /nope ]]
exit 0"#,
            ),
            (
                r#"set -x; ((1+2)); ((x = 5 , x++)); let y=3; echo $((x+1))"#,
                r#"7
+ (( 1+2 ))
+ (( x = 5 , x++ ))
+ let y=3
+ echo 7
exit 0"#,
            ),
            (
                r#"set -x; f(){ echo in "$1"; local v=3 w; return 2; }; f 'q r'"#,
                r#"in q r
+ f 'q r'
+ echo in 'q r'
+ local v=3 w
+ return 2
exit 2"#,
            ),
            (
                r#"set -x; echo $(echo in); x=$(echo a; echo b); echo "$(echo "$(echo deep)")""#,
                r#"in
deep
++ echo in
+ echo in
++ echo a
++ echo b
+ x=$'a\nb'
+++ echo deep
++ echo deep
+ echo deep
exit 0"#,
            ),
            (
                r#"set -x; while [ "$n" != 1 ]; do n=1; done; until true; do :; done"#,
                r#"+ '[' '' '!=' 1 ']'
+ n=1
+ '[' 1 '!=' 1 ']'
+ true
exit 0"#,
            ),
            (
                r#"set -x; select s in a; do break; done <<< 1"#,
                r#"+ select s in a
1) a
#? + break
exit 0"#,
            ),
            (
                r#"PS4='+$LINENO> '; set -x; echo a; echo $(echo b)"#,
                r#"a
b
+1> echo a
++1> echo b
+1> echo b
exit 0"#,
            ),
            (
                r#"PS4='>> '; set -x; echo a; echo $(echo b)"#,
                r#"a
b
>> echo a
>>> echo b
>> echo b
exit 0"#,
            ),
            (
                r#"PS4='$(echo p)'; set -x; echo a"#,
                r#"a
pecho a
exit 0"#,
            ),
            (
                r#"PS4=; set -x; echo a"#,
                r#"a
echo a
exit 0"#,
            ),
            (
                r#"unset PS4; set -x; echo a"#,
                r#"a
echo a
exit 0"#,
            ),
            (
                r#"set -x; declare -i n=2+2; export E='a b'; readonly R=1; declare -a arr=(1 2); local 2>/dev/null; typeset t"#,
                r#"+ declare -i n=2+2
+ export 'E=a b'
+ E='a b'
+ readonly R=1
+ R=1
+ arr=('1' '2')
+ declare -a arr
+ local
+ typeset t
exit 0"#,
            ),
            (
                r#"set -x; export E; unset E; eval 'echo "a b"'; trap 'echo bye' EXIT"#,
                r#"a b
bye
+ export E
+ unset E
+ eval 'echo "a b"'
++ echo 'a b'
+ trap 'echo bye' EXIT
+ echo bye
exit 0"#,
            ),
            (
                r#"set -x; echo a >/dev/null; echo b > /dev/null 2>&1; cat <<< "x y"; >/dev/null"#,
                r#"x y
+ echo a
+ echo b
+ cat
exit 0"#,
            ),
            (
                r#"set -x; x=1 y=2; set +x; echo no"#,
                r#"no
+ x=1
+ y=2
+ set +x
exit 0"#,
            ),
            (
                r#"set -x; $nothing; "" ; echo end"#,
                r#"end
+ ''
: command not found
+ echo end
exit 0"#,
            ),
            (
                r#"set -x; command echo hi; builtin echo hi; exec 3>/dev/null"#,
                r#"hi
hi
+ command echo hi
+ builtin echo hi
+ exec
exit 0"#,
            ),
            (
                r#"set -x; echo $'\t' $'\e' é $'\001' "a\\b" 'a"b' "a'b" '`' '!' '^x' 'a[1]' '?' '<' '-' '='"#,
                r#"	  é  a\b a"b a'b ` ! ^x a[1] ? < - =
+ echo $'\t' $'\E' $'\303\251' $'\001' 'a\b' 'a"b' 'a'\''b' '`' '!' '^x' 'a[1]' '?' '<' - =
exit 0"#,
            ),
            (
                r#"set -x; { x=3; } ; x=$((x+1)) ; y=${x:-3}; z=$x$y"#,
                r#"+ x=3
+ x=4
+ y=4
+ z=44
exit 0"#,
            ),
            (
                r#"set -v; echo a"#,
                r#"a
exit 0"#,
            ),
            (
                r#"set -x; a[1+1]=x; ((a[2]==0)); a[$((1))]=2; unset 'a[1]'"#,
                r#"+ a[1+1]=x
+ (( a[2]==0 ))
+ a[$((1))]=2
+ unset 'a[1]'
exit 0"#,
            ),
            (
                r#"set -x; printf '%s\n' "a b"; test a = b; [ a = "b c" ]"#,
                r#"a b
+ printf '%s\n' 'a b'
+ test a = b
+ '[' a = 'b c' ']'
exit 1"#,
            ),
            (
                r#"set -x; f() { :; }; f a=1 'b c'; function g { :; }; g"#,
                r#"+ f a=1 'b c'
+ :
+ g
+ :
exit 0"#,
            ),
        ],
    );

    let time_script = r#"set -x; time echo a 2>/dev/null; ! false"#;
    let time_out = recorded::run("--dialect=bash", time_script);
    let normalized = time_out
        .lines()
        .map(|line| {
            for label in ["real\t0m", "user\t0m", "sys\t0m"] {
                if let Some(rest) = line.strip_prefix(label)
                    && let Some(num) = rest.strip_suffix('s')
                    && !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                {
                    return format!("{label}0.000s");
                }
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        normalized, "a\n+ echo a\n\nreal\t0m0.000s\nuser\t0m0.000s\nsys\t0m0.000s\n+ false\nexit 0",
        "{time_script}\nraw={time_out:?}"
    );
}

#[test]
fn bash_traces_with_context() {
    check(
        "--dialect=bash",
        &[
            (
                r#"set -x; i=1; y=a; (( $i < 3 )); (( i<$i+1 )); for ((j=$i;j<$i+1;j++)); do :; done; (( $(echo 1) ))"#,
                r#"+ i=1
+ y=a
+ ((  1 < 3  ))
+ ((  i<1+1  ))
+ (( j=1 ))
+ (( j<1+1 ))
+ :
+ (( j++ ))
+ (( j<1+1 ))
++ echo 1
+ ((  1  ))
exit 0"#,
            ),
            (
                r#"set -x; set -- a; for i; do echo $i; done; for i in "$@" $1; do :; done; case $1 in a) echo c;; esac"#,
                r#"a
c
+ set -- a
+ for i in "$@"
+ echo a
+ for i in "$@" $1
+ :
+ for i in "$@" $1
+ :
+ case $1 in
+ echo c
exit 0"#,
            ),
            (
                r#"set -x; [[ a == a && ! ( b == c || -n x ) ]]; [[ ! ! -n x ]]; [[ a == b && c == d ]]"#,
                r#"+ [[ a == a ]]
+ [[ b == c ]]
+ [[ -n x ]]
+ [[ -n x ]]
+ [[ a == b ]]
exit 1"#,
            ),
            (
                r#"set -x; { echo g; } 2>/dev/null; x=1 echo hi 2>/dev/null; y=$(echo err >&2) echo hi 2>/dev/null"#,
                r#"g
hi
hi
+ x=1
+ echo hi
++ echo err
err
+ y=
+ echo hi
exit 0"#,
            ),
            (
                r#"set -x; if false; then :; elif true; then x=1; fi; while false; do :; done; until true; do :; done; ! true"#,
                r#"+ false
+ true
+ x=1
+ false
+ true
+ true
exit 1"#,
            ),
            (
                r#"set -x; unset a; readonly q=1; export z; (echo s); echo > /dev/null; >/dev/null"#,
                r#"s
+ unset a
+ readonly q=1
+ q=1
+ export z
+ echo s
+ echo
exit 0"#,
            ),
            (
                r#"set -x; declare -a a=(1) b=(2 "x y") c=3; readonly -a q=(1); f() { local -a l=(a b) k=3; local z=(1); }; f; declare a[1]=q; declare -a e=(); export A=1 B; x=1 export C="q r"; x=1 y=2 :; a=5 f; a+=(x y)"#,
                r#"+ a=('1')
+ b=('2' 'x y')
+ declare -a a b c=3
+ q=('1')
+ readonly -a q
+ f
+ l=('a' 'b')
+ local -a l k=3
+ z=('1')
+ local z
+ declare 'a[1]=q'
+ e=()
+ declare -a e
+ export A=1 B
+ A=1
+ x=1
+ export 'C=q r'
+ C='q r'
+ x=1
+ y=2
+ :
+ a=5
+ f
+ l=('a' 'b')
+ local -a l k=3
+ z=('1')
+ local z
+ a+=(x y)
exit 0"#,
            ),
            (
                r#"set -x; a=([1]+=b $x `echo 2`); declare -n r=a; r[2]=x; declare n+=3"#,
                r#"+ a=([1]+=b $x `echo 2`)
++ echo 2
+ declare -n r=a
+ r[2]=x
+ declare n+=3
exit 0"#,
            ),
            (
                r#"set -x; i=1; a[$i]=x; a[$(echo 2)]=y; a[ 1 + 1 ]=3; (( $(echo 3) + i++ )); (( "$i" > 0 )); ((  i  ))"#,
                r#"+ i=1
+ a[$i]=x
+ a[$(echo 2)]=y
++ echo 2
+ a[ 1 + 1 ]=3
++ echo 3
+ ((  3 + i++  ))
+ ((  2 > 0  ))
+ ((   i   ))
exit 0"#,
            ),
            (
                r#"set -x; for (( k=0 ; k < 1 ; k++ )); do :; done"#,
                r#"+ (( k=0  ))
+ (( k < 1  ))
+ :
+ (( k++  ))
+ (( k < 1  ))
exit 0"#,
            ),
            (
                r#"i=0; set -x; [[ $((i++)) == 0 ]]; echo $i; x=$((i++)); echo $i"#,
                r#"1
2
+ [[ 0 == 0 ]]
+ echo 1
+ x=1
+ echo 2
exit 0"#,
            ),
            (
                r#"set -x; for i in 1 2; do for j in a b; do [[ $i$j == 1a ]] && continue 2; done; done"#,
                r#"+ for i in 1 2
+ for j in a b
+ [[ 1a == 1a ]]
+ continue 2
+ for i in 1 2
+ for j in a b
+ [[ 2a == 1a ]]
+ for j in a b
+ [[ 2b == 1a ]]
exit 1"#,
            ),
            (
                r#"set -x; a=(1 2); for x in "${a[@]}"; do ((n+=x)); done; echo $n"#,
                r#"3
+ a=(1 2)
+ for x in "${a[@]}"
+ (( n+=x ))
+ for x in "${a[@]}"
+ (( n+=x ))
+ echo 3
exit 0"#,
            ),
            (
                r#"f() { set -x; echo "$1"; }; f "a b"; x=3; set +x; echo $x"#,
                r#"a b
3
+ echo 'a b'
+ x=3
+ set +x
exit 0"#,
            ),
            (
                r#"set -x; declare -A m=([a]=1); m[b]=$((1+2)); m+=([c]=3); echo ${#m[@]}"#,
                r#"3
+ m=(['a']='1')
+ declare -A m
+ m[b]=3
+ m+=([c]=3)
+ echo 3
exit 0"#,
            ),
            (
                r#"readonly r=1; set -x; r=2; echo x"#,
                r#"+ r=2
r: readonly variable
exit 1"#,
            ),
            (
                r#"x=/dev/stdout; set -x; x=/dev/null echo hi > $x"#,
                r#"hi
+ x=/dev/null
+ echo hi
exit 0"#,
            ),
            (
                r#"set -x; exec 2>/dev/null; echo hi"#,
                r#"hi
+ exec
exit 0"#,
            ),
            (
                r#"set -x; a() { b; }; b() { echo $(c); }; c() { echo c; }; a"#,
                r#"c
+ a
+ b
++ c
++ echo c
+ echo c
exit 0"#,
            ),
            (
                r#"set -x; let "x = 1 + 1" y=3; echo $x; declare -i k; k=x+1; k+=2; echo $k"#,
                r#"2
5
+ let 'x = 1 + 1' y=3
+ echo 2
+ declare -i k
+ k=x+1
+ k+=2
+ echo 5
exit 0"#,
            ),
            (
                r#"set -x; cat <<< "a b" ; cat <<EOF"#,
                r#"a b
warning: here-document at line 1 delimited by end-of-file (wanted `EOF')
+ cat
+ cat
exit 0"#,
            ),
            (
                r#"for i in 1 2 3; do set -x; echo $i; set +x; done"#,
                r#"1
2
3
+ echo 1
+ set +x
+ echo 2
+ set +x
+ echo 3
+ set +x
exit 0"#,
            ),
            (
                r#"set -x; x=(); x+=(); x=""; x=''"" y='' ; echo "" ''"#,
                r#" 
+ x=()
+ x+=()
+ x=
+ x=
+ y=
+ echo '' ''
exit 0"#,
            ),
            (
                r#"EOF"#,
                r#"EOF: command not found
exit 127"#,
            ),
            (
                r#"x=5; set -x; echo ${x:=3} ${y:=4}; : ${z:=$x}; echo "$z""#,
                r#"5 4
5
+ echo 5 4
+ : 5
+ echo 5
exit 0"#,
            ),
            (
                r#"PS4='$x> '; x=1; set -x; x=2; echo $x"#,
                r#"2
1> x=2
2> echo 2
exit 0"#,
            ),
            (
                r#"PS4='${FUNCNAME[0]}:$LINENO: '; f() { echo a; }; set -x; f; echo b"#,
                r#"a
b
:1: f
f:1: echo a
:1: echo b
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_traces() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"echo $((1/0))"#,
                r#"division by zero
exit 1"#,
            ),
            (
                r#"true; echo $((1/0))"#,
                r#"division by zero
exit 1"#,
            ),
            (
                r#"functions -M h 0 0 nosuch; echo $(( h() ))"#,
                r#"no such function: nosuch
exit 1"#,
            ),
            (
                r#"options[nosuch]=on"#,
                r#"no such option: nosuch
exit 0"#,
            ),
            (
                r#"true; options[nosuch]=on"#,
                r#"no such option: nosuch
exit 0"#,
            ),
            (
                r#"set -x; a=(1 'b c'); b=(); typeset -A m; m=(k v); a+=(x); x=1; x+=2; a[1]=q; m[k]=2"#,
                r#"+zsh:1> a=( 1 'b c' ) 
+zsh:1> b=( ) 
+zsh:1> typeset -A m
+zsh:1> m=( k v ) 
+zsh:1> a+=( x ) 
+zsh:1> x=1 
+zsh:1> x+=2 
+zsh:1> a[1]=q 
+zsh:1> m[k]=2 
exit 0"#,
            ),
        ],
    );
}
