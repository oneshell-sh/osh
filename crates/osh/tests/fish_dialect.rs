//! `osh` has no Fish parser, so it refuses to run Fish code.

use std::os::unix::process::CommandExt;
use std::process::Command;

#[test]
fn fish_is_rejected_instead_of_running_as_zsh() {
    let osh = || Command::new(env!("CARGO_BIN_EXE_osh"));
    let mut by_name = osh();
    by_name.arg0("/usr/bin/fish");
    let mut by_option = osh();
    by_option.args(["--dialect", "fish"]);
    let mut by_joined_option = osh();
    by_joined_option.arg("--dialect=fish");
    for mut command in [by_name, by_option, by_joined_option] {
        let out = command.args(["-c", "echo ran"]).output().expect("run osh");
        assert!(!out.status.success(), "{command:?}");
        assert_eq!(out.stdout, b"", "{command:?}");
        assert!(!out.stderr.is_empty(), "{command:?}");
    }
}
