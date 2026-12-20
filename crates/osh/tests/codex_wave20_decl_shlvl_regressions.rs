//! Regression tests for Wave 20-2 Codex adversarial review findings:
//! - High #6: Compound declaration (`declare -a ...`) negative subscript validation and bounded
//!   dense array length checks (no silent index-0 clobber, no unbounded `Vec::resize` OOM/panic).
//! - Medium #8: Multiline `-c` command tail-exec `SHLVL` decrement parity with `/usr/bin/zsh`.

use std::process::{Command, Stdio};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};
const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};

fn run_shell_full(bin: &str, args: &[&str], extra_env: &[(&str, &str)]) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run shell");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

#[test]
fn wave20_bash_decl_negative_subscript_validation() {
    // Out-of-range negative subscript on empty array: must reject cleanly without clobbering index 0.
    let (o_out, o_err, o_rc) = run_shell_full(
        OSH_BIN,
        &[
            "--dialect",
            "bash",
            "-c",
            "declare -a a=([-1]=x)\necho \"rc=$? len=${#a[@]} a0=${a[0]-unset}\"",
        ],
        &[],
    );
    assert_eq!(o_rc, 0);
    assert_eq!(String::from_utf8_lossy(&o_out), "rc=1 len=0 a0=unset\n");
    assert!(
        String::from_utf8_lossy(&o_err).contains("bad array subscript"),
        "expected `bad array subscript` diagnostic, got stderr: {:?}",
        String::from_utf8_lossy(&o_err)
    );

    // Non-append redeclaration starts empty, so `[-1]=z` is out-of-range and must NOT write `a[0]=z`.
    let (o_out, o_err, o_rc) = run_shell_full(
        OSH_BIN,
        &[
            "--dialect",
            "bash",
            "-c",
            "declare -a a=(one two)\ndeclare -a a=([-1]=z)\necho \"rc=$? a0=${a[0]}\"",
        ],
        &[],
    );
    assert_eq!(o_rc, 0);
    assert_ne!(String::from_utf8_lossy(&o_out), "rc=0 a0=z\n");
    assert!(
        String::from_utf8_lossy(&o_out).starts_with("rc=1 "),
        "expected rc=1, got stdout: {:?}",
        String::from_utf8_lossy(&o_out)
    );
    assert!(
        !String::from_utf8_lossy(&o_out).contains("a0=z"),
        "index 0 must not be clobbered with z: {:?}",
        String::from_utf8_lossy(&o_out)
    );
    assert!(
        String::from_utf8_lossy(&o_err).contains("bad array subscript"),
        "expected `bad array subscript` diagnostic, got stderr: {:?}",
        String::from_utf8_lossy(&o_err)
    );

    // Append with out-of-range negative subscript preserves existing array and matches Bash.
    let append_oob = "declare -a a=(one two)\ndeclare -a a+=([-3]=z)\necho \"rc=$? all=(${a[*]})\"";
    let (b_out, _, b_rc) =
        run_shell_full(BASH_BIN, &["--norc", "--noprofile", "-c", append_oob], &[]);
    let (o_out, o_err, o_rc) =
        run_shell_full(OSH_BIN, &["--dialect", "bash", "-c", append_oob], &[]);
    assert_eq!((o_out, o_rc), (b_out, b_rc));
    assert!(
        String::from_utf8_lossy(&o_err).contains("bad array subscript"),
        "expected `bad array subscript` diagnostic, got stderr: {:?}",
        String::from_utf8_lossy(&o_err)
    );

    // Extreme negative `i64::MIN` must not overflow or panic.
    let (o_out, o_err, o_rc) = run_shell_full(
        OSH_BIN,
        &[
            "--dialect",
            "bash",
            "-c",
            "declare -a a=([-9223372036854775808]=x)\necho \"rc=$? len=${#a[@]}\"",
        ],
        &[],
    );
    assert_eq!(o_rc, 0);
    assert_eq!(String::from_utf8_lossy(&o_out), "rc=1 len=0\n");
    assert!(
        String::from_utf8_lossy(&o_err).contains("bad array subscript"),
        "expected `bad array subscript` for i64::MIN, got stderr: {:?}",
        String::from_utf8_lossy(&o_err)
    );

    // Valid negative and indexed compound declarations match live `/usr/bin/bash`.
    let valid_cases = [
        "declare -a a=(one two); declare -a a+=([-1]=z); echo \"rc=$? all=(${a[*]})\"",
        "declare -a a=(one two); declare -a a+=([-2]=z); echo \"rc=$? all=(${a[*]})\"",
        "declare -a a=([2]=hi [-1]=lo); echo \"rc=$? a0=${a[0]} a2=${a[2]}\"",
        "declare -a a=([0]=one [1]=two [-1]=z); echo \"rc=$? all=(${a[*]})\"",
        "declare -a a=([2]=hi [0]=lo); echo \"rc=$? a0=${a[0]} a1=${a[1]} a2=${a[2]}\"",
        "declare -a a=([2]=hi foo); echo \"rc=$? a2=${a[2]} a3=${a[3]}\"",
    ];
    for script in valid_cases {
        let (b_out, _, b_rc) =
            run_shell_full(BASH_BIN, &["--norc", "--noprofile", "-c", script], &[]);
        let (o_out, o_err, o_rc) =
            run_shell_full(OSH_BIN, &["--dialect", "bash", "-c", script], &[]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash valid compound decl mismatch for `{script}`:\n  osh={:?} ({o_rc}) err={:?}\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&o_err),
            String::from_utf8_lossy(&b_out),
        );
    }
}

