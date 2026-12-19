#![forbid(unsafe_code)]

//! What arithmetic assignments make of Zsh variables, with results recorded from Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn number_attributes() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"setopt posixidentifiers; ((z=0.5)); typeset -p z; echo $z"#,
                r#"typeset z=0.5
0.5
exit 0"#,
            ),
            (
                r#"((z=1e30)); typeset -p z; echo $z"#,
                r#"typeset -F z=1000000000000000019884624838656.0000000000
1000000000000000019884624838656.0000000000
exit 0"#,
            ),
            (
                r#"float q; echo $((q=1.5)) $q"#,
                r#"1.5 1.500000000e+00
exit 0"#,
            ),
            (
                r#"a=(1 2); ((a=3)); typeset -p a"#,
                r#"typeset -i a=3
exit 0"#,
            ),
            (
                r#"a=(1 2); ((a=3.5)); typeset -p a"#,
                r#"typeset -F a=3.5000000000
exit 0"#,
            ),
            (
                r#"typeset -A h; ((h=3)); typeset -p h"#,
                r#"typeset -i h=3
exit 0"#,
            ),
            (
                r#"typeset -A h; ((h[k]=3.5)); typeset -p h"#,
                r#"typeset -A h=( [k]=3.5 )
exit 0"#,
            ),
            (
                r#"((y=2)); echo ${(t)y}; unset y; ((y=2.)); echo ${(t)y}"#,
                r#"integer
float
exit 0"#,
            ),
            (
                r#"((y=2)); y=abc; echo "[$y]" $?"#,
                r#"[0] 0
exit 0"#,
            ),
            (
                r#"((y=2)); y=1+; echo "[$y]" $?"#,
                r#"bad math expression: operand expected at end of string
exit 1"#,
            ),
            (
                r#"((y=2)); y+=5; echo $y"#,
                r#"7
exit 0"#,
            ),
            (
                r#"((y=2)); read y <<< 7+1; echo $y"#,
                r#"8
exit 0"#,
            ),
            (
                r#"f(){ local g; ((g+=$1)); typeset -p g; }; f 3"#,
                r#"typeset g=3
exit 0"#,
            ),
            (
                r#"f(){ ((g=1)); unset g; g=x; typeset -p g; }; f"#,
                r#"typeset -g g=x
exit 0"#,
            ),
            (
                r#"((x=3)); export x; typeset -p x; env | grep ^x="#,
                r#"export -i x=3
x=3
exit 0"#,
            ),
            (
                r#"(( p = 3 )); (( p /= 2. )); typeset -p p"#,
                r#"typeset -i p=1
exit 0"#,
            ),
            (
                r#"setopt warncreateglobal; f(){ ((y=2)); }; f"#,
                r#"f: numeric parameter y created globally in function f
exit 0"#,
            ),
            (
                r#"print -v m $((mm=4)); typeset -p m mm"#,
                r#"typeset m=4
typeset -i mm=4
exit 0"#,
            ),
            (
                r#"[[ $((z=3)) -eq 3 ]]; typeset -p z"#,
                r#"typeset -i z=3
exit 0"#,
            ),
            (
                r#"(( z = 1 ? 2 : 3 )); typeset -p z"#,
                r#"typeset -i z=2
exit 0"#,
            ),
            (
                r#"f(){ local x; unset x; ((x=1)); typeset -p x; }; f; typeset -p x"#,
                r#"typeset -i x=1
zsh:typeset:1: no such variable: x
exit 1"#,
            ),
            (
                r#"f(){ local -a a; ((a=3)); typeset -p a; }; f; typeset -p a"#,
                r#"typeset -i a=3
zsh:typeset:1: no such variable: a
exit 1"#,
            ),
            (
                r#"f(){ a=(1 2); local b=$a; ((a=3)); typeset -p a; }; f; typeset -p a"#,
                r#"typeset -g -i a=3
typeset -i a=3
exit 0"#,
            ),
            (
                r#"a=(1 2); export a; ((a=3)); typeset -p a"#,
                r#"typeset -i a=3
exit 0"#,
            ),
            (
                r#"typeset -a a; ((a=3)); typeset -p a"#,
                r#"typeset -i a=3
exit 0"#,
            ),
            (
                r#"typeset -U a=(1 1); ((a=3)); typeset -p a"#,
                r#"typeset -i a=3
exit 0"#,
            ),
            (
                r#"readonly z; ((z=3)); typeset -p z"#,
                r#"typeset -r z=''
read-only variable: z
exit 0"#,
            ),
            (
                r#"typeset -x z; ((z=3)); typeset -p z"#,
                r#"export z=3
exit 0"#,
            ),
            (
                r#"typeset z; unset z; ((z=3)); typeset -p z"#,
                r#"typeset -i z=3
exit 0"#,
            ),
            (
                r#"typeset -u z; ((z=3)); typeset -p z; unset z; ((z=3)); typeset -p z"#,
                r#"typeset -u z=3
typeset -i z=3
exit 0"#,
            ),
            (
                r#"setopt allexport; ((z=3)); typeset -p z"#,
                r#"export -i z=3
exit 0"#,
            ),
            (
                r#"emulate ksh; ((z=3)); typeset -p z"#,
                r#"typeset z=3
exit 0"#,
            ),
            (
                r#"emulate sh; ((z=3)); z=abc; echo $z"#,
                r#"abc
exit 0"#,
            ),
            (
                r#"setopt forcefloat; ((z=3)); typeset -p z"#,
                r#"typeset -F z=3.0000000000
exit 0"#,
            ),
            (
                r#"((COLUMNS=99)); echo $COLUMNS"#,
                r#"99
exit 0"#,
            ),
            (
                r#"((z=1./3)); ((z*=3)); echo $z"#,
                r#"1.0000000000
exit 0"#,
            ),
            (
                r#"((z=1./3)); y=$z; echo $((z*3)) $((y*3))"#,
                r#"1. 0.99999999989999999
exit 0"#,
            ),
            (
                r#"((z=0.5)); z=1e3; echo $z; z=abc; echo $z; z=1+1; echo $z"#,
                r#"1000.0000000000
0.0000000000
2.0000000000
exit 0"#,
            ),
            (
                r#"((z=0.5)); export z; env | grep ^z="#,
                r#"z=0.5000000000
exit 0"#,
            ),
            (
                r#"((z=0.5)); [[ $z == 0.5 ]]; echo $?"#,
                r#"1
exit 0"#,
            ),
            (
                r#"((z=0.5)); printf '%s %d %.2f\n' $z 3 $z"#,
                r#"0.5000000000 3 0.50
exit 0"#,
            ),
            (
                r#"((z=2)); z=; typeset -p z; z=" 4 "; typeset -p z"#,
                r#"typeset -i z=0
typeset -i z=4
exit 0"#,
            ),
            (
                r#"((z=2)); z=(a b); typeset -p z"#,
                r#"typeset -a z=( a b )
exit 0"#,
            ),
            (
                r#"((z=2)); for z in a b 5; do echo $z; done; typeset -p z"#,
                r#"0
0
5
typeset -i z=5
exit 0"#,
            ),
            (
                r#"((z=2)); read -r z <<< "hello"; echo "$z""#,
                r#"0
exit 0"#,
            ),
            (
                r#"((z=2)); typeset z; typeset -p z; typeset z=abc; typeset -p z"#,
                r#"z=2
typeset -i z=2
typeset -i z=0
exit 0"#,
            ),
            (
                r#"((z=2)); local z=abc; typeset -p z"#,
                r#"typeset -i z=0
exit 0"#,
            ),
            (
                r#"f(){ ((z=2)); local z=abc; echo $z; }; f; typeset -p z"#,
                r#"abc
typeset -i z=2
exit 0"#,
            ),
            (
                r#"((z=2)); typeset -g z=hello; typeset -p z"#,
                r#"typeset -i z=0
exit 0"#,
            ),
            (
                r#"((z=2)); unset z; z=hello; typeset -p z"#,
                r#"typeset z=hello
exit 0"#,
            ),
            (
                r#"((z=2)); : ${z:=abc}; echo $z"#,
                r#"2
exit 0"#,
            ),
            (
                r#": ${z::=abc}; ((z=2)); : ${z::=a1}; echo $z"#,
                r#"a1
exit 0"#,
            ),
            (
                r#"((z=2)); print -v z hello; typeset -p z"#,
                r#"typeset -i z=0
exit 0"#,
            ),
            (
                r#"((z=2)); set -A z a b; typeset -p z"#,
                r#"typeset -a z=( a b )
exit 0"#,
            ),
            (
                r#"((z=2)); { z=q } always { echo $z }"#,
                r#"0
exit 0"#,
            ),
            (
                r#"integer z; for z in 1 2 3+4; do echo $z; done"#,
                r#"1
2
7
exit 0"#,
            ),
            (
                r#"i=3; ((i=i+0.5)); typeset -p i; ((j=3)); ((j=j+0.5)); typeset -p j"#,
                r#"typeset i=3.5
typeset -i j=3
exit 0"#,
            ),
            (
                r#"((x=1)) ; ((x=x/2.)); echo $x"#,
                r#"0
exit 0"#,
            ),
            (
                r#"set -u; ((zz=1)); echo $zz"#,
                r#"1
exit 0"#,
            ),
            (
                r#"readonly q=1; ((q=2)); echo no"#,
                r#"no
read-only variable: q
exit 0"#,
            ),
            (
                r#"typeset -i 8 o; ((o=9)); echo $o; typeset -p o"#,
                r#"8#11
typeset -i8 o=9
exit 0"#,
            ),
            (
                r#"x=y; ((x=2)); echo $y $x"#,
                r#"2
exit 0"#,
            ),
            (
                r#"((ENV_X=1)); sh -c 'echo [$ENV_X]'"#,
                r#"[]
exit 0"#,
            ),
            (
                r#"((z=3)); typeset +i z; typeset -p z; z=ab; echo $z"#,
                r#"typeset z=3
ab
exit 0"#,
            ),
            (
                r#"((z=3)); typeset -F z; echo $z"#,
                r#"3.0000000000
exit 0"#,
            ),
            (
                r#"((z=3)); z+=x; echo $z"#,
                r#"3
exit 0"#,
            ),
            (
                r#"((z=3)); z+=1.7; echo $z"#,
                r#"4
exit 0"#,
            ),
            (
                r#"((z=1.5)); z+=1; echo $z"#,
                r#"2.5000000000
exit 0"#,
            ),
            (
                r#"((z=3)); echo ${z/3/4} ${(l:4::0:)z} ${z:+set} ${+z} ${(q)z} "$z"x"#,
                r#"4 0003 set 1 3 3x
exit 0"#,
            ),
            (
                r#"typeset -Z 5 x=3; export x; env | grep ^x="#,
                r#"x=3
exit 0"#,
            ),
            (
                r#"typeset -L 2 x=abc; export x; env | grep ^x="#,
                r#"x=abc
exit 0"#,
            ),
            (
                r#"export -F 3 x=1.5; env | grep ^x="#,
                r#"x=1.500
exit 0"#,
            ),
            (
                r#"export -i 16 x=255; env | grep ^x="#,
                r#"x=16#FF
exit 0"#,
            ),
            (
                r#"export -i 16 x=255; y=1 env | grep ^x="#,
                r#"x=16#FF
exit 0"#,
            ),
        ],
    );
}

