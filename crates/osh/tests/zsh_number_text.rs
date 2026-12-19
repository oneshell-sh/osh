#![forbid(unsafe_code)]

//! How Zsh shows numbers and stores them in text, with results recorded from Zsh 5.9.

mod recorded;

use recorded::check;

#[test]
fn bases_and_output_formats() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"integer z; ((z=16#ff)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"integer z; z=16#ff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"integer z; z=0xff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"((z=0xff)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"((z=8#17+1)); typeset -p z; echo $z"#,
                r#"typeset -i8 z=16
8#20
exit 0"#,
            ),
            (
                r#"((z=8#17+16#1)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=16
16#10
exit 0"#,
            ),
            (
                r#"((z=16#1+2)); ((z=8#17)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=15
16#F
exit 0"#,
            ),
            (
                r#"((w=1, z=16#1, v=3)); typeset -p z v w"#,
                r#"typeset -i16 z=1
typeset -i16 v=3
typeset -i w=1
exit 0"#,
            ),
            (
                r#"((z=2)); ((z=8#17)); typeset -p z; echo $z"#,
                r#"typeset -i8 z=15
8#17
exit 0"#,
            ),
            (
                r#"x=16#ff; ((z=x)); typeset -p z; echo $z"#,
                r#"typeset -i z=255
255
exit 0"#,
            ),
            (
                r#"z=5; ((z=16#ff)); typeset -p z; echo $z"#,
                r#"typeset z=255
255
exit 0"#,
            ),
            (
                r#"((z=[#16]255)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"((z=[##16]255)); typeset -p z; echo $z"#,
                r#"typeset -i-16 z=255
FF
exit 0"#,
            ),
            (
                r#"(([#16] z=255)); typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"(([##16] z=255)); typeset -p z; echo $z"#,
                r#"typeset -i-16 z=255
FF
exit 0"#,
            ),
            (
                r#"z=5; (([#16] z=255)); typeset -p z; echo $z"#,
                r#"typeset z='16#FF'
16#FF
exit 0"#,
            ),
            (
                r#"z=5; (([##16] z=255)); typeset -p z; echo $z"#,
                r#"typeset z=FF
FF
exit 0"#,
            ),
            (
                r#"integer z; (([##16] z=255)); typeset -p z; echo $z"#,
                r#"typeset -i z=255
255
exit 0"#,
            ),
            (
                r#"echo $(( z=[#16]255 )) $(( 1+[#2]5 )) $(( [#8] 3 + [#16] 10 ))"#,
                r#"16#FF 2#110 16#D
exit 0"#,
            ),
            (
                r#"echo $(( 3 [#16] )) ; echo n"#,
                r#"16#3
n
exit 0"#,
            ),
            (
                r#"echo $(( [#_3] 12345 )) $(( 1 + [#_] 12345 ))"#,
                r#"12_345 12_346
exit 0"#,
            ),
            (
                r#"((z=1./3)); echo $z "$z" ${(l:20:)z} ${#z}; ((z=0.1)); echo $((z)) $((z+1))"#,
                r#"0.3333333333 0.3333333333         0.3333333333 12
0.10000000000000001 1.1000000000000001
exit 0"#,
            ),
            (
                r#"((x=16#ff)); export x; env | grep ^x="#,
                r#"x=16#FF
exit 0"#,
            ),
            (
                r#"setopt cbases; ((z=16#ff)); echo $z"#,
                r#"0xFF
exit 0"#,
            ),
            (
                r#"((z=2#101)); echo $z $((z)) $((z+1)) ${z}x"#,
                r#"2#101 5 6 2#101x
exit 0"#,
            ),
            (
                r#"((z=-16#ff)); echo $z"#,
                r#"-16#FF
exit 0"#,
            ),
            (
                r#"((z=1 ? 2 : 16#3)); typeset -p z"#,
                r#"typeset -i16 z=2
exit 0"#,
            ),
            (
                r#"((z=1 || 16#3)); typeset -p z"#,
                r#"typeset -i16 z=1
exit 0"#,
            ),
            (
                r#"((z=255, [#16] 0)); typeset -p z"#,
                r#"typeset -i z=255
exit 0"#,
            ),
            (
                r#"((z=5, 16#1)); typeset -p z"#,
                r#"typeset -i z=5
exit 0"#,
            ),
            (
                r#"((16#1, z++)); typeset -p z"#,
                r#"typeset -i16 z=1
exit 0"#,
            ),
            (
                r#"((z=0b11)); typeset -p z; echo $z"#,
                r#"typeset -i2 z=3
2#11
exit 0"#,
            ),
            (
                r#"((z=10#11)); typeset -p z; echo $z"#,
                r#"typeset -i10 z=11
11
exit 0"#,
            ),
            (
                r#"((z=10#11)); ((z=16#11)); typeset -p z; echo $z"#,
                r#"typeset -i10 z=17
17
exit 0"#,
            ),
            (
                r#"typeset -i 10 z; ((z=16#11)); typeset -p z; echo $z"#,
                r#"typeset -i10 z=17
17
exit 0"#,
            ),
            (
                r#"typeset -i z=16#ff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"typeset -i z=3; z=16#ff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"typeset -i z=3; let z=16#ff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=255
16#FF
exit 0"#,
            ),
            (
                r#"typeset -i z=3; z+=16#ff; typeset -p z; echo $z"#,
                r#"typeset -i16 z=258
16#102
exit 0"#,
            ),
            (
                r#"((z=$((16#ff)))); typeset -p z"#,
                r#"typeset -i z=255
exit 0"#,
            ),
            (
                r#"((z=abs(16#2))); zmodload zsh/mathfunc; ((z=abs(16#2))); typeset -p z"#,
                r#"typeset -i z=2
unknown function: abs
exit 0"#,
            ),
            (
                r#"z=5; (([#16] z=2.5)); typeset -p z"#,
                r#"typeset z='16#2'
exit 0"#,
            ),
            (
                r#"z=5; (([#_3] z=12345)); typeset -p z"#,
                r#"typeset z=12_345
exit 0"#,
            ),
            (
                r#"(([#_3] z=12345)); typeset -p z; echo $z"#,
                r#"typeset -i z=12345
12345
exit 0"#,
            ),
            (
                r#"z=5; (([#_3] z=12345.5)); typeset -p z"#,
                r#"typeset z=12_345.5
exit 0"#,
            ),
            (
                r#"(([#16] z=2.5)); typeset -p z; echo $z"#,
                r#"typeset -F z=2.5000000000
2.5000000000
exit 0"#,
            ),
            (
                r#"float z; (([#16] z=2.5)); typeset -p z; echo $z"#,
                r#"typeset -E z=2.500000000e+00
2.500000000e+00
exit 0"#,
            ),
            (
                r#"echo $(( [#16] 2.5 )) $(( [#1] 2 ))"#,
                r#"invalid base (must be 2 to 36 inclusive): 1
exit 1"#,
            ),
            (
                r#"echo $(( [#40] 2 )); echo n"#,
                r#"invalid base (must be 2 to 36 inclusive): 40
exit 1"#,
            ),
            (
                r#"echo $(( [#a] 2 )); echo n"#,
                r#"bad output format specification
exit 1"#,
            ),
            (
                r#"echo $(( 255 + 0 [#16] + 1))"#,
                r#"16#100
exit 0"#,
            ),
            (
                r#"echo $(( (255 [##16]) + 1))"#,
                r#"100
exit 0"#,
            ),
            (
                r#"echo $(( [#16] [#8] 9 )) $(( [#16_2] 65535 ))"#,
                r#"8#11 16#FF_FF
exit 0"#,
            ),
            (
                r#"setopt posixidentifiers; ((z=16#ff)); typeset -p z"#,
                r#"typeset z=255
exit 0"#,
            ),
            (
                r#"echo $(( [#] 255 ))"#,
                r#"bad output format specification
exit 1"#,
            ),
            (
                r#"echo $(( [##] 255 ))"#,
                r#"bad output format specification
exit 1"#,
            ),
            (
                r#"echo $(( [#16_] 1048575 ))"#,
                r#"16#FF_FFF
exit 0"#,
            ),
            (
                r#"echo $(( [#16_0] 1048575 ))"#,
                r#"16#FFFFF
exit 0"#,
            ),
            (
                r#"echo $(( [#_0] 1048575 ))"#,
                r#"1048575
exit 0"#,
            ),
            (
                r#"echo $(( [#-16] 255 ))"#,
                r#"bad output format specification
exit 1"#,
            ),
            (
                r#"echo $(( [# 16] 255 ))"#,
                r#"bad output format specification
exit 1"#,
            ),
            (
                r#"echo $(( [#10] 255 )) $(( [##10] 255 ))"#,
                r#"255 255
exit 0"#,
            ),
            (
                r#"z=5; setopt cbases; (([#16] z=255)); echo $z; ((y=0x10)); echo $y"#,
                r#"0xFF
0x10
exit 0"#,
            ),
            (
                r#"((z=16#ff)); z=10; echo $z; integer y=z; echo $y"#,
                r#"16#A
10
exit 0"#,
            ),
            (
                r#"((z=16#ff)); x=$z; echo $((x+1)) $((z+1)) $(($z+1))"#,
                r#"256 256 256
exit 0"#,
            ),
            (
                r#"typeset -i8 o; ((o=16#ff)); echo $o"#,
                r#"8#377
exit 0"#,
            ),
            (
                r#"typeset -i o; (([#8] o=9)); echo $o"#,
                r#"9
exit 0"#,
            ),
            (
                r#"((z=-3)); echo $z ${#z} ${z#-}"#,
                r#"-3 2 3
exit 0"#,
            ),
        ],
    );
}

