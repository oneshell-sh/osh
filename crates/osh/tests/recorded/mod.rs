//! Runs scripts and compares them with what another shell did.

use std::process::{Command, Stdio};

/// Runs `script` and returns its output, followed by its error messages without their prefix.
pub fn run(dialect: &str, script: &str) -> String {
    let applet = match dialect {
        "--dialect=bash" | "bash" => "bash",
        "--dialect=zsh" | "zsh" => "zsh",
        "--dialect=posix" | "posix" | "dash" => "dash",
        "--dialect=sh" | "sh" => "sh",
        other => panic!("unsupported recorded test dialect: {other}"),
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args([applet, "-f", "-c", script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/tmp")
        .stdin(Stdio::null());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("run osh");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        text += without_prefix(line);
        text.push('\n');
    }
    text + &format!("exit {}", output.status.code().unwrap_or(-1))
}

/// Drops `<shell>: line <n>: `, `<shell>: `, or `<shell>:1: ` from an error message.
fn without_prefix(line: &str) -> &str {
    const SHELLS: &[&str] = &["osh", "zsh", "bash", "sh", "dash", "rbash"];
    if let Some((shell, rest)) = line.split_once(": line ") {
        let base = shell.split_once(": ").map_or(shell, |(s, _)| s);
        if base.contains('/') || SHELLS.contains(&base) {
            return rest.split_once(": ").map_or(rest, |(_, message)| message);
        }
    }
    for shell in SHELLS {
        if let Some(rest) = line.strip_prefix(shell)
            && let Some(msg) = rest
                .strip_prefix(": ")
                .or_else(|| rest.strip_prefix(":1: "))
        {
            return msg;
        }
    }
    line
}

/// Runs each script and compares what it did with the recorded result.
pub fn check(dialect: &str, cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        assert_eq!(run(dialect, script), *expected, "{script}");
    }
}
