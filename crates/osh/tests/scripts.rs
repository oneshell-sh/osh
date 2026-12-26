#![forbid(unsafe_code)]

//! Runs the files in `scripts`, and compares with what Bash 5.3 or Zsh 5.9.2 wrote for them.
//!
//! To record one again, run `env -i PATH=/usr/bin:/bin bash --norc NAME.bash </dev/null >NAME.bash.out
//! 2>&1` in that directory, or the same with `zsh -f`.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

fn check(dialect: &str, name: &str) {
    let script = format!("{name}.{dialect}");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scripts");
    let expected = std::fs::read_to_string(dir.join(format!("{script}.out"))).expect("recorded");
    let no_rc = if dialect == "bash" { "--norc" } else { "-f" };
    let (mut reader, writer) = std::io::pipe().expect("pipe");
    let writer_err = writer.try_clone().expect("clone pipe writer");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args([dialect, no_rc, &script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(writer_err));
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let mut child = cmd.spawn().expect("run osh");
    drop(cmd);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).expect("read output");
    let _ = child.wait().expect("wait osh");
    let text = String::from_utf8_lossy(&bytes);
    for (number, (line, wanted)) in text.lines().zip(expected.lines()).enumerate() {
        assert_eq!(
            line,
            wanted,
            "line {} of the output of {script}",
            number + 1
        );
    }
    assert_eq!(text, expected, "{script}");
}

macro_rules! scripts {
    ($dialect:ident: $($name:ident),* $(,)?) => {
        mod $dialect {
            $(
                #[test]
                fn $name() {
                    super::check(stringify!($dialect), stringify!($name));
                }
            )*
        }
    };
}

scripts!(zsh: functions);
#[cfg(not(target_os = "linux"))]
scripts!(bash: functions, nested_lines);
// These name the paths and the platform of the host on which they were recorded.
#[cfg(target_os = "linux")]
scripts!(bash: functions, lookup, nested_lines, params);
