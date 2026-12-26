#![forbid(unsafe_code)]

//! Starting external commands: scripts without a `#!` line, and the message and status when a
//! command cannot be started. Expected output was recorded from Zsh 5.9.2 and Bash 5.3.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

struct TempDir(PathBuf);

impl TempDir {
    fn with_programs(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("osh-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create directory");
        for (file, text, mode) in [
            ("plain", &b"echo \"ran $0 $*\"\nexit 3\n"[..], 0o755),
            ("empty", b"", 0o755),
            ("binary", b"\x01\x00\x02\n", 0o755),
            ("lost", b"#!/nosuch/shell\n", 0o755),
            ("data", b"text\n", 0o644),
        ] {
            let path = dir.join(file);
            fs::write(&path, text).expect("write program");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("set mode");
        }
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check(dir: &Path, args: &[&str], cases: &[(&str, &str)]) {
    for (script, expected) in cases {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
        cmd.args(args)
            .arg(format!("{{ {script}\n}} 2>&1; echo $?"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir(dir);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        let output = cmd.output().expect("run osh");
        let text = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = text
            .lines()
            .map(|line| {
                line.strip_prefix("zsh:1: ")
                    .or_else(|| line.strip_prefix("zsh: "))
                    .or_else(|| line.strip_prefix("osh: "))
                    .unwrap_or(line)
            })
            .map(|line| line.split_once(": line 1: ").map_or(line, |(_, rest)| rest))
            .collect();
        assert_eq!(lines.join("\n"), *expected, "{script}");
    }
}

const PLAIN_SCRIPTS: &[(&str, &str)] = &[
    ("./plain a b", "ran ./plain a b\n3"),
    ("command ./plain a", "ran ./plain a\n3"),
    ("(exec ./plain a)", "ran ./plain a\n3"),
    ("./plain a | cat", "ran ./plain a\n0"),
    ("x=$(./plain a); echo \"$x\"", "ran ./plain a\n0"),
    ("./plain a & wait $!", "ran ./plain a\n3"),
    ("./empty", "0"),
    (
        "mkdir -p ./-d; cp plain ./-d/plain; -d/plain a; PATH=-d:$PATH plain a",
        "ran -d/plain a\nran -d/plain a\n3",
    ),
];

#[test]
fn zsh() {
    let dir = TempDir::with_programs("launch-zsh");
    check(&dir.0, &["zsh", "-fc"], PLAIN_SCRIPTS);
    check(
        &dir.0,
        &["zsh", "-fc"],
        &[
            ("./binary", "exec format error: ./binary\n126"),
            (
                "./lost",
                "./lost: bad interpreter: /nosuch/shell: no such file or directory\n127",
            ),
            ("./data", "permission denied: ./data\n126"),
            ("command ./data", "permission denied: ./data\n126"),
            ("(exec ./data)", "permission denied: ./data\n126"),
            ("./", "permission denied: ./\n126"),
            ("./data/x", "not a directory: ./data/x\n127"),
            ("/nosuch", "no such file or directory: /nosuch\n127"),
            ("(exec /nosuch)", "no such file or directory: /nosuch\n127"),
            ("nosuch", "command not found: nosuch\n127"),
            ("''", "permission denied: \n126"),
        ],
    );
}

#[test]
fn bash() {
    let dir = TempDir::with_programs("launch-bash");
    let args = ["bash", "-c"];
    check(&dir.0, &args, PLAIN_SCRIPTS);
    check(
        &dir.0,
        &args,
        &[
            (
                "./binary",
                "./binary: cannot execute binary file: Exec format error\n126",
            ),
            ("./data", "./data: Permission denied\n126"),
            ("command ./data", "./data: Permission denied\n126"),
            ("(exec ./data)", "./data: Permission denied\n126"),
            ("./", "./: Is a directory\n126"),
            ("./data/x", "./data/x: Not a directory\n126"),
            ("/nosuch", "/nosuch: No such file or directory\n127"),
            ("nosuch", "nosuch: command not found\n127"),
            ("(exec nosuch)", "exec: nosuch: not found\n127"),
            (": > ./data/x", "./data/x: Not a directory\n1"),
            (
                "set -C; : > data",
                "data: cannot overwrite existing file\n1",
            ),
        ],
    );
}
