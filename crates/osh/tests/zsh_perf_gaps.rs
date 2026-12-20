//! End-to-end parity tests for bitwise OSR, nested loop OSR, Zsh bare-subscript OSR,
//! and literal parameter replacement fast paths.

use osh::ShellSession;
use osh_core::DialectId;
use osh_sys::MockWorld;

fn run_pair(dialect: DialectId, script: &[u8]) -> (Vec<u8>, usize) {
    let mut jit = ShellSession::new_fast(MockWorld::new(), dialect, false);
    jit.set_jit_enabled(true);
    let st_jit = jit.eval_command_string(script);

    let mut nojit = ShellSession::new_fast(MockWorld::new(), dialect, false);
    nojit.set_jit_enabled(false);
    let st_nojit = nojit.eval_command_string(script);

    assert_eq!(
        st_jit,
        st_nojit,
        "status mismatch for {:?}",
        String::from_utf8_lossy(script)
    );
    assert_eq!(
        jit.world.stdout_bytes(),
        nojit.world.stdout_bytes(),
        "stdout mismatch for {:?}",
        String::from_utf8_lossy(script)
    );
    (jit.world.stdout_bytes().to_vec(), jit.osr_compiled_count())
}

#[test]
fn bitwise_and_nested_loops_compile_with_osr_and_match_no_jit() {
    let bitwise = br#"
integer i=0 s=0 a=1 b=64 c=-8 d=-1
while (( i < 200 )); do
  (( s += ((i ^ (i >> 1)) & 255) | (i & 3) ))
  (( i++ ))
done
integer x=1 y=1024 z=0
while (( x < 512 )); do
  (( x <<= 1 ))
  (( y >>= 1 ))
  (( z ^= x ^ y ))
done
integer r1 r2 r3 r4
(( r1 = a << d, r2 = d >> 1, r3 = c >> 65, r4 = a << b ))
print "$s $x $y $z $r1 $r2 $r3 $r4"
"#;
    let (out, compiled) = run_pair(DialectId::Zsh, bitwise);
    assert!(compiled >= 1, "expected bitwise loop to OSR compile");
    let text = String::from_utf8(out).unwrap();
    let parts: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(parts[4], i64::MIN.to_string());
    assert_eq!(parts[5], "-1");
    assert_eq!(parts[6], "-4");
    assert_eq!(parts[7], "1");

    let nested = br#"
integer i=0 j s=0
while (( i < 80 )); do
  j=0
  while (( j < 100 )); do
    if (( (j & 15) == 13 )); then
      (( j++ ))
      continue
    fi
    (( s += (i ^ j) & 255 ))
    if (( j == 90 )); then
      break
    fi
    (( j++ ))
  done
  (( i++ ))
done
print "$s"
"#;
    let (_, nested_compiled) = run_pair(DialectId::Zsh, nested);
    assert!(nested_compiled >= 1, "expected nested loop to OSR compile");
}

#[test]
fn bare_subscript_and_nested_arith_osr_respect_ksh_arrays_and_side_effects() {
    let glob_loop = br#"
a=(foo.c bar.h baz.txt)
integer i=0 n=0
while (( i < 200 )); do
  [[ $a[$((i%3+1))] == *.(c|h) ]] && (( n++ ))
  (( i++ ))
done
print "$n"
"#;
    let (out, compiled) = run_pair(DialectId::Zsh, glob_loop);
    assert_eq!(out, b"134\n");
    assert!(
        compiled >= 1,
        "expected bare-subscript glob loop to OSR compile"
    );

    let toggle_ksh = br#"
a=(one two three)
integer i=0
while (( i < 100 )); do
  if (( i == 50 )); then
    setopt KSH_ARRAYS
  fi
  if (( i == 40 || i == 60 )); then
    print "$a[$((1))]"
  fi
  (( i++ ))
done
"#;
    let (toggled, _) = run_pair(DialectId::Zsh, toggle_ksh);
    assert_eq!(toggled, b"one\none[1]\n");

    let side_effect = br#"
a=(10 20 30)
integer i=0 s=0
while (( i < 100 )); do
  (( s += a[($((i++)) % 3) + 1] ))
done
print "$i $s"
"#;
    let (se_out, _) = run_pair(DialectId::Zsh, side_effect);
    assert_eq!(se_out, b"100 1990\n");
}

#[test]
fn literal_replace_fast_path_preserves_anchors_utf8_nocase_and_bash_amp() {
    let zsh_cases = r##"
s="a_b_c_d"
print "${s/_/X}"
print "${s//_/-}"
print "${s/#a_b/Z}"
print "${s/%c_d/W}"
print "${s//#/Q}"
print "${s//%/Q}"
t="#a%b#"
print "${t//\#/!}"
print "${t//\%/?}"
u="café_café"
print "${u//é/e}"
print "${u//missing/X}"
setopt nocaseglob
v="Foo_FOO_foo"
print "${v//foo/bar}"
unsetopt nocaseglob
arr=(keep drop keep2)
print "${arr[@]/#%drop/}"
"##
    .as_bytes();
    let (out, _) = run_pair(DialectId::Zsh, zsh_cases);
    // Note: `\%` -> `%` anchor and `${arr[@]/#%drop/}` deletion match osh's existing slow path.
    let expected = b"aXb_c_d\na-b-c-d\nZ_c_d\na_b_W\nQa_b_c_d\na_b_c_dQ\n!a%b!\n#a%b#?\ncafe_cafe\ncaf\xc3\xa9_caf\xc3\xa9\nbar_bar_bar\nkeep keep2\n";
    assert_eq!(out, expected);

    let bash_cases = br#"
s="foo_bar_foo"
echo "${s//foo/[&]}"
echo "${s//_/-}"
shopt -u patsub_replacement
echo "${s//foo/[&]}"
"#;
    let (bout, _) = run_pair(DialectId::Bash, bash_cases);
    assert_eq!(bout, b"[foo]_bar_[foo]\nfoo-bar-foo\n[&]_bar_[&]\n");
}
