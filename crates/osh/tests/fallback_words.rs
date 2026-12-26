#![forbid(unsafe_code)]

//! Which value `${name:-word}` and its relatives test, with results recorded from Bash 5.3 and
//! Zsh 5.9.

use std::process::Command;

/// Runs `script` and returns its output, followed by its error messages without their prefix.
fn run(dialect: &str, script: &str) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args([dialect, "-f", "-c", script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(std::env::temp_dir());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("run osh");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let rest = line.split_once(": line ").map_or(line, |(_, rest)| rest);
        text += rest.split_once(": ").map_or(rest, |(_, message)| message);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

fn check(dialect: &str, cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(dialect, script), *expected, "{script}");
    }
}

#[test]
fn fallback_words_test_the_selected_element() {
    check(
        "bash",
        &[
            (
                r#"a=([3]=x [5]=yy); i=5; echo ${a[3]:-u} ${a[4]:-u} ${a[i]:-u} ${a[-1]-u} ${a[3]:+s} ${a[0]+s}."#,
                r#"x u yy yy s .
exit 0"#,
            ),
            (
                r#"declare -ai a=([3]=2 [5]=6); echo ${a[3]} ${a[3]:-u} ${#a[5]} ${a[3]@a}"#,
                r#"2 2 1 ai
exit 0"#,
            ),
            (
                r#"i=0; a=(p q r); echo ${a[i++]:-u} $i; echo "${a[i++]:+s}" $i; echo ${a[i++]-u} $i"#,
                r#"p 1
s 2
r 3
exit 0"#,
            ),
            (
                r#"a=(""); printf '<%s>' "${a[*]:-u}" "${a[@]:-u}" "${a[@]-u}" "${a[@]:+s}" ${a[@]:-u}; echo"#,
                r#"<u><u><><><u>
exit 0"#,
            ),
            (
                r#"set --; printf '<%s>' ${@-u} "${@-u}" "${*-u}" "${@:+s}" "${*+s}"; echo"#,
                r#"<u><u><u><>
exit 0"#,
            ),
            (
                r#"IFS=; set -- "" ""; printf '<%s>' "${*:-u}" "${@:-u}"; echo"#,
                r#"<u><><>
exit 0"#,
            ),
        ],
    );
}

#[test]
fn zsh_fallback_words_test_the_selected_element() {
    check(
        "zsh",
        &[
            (
                r#"i=1; a=(p q r); echo ${a[i++]:-u} $i; echo "${a[i++]:+s}" $i"#,
                r#"p 2
s 3
exit 0"#,
            ),
            (
                r#"a=(""); printf '<%s>' ${a:-u} "${a:-u}" ${a[@]:-u} "${a[@]:-u}" "${a[*]:-u}" "${a:+s}"; echo"#,
                r#"<u><><u><>
exit 0"#,
            ),
            (
                r#"set -- ""; printf '<%s>' "${@:-u}" "${*:-u}" "${@:+s}" "${*:+s}"; echo"#,
                r#"<><u><s><>
exit 0"#,
            ),
        ],
    );
}
