//! Integration tests for `argv[0]` identity, retired alias rejection, login detection,
//! two-phase ordered CLI parsing, Bash `--dump-strings` refusal, `dash -f` glob suppression,
//! symlink-verified `$BASH`, `ENOEXEC` fallback, `osh --shims-dir` / `--install-shims`, and
//! strengthened `OSH_NO_JIT` checks.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::{
    CliOption, EntryKind, ShellSession, env_disables_jit_value, parse_args, resolve_invocation,
};
use osh_core::DialectId;
use osh_state::EmulationMode;
use osh_sys::MockWorld;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

static SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(label: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-cli-inv-{label}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn os_args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn link_to(target: &Path, dir: &Path, name: &str) -> PathBuf {
    let link = dir.join(name);
    symlink(target, &link).expect("create symlink");
    link
}

#[test]
fn resolve_invocation_handles_native_shims_fallback_retired_and_login_paths() {
    let native = resolve_invocation(b"osh").expect("osh");
    assert_eq!(native.entry, EntryKind::NativeOsh);
    assert_eq!(native.dialect, DialectId::Zsh);
    assert!(!native.login);
    assert!(!native.restricted);
    assert!(!native.sh_letters);

    let win_native = resolve_invocation(br"C:\bin\OSH.EXE").expect("windows osh");
    assert_eq!(win_native.entry, EntryKind::NativeOsh);
    assert_eq!(win_native.dialect, DialectId::Zsh);
    assert!(!win_native.login);

    // Arbitrary unrecognized binary names fall back to Zsh WITHOUT `NativeOsh` privileges.
    let custom = resolve_invocation(b"mycustom-shell").expect("custom name");
    assert_eq!(custom.entry, EntryKind::FallbackZsh);
    assert_eq!(custom.dialect, DialectId::Zsh);
    for args in [
        &["mycustom", "--dialect=bash", "-c", ":"][..],
        &["mycustom", "--no-jit", "-c", ":"][..],
        &["mycustom", "--shims-dir"][..],
        &["mycustom", "--install-shims"][..],
    ] {
        let err = parse_args(os_args(args)).expect_err(&format!("expected error for {args:?}"));
        assert_eq!(err.exit_code, 1, "wrong exit code for {args:?}: {err}");
    }

    let shim_cases = [
        (b"zsh".as_slice(), DialectId::Zsh, None, false, false),
        (b"bash".as_slice(), DialectId::Bash, None, false, false),
        (b"rbash".as_slice(), DialectId::Bash, None, true, false),
        (
            b"sh".as_slice(),
            DialectId::Posix,
            Some(EmulationMode::Sh),
            false,
            true,
        ),
        (b"dash".as_slice(), DialectId::Posix, None, false, true),
        (
            b"ksh".as_slice(),
            DialectId::Zsh,
            Some(EmulationMode::Ksh),
            false,
            true,
        ),
    ];
    for (name, dialect, emul, restricted, sh_letters) in shim_cases {
        let id = resolve_invocation(name).expect("shim invocation");
        assert_eq!(id.entry, EntryKind::CompatShim, "{name:?}");
        assert_eq!(id.dialect, dialect, "{name:?}");
        assert_eq!(id.argv0_emulate, emul, "{name:?}");
        assert_eq!(id.restricted, restricted, "{name:?}");
        assert_eq!(id.sh_letters, sh_letters, "{name:?}");
    }

    // Retired prefixed aliases fail explicitly with exit 2 instead of falling back to Zsh.
    for retired in [
        b"osh-zsh".as_slice(),
        b"osh-bash".as_slice(),
        b"osh-rbash".as_slice(),
        b"osh-sh".as_slice(),
        b"osh-posix".as_slice(),
        b"osh-ksh".as_slice(),
    ] {
        let err = resolve_invocation(retired).expect_err("retired alias must fail");
        assert_eq!(err.exit_code, 2, "{retired:?}");
        assert!(
            err.message.contains("retired alias"),
            "missing migration hint for {retired:?}: {}",
            err.message
        );
    }

    for fish in [b"fish".as_slice(), b"osh-fish".as_slice()] {
        let err = resolve_invocation(fish).expect_err("fish unsupported");
        assert_eq!(err.exit_code, 2);
    }

    // Login detection inspects raw `argv[0]` before basename splitting.
    let login_short = resolve_invocation(b"-bash").expect("-bash");
    assert!(login_short.login);
    assert_eq!(login_short.dialect, DialectId::Bash);

    let login_abs = resolve_invocation(b"-/tmp/bash").expect("-/tmp/bash");
    assert!(login_abs.login);
    assert_eq!(login_abs.dialect, DialectId::Bash);

    let not_login_dash_name = resolve_invocation(b"/tmp/-bash").expect("/tmp/-bash");
    assert!(!not_login_dash_name.login);
    assert_eq!(not_login_dash_name.entry, EntryKind::FallbackZsh);
}

#[test]
fn login_abs_path_sets_bash_login_shell_option() {
    let out = Command::new(OSH_BIN)
        .arg0("-/tmp/bash")
        .args(["-c", "shopt -q login_shell"])
        .output()
        .expect("run -/tmp/bash");
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected login_shell on for -/tmp/bash, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out_short = Command::new(OSH_BIN)
        .arg0("-bash")
        .args(["-c", "shopt -q login_shell"])
        .output()
        .expect("run -bash");
    assert_eq!(out_short.status.code(), Some(0));
}

#[test]
fn two_phase_cli_ordering_shim_isolation_and_dump_strings_refusal() {
    // `osh -f --dialect=bash` must fail rather than misparsing `-f` as `no_rcs`.
    let err = parse_args(os_args(&["osh", "-f", "--dialect=bash", "-c", "echo *"])).unwrap_err();
    assert_eq!(err.exit_code, 1);

    // `osh --dialect=posix --bad-opt` exits 2 (POSIX), not 1 (Zsh).
    let posix_err = parse_args(os_args(&["osh", "--dialect=posix", "--bad-opt"])).unwrap_err();
    assert_eq!(posix_err.exit_code, 2);

    // Strict compat shims reject `osh`-private flags and preserve long-opt ordering rules.
    for args in [
        &["bash", "--dialect=zsh", "-c", ":"][..],
        &["bash", "--no-jit", "-c", ":"][..],
        &["bash", "-e", "--norc", "-c", ":"][..],
        &["bash", "--shims-dir"][..],
        &["bash", "--install-shims"][..],
        &["sh", "--version"][..],
        &["sh", "--help"][..],
        &["sh", "--norc"][..],
        &["dash", "--version"][..],
    ] {
        let e = parse_args(os_args(args)).expect_err(&format!("expected failure for {args:?}"));
        assert_eq!(e.exit_code, 2, "wrong exit code for {args:?}: {e}");
    }

    for args in [
        &["zsh", "--dialect=bash", "-c", ":"][..],
        &["zsh", "--no-jit", "-c", ":"][..],
        &["zsh", "--shims-dir"][..],
        &["zsh", "--install-shims"][..],
    ] {
        let e = parse_args(os_args(args)).expect_err(&format!("expected failure for {args:?}"));
        assert_eq!(e.exit_code, 1, "wrong exit code for {args:?}: {e}");
    }

    // Zsh accepts generic long options (`--no-rcs`, `--extended-glob`).
    let zsh_ok = parse_args(os_args(&["zsh", "--no-rcs", "--extended-glob", "-c", ":"])).unwrap();
    assert!(zsh_ok.no_rcs);
    assert!(
        zsh_ok
            .cli_opts
            .iter()
            .any(|opt| matches!(opt, CliOption::Named(k, true) if k == "extendedglob"))
    );

    // Bash `--dump-strings`, `--dump-po-strings`, and `-D` refuse with exit 2 and never execute.
    for flag in ["--dump-strings", "--dump-po-strings", "-D"] {
        let out = Command::new(OSH_BIN)
            .arg0("bash")
            .args([flag, "-c", "echo PWNED"])
            .output()
            .expect("run bash dump flag");
        assert_eq!(out.status.code(), Some(2), "flag {flag}");
        assert!(
            out.stdout.is_empty(),
            "flag {flag} executed script: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn ordered_errexit_and_dash_noglob_work_end_to_end() {
    let dir = make_temp_dir("opts");
    std::fs::write(dir.join("alpha.txt"), b"x").expect("seed file");

    // `+o errexit -e` must leave errexit ON (exit 1, no output after `false`).
    let on = Command::new(OSH_BIN)
        .arg0("bash")
        .args(["+o", "errexit", "-e", "-c", "false; echo continued"])
        .output()
        .expect("run bash +o errexit -e");
    assert_eq!(on.status.code(), Some(1));
    assert!(on.stdout.is_empty());

    // `-e +o errexit` must leave errexit OFF (exit 0, prints `continued`).
    let off = Command::new(OSH_BIN)
        .arg0("bash")
        .args(["-e", "+o", "errexit", "-c", "false; echo continued"])
        .output()
        .expect("run bash -e +o errexit");
    assert_eq!(off.status.code(), Some(0));
    assert_eq!(off.stdout, b"continued\n");

    // `dash -fc 'echo *'`, `sh -fc 'echo *'`, and `osh --dialect=posix -fc 'echo *'` suppress globs.
    for (arg0, args) in [
        ("dash", vec!["-fc", "echo *"]),
        ("sh", vec!["-fc", "echo *"]),
        ("osh", vec!["--dialect=posix", "-fc", "echo *"]),
        ("osh", vec!["--dialect=bash", "-f", "-c", "echo *"]),
    ] {
        let out = Command::new(OSH_BIN)
            .arg0(arg0)
            .current_dir(&dir)
            .args(&args)
            .output()
            .expect("run noglob check");
        assert_eq!(out.status.code(), Some(0), "{arg0} {args:?}");
        assert_eq!(out.stdout, b"*\n", "{arg0} {args:?} expanded glob");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_var_verifies_file_identity_and_preserves_matching_symlinks() {
    let dir = make_temp_dir("bash-id");
    let osh_path = Path::new(OSH_BIN);
    let bash_link = link_to(osh_path, &dir, "bash");
    let zsh_link = link_to(osh_path, &dir, "zsh");
    let sh_link = link_to(osh_path, &dir, "sh");

    // Matching symlink `dir/bash -> OSH_BIN` preserves symlink path in `$BASH`.
    let bash_var = Command::new(&bash_link)
        .args([
            "-c",
            r#"echo "$BASH"; "$BASH" -c 'a=(x y); echo "${a[0]}"'"#,
        ])
        .output()
        .expect("run bash symlink");
    assert_eq!(bash_var.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&bash_var.stdout),
        format!("{}\nx\n", bash_link.display())
    );

    // Spoofed bare `argv[0]=bash` with `PATH=/usr/bin:/bin` must NOT pick `/usr/bin/bash`.
    let spoof = Command::new(OSH_BIN)
        .arg0("bash")
        .env("PATH", "/usr/bin:/bin")
        .args(["-c", r#"echo "$BASH""#])
        .output()
        .expect("run spoofed argv0 bash");
    assert_eq!(spoof.status.code(), Some(0));
    let spoof_bash = String::from_utf8_lossy(&spoof.stdout).trim().to_owned();
    assert_ne!(
        spoof_bash, "/usr/bin/bash",
        "must not resolve BASH to another installation on PATH"
    );
    assert_eq!(
        Path::new(&spoof_bash).canonicalize().ok(),
        osh_path.canonicalize().ok()
    );

    // Version banners match entry kind and dialect.
    let bv = Command::new(&bash_link)
        .arg("--version")
        .output()
        .expect("bash --version");
    assert_eq!(bv.status.code(), Some(0));
    assert_eq!(bv.stdout, b"GNU bash, version 5.3.0(1)-osh\n");

    let zv = Command::new(&zsh_link)
        .arg("--version")
        .output()
        .expect("zsh --version");
    assert_eq!(zv.status.code(), Some(0));
    assert_eq!(zv.stdout, b"zsh 5.9.2 (osh 0.1.0)\n");

    let sv = Command::new(&sh_link)
        .arg("--version")
        .output()
        .expect("sh --version");
    assert_eq!(sv.status.code(), Some(2));

    // `$ZSH_NAME` derives from `argv[0]` basename.
    for (bin, want) in [(&zsh_link, "zsh\n"), (&sh_link, "sh\n")] {
        let out = Command::new(bin)
            .args(["-fc", "echo $ZSH_NAME"])
            .output()
            .expect("run ZSH_NAME check");
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), want);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enoexec_fallback_works_for_copied_bash_and_cross_named_symlink() {
    let dir = make_temp_dir("enoexec");
    let script = dir.join("noshebang");
    std::fs::write(&script, b"a=(zero one)\necho \"${a[0]}|${a[1]}\"\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    let cmd = format!("'{}'", script.display());

    // 1. Physical binary named `bash`.
    let bash_copy = dir.join("bash_copy");
    std::fs::copy(OSH_BIN, &bash_copy).expect("copy osh");
    std::fs::set_permissions(&bash_copy, std::fs::Permissions::from_mode(0o755))
        .expect("chmod copy");
    let bash_phys = dir.join("bash");
    std::fs::rename(&bash_copy, &bash_phys).expect("rename to bash");
    let out1 = Command::new(&bash_phys)
        .args(["-c", &cmd])
        .output()
        .expect("run copied bash ENOEXEC");
    assert_eq!(
        out1.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert_eq!(out1.stdout, b"zero|one\n");

    // 2. Physical binary named `zsh`, invoked through a `bash` symlink!
    let cross_dir = dir.join("cross");
    std::fs::create_dir_all(&cross_dir).expect("mkdir cross");
    let zsh_phys = cross_dir.join("zsh");
    std::fs::copy(OSH_BIN, &zsh_phys).expect("copy osh as zsh");
    std::fs::set_permissions(&zsh_phys, std::fs::Permissions::from_mode(0o755))
        .expect("chmod zsh copy");
    let bash_via_zsh = link_to(&zsh_phys, &cross_dir, "bash");
    let out2 = Command::new(&bash_via_zsh)
        .args(["-c", &cmd])
        .output()
        .expect("run cross-named symlink ENOEXEC");
    assert_eq!(
        out2.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(out2.stdout, b"zero|one\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shims_dir_and_install_shims_enforce_safety_and_idempotency() {
    let dir = make_temp_dir("shims-cmd");
    let prefix = dir.join("prefix");
    let bin_dir = prefix.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let osh_link = link_to(Path::new(OSH_BIN), &bin_dir, "osh");

    // `--shims-dir` is side-effect free and derives `<prefix>/libexec/osh` without canonicalizing.
    let sd = Command::new(&osh_link)
        .env_remove("OSH_SHIMS_DIR")
        .arg("--shims-dir")
        .output()
        .expect("run --shims-dir");
    assert_eq!(sd.status.code(), Some(0));
    let expected_shims = prefix.join("libexec").join("osh");
    assert_eq!(
        String::from_utf8_lossy(&sd.stdout).trim(),
        expected_shims.to_string_lossy()
    );
    assert!(!expected_shims.exists(), "--shims-dir must not create dirs");

    // `OSH_SHIMS_DIR` overrides derived path.
    let custom_dir = dir.join("custom-shims");
    let sd_env = Command::new(&osh_link)
        .env("OSH_SHIMS_DIR", &custom_dir)
        .arg("--shims-dir")
        .output()
        .expect("run --shims-dir with env");
    assert_eq!(sd_env.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&sd_env.stdout).trim(),
        custom_dir.to_string_lossy()
    );

    // Reject trailing args on `--install-shims`.
    let bad_extra = Command::new(&osh_link)
        .args(["--install-shims", &custom_dir.to_string_lossy(), "-c"])
        .output()
        .expect("run --install-shims extra");
    assert_eq!(bad_extra.status.code(), Some(2));

    // Refuse system dirs and `osh`'s own `bin` dir.
    for blocked in ["/bin", "/usr/bin", &bin_dir.to_string_lossy()] {
        let out = Command::new(&osh_link)
            .args(["--install-shims", blocked])
            .output()
            .expect("run blocked --install-shims");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected refusal for {blocked}, stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Refuse overwriting unrelated regular file or unrelated symlink (without touching them).
    let conflict_dir = dir.join("conflict");
    std::fs::create_dir_all(&conflict_dir).expect("mkdir conflict");
    let fake_bash = conflict_dir.join("bash");
    std::fs::write(&fake_bash, b"keep-me").expect("seed fake bash");
    let conf_out = Command::new(&osh_link)
        .args(["--install-shims", &conflict_dir.to_string_lossy()])
        .output()
        .expect("run conflicting --install-shims");
    assert_eq!(conf_out.status.code(), Some(2));
    assert_eq!(
        std::fs::read(&fake_bash).expect("read fake bash"),
        b"keep-me"
    );
    assert!(
        !conflict_dir.join("zsh").exists(),
        "preflight must abort before linking"
    );

    // Successful install creates all 5 shims pointing to `osh_link` and is idempotent on rerun.
    for _ in 0..2 {
        let ok = Command::new(&osh_link)
            .args(["--install-shims", &custom_dir.to_string_lossy()])
            .output()
            .expect("run --install-shims");
        assert_eq!(
            ok.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }
    for name in ["zsh", "bash", "rbash", "sh", "dash"] {
        let target = std::fs::read_link(custom_dir.join(name)).expect("read shim symlink");
        assert_eq!(
            target, osh_link,
            "shim {name} should target logical osh path"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn osh_no_jit_disables_osr_compilation_including_nested_eval() {
    assert!(!env_disables_jit_value(None));
    assert!(!env_disables_jit_value(Some(OsStr::new(""))));
    assert!(!env_disables_jit_value(Some(OsStr::new("0"))));
    assert!(env_disables_jit_value(Some(OsStr::new("1"))));
    assert!(env_disables_jit_value(Some(OsStr::new("true"))));

    let script = b"i=0; while (( i < 200 )); do (( i++ )); done; eval 'j=0; while (( j < 200 )); do (( j++ )); done'";

    let mut jit_on = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    jit_on.set_jit_enabled(true);
    let st_on = jit_on.eval_source(script);
    assert_eq!(st_on.code(), 0);
    assert!(
        jit_on.osr_compiled_count() > 0,
        "expected OSR compilation with JIT enabled"
    );

    let mut jit_off = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    jit_off.set_jit_enabled(false);
    let st_off = jit_off.eval_source(script);
    assert_eq!(st_off.code(), 0);
    assert_eq!(
        jit_off.osr_compiled_count(),
        0,
        "expected zero OSR compilations with JIT disabled"
    );
}
