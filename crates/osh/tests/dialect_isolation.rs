#![cfg(unix)]
#![forbid(unsafe_code)]

//! Cross-dialect isolation regression tests covering `dash` (`DialectId::Posix`),
//! `zsh` (`DialectId::Zsh`), and `bash` (`DialectId::Bash`).

use std::process::{Command, Output};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

const NON_POSIX_BUILTINS: [&str; 10] = [
    "declare", "typeset", "pushd", "popd", "dirs", "disown", "enable", "history", "let", "source",
];

fn run_osh(args: &[&str], envs: &[(&str, Option<&str>)]) -> Output {
    let mut cmd = Command::new(OSH_BIN);
    cmd.args(args).env("OSH_NO_CACHE", "1");
    for &(k, v) in envs {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    cmd.output().expect("run osh")
}

#[test]
fn groups_shellopts_bashopts_are_unset_and_mutable_in_dash_and_zsh() {
    for (dialect, flag) in [("dash", "-c"), ("zsh", "-fc")] {
        let unset_out = run_osh(
            &[
                dialect,
                flag,
                r#"printf '%s|%s|%s\n' "${GROUPS-UNSET}" "${SHELLOPTS-UNSET}" "${BASHOPTS-UNSET}""#,
            ],
            &[
                ("GROUPS", None),
                ("SHELLOPTS", None),
                ("BASHOPTS", None),
            ],
        );
        assert!(
            unset_out.status.success(),
            "dialect={dialect} stderr={}",
            String::from_utf8_lossy(&unset_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&unset_out.stdout),
            "UNSET|UNSET|UNSET\n",
            "dialect={dialect} must leave GROUPS/SHELLOPTS/BASHOPTS unset"
        );

        let mut_out = run_osh(
            &[
                dialect,
                flag,
                r#"GROUPS=g; SHELLOPTS=s; BASHOPTS=b; printf '%s|%s|%s\n' "$GROUPS" "$SHELLOPTS" "$BASHOPTS""#,
            ],
            &[
                ("GROUPS", None),
                ("SHELLOPTS", None),
                ("BASHOPTS", None),
            ],
        );
        assert!(
            mut_out.status.success(),
            "dialect={dialect} stderr={}",
            String::from_utf8_lossy(&mut_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&mut_out.stdout),
            "g|s|b\n",
            "dialect={dialect} must allow mutating GROUPS/SHELLOPTS/BASHOPTS"
        );
    }
}

#[test]
fn bash_loadables_path_is_absent_in_dash_and_zsh_but_seeded_in_bash() {
    for (dialect, flag) in [("dash", "-c"), ("zsh", "-fc")] {
        let out = run_osh(
            &[dialect, flag, r#"printf '%s\n' "${BASH_LOADABLES_PATH-UNSET}""#],
            &[("BASH_LOADABLES_PATH", None)],
        );
        assert!(
            out.status.success(),
            "dialect={dialect} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "UNSET\n",
            "dialect={dialect} must not seed BASH_LOADABLES_PATH"
        );
    }

    let bash_out = run_osh(
        &["bash", "-c", r#"printf '%s\n' "$BASH_LOADABLES_PATH""#],
        &[("BASH_LOADABLES_PATH", None)],
    );
    assert!(bash_out.status.success());
    assert!(
        !String::from_utf8_lossy(&bash_out.stdout).trim().is_empty(),
        "bash should still seed BASH_LOADABLES_PATH"
    );
}

#[test]
fn bash_func_env_is_ignored_in_dash_and_zsh() {
    let env_fn = [(
        "BASH_FUNC_isolated_fn%%",
        Some("() { echo FROM_BASH_FUNC; }"),
    )];

    let bash_out = run_osh(&["bash", "-c", "isolated_fn"], &env_fn);
    assert!(bash_out.status.success());
    assert_eq!(String::from_utf8_lossy(&bash_out.stdout), "FROM_BASH_FUNC\n");

    for (dialect, flag) in [("dash", "-c"), ("zsh", "-fc")] {
        let out = run_osh(&[dialect, flag, "isolated_fn"], &env_fn);
        assert!(
            !out.status.success(),
            "dialect={dialect} must ignore BASH_FUNC_*%%"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("FROM_BASH_FUNC"),
            "dialect={dialect} leaked BASH_FUNC_*%%: stdout={:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn non_posix_builtins_are_absent_in_dash_and_present_in_bash_and_zsh() {
    for builtin in NON_POSIX_BUILTINS {
        let cmd_v = run_osh(
            &["dash", "-c", &format!("command -v {builtin}")],
            &[("PATH", Some("/nonexistent"))],
        );
        assert!(
            !cmd_v.status.success(),
            "dash `command -v {builtin}` unexpectedly succeeded: stdout={:?}",
            String::from_utf8_lossy(&cmd_v.stdout)
        );
        assert!(
            String::from_utf8_lossy(&cmd_v.stdout).is_empty(),
            "dash `command -v {builtin}` should emit nothing: stdout={:?}",
            String::from_utf8_lossy(&cmd_v.stdout)
        );

        let type_out = run_osh(
            &["dash", "-c", &format!("type {builtin}")],
            &[("PATH", Some("/nonexistent"))],
        );
        assert!(
            !type_out.status.success(),
            "dash `type {builtin}` unexpectedly succeeded"
        );
        assert!(
            !String::from_utf8_lossy(&type_out.stdout).contains("builtin"),
            "dash `type {builtin}` claimed builtin: {:?}",
            String::from_utf8_lossy(&type_out.stdout)
        );

        for (dialect, flag) in [("bash", "-c"), ("zsh", "-fc")] {
            let ok = run_osh(
                &[dialect, flag, &format!("command -v {builtin}")],
                &[("PATH", Some("/nonexistent"))],
            );
            assert!(
                ok.status.success(),
                "{dialect} should still recognize `{builtin}` as a builtin"
            );
        }
    }

    // `source` and `let` must also not be treated as special builtins blocking functions in `dash`.
    let fn_out = run_osh(
        &[
            "dash",
            "-c",
            "source() { echo fn_source; }; let() { echo fn_let; }; source; let",
        ],
        &[],
    );
    assert!(
        fn_out.status.success(),
        "dash function shadowing source/let failed: stderr={}",
        String::from_utf8_lossy(&fn_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&fn_out.stdout),
        "fn_source\nfn_let\n"
    );
}

#[test]
fn dash_enforces_strict_posix_syntax_rejection() {
    for script in [
        "a=(1 2)",
        "cat <<< hi",
        "cat <(echo hi)",
        "function f { echo hi; }",
    ] {
        let out = run_osh(&["dash", "-c", script], &[]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "dash should reject non-POSIX syntax `{script}` with rc=2, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for script in ["echo \"${!a}\"", "echo \"${a/x/y}\""] {
        let out = run_osh(&["dash", "-c", script], &[]);
        assert!(
            !out.status.success(),
            "dash should reject non-POSIX param op `{script}`"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bad substitution"),
            "dash stderr for `{script}`: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn zsh_rejects_bash_prefix_bang_param_expansions() {
    for script in [
        "a=1; echo \"${!a}\"",
        "a=(x y); echo \"${!a[@]}\"",
        "pfx_1=x; echo \"${!pfx_*}\"",
    ] {
        let out = run_osh(&["zsh", "-fc", script], &[]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "zsh should reject `{script}` with rc=1, stdout={:?}, stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bad substitution"),
            "zsh stderr for `{script}` should say bad substitution: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "zsh stdout for `{script}` should be empty: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // `$!` and `${!:-def}` remain valid special-parameter expansions in Zsh.
    let ok = run_osh(&["zsh", "-fc", r#"print -r -- "${!:-def}""#], &[]);
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "def\n");
}

#[test]
fn bash_shopt_bash_version_and_prefix_bang_remain_intact() {
    let out = run_osh(
        &[
            "bash",
            "-c",
            r#"shopt -s extglob; target=42; a=target; arr=(x y); pfx_one=1; echo "$BASH_VERSION|$BASHOPTS|${!a}|${!arr[@]}|${!pfx_*}""#,
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = stdout.trim_end_matches('\n').split('|').collect();
    assert_eq!(parts.len(), 5, "stdout={stdout:?}");
    assert!(parts[0].starts_with("5."), "BASH_VERSION={:?}", parts[0]);
    assert!(
        parts[1].split(':').any(|opt| opt == "extglob"),
        "BASHOPTS={:?}",
        parts[1]
    );
    assert_eq!(parts[2], "42");
    assert_eq!(parts[3], "0 1");
    assert_eq!(parts[4], "pfx_one");
}

#[test]
fn no_negated_dialect_checks_in_prod_code() {
    use std::path::{Path, PathBuf};

    fn collect_src_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_src_rs(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    fn has_negated_eq_dialect(line: &str) -> bool {
        let mut rest = line;
        while let Some(idx) = rest.find("!(") {
            let after = &rest[idx + 2..];
            if let Some(close) = after.find(')') {
                let inner = &after[..close];
                if inner.contains("dialect == DialectId::")
                    || inner.contains("dialect == osh_core::DialectId::")
                {
                    return true;
                }
            }
            rest = &rest[idx + 2..];
        }
        false
    }

    let crates_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates parent dir");

    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates_root).expect("read crates dir").flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_src_rs(&src_dir, &mut files);
        }
    }
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(crates_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "osh-core/src/policy.rs"
            || rel.ends_with("/tests.rs")
            || rel.ends_with("_tests.rs")
        {
            continue;
        }
        let content = std::fs::read_to_string(&path).expect("read source file");
        for (idx, line) in content.lines().enumerate() {
            if line.trim() == "#[cfg(test)]" {
                break;
            }
            if line.contains("!= DialectId::")
                || line.contains("!= osh_core::DialectId::")
                || has_negated_eq_dialect(line)
            {
                violations.push(format!("{rel}:{}: {}", idx + 1, line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "found production negated dialect checks (use DialectCaps via dialect.caps() instead):\n{}",
        violations.join("\n")
    );
}
