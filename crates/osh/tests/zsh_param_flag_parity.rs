#![forbid(unsafe_code)]

//! `${(...)name}` flags form a set that is applied in one fixed order. Expected values were
//! recorded from Zsh 5.9.2; scripts that fail also record the message.

use std::process::Command;

#[test]
fn flags_match_zsh() {
    let cases: &[(&str, &str)] = &[
        (
            "a=x; n=3; print -r -- ${(l:n+1:)a}X ${(l:$((n+1)):)a}X ${(l:${n}4:)a}X",
            "   xX    xX                                  xX",
        ),
        ("a=x; print -r -- ${(l::)a}X", "xX"),
        ("a=x; print -r -- ${#${(l:4294967299:)a}}X", "3X"),
        (
            "a=ab; print -r -- ${(l:0:r:4::.:)a}X ${(l:1:r:1:)a}X ${(l:5::x::yz:)a}X",
            "ab..X abX xyzabX",
        ),
        (
            "a=x; print -r -- ${(l:3::-:r:3::+:)a} ${(r:3::+:l:3::-:)a}",
            "---x++ ---x++",
        ),
        (
            "a=x; print -r -- ${(l:3:)(U)a}; echo no",
            "osh: bad substitution",
        ),
        (
            "print -r -- ${(y)a}",
            "osh: error in flags near position 4 in '${(y)a}'",
        ),
        (
            "print -r -- ${(j)a}",
            "osh: error in flags near position 5 in '${(j)a}'",
        ),
        (
            "a=abc; print -r -- ${(qqqqq)a}",
            "osh: error in flags near position 8 in '${(qqqqq)a}'",
        ),
        (
            "a=abc; print -r -- ${(q-q)a}",
            "osh: error in flags near position 6 in '${(q-q)a}'",
        ),
        (
            "a='x:y'; print -rl -- ${(Us.:.)a} ${(s.:.U)a} ${(s.:.j.-.)a} ${(j.-.s.:.)a}",
            "X
Y
X
Y
x
y
x
y",
        ),
        ("a='$b'; b='p q'; print -r -- ${(eq)a} ${(qe)a}", "$b $b"),
        (
            "a='a%%b c'; print -r -- ${(%q)a} ${(q%)a}",
            r"a%b\ c a%b\ c",
        ),
        (
            "a='b a b'; print -rl -- ${(uoz)a} ${(zou)a}",
            "a
b
a
b",
        ),
        (
            "a=(c a b a); print -r -- ${(ou)a} ${(uo)a} ${(OuU)a} ${(Uol:3:)a}X",
            "a b c a b c C B A   A   A   B   CX",
        ),
        ("a='a b'; print -r -- ${(qQ)a} ${(Qq)a}", "a b a b"),
        (
            "a=abc; print -r -- ${(LU)a} ${(UL)a} ${(UC)a} ${(CU)a} ${(CL)a}",
            "ABC abc Abc ABC abc",
        ),
        (
            "a=(1 2 3); print -r -- ${(a)a} ${(Oa)a} ${(oa)a} ${(Oan)a}",
            "1 2 3 3 2 1 1 2 3 3 2 1",
        ),
        (
            r"a=(1 2); s=XY; print -r -- ${(pj:$s:)a} ${(pj:a$s:)a} ${(pj:\n:)a}",
            "1XY2 1a$s2 1
2",
        ),
        (
            "a=abcabc; print -r -- ${(M)a#a} ${(R)a#a} ${(B)a#a} ${(BE)a#a} ${(BEN)a#a} ${(MR)a#a} ${(SM)a%b?}",
            "a bcabc 1 1 2 1 2 1 a bcabc bc",
        ),
        (
            "a=abcabc; print -r -- ${(SMI:2:)a#b?} ${(SBI:2:)a#b?} ${(SI:3:)a#b?}",
            "bc 5 abcabc",
        ),
        (
            "a=abc; print -r -- ${(SI:2:)a/b/X} ${(I:2:)${:-abab}/b/X}",
            "abc abaX",
        ),
        (
            r#"a=(aa bb); print -r -- ${(M)a:#a*} ${(R)a:#a*} "${(M)a:#a*}" "${(@M)a:#a*}""#,
            "aa bb aa bb aa",
        ),
        (
            r#"a=(a b c d); print -rl -- "${a[@]:1:2}" "${(@)a:1:2}" "${a:1:2}""#,
            "b
c
b
c
b c",
        ),
        (
            "a=abcdef; print -r -- ${(U)a:1:2} ${(l:4:)a:1:2}X ${a[2,5]:1:2}",
            "BC   bcX cd",
        ),
        (
            r#"a=(a b a); b=(a); print -rl -- "${(o)a:|b}" "${(o)a:^b}""#,
            "a b a
a
a b a",
        ),
        (
            r#"typeset -A h=(b 1 a 2); print -rl -- ${(ok)h} ${(kOv)h} "${(@ok)h}""#,
            "a
b
b
a
2
1
a
b",
        ),
        (
            r#"typeset -A h=(a 1 b 2); print -r -- ${(okv)h:#a} ${(ok)h:0:1} "${#${(@kv)h:#a}}""#,
            "1 2 b a 3",
        ),
        (
            r"a=$'x\'\ty\e\x01'; print -r -- ${(q)a} ${(qqqq)a} ${(q+)a} ${(V)${(q-)a}}",
            r"x\'$'\t'y$'\033'$'\001' $'x\'\ty\033\001' $'x\'\ty\C-[\C-A' x\''\ty^[^A'",
        ),
        (
            "setopt nounset; print -r -- ${(l:3:)unset}X",
            "osh: unset: parameter not set",
        ),
        (
            "a=(1 2); print -r -- ${(t)a} ${(tU)a} ${(tl:8:)a}X",
            "array ARRAY    arrayX",
        ),
        (
            r"a=x; print -r -- ${(q)a:t} ${(g:o:):-'\101'} ${(g:c:):-'^A'} | cat -v",
            "x A ^A",
        ),
    ];
    check(cases);
}

