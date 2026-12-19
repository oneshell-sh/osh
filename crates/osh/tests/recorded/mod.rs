//! Runs scripts and compares them with what another shell did.

use std::process::{Command, Stdio};

/// Runs `script` and returns its output, followed by its error messages without their prefix.
fn run(dialect: &str, script: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_osh"))
        .args([dialect, "-f", "-c", script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/tmp")
        .stdin(Stdio::null())
        .output()
        .expect("run osh");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        text += without_prefix(line);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

/// Drops `osh: line 1: ` or `osh: ` from an error message.
fn without_prefix(line: &str) -> &str {
    if let Some((shell, rest)) = line.split_once(": line ")
        && (shell.contains('/') || shell.starts_with("osh"))
    {
        return rest.split_once(": ").map_or(rest, |(_, message)| message);
    }
    line.strip_prefix("osh: ")
        .or_else(|| line.strip_prefix("osh:1: "))
        .unwrap_or(line)
}

/// Runs each script and compares what it did with the recorded result.
pub fn check(dialect: &str, cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(dialect, script), *expected, "{script}");
    }
}