#[test]
fn characters_of_strings() {
    check(
        "--dialect=zsh",
        &[
            (
                r#"a=(1 2 3); ((a[2]=0.5)); typeset -p a"#,
                r#"typeset -a a=( 1 0.5 3 )
exit 0"#,
            ),
            (
                r#"((a[2]=0.5)); typeset -p a"#,
                r#"typeset -a a=( '' 0.5 )
exit 0"#,
            ),
            (
                r#"a=hello; ((a[2]=0.5)); typeset -p a"#,
                r#"typeset a=h0.5llo
exit 0"#,
            ),
            (
                r#"a=hello; ((a[-9]=7)); typeset -p a"#,
                r#"typeset a=7hello
exit 0"#,
            ),
            (
                r#"a=hello; ((a[-5]=7)); typeset -p a"#,
                r#"typeset a=7ello
exit 0"#,
            ),
            (
                r#"a=hello; ((a[9]=7)); typeset -p a"#,
                r#"typeset a=hello7
exit 0"#,
            ),
            (
                r#"a=; ((a[1]=7)); typeset -p a"#,
                r#"typeset a=7
exit 0"#,
            ),
            (
                r#"a=; ((a[3]=7)); typeset -p a"#,
                r#"typeset a=7
exit 0"#,
            ),
            (
                r#"typeset a; ((a[3]=7)); typeset -p a"#,
                r#"typeset a=7
exit 0"#,
            ),
            (
                r#"a=567; echo $((a[2]+=1)) $a; echo $((a[2]*=3)) $a"#,
                r#"7 577
21 5217
exit 0"#,
            ),
            (
                r#"a=567; echo $((a[2]++)) $((++a[2])) $a"#,
                r#"6 8 587
exit 0"#,
            ),
            (
                r#"a=567; let 'a[2]=9'; echo $a"#,
                r#"597
exit 0"#,
            ),
            (
                r#"float f=2.5; ((f[2]=9)); typeset -p f"#,
                r#"typeset -E f=9.000000000e+00
exit 0"#,
            ),
            (
                r#"float f=2.5; ((f[1]+=9)); typeset -p f"#,
                r#"typeset -E f=1.150000000e+01
exit 0"#,
            ),
            (
                r#"integer i=13; ((i[2]+=1)); typeset -p i"#,
                r#"typeset -i i=14
exit 0"#,
            ),
            (
                r#"integer i=13; echo $((i[2])) $((i[1]))"#,
                r#"13 13
exit 0"#,
            ),
            (
                r#"a=13; ((a[0]=7)); echo no"#,
                r#"no
a: assignment to invalid subscript range
exit 0"#,
            ),
            (
                r#"a=13; setopt ksharrays; ((a[0]=7)); typeset -p a; ((a[-1]=8)); typeset -p a"#,
                r#"typeset a=73
typeset a=78
exit 0"#,
            ),
            (
                r#"a=13; setopt kshzerosubscript; ((a[0]=7)); typeset -p a"#,
                r#"typeset a=73
exit 0"#,
            ),
            (
                r#"x=5; : ${a[((q=3))]}; typeset -p q"#,
                r#"typeset -i q=3
exit 0"#,
            ),
            (
                r#"a=(1 2 3); echo $a[q=2]; typeset -p q"#,
                r#"2
typeset -i q=2
exit 0"#,
            ),
            (
                r#"a=(1 2 3); ((a[16#2]=5, z=3)); typeset -p a z"#,
                r#"typeset -a a=( 1 5 3 )
typeset -i z=3
exit 0"#,
            ),
            (
                r#"a=(1 2 3); ((z=a[16#2])); typeset -p a z"#,
                r#"typeset -a a=( 1 2 3 )
typeset -i z=2
exit 0"#,
            ),
            (
                r#"a=(1 2); (([#16] a[1]=255)); typeset -p a"#,
                r#"typeset -a a=( '16#FF' 2 )
exit 0"#,
            ),
            (
                r#"(([#16] a[1]=255)); typeset -p a"#,
                r#"typeset -a a=( '16#FF' )
exit 0"#,
            ),
            (
                r#"typeset -A a; (([#16] a[k]=255)); typeset -p a"#,
                r#"typeset -A a=( [k]='16#FF' )
exit 0"#,
            ),
            (
                r#"((z=2)); z[1]=5; typeset -p z"#,
                r#"typeset -i z=5
exit 0"#,
            ),
            (
                r#"((z=2)); z[3]=5; typeset -p z"#,
                r#"typeset -i z=5
exit 0"#,
            ),
            (
                r#"((z=12)); echo ${z[1]} ${z:0:1} ${#z} ${z/1/x}"#,
                r#"1 1 2 x2
exit 0"#,
            ),
            (
                r#"a=abc; ((a[2,3]=7)); typeset -p a"#,
                r#"typeset a=a7
exit 0"#,
            ),
            (
                r#"a=abcd; a[2]=XY; typeset -p a"#,
                r#"typeset a=aXYcd
exit 0"#,
            ),
            (
                r#"a=12; i=1; ((a[i++]=9)); typeset -p a i"#,
                r#"typeset a=92
typeset i=2
exit 0"#,
            ),
            (
                r#"a=(12 34); ((a[1]=9)); typeset -p a"#,
                r#"typeset -a a=( 9 34 )
exit 0"#,
            ),
            (
                r#"a=12; ((a[1]=-5)); typeset -p a"#,
                r#"typeset a=-52
exit 0"#,
            ),
            (
                r#"a=12; ((a[1]=0x1f)); typeset -p a"#,
                r#"typeset a=312
exit 0"#,
            ),
            (
                r#"a=12; (([#16] a[1]=31)); typeset -p a"#,
                r#"typeset a='16#1F2'
exit 0"#,
            ),
            (
                r#"a=12; ((a[1]=1.0/3)); typeset -p a"#,
                r#"typeset a=0.333333333333333312
exit 0"#,
            ),
            (
                r#"typeset -r a=12; ((a[1]=1)); typeset -p a"#,
                r#"typeset -r a=12
read-only variable: a
exit 0"#,
            ),
            (
                r#"typeset -l a=AB; ((a[1]=1)); typeset -p a"#,
                r#"typeset -l a=1B
exit 0"#,
            ),
            (
                r#"export a=12; ((a[1]=5)); typeset -p a"#,
                r#"export a=52
exit 0"#,
            ),
            (
                r#"f(){ local a=12; ((a[1]=5)); typeset -p a; }; f"#,
                r#"typeset a=52
exit 0"#,
            ),
            (
                r#"a=12; ((a[1]=5, a[2]=6)); typeset -p a"#,
                r#"typeset a=56
exit 0"#,
            ),
            (
                r#"a=12; ((a[2]=a[1]=7)); typeset -p a"#,
                r#"typeset a=77
exit 0"#,
            ),
            (
                r#"a=12345; ((a[1]++,a[3]--,a[5]+=10)); typeset -p a"#,
                r#"typeset a=222415
exit 0"#,
            ),
            (
                r#"a=0000; for ((i=1;i<=4;i++)); do ((a[i]=i)); done; echo $a"#,
                r#"1234
exit 0"#,
            ),
            (
                r#"a=567; echo $((a[2,3]))"#,
                r#"67
exit 0"#,
            ),
            (
                r#"a=(5 6 7); echo $((a[2,3]))"#,
                r#"bad math expression: operator expected at `7'
exit 1"#,
            ),
            (
                r#"a=567; ((a[2,3]+=1)); echo $a"#,
                r#"568
exit 0"#,
            ),
            (
                r#"a=(1 2 3); ((a[2,3]=9)); echo $a"#,
                r#"1 9
exit 0"#,
            ),
            (
                r#"a=(1 2); setopt kshzerosubscript; ((a[0]=7)); echo $a"#,
                r#"7 2
exit 0"#,
            ),
            (
                r#"integer i=13; i[2]=9; echo $i"#,
                r#"9
exit 0"#,
            ),
            (
                r#"float f=1.5; echo $((f[1])) $((f[3]))"#,
                r#"1.5 1.5
exit 0"#,
            ),
            (
                r#"a=(1 2); ((a[1]=1.5)); (([#8] a[2]=9.5)); echo $a"#,
                r#"1.5 8#11
exit 0"#,
            ),
            (
                r#"((z=3)); (( z[2]=4 )); typeset -p z"#,
                r#"typeset -i z=4
exit 0"#,
            ),
            (
                r#"integer i=13; i[2]=9; echo $i; i[2]=3+4; echo $i; i[9]=1; echo $i"#,
                r#"9
7
1
exit 0"#,
            ),
            (
                r#"float i=13; i[2]=9; echo $i"#,
                r#"9.000000000e+00
exit 0"#,
            ),
        ],
    );
}
