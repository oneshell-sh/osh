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
    let mut failures = Vec::new();
    for &(script, expected) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_osh"))
            .args(["-fc", script])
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
