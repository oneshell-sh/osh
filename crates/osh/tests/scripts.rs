#![forbid(unsafe_code)]

//! Runs the files in `scripts`, and compares with what Bash 5.3 or Zsh 5.9.2 wrote for them.
//!
//! To record one again, run `env -i PATH=/usr/bin:/bin bash --norc NAME.bash </dev/null >NAME.bash.out
//! 2>&1` in that directory, or the same with `zsh -f`.

use std::path::Path;
use std::process::{Command, Stdio};

fn check(dialect: &str, name: &str) {
    let script = format!("{name}.{dialect}");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scripts");
    let expected = std::fs::read_to_string(dir.join(format!("{script}.out"))).expect("recorded");
    let no_rc = if dialect == "bash" { "--norc" } else { "-f" };
    let output = Command::new("/bin/sh")
        .args(["-c", "exec \"$@\" 2>&1", "sh", env!("CARGO_BIN_EXE_osh")])
        .args([&format!("--dialect={dialect}"), no_rc, &script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("run osh");
    let text = String::from_utf8_lossy(&output.stdout);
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
