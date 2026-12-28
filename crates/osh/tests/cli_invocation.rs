//! Integration tests for BusyBox-like multicall dispatch, retired alias rejection,
//! login detection, strict applet isolation, Bash `--dump-strings` refusal, ordered
//! `errexit`, `dash -f` glob suppression, symlink-verified `$BASH`, `ENOEXEC` fallback,
//! `osh shims-dir` / `osh install-shims`, and strengthened `OSH_NO_JIT` checks.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::{
    CliOption, EntryKind, ShellSession, env_disables_jit_value, parse_args, resolve_applet,
    resolve_invocation,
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
fn resolve_invocation_handles_multicall_applets_unknown_retired_and_login_paths() {
    let host = resolve_invocation(b"osh").expect("osh");
    assert_eq!(host.entry, EntryKind::MulticallHost);
    assert_eq!(host.dialect, DialectId::Zsh);
    assert!(!host.login);
    assert!(!host.restricted);
    assert!(!host.sh_letters);

    let win_host = resolve_invocation(br"C:\bin\OSH.EXE").expect("windows osh");
    assert_eq!(win_host.entry, EntryKind::MulticallHost);
    assert_eq!(win_host.dialect, DialectId::Zsh);
    assert!(!win_host.login);

    // Arbitrary unrecognized `argv[0]` labels (e.g. `exec -a specialname "$BASH"`) run as a
    // plain Zsh applet with zero `MulticallHost` privileges, while `osh <unknown>` stays rejected.
    let custom = resolve_invocation(b"mycustom-shell").expect("custom argv[0] applet fallback");
    assert_eq!(custom.entry, EntryKind::Applet);
    assert_eq!(custom.dialect, DialectId::Zsh);
    assert!(!custom.login);
    for args in [
        &["mycustom-shell", "--dialect=bash", "-c", ":"][..],
        &["mycustom-shell", "--no-jit", "-c", ":"][..],
        &["mycustom-shell", "--shims-dir"][..],
        &["mycustom-shell", "--install-shims"][..],
    ] {
        let err = parse_args(os_args(args)).expect_err(&format!("expected error for {args:?}"));
        assert_eq!(err.exit_code, 1, "wrong exit code for {args:?}: {err}");
    }
    assert_eq!(
        resolve_applet(b"mycustom-shell")
            .expect_err("osh mycustom-shell must remain rejected")
            .exit_code,
        2
    );

    let applet_cases = [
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
    for (name, dialect, emul, restricted, sh_letters) in applet_cases {
        let id = resolve_invocation(name).expect("applet invocation");
        assert_eq!(id.entry, EntryKind::Applet, "{name:?}");
        assert_eq!(id.dialect, dialect, "{name:?}");
        assert_eq!(id.argv0_emulate, emul, "{name:?}");
        assert_eq!(id.restricted, restricted, "{name:?}");
        assert_eq!(id.sh_letters, sh_letters, "{name:?}");

        let via_subcmd = resolve_applet(name).expect("resolve_applet");
        assert_eq!(via_subcmd.entry, EntryKind::Applet, "{name:?}");
        assert_eq!(via_subcmd.dialect, dialect, "{name:?}");
        assert_eq!(via_subcmd.argv0_emulate, emul, "{name:?}");
        assert_eq!(via_subcmd.restricted, restricted, "{name:?}");
        assert_eq!(via_subcmd.sh_letters, sh_letters, "{name:?}");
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
    assert_eq!(
        resolve_applet(b"fish")
            .expect_err("osh fish unsupported")
            .exit_code,
        2
    );

    // Login detection inspects raw `argv[0]` before basename splitting.
    let login_short = resolve_invocation(b"-bash").expect("-bash");
    assert!(login_short.login);
    assert_eq!(login_short.dialect, DialectId::Bash);

    let login_abs = resolve_invocation(b"-/tmp/bash").expect("-/tmp/bash");
    assert!(login_abs.login);
    assert_eq!(login_abs.dialect, DialectId::Bash);

    let not_login = resolve_invocation(b"/tmp/-bash").expect("/tmp/-bash fallback");
    assert_eq!(not_login.entry, EntryKind::Applet);
    assert_eq!(not_login.dialect, DialectId::Zsh);
    assert!(!not_login.login);
}

#[test]
fn multicall_host_dispatch_help_version_no_jit_and_rejections() {
    for args in [&[][..], &["help"][..], &["--help"][..], &["-h"][..]] {
        let out = Command::new(OSH_BIN)
            .args(args)
            .output()
            .expect("run osh help");
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        assert!(!out.stdout.is_empty(), "expected help output for {args:?}");
    }

    for args in [&["version"][..], &["--version"][..], &["-V"][..]] {
        let out = Command::new(OSH_BIN)
            .args(args)
            .output()
            .expect("run osh version");
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("multicall"),
            "expected multicall in version output for {args:?}: {stdout:?}"
        );
    }

    for args in [
        &["-fc", ":"][..],
        &["-c", ":"][..],
        &["script.sh"][..],
        &["--dialect=bash", "-c", ":"][..],
        &["--no-jit"][..],
    ] {
        let out = Command::new(OSH_BIN)
            .args(args)
            .output()
            .expect("run rejected osh invocation");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let no_jit_ok = Command::new(OSH_BIN)
        .args(["--no-jit", "zsh", "-fc", "print ok"])
        .output()
        .expect("run osh --no-jit zsh");
    assert_eq!(no_jit_ok.status.code(), Some(0));
    assert_eq!(no_jit_ok.stdout, b"ok\n");

    let exec_a = Command::new(OSH_BIN)
        .arg0("specialname")
        .args(["-c", "echo $0"])
        .output()
        .expect("run exec -a specialname");
    assert_eq!(exec_a.status.code(), Some(0));
    assert_eq!(exec_a.stdout, b"specialname\n");

    let exec_a_shims = Command::new(OSH_BIN)
        .arg0("specialname")
        .arg("--shims-dir")
        .output()
        .expect("run exec -a specialname --shims-dir");
    assert_eq!(exec_a_shims.status.code(), Some(1));

    let host_unknown = Command::new(OSH_BIN)
        .args(["mycustom-shell", "-c", ":"])
        .output()
        .expect("run osh mycustom-shell");
    assert_eq!(host_unknown.status.code(), Some(2));
}

#[test]
fn login_abs_path_and_multicall_login_set_bash_login_shell_option() {
    for (arg0, args) in [
        ("-/tmp/bash", &["-c", "shopt -q login_shell"][..]),
        ("-bash", &["-c", "shopt -q login_shell"][..]),
        ("osh", &["-bash", "-c", "shopt -q login_shell"][..]),
    ] {
        let out = Command::new(OSH_BIN)
            .arg0(arg0)
            .args(args)
            .output()
            .expect("run login bash check");
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected login_shell on for {arg0} {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn strict_applet_isolation_and_dump_strings_refusal() {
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

    // `bash shims-dir` treats `shims-dir` as a script path, not a management command.
    let bash_script = Command::new(OSH_BIN)
        .arg0("bash")
        .arg("shims-dir")
        .output()
        .expect("run bash shims-dir");
    assert_ne!(bash_script.status.code(), Some(0));
    assert!(
        bash_script.stdout.is_empty(),
        "bash shims-dir must not print shims dir: {:?}",
        String::from_utf8_lossy(&bash_script.stdout)
    );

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

    for (arg0, args) in [
        ("dash", vec!["-fc", "echo *"]),
        ("sh", vec!["-fc", "echo *"]),
        ("osh", vec!["dash", "-fc", "echo *"]),
        ("osh", vec!["bash", "-f", "-c", "echo *"]),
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

    // `osh bash` resolves `<shims_dir>/bash` when that symlink points to `OSH_BIN`.
    let shims_dir = dir.join("shims");
    std::fs::create_dir_all(&shims_dir).expect("mkdir shims");
    let shim_bash = link_to(osh_path, &shims_dir, "bash");
    let via_multicall = Command::new(OSH_BIN)
        .env("OSH_SHIMS_DIR", &shims_dir)
        .args(["bash", "-c", r#"echo "$BASH""#])
        .output()
        .expect("run osh bash with OSH_SHIMS_DIR");
    assert_eq!(via_multicall.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&via_multicall.stdout).trim(),
        shim_bash.to_string_lossy()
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
    assert_eq!(
        zv.stdout,
        concat!("zsh 5.9.3 (osh ", env!("CARGO_PKG_VERSION"), ")\n").as_bytes()
    );

    let sv = Command::new(&sh_link)
        .arg("--version")
        .output()
        .expect("sh --version");
    assert_eq!(sv.status.code(), Some(2));

    // `$ZSH_NAME` derives from `argv[0]` basename in Zsh/ksh mode and stays unset in strict POSIX `sh`.
    let ksh_link = dir.join("ksh");
    std::os::unix::fs::symlink(OSH_BIN, &ksh_link).expect("symlink ksh");
    for (bin, want) in [(&zsh_link, "zsh\n"), (&ksh_link, "ksh\n"), (&sh_link, "\n")] {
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

    // 2. Physical binary named `zsh`, invoked through a `bash` symlink.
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
    let expected_shims = prefix.join("libexec").join("osh");

    // `osh shims-dir` and `osh --shims-dir` are side-effect free and avoid canonicalizing.
    for cmd in ["shims-dir", "--shims-dir"] {
        let sd = Command::new(&osh_link)
            .env_remove("OSH_SHIMS_DIR")
            .arg(cmd)
            .output()
            .expect("run shims-dir");
        assert_eq!(sd.status.code(), Some(0), "cmd={cmd}");
        assert_eq!(
            String::from_utf8_lossy(&sd.stdout).trim(),
            expected_shims.to_string_lossy()
        );
        assert!(!expected_shims.exists(), "{cmd} must not create dirs");
    }

    // `OSH_SHIMS_DIR` overrides derived path.
    let custom_dir = dir.join("custom-shims");
    for cmd in ["shims-dir", "--shims-dir"] {
        let sd_env = Command::new(&osh_link)
            .env("OSH_SHIMS_DIR", &custom_dir)
            .arg(cmd)
            .output()
            .expect("run shims-dir with env");
        assert_eq!(sd_env.status.code(), Some(0), "cmd={cmd}");
        assert_eq!(
            String::from_utf8_lossy(&sd_env.stdout).trim(),
            custom_dir.to_string_lossy()
        );
    }

    for cmd in ["install-shims", "--install-shims"] {
        // Reject trailing args.
        let bad_extra = Command::new(&osh_link)
            .args([cmd, &custom_dir.to_string_lossy(), "-c"])
            .output()
            .expect("run install-shims extra");
        assert_eq!(bad_extra.status.code(), Some(2), "cmd={cmd}");

        // Refuse system dirs and `osh`'s own `bin` dir.
        for blocked in ["/bin", "/usr/bin", &bin_dir.to_string_lossy()] {
            let out = Command::new(&osh_link)
                .args([cmd, blocked])
                .output()
                .expect("run blocked install-shims");
            assert_eq!(
                out.status.code(),
                Some(2),
                "expected refusal for {cmd} {blocked}, stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // Refuse overwriting unrelated regular file without touching it.
    let conflict_dir = dir.join("conflict");
    std::fs::create_dir_all(&conflict_dir).expect("mkdir conflict");
    let fake_bash = conflict_dir.join("bash");
    std::fs::write(&fake_bash, b"keep-me").expect("seed fake bash");
    let conf_out = Command::new(&osh_link)
        .args(["install-shims", &conflict_dir.to_string_lossy()])
        .output()
        .expect("run conflicting install-shims");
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
    for cmd in ["install-shims", "--install-shims"] {
        let ok = Command::new(&osh_link)
            .args([cmd, &custom_dir.to_string_lossy()])
            .output()
            .expect("run install-shims");
        assert_eq!(
            ok.status.code(),
            Some(0),
            "cmd={cmd} stderr: {}",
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
fn shims_dir_detects_homebrew_opt_and_cellar_layouts() {
    let dir = make_temp_dir("shims-brew");
    let brew = dir.join("homebrew");
    let cellar = brew.join("Cellar").join("osh").join("0.1.0");
    let cellar_bin = cellar.join("bin");
    let cellar_shims = cellar.join("libexec").join("osh");
    let brew_bin = brew.join("bin");
    let brew_opt = brew.join("opt");
    std::fs::create_dir_all(&cellar_bin).expect("mkdir cellar bin");
    std::fs::create_dir_all(&cellar_shims).expect("mkdir cellar shims");
    std::fs::create_dir_all(&brew_bin).expect("mkdir brew bin");
    std::fs::create_dir_all(&brew_opt).expect("mkdir brew opt");

    let cellar_osh = cellar_bin.join("osh");
    std::fs::copy(OSH_BIN, &cellar_osh).expect("copy osh into cellar");
    std::fs::set_permissions(&cellar_osh, std::fs::Permissions::from_mode(0o755))
        .expect("chmod cellar osh");

    let brew_osh_link = link_to(&cellar_osh, &brew_bin, "osh");
    let opt_osh_link = brew_opt.join("osh");
    std::os::unix::fs::symlink(&cellar, &opt_osh_link).expect("symlink opt/osh -> Cellar");

    let out_opt = Command::new(&brew_osh_link)
        .env_remove("OSH_SHIMS_DIR")
        .arg("shims-dir")
        .output()
        .expect("run brew shims-dir");
    assert_eq!(
        out_opt.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_opt.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_opt.stdout).trim(),
        opt_osh_link.join("libexec").join("osh").to_string_lossy()
    );

    // Without `opt/osh`, fall back to canonical Cellar `libexec/osh`.
    std::fs::remove_file(&opt_osh_link).expect("remove opt/osh symlink");
    let out_cellar = Command::new(&brew_osh_link)
        .env_remove("OSH_SHIMS_DIR")
        .arg("shims-dir")
        .output()
        .expect("run cellar shims-dir");
    assert_eq!(
        out_cellar.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_cellar.stderr)
    );
    let expected_cellar = std::fs::canonicalize(&cellar_shims).expect("canonicalize cellar shims");
    let actual_cellar = std::fs::canonicalize(String::from_utf8_lossy(&out_cellar.stdout).trim())
        .expect("canonicalize actual cellar shims");
    assert_eq!(actual_cellar, expected_cellar);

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