#[test]
fn wave20_bash_decl_huge_sparse_index_bounded() {
    // True Bash sparse arrays (`Value::SparseArray`) store keyed elements in O(1) memory
    // without allocating holes, matching GNU bash on arbitrarily large sparse indices.
    let huge_cases = [
        (
            "declare -a a=([1000000000]=x)\necho \"rc=$? len=${#a[@]}\"",
            "rc=0 len=1\n",
        ),
        (
            "declare -a a=([9223372036854775807]=x)\necho \"rc=$? len=${#a[@]}\"",
            "rc=0 len=1\n",
        ),
        (
            "declare -a a=([1048576]=x)\necho \"rc=$? len=${#a[@]}\"",
            "rc=0 len=1\n",
        ),
        (
            "declare -a a=([1048575]=x y)\necho \"rc=$? len=${#a[@]}\"",
            "rc=0 len=2\n",
        ),
    ];

    for (script, expected) in huge_cases {
        let (o_out, o_err, o_rc) =
            run_shell_full(OSH_BIN, &["--dialect", "bash", "-c", script], &[]);
        assert_eq!(o_rc, 0, "shell crashed or aborted on `{script}`");
        assert_eq!(
            String::from_utf8_lossy(&o_out),
            expected,
            "sparse array mismatch for `{script}`, stderr={:?}",
            String::from_utf8_lossy(&o_err)
        );
        assert!(
            o_err.is_empty(),
            "unexpected stderr for sparse array `{script}`: {:?}",
            String::from_utf8_lossy(&o_err)
        );
    }
}

#[test]
fn wave20_zsh_multiline_c_shlvl_decrement() {
    let cases = [
        "echo $SHLVL\nprintenv SHLVL",
        "printenv SHLVL # line1\n",
        "echo 'a\nb'; printenv SHLVL",
        "printenv SHLVL\necho after",
        "(printenv SHLVL)\nexit",
        "(printenv SHLVL)\n",
        "printenv SHLVL\n# trailing comment\n",
        "printenv SHLVL\n\n   \n",
        "echo first\nprintenv SHLVL\n# trailing\n",
        "eval 'printenv SHLVL'",
        "true && printenv SHLVL\n",
        "trap 'true' EXIT\nprintenv SHLVL",
    ];

    for script in cases {
        let (z_out, z_err, z_rc) = run_shell_full(ZSH_BIN, &["-fc", script], &[("SHLVL", "7")]);
        let (o_out, o_err, o_rc) = run_shell_full(OSH_BIN, &["-fc", script], &[("SHLVL", "7")]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (z_out.clone(), z_rc),
            "zsh multiline -c SHLVL mismatch for `{script:?}`:\n  osh={:?} ({o_rc}) err={:?}\n  zsh={:?} ({z_rc}) err={:?}",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&o_err),
            String::from_utf8_lossy(&z_out),
            String::from_utf8_lossy(&z_err),
        );
    }
}
