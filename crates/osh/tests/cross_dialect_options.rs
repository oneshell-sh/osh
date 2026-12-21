//! Options set inside `source --dialect=…` stay there, and the caller's options survive it.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Script(PathBuf);

impl Script {
    fn new(name: &str, body: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("osh-cross-opts-{}-{name}", std::process::id()));
        std::fs::write(&path, body).expect("write sourced script");
        Self(path)
    }

    fn path(&self) -> std::path::Display<'_> {
        self.0.display()
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_zsh(script: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh")
}

fn zsh_stdout(script: &str) -> String {
    let out = run_zsh(script);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={err}");
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

#[test]
fn options_set_by_a_bash_script_do_not_reach_the_zsh_caller() {
    let lib = Script::new("leak.bash", "set -f\nshopt -s nocasematch\nset -o posix\n");
    let out = zsh_stdout(&format!(
        "source --dialect=bash '{}'
         [[ -o noglob ]] && print noglob-reported
         [[ ABC == abc ]] && print case-ignored
         print -r -- /et[c]",
        lib.path()
    ));
    assert_eq!(out, "/etc\n");
}

#[test]
fn options_of_the_zsh_caller_survive_a_bash_script() {
    let lib = Script::new(
        "keep.bash",
        "echo /et[c]\n[[ -o noglob ]] && echo noglob-inherited\n:\n",
    );
    let out = zsh_stdout(&format!(
        "setopt noglob prompt_subst auto_pushd
         source --dialect=bash '{}'
         [[ -o noglob && -o prompt_subst && -o auto_pushd ]] && print kept
         print -r -- /et[c]",
        lib.path()
    ));
    assert_eq!(out, "/etc\nkept\n/et[c]\n");
}

#[test]
fn a_restricted_shell_stays_restricted_in_another_dialect() {
    let target = Script::new("restricted.out", "untouched");
    let lib = Script::new(
        "restricted.bash",
        &format!(
            "write() {{ echo changed > '{0}'; }}\n[[ -n $TRY ]] && echo changed > '{0}'\n:\n",
            target.path()
        ),
    );
    for escape in [
        "write",
        &format!("TRY=1; source --dialect=bash '{}'", lib.path()),
    ] {
        run_zsh(&format!(
            "source --dialect=bash '{}'; setopt restricted; {escape}",
            lib.path()
        ));
        let text = std::fs::read_to_string(&target.0).expect("read target");
        assert_eq!(text, "untouched", "{escape}");
    }
}