#[test]
fn text_held_in_values_expands_like_zsh() {
    check(&[
        (
            r#"a="x y"; s="a \"\$a\" \\\$a \\\" '\$a' \$(echo 1 2) \${a:-\"q w\"} \`echo 3 4\` \$[1+2] \$ * ~"; print -rl -- ${(e)s} -- "${(e)s}""#,
            r#"a "x y" $a \" 'x y' 1
2 x y 3
4 3 $ * ~
--
a "x y" $a \" 'x y' 1 2 x y 3 4 3 $ * ~"#,
        ),
        (r#"s='$((1+2))x'; print -r -- ${(e)s} "${(e)s}""#, "3x 3x"),
        (
            r#"a=(1 2 3); s='<$a>'; print -rl -- ${(e)s} "${(e)s}""#,
            r"<1
2
3>
<1 2 3>",
        ),
        (
            r#"a=(1 2 3); s='<$a[2]>'; print -rl -- ${(e)s} "${(e)s}""#,
            r"<2>
<2>",
        ),
        (
            r#"a=(1 2 3); s='$a'; print -rl -- ${(e)s} "${(e)s}""#,
            r"1
2
3
1 2 3",
        ),
        (
            r#"a=(1 '' 3); s='$a'; print -rl -- ${(e)s} "${(e)s}" ${(e)=s}"#,
            r"1
3
1  3
1
3",
        ),
        (
            r#"s='a\nb\\n\$x'; print -rl -- ${(e)s} "${(e)s}""#,
            r"a\nb\n$x
a\nb\n$x",
        ),
        (
            r#"s='$(print "a  b")|$(print -l c d)'; print -rl -- ${(e)s} "${(e)s}""#,
            r"a
b|c
d
a  b|c
d",
        ),
        (
            "s='$a${b}'; a=1 b=2; t=(${(e)s} ${(e)s}); print $#t $t",
            "2 12 12",
        ),
        (
            r#"arr=('$a x' '`echo b c`' '$(echo)'); a="1 2"; print -rl -- ${(e)arr} - "${(e)arr}" - "${(@e)arr}""#,
            r"1 2 x
b
c
-
1 2 x b c 
-
1 2 x
b
c",
        ),
        (
            "typeset -A h=(k '$a'); a=7; print -r -- ${(e)h} ${(ekv)h}",
            "7 k 7",
        ),
        (
            "a=*; s='$a'; cd /; print -r -- ${(e)s} ${~${(e)s}}",
            "* app bin boot core.430398 core.437697 core.45 core.49 core.7464 dev etc fastboot home lib lib64 lost+found mnt opt proc root run sbin srv sys tmp usr var",
        ),
        (r"s='$(echo \*)'; cd /; print -r -- ${(e)s}", "*"),
        (
            "s='${(U)a} ${a/x/y} ${#a}'; a=xx; print -r -- ${(e)s}",
            "XX yx 2",
        ),
        (
            r#"s='\`x\` \" \a'; print -r -- ${(e)s} "${(e)s}""#,
            r#"`x` \" \a `x` \" \a"#,
        ),
        (
            "s='<(echo x) =(echo y) ~root {a,b}'; print -r -- ${(e)s}",
            "<(echo x) =(echo y) ~root {a,b}",
        ),
        (
            r#"setopt shwordsplit; a="1 2"; s='x$a'; print -rl -- ${(e)s} "${(e)s}""#,
            r"x1
2
x1 2",
        ),
        (
            "setopt extendedglob; a='b c'; s='$a'; x=foo; print -r -- ${(e)x:s/foo/$a/}; print -r -- ${x/foo/${(e)s}}",
            r"b c
b c",
        ),
        (
            "a='$b' b='$c' c=3; print -r -- ${(e)a} ${(ee)a} ${(e)${(e)a}}",
            "$c $c 3",
        ),
        (
            r#"s='${(q)a}'; a='1 2'; print -r -- ${(e)s} "${(e)s}" "${(qe)s}" ${(qe)s}"#,
            r"1\ 2 1\ 2 $\{\(q\)a\} $\{\(q\)a\}",
        ),
        (
            "PS=','; a=(1 2); sep='$PS'; print -r -- ${(pj:$PS:)a} ${(j:$PS:)a}",
            "1,2 1$PS2",
        ),
        ("s='$(exit 3)'; x=${(e)s}; echo $?", "3"),
        (
            r#"f() { s='$1'; print -r -- ${(e)s} "${(e)s}"; }; f 'a b'"#,
            "a b a b",
        ),
        (
            "s='${a::=5}$a'; print -r -- ${(e)s}; print $a",
            r"55
5",
        ),
        (r#"s='$((x=4))$x'; print -r -- "${(e)s}" $x"#, "44 4"),
        (
            r#"s='"a b" c'; print -rl -- ${(e)s}; s='$x"a b" c'; print -rl -- ${(e)s}"#,
            r#""a b" c
"a b" c"#,
        ),
        (
            r"s=$'$x\n\\\nz'; print -rl -- ${(e)s}",
            r"
z",
        ),
        (
            r#"setopt promptsubst; a='1 2'; s='$a-$(echo q)'; print -r -- ${(%%)s} "${(%%)s}""#,
            "1 2-q 1 2-q",
        ),
    ]);
}

fn check(cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for &(script, expected) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_osh"))
            .args(["-fc", script])
            .current_dir("/")
            .output()
            .expect("run osh");
        let got = [out.stdout, out.stderr].concat();
        let got = String::from_utf8_lossy(&got);
        if got.trim_end_matches('\n') != expected {
            failures.push(format!("{script}\n  got={got:?}\n  expected={expected:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
