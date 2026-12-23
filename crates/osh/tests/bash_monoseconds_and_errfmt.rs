//! Wave 7 Bash 5.3 parity integration tests:
//! `BASH_MONOSECONDS`, dynamic variable listing (`${!prefix*}` and `compgen -v`),
//! and `shopt -s gnu_errfmt` diagnostic formatting.

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_bash_c(script: &str) -> std::process::Output {
    Command::new(OSH_BIN)
        .args(["bash", "-c", script])
        .output()
        .expect("run osh bash -c")
}

#[test]
fn bash_monoseconds_is_set_non_negative_and_monotonic() {
    let out = run_bash_c(
        r#"
[[ -v BASH_MONOSECONDS ]] && echo set || echo unset
a=$BASH_MONOSECONDS
b=$BASH_MONOSECONDS
echo $((a >= 0)) $((b >= a))
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "set\n1 1\n");
}

#[test]
fn bash_prefix_expansion_and_compgen_include_dynamic_vars() {
    let out = run_bash_c(
        r#"
echo "epoch=${!EPOCH*}"
echo "dir=${!DIR*}"
echo "srand=${!SRAND*}"
echo "mono=${!BASH_MON*}"
echo "func_out=<${!FUNC*}>"
f() { echo "func_in=<${!FUNC*}>"; }
f
unset RANDOM
echo "rand_unset=<$RANDOM><${!RAND*}>"
compgen -v EPOCH | sort | tr '\n' ' '
echo
compgen -v BASH_MON | tr '\n' ' '
echo
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "epoch=EPOCHREALTIME EPOCHSECONDS");
    assert_eq!(lines[1], "dir=DIRSTACK");
    assert_eq!(lines[2], "srand=SRANDOM");
    assert_eq!(lines[3], "mono=BASH_MONOSECONDS");
    assert_eq!(lines[4], "func_out=<>");
    assert_eq!(lines[5], "func_in=<FUNCNAME>");
    assert_eq!(lines[6], "rand_unset=<><>");
    assert_eq!(lines[7], "EPOCHREALTIME EPOCHSECONDS ");
    assert_eq!(lines[8], "BASH_MONOSECONDS ");
}

#[test]
fn bash_gnu_errfmt_formats_non_builtin_and_preserves_builtin_errors() {
    let base = std::env::temp_dir().join(format!("osh-wave7-gnuerr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir");

    let cnf = base.join("cnf.sh");
    std::fs::write(&cnf, "shopt -s gnu_errfmt\nno_such_cmd_xyz_wave7\n").expect("write cnf");
    let out_cnf = Command::new(OSH_BIN)
        .args(["bash", &cnf.to_string_lossy()])
        .output()
        .expect("run cnf");
    assert_eq!(out_cnf.status.code(), Some(127));
    assert_eq!(
        String::from_utf8_lossy(&out_cnf.stderr),
        format!(
            "{}:2: no_such_cmd_xyz_wave7: command not found\n",
            cnf.display()
        )
    );

    let syn = base.join("syn.sh");
    std::fs::write(&syn, "shopt -s gnu_errfmt\nif then\n").expect("write syn");
    let out_syn = Command::new(OSH_BIN)
        .args(["bash", &syn.to_string_lossy()])
        .output()
        .expect("run syn");
    assert_eq!(out_syn.status.code(), Some(2));
    let syn_err = String::from_utf8_lossy(&out_syn.stderr);
    assert!(
        syn_err.contains(&format!("{}:2: syntax error", syn.display())),
        "syn_err: {syn_err:?}"
    );

    let bi = base.join("bi.sh");
    std::fs::write(&bi, "shopt -s gnu_errfmt\ncd /nonexistent_xyz_wave7\n").expect("write bi");
    let out_bi = Command::new(OSH_BIN)
        .args(["bash", &bi.to_string_lossy()])
        .output()
        .expect("run bi");
    assert_eq!(out_bi.status.code(), Some(1));
    let bi_err = String::from_utf8_lossy(&out_bi.stderr);
    assert!(
        bi_err.contains(&format!("{}: line 2: cd:", bi.display())),
        "bi_err: {bi_err:?}"
    );

    let out_c = Command::new(OSH_BIN)
        .args(["bash", "-O", "gnu_errfmt", "-c", "no_such_cmd_xyz_wave7"])
        .output()
        .expect("run -O gnu_errfmt -c");
    assert_eq!(out_c.status.code(), Some(127));
    let c_err = String::from_utf8_lossy(&out_c.stderr);
    assert!(
        c_err.contains(":1: no_such_cmd_xyz_wave7: command not found"),
        "c_err: {c_err:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn bash_reassigned_dynamic_vars_become_ordinary_after_unset() {
    let out = run_bash_c(
        r#"
unset RANDOM
RANDOM=42
echo "$RANDOM|$RANDOM|${!RAND*}"
unset RANDOM
declare RANDOM=42
echo "$RANDOM|$RANDOM"
unset BASH_ARGV0
orig0=$0
BASH_ARGV0=foo
[[ "$0" == "$orig0" ]] && echo same0 || echo diff0
echo "$BASH_ARGV0|${!BASH_ARGV0*}"
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "42|42|RANDOM\n42|42\nsame0\nfoo|BASH_ARGV0\n"
    );
}

#[test]
fn bash_loadables_path_seeded_and_preserves_env() {
    let out = run_bash_c(
        r#"
echo "$BASH_LOADABLES_PATH"
echo "${!BASH_LOAD*}"
compgen -v BASH_LOAD
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "/usr/local/lib/bash:/usr/lib/bash:/opt/local/lib/bash:/usr/pkg/lib/bash:/opt/pkg/lib/bash:.\nBASH_LOADABLES_PATH\nBASH_LOADABLES_PATH\n"
    );

    let inherited = Command::new(OSH_BIN)
        .env("BASH_LOADABLES_PATH", "/custom/bash/loadables")
        .args(["bash", "-c", "echo \"$BASH_LOADABLES_PATH\""])
        .output()
        .expect("run with inherited BASH_LOADABLES_PATH");
    assert!(inherited.status.success());
    assert_eq!(
        String::from_utf8_lossy(&inherited.stdout),
        "/custom/bash/loadables\n"
    );
}
