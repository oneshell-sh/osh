#![forbid(unsafe_code)]

//! Regression tests for Wave 1 JIT & OSR soundness fixes:
//! 1. Sparse/0-based `ArrayGet` deopt must not corrupt in-place `AssocSet` mutations.
//! 2. Whole-function JIT `return N` must mask to `& 0xff` in Bash/POSIX and stay unmasked in Zsh.
//! 3. OSR loops and whole-function JIT must honor Bash `shopt -s nocasematch` across toggles.
//! 4. Whole-function JIT in Bash must bail out when `local` shadows an outer `readonly` variable.

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

#[derive(Eq, PartialEq, Debug)]
struct RunOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_osh(args: &[&str], script: &str, no_jit: bool) -> RunOutput {
    let mut cmd = Command::new(OSH_BIN);
    if no_jit {
        cmd.env("OSH_NO_JIT", "1");
    }
    let out = cmd.args(args).arg(script).output().expect("run osh");
    RunOutput {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn assert_parity(args: &[&str], script: &str, expected_stdout: &str, expected_code: i32) {
    let jit = run_osh(args, script, false);
    let tier1 = run_osh(args, script, true);
    assert_eq!(
        jit, tier1,
        "JIT vs OSH_NO_JIT=1 mismatch for {args:?} script:\n{script}\njit={jit:?}\ntier1={tier1:?}"
    );
    assert_eq!(
        jit.stdout, expected_stdout,
        "unexpected stdout for {args:?} script:\n{script}\njit={jit:?}"
    );
    assert_eq!(
        jit.code, expected_code,
        "unexpected exit code for {args:?} script:\n{script}\njit={jit:?}"
    );
}

#[test]
fn sparse_array_get_deopt_preserves_assoc_array_loop() {
    let script = r#"
declare -A m
arr=([0]=a [5]=b)
m[k]=""
i=0
idx=0
while (( i < 100 )); do
    (( i++ ))
    m[k]="${m[k]}x"
    if (( i == 80 )); then
        (( idx = -99 ))
    else
        (( idx = 0 ))
    fi
    v="${arr[idx]}"
done
echo "len=${#m[k]} i=$i"
"#;
    assert_parity(&["bash", "-c"], script, "len=100 i=100\n", 0);
}

#[test]
fn sparse_array_get_deopt_preserves_assoc_array_func() {
    let script = r#"
declare -A m
arr=([0]=a [5]=b)
idx=0
f() {
    m[k]="${m[k]}x"
    v="${arr[idx]}"
}
i=0
while (( i < 25 )); do
    f
    (( i++ ))
done
m[k]=""
idx=-99
f
echo "m[k]=${m[k]} len=${#m[k]}"
"#;
    assert_parity(&["bash", "-c"], script, "m[k]=x len=1\n", 0);
}

#[test]
fn dense_to_sparse_array_get_deopt_preserves_assoc_array_func() {
    let script = r#"
declare -A m
arr=(a b)
idx=0
f() {
    m[k]="${m[k]}x"
    v="${arr[idx]}"
}
i=0
while (( i < 25 )); do
    f
    (( i++ ))
done
m[k]=""
arr[5]=c
idx=-99
f
echo "m[k]=${m[k]} len=${#m[k]}"
"#;
    assert_parity(&["bash", "-c"], script, "m[k]=x len=1\n", 0);
}

#[test]
fn func_jit_return_masking_bash_posix_and_zsh() {
    let bash_script = r#"
f_neg() { return -1; }
f_257() { return 257; }
f_256() { return 256; }
i=0
while (( i < 25 )); do
    f_neg; s1=$?
    f_257; s2=$?
    f_256; s3=$?
    (( i++ ))
done
ok=0
i=0
while (( i < 40 )); do
    if f_256; then (( ok++ )); fi
    (( i++ ))
done
echo "neg=$s1 r257=$s2 r256=$s3 ok=$ok"
"#;
    assert_parity(
        &["bash", "-c"],
        bash_script,
        "neg=255 r257=1 r256=0 ok=40\n",
        0,
    );
    let posix_script = r#"
f_neg() { return -1; }
f_257() { return 257; }
f_256() { return 256; }
i=0
while [ "$i" -lt 25 ]; do
    f_neg; s1=$?
    f_257; s2=$?
    f_256; s3=$?
    i=$((i + 1))
done
ok=0
i=0
while [ "$i" -lt 40 ]; do
    if f_256; then ok=$((ok + 1)); fi
    i=$((i + 1))
done
echo "neg=$s1 r257=$s2 r256=$s3 ok=$ok"
"#;
    assert_parity(
        &["sh", "-c"],
        posix_script,
        "neg=255 r257=1 r256=0 ok=40\n",
        0,
    );
    assert_parity(
        &["dash", "-c"],
        posix_script,
        "neg=255 r257=1 r256=0 ok=40\n",
        0,
    );

    let zsh_script = r#"
f_neg() { return -1; }
f_257() { return 257; }
i=0
while (( i < 25 )); do
    f_neg; s1=$?
    f_257; s2=$?
    (( i++ ))
done
echo "neg=$s1 r257=$s2"
"#;
    assert_parity(&["zsh", "-f", "-c"], zsh_script, "neg=-1 r257=257\n", 0);
}

#[test]
fn jit_respects_bash_nocasematch_and_toggle_after_warmup() {
    let func_script = r#"
f_cond() {
    if [[ "$1" == "FOO" ]]; then return 0; fi
    return 1
}
f_bracket() {
    if [ "$1" = "FOO" ]; then return 0; fi
    return 1
}
i=0
c1=0; b1=0
while (( i < 25 )); do
    if f_cond "foo"; then (( c1++ )); fi
    if f_bracket "foo"; then (( b1++ )); fi
    (( i++ ))
done
shopt -s nocasematch
i=0
c2=0; b2=0
while (( i < 25 )); do
    if f_cond "foo"; then (( c2++ )); fi
    if f_bracket "foo"; then (( b2++ )); fi
    (( i++ ))
done
shopt -u nocasematch
i=0
c3=0; b3=0
while (( i < 25 )); do
    if f_cond "foo"; then (( c3++ )); fi
    if f_bracket "foo"; then (( b3++ )); fi
    (( i++ ))
done
echo "off:$c1,$b1 on:$c2,$b2 off2:$c3,$b3"
"#;
    assert_parity(
        &["bash", "-c"],
        func_script,
        "off:0,0 on:25,0 off2:0,0\n",
        0,
    );

    // Pre-existing Tier-1 bug in `crates/osh-vm/src/vm/step.rs:588`: Tier-1 `case` ignores
    // `bash_nocasematch()`; assert JIT itself matches Bash 5.3 across nocasematch toggles.
    let case_script = r#"
f_case() {
    case "$1" in
        FOO) return 0 ;;
        *) return 1 ;;
    esac
}
i=0; k1=0
while (( i < 25 )); do
    if f_case "foo"; then (( k1++ )); fi
    (( i++ ))
done
shopt -s nocasematch
i=0; k2=0
while (( i < 25 )); do
    if f_case "foo"; then (( k2++ )); fi
    (( i++ ))
done
shopt -u nocasematch
i=0; k3=0
while (( i < 25 )); do
    if f_case "foo"; then (( k3++ )); fi
    (( i++ ))
done
echo "off:$k1 on:$k2 off2:$k3"
"#;
    let case_jit = run_osh(&["bash", "-c"], case_script, false);
    assert_eq!(case_jit.code, 0);
    assert_eq!(case_jit.stdout, "off:0 on:25 off2:0\n");

