//! Integration tests for `osh setup` wizard, idempotency, MCP config, undo, and `osh doctor`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("osh-setup-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn setup_help_and_non_interactive_guard() {
    let help = Command::new(OSH_BIN)
        .args(["setup", "--help"])
        .output()
        .expect("run setup --help");
    assert_eq!(help.status.code(), Some(0));
    let out = String::from_utf8_lossy(&help.stdout);
    assert!(out.contains("osh setup status"), "stdout={out}");
    assert!(out.contains("osh setup undo"), "stdout={out}");

    let bare = Command::new(OSH_BIN)
        .arg("setup")
        .output()
        .expect("run bare setup non-interactively");
    assert_eq!(bare.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bare.stderr);
    assert!(err.contains("osh setup --yes"), "stderr={err}");
}

#[test]
fn setup_dry_run_writes_nothing() {
    let dir = make_temp_dir("dry");
    let shims = dir.join("shims");
    let out = Command::new(OSH_BIN)
        .args([
            "setup",
            "--dry-run",
            "--shell",
            "zsh",
            "--path",
            "--mcp",
            "claude",
            "--skill",
        ])
        .env("HOME", &dir)
        .env("OSH_SHIMS_DIR", &shims)
        .env("XDG_CONFIG_HOME", dir.join("cfg"))
        .output()
        .expect("run setup --dry-run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!shims.exists(), "dry-run must not create shims dir");
    assert!(
        !dir.join(".zshrc").exists(),
        "dry-run must not write .zshrc"
    );
    assert!(
        !dir.join(".claude.json").exists(),
        "dry-run must not write .claude.json"
    );
    assert!(
        !dir.join(".agents/skills/osh/SKILL.md").exists(),
        "dry-run must not write SKILL.md"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn setup_yes_idempotent_doctor_and_undo() {
    let dir = make_temp_dir("full");
    let shims = dir.join("shims");
    let cfg = dir.join("cfg");
    fs::write(dir.join(".zshrc"), "export USER_CUSTOM=1\n").expect("seed .zshrc");
    fs::write(
        dir.join(".claude.json"),
        r#"{"theme":"dark","mcpServers":{"keep":{"command":"echo"}}}"#,
    )
    .expect("seed .claude.json");
    fs::create_dir_all(dir.join(".codex")).expect("mkdir .codex");
    fs::write(dir.join(".codex/config.toml"), "model = \"o3\"\n").expect("seed config.toml");

    let run_once = || {
        Command::new(OSH_BIN)
            .args([
                "setup",
                "--yes",
                "--shell",
                "zsh",
                "--mcp",
                "claude",
                "--mcp",
                "codex",
                "--mcp",
                "cursor",
                "--mcp",
                "antigravity",
                "--mcp",
                "opencode",
                "--skill",
            ])
            .env("HOME", &dir)
            .env("OSH_SHIMS_DIR", &shims)
            .env("XDG_CONFIG_HOME", &cfg)
            .env_remove("ZDOTDIR")
            .output()
            .expect("run setup --yes")
    };

    let first = run_once();
    assert_eq!(
        first.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    let zshrc_after_1 = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc");
    assert!(zshrc_after_1.contains("export USER_CUSTOM=1"));
    assert_eq!(zshrc_after_1.matches("# >>> osh >>>").count(), 1);
    assert_eq!(zshrc_after_1.matches("# <<< osh <<<").count(), 1);

    let second = run_once();
    assert_eq!(
        second.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );
    let zshrc_after_2 = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc 2");
    assert_eq!(zshrc_after_1, zshrc_after_2, "setup must be idempotent");

    let doctor = Command::new(OSH_BIN)
        .arg("doctor")
        .env("HOME", &dir)
        .env("OSH_SHIMS_DIR", &shims)
        .env("XDG_CONFIG_HOME", &cfg)
        .env_remove("ZDOTDIR")
        .output()
        .expect("run doctor");
    assert_eq!(doctor.status.code(), Some(0));
    let doc_out = String::from_utf8_lossy(&doctor.stdout);
    assert!(doc_out.contains("setup:"), "doctor={doc_out}");
    assert!(doc_out.contains("zsh: ok ->"), "doctor={doc_out}");
    assert!(doc_out.contains("claude(configured)"), "doctor={doc_out}");
    assert!(doc_out.contains("codex(configured)"), "doctor={doc_out}");
    assert!(doc_out.contains("opencode(configured)"), "doctor={doc_out}");

    let status = Command::new(OSH_BIN)
        .args(["setup", "status"])
        .env("HOME", &dir)
        .env("OSH_SHIMS_DIR", &shims)
        .env("XDG_CONFIG_HOME", &cfg)
        .env_remove("ZDOTDIR")
        .output()
        .expect("run setup status");
    assert_eq!(status.status.code(), Some(0));
    let st_out = String::from_utf8_lossy(&status.stdout);
    assert!(st_out.contains("shims: healthy"), "status={st_out}");
    assert!(st_out.contains("agent skill:"), "status={st_out}");

    let undo = Command::new(OSH_BIN)
        .args(["setup", "undo", "--mcp"])
        .env("HOME", &dir)
        .env("OSH_SHIMS_DIR", &shims)
        .env("XDG_CONFIG_HOME", &cfg)
        .env_remove("ZDOTDIR")
        .output()
        .expect("run setup undo --mcp");
    assert_eq!(
        undo.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&undo.stderr)
    );

    let zshrc_final = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc final");
    assert_eq!(zshrc_final, "export USER_CUSTOM=1\n");
    let claude_final = fs::read_to_string(dir.join(".claude.json")).expect("read .claude.json");
    assert!(claude_final.contains("\"keep\""));
    assert!(!claude_final.contains("\"osh\""));
    let codex_final = fs::read_to_string(dir.join(".codex/config.toml")).expect("read config.toml");
    assert_eq!(codex_final, "model = \"o3\"\n");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn doctor_detects_shadowed_osh_and_stale_shims() {
    let dir = make_temp_dir("shadow");
    let fake_bin = dir.join("fake_bin");
    let shims = dir.join("shims");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");
    fs::create_dir_all(&shims).expect("mkdir shims");
    let fake_osh = fake_bin.join("osh");
    fs::write(&fake_osh, b"#!/bin/sh\n").expect("write fake osh");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.join("nonexistent-osh"), shims.join("zsh"))
            .expect("dangling shim");
        std::os::unix::fs::symlink(&fake_osh, shims.join("bash")).expect("stale shim");
    }

    let out = Command::new(OSH_BIN)
        .arg("doctor")
        .env("HOME", &dir)
        .env("PATH", &fake_bin)
        .env("OSH_SHIMS_DIR", &shims)
        .output()
        .expect("run doctor with shadow");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("shadowed by"), "doctor={stdout}");
    assert!(stdout.contains("broken ->"), "doctor={stdout}");
    assert!(stdout.contains("stale ->"), "doctor={stdout}");
    assert!(
        stdout.contains("Repair shims: osh install-shims"),
        "doctor={stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn setup_snippet_adapts_to_terminal_program() {
    let out = Command::new(OSH_BIN)
        .args(["setup", "snippet", "--shell", "zsh"])
        .env("TERM_PROGRAM", "ghostty")
        .env_remove("TMUX")
        .output()
        .expect("run setup snippet");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Ghostty"), "stdout={stdout}");
    assert!(stdout.contains("command = "), "stdout={stdout}");
    assert!(stdout.contains("mcpServers"), "stdout={stdout}");
}
