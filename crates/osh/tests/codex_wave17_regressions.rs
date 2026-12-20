//! Differential regressions for Wave 17 architectural fixes:
//! - Unified `Stmt::DeclCmd` / `Op::ExecDecl` execution (empty expansions never dump variables,
//!   recoverable operand errors continue and aggregate status, command-substitution non-zero
//!   status inside array elements does not abort readonly finalization or subsequent operands).
//! - Per-command `zerr_already_fired` reset (consecutive failing redirections / commands fire
//!   `ERR` / `ZERR` each time while nested function returns still deduplicate).
//! - Zsh `emulate sh` frontend preservation, `SHLVL` startup increment, `sqrt(neg)->NaN`, and
//!   `eval` `%N=(eval)`.

use std::process::Command;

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

fn run_shell(bin: &str, args: &[&str]) -> (Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run shell");
    (out.stdout, out.status.code().unwrap_or(-1))
}

#[test]
fn wave17_bash_decl_cmd_empty_expansions_recoverable_errors_and_cmdsubst() {
    let dir = std::env::temp_dir().join(format!("osh-w17-decl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let redir_file = dir.join("decl.out");
    let redir_case = format!(
        "set --; SECRET=1; X=ok declare \"$@\" a=(hello) >'{p}'; echo \"sz=$(wc -c <'{p}' | tr -d ' '):${{a[0]}}:${{X-unset}}\"",
        p = redir_file.display()
    );

    let cases = [
        // Empty positional/parameter expansions before and after array operands must NOT dump vars.
        "set --; SECRET=1; out=$(X=ok declare \"$@\" a=(hello)); echo \"empty_pos:${#out}:${X-unset}\"",
        "unset empty_u; SECRET=1; out=$(declare $empty_u a=(hello) $empty_u); echo \"empty_unq:${#out}\"",
        &redir_case,
        // Recoverable operand error must continue processing subsequent array operands and return 1.
        "declare bad-name c=(ok) 2>/dev/null; echo \"bad:$?:${c[0]}\"",
        "readonly a=(old); declare a=(new) c=(ok) 2>/dev/null; echo \"ro_cont:$?:${a[0]}:${c[0]}\"",
        // Failing command substitution inside array element must NOT skip `-r` or later operands.
        "declare -ra a=($(false)) b=ok; rc=$?; (a=(x) 2>/dev/null); ro=$?; echo \"cmdsub:$rc:$b:$ro\"",
        "set -e; declare -ra a=($(false)) b=ok; echo \"sete_ok:$?:$b\"",
        // ERR trap fires once on aggregated declaration failure.
        "trap 'echo err:$?' ERR; declare bad-name c=(ok) 2>/dev/null; echo \"after:${c[0]}\"",
    ];

    for script in cases {
        let (b_out, b_rc) = run_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["--dialect", "bash", "-c", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash DeclCmd mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave17_consecutive_redirs_and_commands_fire_err_trap_while_nested_dedups() {
    let bash_cases = [
        "trap 'echo hit' ERR; { :; } </nonexistent_osh_w17_a 2>/dev/null; { :; } </nonexistent_osh_w17_b 2>/dev/null",
        "trap 'echo hit' ERR; false; { :; } </nonexistent_osh_w17_c 2>/dev/null",
        "trap 'echo hit' ERR; { :; } </nonexistent_osh_w17_d 2>/dev/null; false",
        "f() { false; }; trap 'echo hit' ERR; f; f",
    ];
    for script in bash_cases {
        let (b_out, b_rc) = run_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["--dialect", "bash", "-c", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash ERR trap dedup mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }

    let zsh_cases = [
        "trap 'echo zhit' ZERR; { :; } </nonexistent_osh_w17_a 2>/dev/null; { :; } </nonexistent_osh_w17_b 2>/dev/null",
        "f() { false; }; trap 'echo zhit' ZERR; f; f",
        "emulate sh -c '[[ a == a ]]'; echo $?",
        "zmodload zsh/mathfunc; print $(( sqrt(-1) )); echo $?",
        "eval 'print -P %N'",
    ];
    for script in zsh_cases {
        let (z_out, z_rc) = run_shell(ZSH_BIN, &["-fc", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["-fc", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (z_out.clone(), z_rc),
            "zsh wave17 mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  zsh={:?} ({z_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&z_out),
        );
    }
}

fn run_shell_both(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run shell");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

#[test]
fn wave18_bash_array_only_decl_cmd_and_two_phase_expansion() {
    let cases = [
        // High #6: array-only declarations route through DeclCmd (preserving builtin status 0).
        "set -e; declare -a a=($(false)); echo ok:$?",
        "set -e; declare a=($(false)); echo ok:$?",
        "set -e; declare -A m=([k]=$(false)); echo ok:$?",
        "f(){ local -a a=($(false)); echo ok:$?; }; set -e; f",
        "f(){ local a=($(false)); echo ok:$?; }; set -e; f",
        "trap 'echo ERR' ERR; declare -a a=($(false)); echo after:$?",
        "f(){ local -a a=($(false)); echo ok:$?; }; trap 'echo ERR' ERR; f",
        "a=(outer); f(){ local -a a=(inner); echo \"in:${a[0]}\"; }; f; echo \"out:${a[0]}\"",
        "a=(outer); f(){ declare -ga a=(inner); echo \"in:${a[0]}\"; }; f; echo \"out:${a[0]}\"",
        "a=(outer); f(){ local a=loc; declare -ga a=(glob); echo \"in:${a[*]}\"; }; f; echo \"out:${a[*]}\"",
        // High #7: 2-phase DeclCmd expansion (operands expand before mutations and before TempEnv).
        "x=old; declare x=new a=(hi) y=\"$x\"; echo \"$x:$y:${a[0]}\"",
        "x=old; declare x=new a=(\"$x\") y=\"$x\"; echo \"$x:$y:${a[0]}\"",
        "x=old; declare x=new a=($(echo \"$x\")) y=\"$x\"; echo \"$x:$y:${a[0]}\"",
        "X=temp declare y=\"$X\" a=($X); echo \"y=$y:a=${a[0]}:X=${X-unset}\"",
        "X=outer; X=temp declare y=\"$X\" a=(\"$X\"); echo \"X=$X:y=$y:a=${a[0]}\"",
        "a=temp declare a=(hello); echo \"a=${a[*]}\"",
        "declare -A m n; k=k1; declare m=([$k]=v1) k=k2 n=([$k]=v2); echo \"m=${m[k1]}:k=$k:n1=${n[k1]}:n2=${n[k2]}\"",
        "declare a=(1 2) a+=(3); echo \"${a[*]}\"",
        "declare a=(1 2) a[0]=x; echo \"${a[*]}\"",
        "declare -A m=([k1]=v1); declare -A m+=([k2]=v2); echo \"${m[k1]}:${m[k2]}\"",
    ];

    for script in cases {
        let (b_out, b_rc) = run_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["--dialect", "bash", "-c", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash wave18 DeclCmd mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }
}

#[test]
fn wave18_bash_and_zsh_explicit_return_err_trap_scope_and_redirs() {
    let bash_cases = [
        "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f; echo \"after:$?\"",
        "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f >/dev/null; echo \"after:$?\"",
        "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f 2>/dev/null; echo \"after:$?\"",
        "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f || echo recovered",
        "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; if f; then :; fi; echo ok",
        "set -E; x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f; echo \"after:$?\"",
        "set -E; x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f >/dev/null; echo \"after:$?\"",
        "set -E; x=outer; f(){ local x=inner; false; return 7; }; trap 'echo \"ERR:$x:$?\"' ERR; f; echo \"after:$?\"",
    ];

    for script in bash_cases {
        let (b_out, b_rc) = run_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["--dialect", "bash", "-c", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash wave18 ERR trap mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }

    // Verify stderr ERR trap output is NOT swallowed by callee's `2>/dev/null`.
    let stderr_script = "x=outer; f(){ local x=inner; return 7; }; trap 'echo \"ERR:$x:$?\" >&2' ERR; f 2>/dev/null";
    let (b_out, b_err, b_rc) =
        run_shell_both(BASH_BIN, &["--norc", "--noprofile", "-c", stderr_script]);
    let (o_out, o_err, o_rc) = run_shell_both(OSH_BIN, &["--dialect", "bash", "-c", stderr_script]);
    assert_eq!((o_out, o_err, o_rc), (b_out, b_err, b_rc));

    let zsh_cases = [
        "x=outer; f(){ local x=inner; return 7; }; trap 'print \"ZERR:$x:$?\"' ZERR; f; print \"after:$?\"",
        "x=outer; f(){ setopt localtraps; local x=inner; trap 'print \"LOCAL_ZERR:$x:$?\"' ZERR; return 7; }; f; print \"after:$?\"",
        "x=outer; f(){ local x=inner; false; return 7; }; trap 'print \"ZERR:$x:$?\"' ZERR; f; print \"after:$?\"",
    ];

    for script in zsh_cases {
        let (z_out, z_rc) = run_shell(ZSH_BIN, &["-fc", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["-fc", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (z_out.clone(), z_rc),
            "zsh wave18 ZERR trap mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  zsh={:?} ({z_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&z_out),
        );
    }
}

#[test]
fn wave18_zsh_csh_null_glob_respects_explicit_nullglob_qualifier() {
    let dir = std::env::temp_dir().join(format!("osh-w18-cshng-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(dir.join("tmp1"), b"").expect("create tmp1");
    let cd = format!("cd '{}'; ", dir.display());

    let cases = [
        format!("{cd}setopt cshnullglob; print -r -- xyzmissing*(N); print ok"),
        format!("{cd}setopt cshnullglob; print -r -- xyzmissing*(N) also_missing*; print ok"),
        format!("{cd}setopt cshnullglob extendedglob; print -r -- xyzmissing*(#qN); print ok"),
        format!(
            "{cd}setopt cshnullglob extendedglob; print -r -- xyzmissing*(#qN) also_missing*; print ok"
        ),
        format!("{cd}setopt cshnullglob; print -r -- xyzmissing*(.,N); print ok"),
        format!("{cd}setopt cshnullglob; print -r -- xyzmissing*(oN); print ok"),
        format!("{cd}setopt cshnullglob; print -r -- tmp* nothing* blah"),
        format!("{cd}setopt cshnullglob; print -r -- tmp*(N) nothing* blah"),
        format!("{cd}setopt cshnullglob; print -r -- xyzmissing*(N) tmp* blah"),
        format!("{cd}setopt cshnullglob; print -r -- tmp*(/) nothing*"),
    ];

    for script in &cases {
        let (z_out, z_rc) = run_shell(ZSH_BIN, &["-fc", script]);
        let (o_out, o_rc) = run_shell(OSH_BIN, &["-fc", script]);
        assert_eq!(
            (o_out.clone(), o_rc),
            (z_out.clone(), z_rc),
            "zsh wave18 cshnullglob mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  zsh={:?} ({z_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&z_out),
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