#[test]
fn native_loops_and_functions() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"for ((i=0;i<300;i++)); do :; done; typeset -p i; i=2+3; echo $i"#,
                r#"typeset -i i=300
5
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do i=$i; ((s+=i)); done; typeset -p i s; s=1+1; echo $s"#,
                r#"typeset -i i=300
typeset -i s=44850
2
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do t=$i; ((t++)); done; typeset -p t"#,
                r#"typeset t=300
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do ((t=i)); t=$i; done; typeset -p t"#,
                r#"typeset -i t=299
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do ((t=i)); t=${t}x; done; typeset -p t"#,
                r#"bad math expression: operator expected at `x'
exit 1"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do ((t=i)); t=ab; done; typeset -p t"#,
                r#"typeset -i t=0
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do t=ab; ((t=i)); done; typeset -p t"#,
                r#"typeset t=299
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do ((t=i/2.)); done; typeset -p t"#,
                r#"typeset -F t=149.5000000000
exit 0"#,
            ),
            (
                r#"f(){ ((g=$1)); g=x$1; }; for i in {1..300}; do f $i; done; typeset -p g"#,
                r#"typeset -i g=0
exit 0"#,
            ),
            (
                r#"f(){ ((g+=$1)); }; for i in {1..300}; do f $i; done; typeset -p g i"#,
                r#"typeset -i g=45150
typeset i=300
exit 0"#,
            ),
            (
                r#"repeat 300 ((n++)); typeset -p n"#,
                r#"typeset -i n=300
exit 0"#,
            ),
            (
                r#"i=0; while ((i++<300)); do ((c+=i)); done; typeset -p i c"#,
                r#"typeset i=301
typeset -i c=45150
exit 0"#,
            ),
            (
                r#"((z=16#ff)); for ((i=0;i<300;i++)); do ((z+=1)); done; echo $z"#,
                r#"16#22B
exit 0"#,
            ),
            (
                r#"((z=16#ff)); for ((i=0;i<300;i++)); do ((z+=1)); r=$z; done; echo $z $r"#,
                r#"16#22B 16#22B
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do ((h=(h*33+i)&0xffff)); done; echo $h; typeset -p h i"#,
                r#"16#22B2
typeset -i16 h=8882
typeset -i i=300
exit 0"#,
            ),
            (
                r#"h=1; for ((i=0;i<300;i++)); do ((h=(h*33+i)%0xffff)); done; echo $h; typeset -p h i"#,
                r#"24971
typeset h=24971
typeset -i i=300
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do if ((i>0x80)); then ((k=i%0x11)); k2=$k; fi; done; typeset -p k k2"#,
                r#"typeset -i16 k=10
typeset k2='16#A'
exit 0"#,
            ),
            (
                r#"f(){ ((g=$1%0x11)); r=$g; }; for ((i=0;i<300;i++)); do f $i; done; typeset -p g r"#,
                r#"typeset -i16 g=10
typeset r='16#A'
exit 0"#,
            ),
            (
                r#"f(){ local h=1; ((h=$1%0x11)); r=$h; }; for ((i=0;i<300;i++)); do f $i; done; typeset -p r"#,
                r#"typeset r=10
exit 0"#,
            ),
            (
                r#"f(){ local -i h=1; ((h=$1%0x11)); r=$h; }; for ((i=0;i<300;i++)); do f $i; done; typeset -p r"#,
                r#"typeset r='16#A'
exit 0"#,
            ),
            (
                r#"f(){ integer h; ((h=$1%0x11)); r=$h; }; for ((i=0;i<300;i++)); do f $i; done; typeset -p r"#,
                r#"typeset r='16#A'
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do if ((i>200)); then n=$i; ((n++)); fi; done; typeset -p n"#,
                r#"typeset n=300
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do if ((i>200)); then ((n++)); n=$i; fi; done; typeset -p n"#,
                r#"typeset -i n=299
exit 0"#,
            ),
            (
                r#"for ((i=0;i<300;i++)); do if ((i>290)); then ((n++)); fi; done; n=x; typeset -p n"#,
                r#"typeset -i n=0
exit 0"#,
            ),
            (
                r#"f(){ ((n++)); }; for ((i=0;i<300;i++)); do f; done; typeset -p n; n=x; echo $n"#,
                r#"typeset -i n=300
0
exit 0"#,
            ),
            (
                r#"integer z; for ((i=0;i<300;i++)); do z=$i+1; done; echo $z"#,
                r#"300
exit 0"#,
            ),
            (
                r#"((t=1.5)); for ((i=0;i<300;i++)); do ((t+=1)); done; echo $t"#,
                r#"301.5000000000
exit 0"#,
            ),
        ],
    );
}