    let loop_script = r#"
x="foo"
i=0
hits=0
while (( i < 50 )); do
    if [[ "$x" == "FOO" ]]; then (( hits++ )); fi
    (( i++ ))
done
shopt -s nocasematch
i=0
hits_on=0
while (( i < 50 )); do
    if [[ "$x" == "FOO" ]]; then (( hits_on++ )); fi
    (( i++ ))
done
shopt -u nocasematch
i=0
hits_off=0
while (( i < 50 )); do
    if [[ "$x" == "FOO" ]]; then (( hits_off++ )); fi
    (( i++ ))
done
echo "off=$hits on=$hits_on off2=$hits_off"
"#;
    assert_parity(&["bash", "-c"], loop_script, "off=0 on=50 off2=0\n", 0);
}

#[test]
fn func_jit_bails_on_bash_local_shadowing_outer_readonly() {
    let always_ro = r#"
readonly x=1
f() {
    local x=2
    r=$x
}
i=0
while (( i < 25 )); do
    f
    (( i++ ))
done
echo "done=$x r=$r"
"#;
    let jit = run_osh(&["bash", "-c"], always_ro, false);
    let tier1 = run_osh(&["bash", "-c"], always_ro, true);
    assert_eq!(jit, tier1);
    assert_eq!(
        jit.stderr.lines().count(),
        25,
        "expected 25 readonly errors, got stderr:\n{}",
        jit.stderr
    );
    assert!(jit.stderr.contains("readonly variable"));

    let always_ro_int = r#"
readonly n=1
f() {
    local -i n=2
    r=$n
}
i=0
while (( i < 25 )); do
    f
    (( i++ ))
done
echo "done=$n r=$r"
"#;
    let jit_int = run_osh(&["bash", "-c"], always_ro_int, false);
    let tier1_int = run_osh(&["bash", "-c"], always_ro_int, true);
    assert_eq!(jit_int, tier1_int);
    assert_eq!(
        jit_int.stderr.lines().count(),
        25,
        "expected 25 readonly errors, got stderr:\n{}",
        jit_int.stderr
    );

    let late_ro = r#"
f() {
    local x=2
    r=$x
}
i=0
while (( i < 20 )); do
    f
    (( i++ ))
done
readonly x=1
i=0
while (( i < 5 )); do
    f
    (( i++ ))
done
echo "done=$x r=$r"
"#;
    let jit_late = run_osh(&["bash", "-c"], late_ro, false);
    let tier1_late = run_osh(&["bash", "-c"], late_ro, true);
    assert_eq!(jit_late, tier1_late);
    assert_eq!(
        jit_late.stderr.lines().count(),
        5,
        "expected 5 readonly errors after late readonly, got stderr:\n{}",
        jit_late.stderr
    );
    assert!(jit_late.stderr.contains("readonly variable"));
}
