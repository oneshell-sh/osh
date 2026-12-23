#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 14 Zsh interactive navigation, directory stack, tilde expansion,
//! and suffix alias parity tests.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("osh_wave14_{label}_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let dir = fs::canonicalize(&dir).unwrap_or(dir);
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_zsh_interactive(script: &str, extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(OSH_BIN);
    cmd.args(["zsh", "-fi"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PS1", "")
        .env("RPS1", "")
        .env("PROMPT", "");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn osh zsh -fi");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .expect("write interactive script");
    }
    child.wait_with_output().expect("wait osh zsh -fi")
}

fn run_zsh_noninteractive(script: &str) -> Output {
    Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh zsh -fc")
}

#[test]
fn zsh_autocd_supports_dotdot_subdir_cdpath_and_cdable_vars() {
    let tmp = TempDir::new("autocd");
    let sub_a = tmp.path().join("sub_a");
    let cdbase = tmp.path().join("cdbase");
    let cdtgt = cdbase.join("targetdir");
    let cdvar = tmp.path().join("vardir");
    let bin = tmp.path().join("bin");
    let clash = sub_a.join("mycmd");
    fs::create_dir_all(&sub_a).expect("mkdir sub_a");
    fs::create_dir_all(&cdtgt).expect("mkdir targetdir");
    fs::create_dir_all(&cdvar).expect("mkdir vardir");
    fs::create_dir_all(&bin).expect("mkdir bin");
    fs::create_dir_all(&clash).expect("mkdir clash dir");

    let exe = bin.join("mycmd");
    fs::write(&exe, "#!/bin/sh\necho PATH_WON\n").expect("write mycmd");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod mycmd");
    }

    let script = format!(
        "setopt autocd cdablevars\n\
         cd '{}'\n\
         ..\n\
         print -r -- \"DOTDOT=$PWD\"\n\
         sub_a\n\
         print -r -- \"SUB=$PWD\"\n\
         CDPATH='{}'\n\
         targetdir\n\
         print -r -- \"CDPATH=$PWD\"\n\
         myvar='{}'\n\
         myvar\n\
         print -r -- \"CDABLE=$PWD\"\n\
         cd '{}'\n\
         PATH='{}:'$PATH\n\
         mycmd\n\
         print -r -- \"AFTER_CMD=$PWD\"\n",
        sub_a.display(),
        cdbase.display(),
        cdvar.display(),
        sub_a.display(),
        bin.display()
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("DOTDOT={}", tmp.path().display())),
        "stdout={stdout:?} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(&format!("SUB={}", sub_a.display())),
        "stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("CDPATH={}", cdtgt.display())),
        "stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&cdtgt.display().to_string()),
        "CDPATH autocd should print resolved dir: stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("CDABLE={}", cdvar.display())),
        "stdout={stdout:?}"
    );
    assert!(
        stdout.contains("~myvar\n"),
        "CDABLE_VARS autocd should print ~var: stdout={stdout:?}"
    );
    assert!(
        stdout.contains("PATH_WON\n"),
        "PATH command must beat directory: stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("AFTER_CMD={}", sub_a.display())),
        "stdout={stdout:?}"
    );

    // Non-interactive zsh -fc must never perform autocd even with setopt autocd.
    let ni = run_zsh_noninteractive(&format!("setopt autocd; cd '{}'; ..", sub_a.display()));
    assert!(!ni.status.success(), "non-interactive autocd must fail");
}

#[test]
fn zsh_cd_stack_offsets_respect_autopushd_and_pushdminus() {
    let tmp = TempDir::new("cdstack");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    for d in [&a, &b, &c] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let script = format!(
        "setopt autopushd pushdminus\n\
         alias 1='cd -1'\n\
         cd '{}'\n\
         cd '{}'\n\
         cd '{}'\n\
         1\n\
         print -r -- \"AP_PWD=$PWD\"\n\
         dirs -v\n\
         unsetopt autopushd\n\
         cd '{}'\n\
         pushd -q '{}'\n\
         pushd -q '{}'\n\
         cd -1\n\
         print -r -- \"NOAP_PWD=$PWD\"\n\
         dirs -v\n\
         unsetopt pushdminus\n\
         cd '{}'\n\
         pushd -q '{}'\n\
         pushd -q '{}'\n\
         cd +1\n\
         print -r -- \"PLUS1_PWD=$PWD\"\n",
        a.display(),
        b.display(),
        c.display(),
        a.display(),
        b.display(),
        c.display(),
        a.display(),
        b.display(),
        c.display()
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains(&format!("AP_PWD={}", b.display())),
        "stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!(
            "0\t{}\n1\t{}\n2\t{}",
            b.display(),
            c.display(),
            a.display()
        )),
        "AUTO_PUSHD cd -1 stack mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("NOAP_PWD={}", b.display())),
        "stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("0\t{}\n1\t{}", b.display(), a.display())),
        "NO_AUTO_PUSHD cd -1 stack mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("PLUS1_PWD={}", b.display())),
        "stdout={stdout:?} stderr={stderr:?}"
    );
}

