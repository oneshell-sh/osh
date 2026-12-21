#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 2 POSIX isolation & security-tail regression tests:
//! - `osh-dash` skips `~/.zshenv` / `~/.zshrc` and exits 2 on bad `-o`
//! - interactive `DialectId::Posix` / `EmulationMode::Sh` sources `$ENV` (blocked when restricted with `/`)
//! - Bash `-c <cmd>` sets global `BASH_EXECUTION_STRING`
//! - `sh`/`ksh` assignment to `path`, `cdpath`, `fpath`, `manpath`, `mailpath` does not clobber uppercase peers
//! - POSIX / `sh` `$-` emits POSIX letters (`f` for noglob, no Zsh `59Fy`, no spurious `b`)
//! - non-interactive POSIX / `POSIX_BUILTINS` aborts on special-builtin errors (suppressed by `command`)
//! - `return N` masks with `& 0xFF` in POSIX / `sh` only (Zsh stays unmasked)
//! - autoload `.zwc` respects `OSH_NO_CACHE=1` and non-Zsh dialects
//! - `rbash` blocks `popd` and `enable -d`, keeps `shopt -u restricted_shell` on, and emits `r` in `$-`

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const DASH_BIN: &str = "/usr/bin/dash";
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

fn has_dash() -> bool {
    std::path::Path::new(DASH_BIN).is_file()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("osh-wave2-posix-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_bin(bin: &str, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(bin);
    cmd.args(args).env("OSH_NO_CACHE", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run shell command")
}

#[test]
fn dash_skips_zsh_rcs_and_exits_2_on_bad_o() {
    let tmp = TempDir::new("dash-rcs");
    let home = tmp.path.to_str().expect("utf8 path");
    fs::write(tmp.path.join(".zshenv"), "echo ZSHENV_RAN\n").expect("write .zshenv");
    fs::write(tmp.path.join(".zshrc"), "echo ZSHRC_RAN\n").expect("write .zshrc");

    for args in [
        &["dash", "-c", "echo OK"][..],
        &["dash", "-i", "-c", "echo OK"][..],
    ] {
        let out = run_bin(OSH_BIN, args, &[("HOME", home), ("ZDOTDIR", home)]);
        assert!(out.status.success(), "args={args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout, "OK\n", "dash must never source zsh rcs: {args:?}");
    }

    if has_dash() {
        let dash_ref = run_bin(DASH_BIN, &["-o", "nosuchopt", "-c", "echo hi"], &[]);
        assert_eq!(dash_ref.status.code(), Some(2));
    }
    let osh_dash = run_bin(OSH_BIN, &["dash", "-o", "nosuchopt", "-c", "echo hi"], &[]);
    assert_eq!(osh_dash.status.code(), Some(2));
}

#[test]
fn interactive_posix_and_sh_source_env_with_restricted_check() {
    let tmp = TempDir::new("posix-env");
    let env_file = tmp.path.join("env.sh");
    fs::write(&env_file, "ENV_LOADED=yes\n").expect("write env.sh");
    let env_path = env_file.to_str().expect("utf8 path");

    for dialect in ["dash", "sh"] {
        let out = run_bin(
            OSH_BIN,
            &[dialect, "-i", "-c", "echo \"ENV=$ENV_LOADED\""],
            &[("ENV", env_path)],
        );
        assert!(out.status.success(), "dialect={dialect}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "ENV=yes\n",
            "dialect={dialect} should source $ENV interactively"
        );

        let non_i = run_bin(
            OSH_BIN,
            &[dialect, "-c", "echo \"ENV=$ENV_LOADED\""],
            &[("ENV", env_path)],
        );
        assert_eq!(
            String::from_utf8_lossy(&non_i.stdout),
            "ENV=\n",
            "dialect={dialect} must not source $ENV non-interactively"
        );

        let restricted = run_bin(
            OSH_BIN,
            &[dialect, "-r", "-i", "-c", "echo \"ENV=$ENV_LOADED\""],
            &[("ENV", env_path)],
        );
        assert_eq!(
            String::from_utf8_lossy(&restricted.stdout),
            "ENV=\n",
            "restricted {dialect} must skip $ENV containing '/'"
        );
    }
}

#[test]
fn bash_sets_bash_execution_string_on_dash_c() {
    let script = "echo \"$BASH_EXECUTION_STRING\"";
    let ref_out = run_bin(
        BASH_BIN,
        &["-c", script],
        &[("BASH_EXECUTION_STRING", "stale")],
    );
    let osh_out = run_bin(
        OSH_BIN,
        &["bash", "-c", script],
        &[("BASH_EXECUTION_STRING", "stale")],
    );
    assert!(ref_out.status.success());
    assert!(osh_out.status.success());
    assert_eq!(osh_out.stdout, ref_out.stdout);
}

#[test]
fn sh_and_ksh_do_not_tie_lowercase_path_peers() {
    let script = "PATH=/usr/bin:/bin; path=p; cdpath=c; fpath=f; manpath=m; mailpath=l; \
                  echo \"$PATH|$path|$cdpath|$fpath|$manpath|$mailpath\"";
    let expected_path = "/usr/bin:/bin|p|c|f|m|l\n";
    if has_dash() {
        let dash_ref = run_bin(DASH_BIN, &["-c", script], &[]);
        assert_eq!(String::from_utf8_lossy(&dash_ref.stdout), expected_path);
    }
    let osh_dash = run_bin(OSH_BIN, &["dash", "-c", script], &[]);
    assert!(osh_dash.status.success());
    assert_eq!(
        String::from_utf8_lossy(&osh_dash.stdout),
        expected_path,
        "dash must not clobber $PATH via tied peers"
    );

    let peers_script = "CDPATH=/a:/b; cdpath=c; FPATH=/a:/b; fpath=f; MANPATH=/a:/b; manpath=m; \
                        MAILPATH=/a:/b; mailpath=l; \
                        echo \"$CDPATH|$cdpath|$FPATH|$fpath|$MANPATH|$manpath|$MAILPATH|$mailpath\"";
    let expected_peers = "/a:/b|c|/a:/b|f|/a:/b|m|/a:/b|l\n";
    if has_dash() {
        let peers_ref = run_bin(DASH_BIN, &["-c", peers_script], &[]);
        assert_eq!(String::from_utf8_lossy(&peers_ref.stdout), expected_peers);
    }
    for dialect in ["sh", "ksh"] {
        let out = run_bin(OSH_BIN, &[dialect, "-c", peers_script], &[]);
        assert!(out.status.success(), "dialect={dialect}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected_peers,
            "dialect={dialect} must not clobber uppercase special peers"
        );
    }

    let zsh_tied = run_bin(
        OSH_BIN,
        &["zsh", "-fc", "PATH=/a:/b; echo \"${path[1]}|${path[2]}\""],
        &[],
    );
    assert!(zsh_tied.status.success());
    assert_eq!(String::from_utf8_lossy(&zsh_tied.stdout), "/a|/b\n");
}

#[test]
fn posix_and_sh_flag_letters_match_posix() {
    for (script, expected) in [
        ("echo \"$-\"", ""),
        ("set -f; echo \"$-\"", "f"),
        ("set -euf; echo \"$-\"", "efu"),
    ] {
        let osh_dash = run_bin(OSH_BIN, &["dash", "-c", script], &[]);
        let osh_sh = run_bin(OSH_BIN, &["sh", "-c", script], &[]);
        assert!(osh_dash.status.success());
        assert!(osh_sh.status.success());

        let sorted = |s: &str| {
            let mut chars: Vec<char> = s.trim().chars().collect();
            chars.sort_unstable();
            chars.into_iter().collect::<String>()
        };
        if has_dash() {
            let dash_ref = run_bin(DASH_BIN, &["-c", script], &[]);
            let ref_s = String::from_utf8_lossy(&dash_ref.stdout);
            assert_eq!(sorted(&ref_s), expected, "dash ref script={script}");
        }
        let dash_s = String::from_utf8_lossy(&osh_dash.stdout);
        let sh_s = String::from_utf8_lossy(&osh_sh.stdout);
        assert_eq!(sorted(&dash_s), expected, "dash script={script}");
        assert_eq!(sorted(&sh_s), expected, "sh script={script}");
        for forbidden in ['5', '9', 'F', 'y', 'b'] {
            assert!(
                !dash_s.contains(forbidden) && !sh_s.contains(forbidden),
                "unexpected flag {forbidden:?} in dash={dash_s:?} sh={sh_s:?} for {script}"
            );
        }
    }
}

#[test]
fn posix_special_builtin_errors_abort_non_interactive_only() {
    let cases = [
        "shift 99; echo AFTER",
        "set -o nosuchopt; echo AFTER",
        "set -Z; echo AFTER",
        "readonly r=1; unset r; echo AFTER",
        "export 1bad=2; echo AFTER",
        "readonly 1bad=2; echo AFTER",
        "eval \"(\"; echo AFTER",
    ];
    for script in cases {
        if has_dash() {
            let dash_ref = run_bin(DASH_BIN, &["-c", script], &[]);
            assert!(!dash_ref.status.success(), "dash ref should fail: {script}");
            assert!(
                !String::from_utf8_lossy(&dash_ref.stdout).contains("AFTER"),
                "dash ref should abort: {script}"
            );
        }

        for dialect in ["dash", "sh"] {
            if dialect == "dash" && script == "eval \"(\"; echo AFTER" {
                continue;
            }
            let out = run_bin(OSH_BIN, &[dialect, "-c", script], &[]);
            assert!(
                !out.status.success(),
                "{dialect} should abort on {script}: stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains("AFTER"),
                "{dialect} must not continue after special builtin error: {script}"
            );
        }
    }

    for cmd_script in [
        "command shift 99; echo AFTER",
        "command eval \"(\"; echo AFTER",
    ] {
        let osh_dash = run_bin(OSH_BIN, &["dash", "-c", cmd_script], &[]);
        assert!(osh_dash.status.success());
        if has_dash() {
            let dash_ref = run_bin(DASH_BIN, &["-c", cmd_script], &[]);
            assert!(dash_ref.status.success());
            assert_eq!(
                String::from_utf8_lossy(&osh_dash.stdout),
                String::from_utf8_lossy(&dash_ref.stdout),
                "`command` prefix must suppress abort for {cmd_script}"
            );
        }
        assert_eq!(
            String::from_utf8_lossy(&osh_dash.stdout),
            "AFTER\n",
            "`command` prefix must suppress abort for {cmd_script}"
        );
    }

    let interactive = run_bin(OSH_BIN, &["dash", "-i", "-c", "shift 99; echo AFTER"], &[]);
    assert_eq!(
        String::from_utf8_lossy(&interactive.stdout),
        "AFTER\n",
        "interactive dash must not abort on shift error"
    );
}

#[test]
fn return_masks_exit_code_in_posix_and_sh_only() {
    let script = "f() { return 257; }; f; echo $?";
    let bash_posix = run_bin(BASH_BIN, &["--posix", "-c", script], &[]);
    assert_eq!(String::from_utf8_lossy(&bash_posix.stdout), "1\n");

    for dialect in ["dash", "sh"] {
        let out = run_bin(OSH_BIN, &[dialect, "-c", script], &[]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "1\n",
            "{dialect} must mask return status with & 0xFF"
        );
    }

    let zsh_out = run_bin(OSH_BIN, &["zsh", "-fc", script], &[]);
    assert!(zsh_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&zsh_out.stdout),
        "257\n",
        "zsh must leave return status unmasked"
    );
}

#[test]
fn autoload_zwc_skips_when_osh_no_cache_set() {
    let tmp = TempDir::new("autoload-zwc");
    let fn_path = tmp.path.join("myfn");
    let zwc_path = tmp.path.join("myfn.zwc");
    fs::write(&fn_path, "myfn() { echo AUTOLOAD_OK; }\n").expect("write autoload fn");
    fs::write(&zwc_path, b"OSHBcorrupt-autoload-zwc").expect("write corrupt zwc");
    fs::set_permissions(&zwc_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

    let script = format!("fpath=('{}'); autoload -Uz myfn; myfn", tmp.path.display());
    let cache_dir = tmp.path.join("cache");
    let cache_s = cache_dir.to_str().expect("utf8 path");

    let with_cache = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .env("OSH_CACHE_DIR", cache_s)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run autoload with cache");
    assert!(with_cache.status.success());
    assert!(
        String::from_utf8_lossy(&with_cache.stderr).contains("invalid description"),
        "expected warning on corrupt trusted .zwc: {:?}",
        String::from_utf8_lossy(&with_cache.stderr)
    );

    let no_cache = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .env("OSH_CACHE_DIR", cache_s)
        .env("OSH_NO_CACHE", "1")
        .output()
        .expect("run autoload with OSH_NO_CACHE=1");
    assert!(no_cache.status.success());
    assert_eq!(String::from_utf8_lossy(&no_cache.stdout), "AUTOLOAD_OK\n");
    assert_eq!(
        String::from_utf8_lossy(&no_cache.stderr),
        "",
        "OSH_NO_CACHE=1 must skip autoload .zwc"
    );
}

#[test]
fn rbash_tail_blocks_popd_enable_d_shopt_u_and_sets_r_flag() {
    let popd = run_bin(OSH_BIN, &["rbash", "-c", "popd"], &[]);
    assert_eq!(popd.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&popd.stderr).contains("popd: restricted"),
        "stderr={:?}",
        String::from_utf8_lossy(&popd.stderr)
    );

    let en_ref = run_bin(BASH_BIN, &["-r", "-c", "enable -d echo"], &[]);
    let en = run_bin(OSH_BIN, &["rbash", "-c", "enable -d echo"], &[]);
    assert_eq!(en_ref.status.code(), Some(1));
    assert_eq!(en.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&en.stderr).contains("enable: restricted"),
        "stderr={:?}",
        String::from_utf8_lossy(&en.stderr)
    );

    let shopt_ref = run_bin(
        BASH_BIN,
        &[
            "-r",
            "-c",
            "shopt -u restricted_shell; shopt restricted_shell",
        ],
        &[],
    );
    let shopt = run_bin(
        OSH_BIN,
        &[
            "rbash",
            "-c",
            "shopt -u restricted_shell; shopt restricted_shell",
        ],
        &[],
    );
    assert!(shopt_ref.status.success());
    assert!(shopt.status.success());
    assert!(
        String::from_utf8_lossy(&shopt.stdout).contains("on"),
        "restricted_shell must remain on: stdout={:?}",
        String::from_utf8_lossy(&shopt.stdout)
    );

    let flags_ref = run_bin(BASH_BIN, &["-r", "-c", "echo \"$-\""], &[]);
    let flags = run_bin(OSH_BIN, &["rbash", "-c", "echo \"$-\""], &[]);
    assert!(flags_ref.status.success());
    assert!(flags.status.success());
    assert!(String::from_utf8_lossy(&flags_ref.stdout).contains('r'));
    assert!(
        String::from_utf8_lossy(&flags.stdout).contains('r'),
        "rbash $- must include 'r': stdout={:?}",
        String::from_utf8_lossy(&flags.stdout)
    );
}