#[test]
fn zsh_cdpath_cwd_precedence_and_cdsilent() {
    let tmp = TempDir::new("cdpath");
    let cwd = tmp.path().join("cwd");
    let cdbase = tmp.path().join("cdbase");
    let local_dup = cwd.join("dup");
    let base_dup = cdbase.join("dup");
    let only_base = cdbase.join("only");
    for d in [&local_dup, &base_dup, &only_base] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let script = format!(
        "cd '{}'\n\
         CDPATH='{}'\n\
         cd dup\n\
         print -r -- \"DUP=$PWD\"\n\
         cd '{}'\n\
         print -r -- \"BEFORE_ONLY\"\n\
         cd only\n\
         print -r -- \"ONLY=$PWD\"\n\
         cd '{}'\n\
         setopt cdsilent\n\
         print -r -- \"BEFORE_SILENT\"\n\
         cd only\n\
         print -r -- \"SILENT=$PWD\"\n\
         unsetopt cdsilent\n\
         cd '{}'\n\
         print -r -- \"BEFORE_Q\"\n\
         cd -q only\n\
         print -r -- \"Q=$PWD\"\n",
        cwd.display(),
        cdbase.display(),
        cwd.display(),
        cwd.display(),
        cwd.display(),
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains(&format!("DUP={}", local_dup.display())),
        "CWD must beat CDPATH in Zsh: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!(
            "BEFORE_ONLY\n{}\nONLY={}",
            only_base.display(),
            only_base.display()
        )),
        "CDPATH cd must print target path: stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("BEFORE_SILENT\nSILENT={}", only_base.display())),
        "CD_SILENT must suppress CDPATH output: stdout={stdout:?}"
    );
    assert!(
        stdout.contains(&format!("BEFORE_Q\nQ={}", only_base.display())),
        "cd -q must suppress CDPATH output: stdout={stdout:?}"
    );
}

#[test]
fn zsh_pushd_popd_output_respects_interactive_quiet_and_pushdsilent() {
    let tmp = TempDir::new("pushdsilent");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    for d in [&a, &b, &c] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let script = format!(
        "cd '{}'\n\
         print -r -- \"P1\"\n\
         pushd '{}'\n\
         print -r -- \"P2\"\n\
         pushd '{}'\n\
         print -r -- \"POP1\"\n\
         popd +1\n\
         print -r -- \"POP2\"\n\
         popd\n\
         setopt pushdsilent\n\
         print -r -- \"S1\"\n\
         pushd '{}'\n\
         print -r -- \"S2\"\n\
         popd\n\
         print -r -- \"S3\"\n",
        a.display(),
        b.display(),
        c.display(),
        b.display(),
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains(&format!("P1\n{} {}\nP2", b.display(), a.display())),
        "interactive pushd must print stack: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("POP1\n{} {}\nPOP2", c.display(), a.display())),
        "popd +1 must remove entry 1 and print stack: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("POP2\n{}\nS1", a.display())),
        "popd must print remaining stack: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("S1\nS2\nS3"),
        "PUSHD_SILENT must suppress pushd/popd output: stdout={stdout:?} stderr={stderr:?}"
    );

    // Non-interactive pushd/popd remain silent.
    let ni = run_zsh_noninteractive(&format!(
        "cd '{}'; pushd '{}'; popd",
        a.display(),
        b.display()
    ));
    assert!(ni.status.success());
    assert!(
        ni.stdout.is_empty(),
        "non-interactive pushd/popd must be silent: {:?}",
        String::from_utf8_lossy(&ni.stdout)
    );
}

#[test]
fn zsh_suffix_aliases_support_paths_and_reject_dotfiles() {
    let tmp = TempDir::new("suffix");
    let script = format!(
        "alias -s oshx='print -r -- OPEN'\n\
         foo.oshx a1\n\
         ./bar.oshx a2\n\
         {}/baz.oshx a3\n\
         .oshx\n\
         print -r -- \"DOT_RC=$?\"\n",
        tmp.path().display()
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("OPEN foo.oshx a1\n"),
        "bare suffix alias failed: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("OPEN ./bar.oshx a2\n"),
        "relative path suffix alias failed: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("OPEN {}/baz.oshx a3\n", tmp.path().display())),
        "absolute path suffix alias failed: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("DOT_RC=127\n"),
        "dotfile must not match suffix alias: stdout={stdout:?} stderr={stderr:?}"
    );
}

#[test]
fn zsh_tilde_dirstack_hash_d_and_autonamedirs() {
    let tmp = TempDir::new("tilde");
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    for d in [&a, &b, &c] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let script = format!(
        "cd '{}'\n\
         pushd -q '{}'\n\
         pushd -q '{}'\n\
         print -r -- \"NOPM:\" ~0 ~1 ~2 ~+1 ~-1 ~-0\n\
         setopt pushdminus\n\
         print -r -- \"PM:\" ~0 ~1 ~2 ~+1 ~-1 ~-0\n\
         hash -d proj='{}'\n\
         print -r -- \"HASH=~proj\"\n\
         print -r -- \"HASH_EXP:\" ~proj\n\
         foo='{}'\n\
         print -r -- \"VAR:\" ~foo\n\
         setopt autonamedirs\n\
         bar='{}'\n\
         print -r -- \"AUTO:\" ~bar\n",
        a.display(),
        b.display(),
        c.display(),
        b.display(),
        a.display(),
        c.display(),
    );
    let out = run_zsh_interactive(&script, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains(&format!(
            "NOPM: {} {} {} {} {} {}",
            c.display(),
            b.display(),
            a.display(),
            b.display(),
            b.display(),
            a.display()
        )),
        "NOPM tilde mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!(
            "PM: {} {} {} {} {} {}",
            c.display(),
            b.display(),
            a.display(),
            b.display(),
            b.display(),
            c.display()
        )),
        "PM tilde mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("HASH_EXP: {}", b.display())),
        "hash -d tilde mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("VAR: {}", a.display())),
        "var tilde mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains(&format!("AUTO: {}", c.display())),
        "autonamedirs tilde mismatch: stdout={stdout:?} stderr={stderr:?}"
    );
}
