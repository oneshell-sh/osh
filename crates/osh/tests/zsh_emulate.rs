#![forbid(unsafe_code)]

//! `emulate` gives every option the value that Zsh gives it, however the emulation is entered, and
//! the option listings match Zsh's.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

/// Defines `emit`, which prints every option. The names are read up front because the `(ok)` flags
/// do not parse in `sh` emulation.
const EMIT: &str = r#"typeset -ga K; K=(${(ok)options})
emit() { local k; for k in "${K[@]}"; do print -r -- "$k=${options[$k]}"; done; }
"#;

fn run(shell: &str, script: &str) -> (String, String, Option<i32>) {
    let mut cmd = Command::new(shell);
    if shell == OSH_BIN {
        cmd.arg("zsh");
    }
    let out = cmd
        .args(["-fc", script])
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("run {shell}: {err}"));
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

fn options(shell: &str, script: &str) -> BTreeMap<String, String> {
    let (out, err, _) = run(shell, &format!("{EMIT}{script}"));
    let values: BTreeMap<_, _> = out
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    assert!(
        values.len() > 190,
        "{shell} printed {} options for {script:?}: {err}",
        values.len()
    );
    values
}

fn assert_same_options(script: &str) {
    let zsh = options(ZSH_BIN, script);
    let osh = options(OSH_BIN, script);
    let wrong: Vec<_> = zsh
        .iter()
        .filter(|&(name, value)| osh.get(name) != Some(value))
        .map(|(name, value)| format!("{name}: zsh={value} osh={:?}", osh.get(name)))
        .collect();
    assert!(wrong.is_empty(), "{script:?}: {wrong:#?}");
}

fn assert_same_output(scripts: &[&str]) {
    for script in scripts {
        let (zsh, _, zsh_status) = run(ZSH_BIN, script);
        let (osh, err, osh_status) = run(OSH_BIN, script);
        assert_eq!((zsh, zsh_status), (osh, osh_status), "{script:?}: {err}");
    }
}

#[test]
fn every_way_into_an_emulation_sets_the_same_options_as_zsh() {
    let dir = std::env::temp_dir().join(format!("osh-emulate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create function directory");
    std::fs::write(dir.join("af"), "emit\n").expect("write autoload function");

    let changed = "setopt extendedglob nobareglobqual autocd nobanghist noglobalrcs errreturn \
                   pipefail cbases shwordsplit; ";
    for mode in ["zsh", "sh", "ksh", "csh"] {
        for reset in ["", "-R"] {
            for before in ["", changed] {
                for enter in [
                    format!("emulate {reset} {mode}; emit"),
                    format!("g() {{ emulate {reset} -L {mode}; emit; }}; g"),
                    format!("emulate {reset} {mode} -c 'emit'"),
                    format!("emulate {reset} {mode} -c 'f() {{ emit; }}'; f"),
                    format!(
                        "fpath=({}); emulate {reset} {mode} -c 'autoload -Uz af'; af",
                        dir.display()
                    ),
                    format!("emulate {reset} {mode} -c 'emulate csh'; emit"),
                ] {
                    assert_same_options(&format!("{before}{enter}"));
                }
            }
        }
    }
    std::fs::remove_dir_all(&dir).expect("remove function directory");
}

#[test]
fn listings_match_zsh() {
    assert_same_output(&[
        "setopt; setopt extendedglob noglob; setopt; unsetopt",
        "setopt kshoptionprint; setopt; unsetopt",
        "emulate csh; setopt; unsetopt; set -o; set +o",
        "emulate ksh; setopt; set +o",
        "emulate -R sh; setopt; unsetopt; set +o",
        "set -o; set +o",
        "emulate -l sh; emulate -lR ksh; emulate -l csh",
    ]);
}

#[test]
fn arguments_are_read_like_zsh() {
    assert_same_output(&[
        "emulate foo; emulate; emulate bash; emulate; emulate rksh; emulate",
        "emulate -L; echo $?; emulate -Lx zsh; echo $?; emulate -c 'echo x'; echo $?",
        "emulate zsh extra; echo $?; emulate zsh -c 'echo x' extra; echo $?",
        "emulate -L zsh -c 'echo x'; echo $?; emulate zsh -c; echo $?; emulate zsh -o; echo $?",
        "emulate sh -o nosuch; echo $?; emulate sh -q; echo $?; emulate",
        "emulate -l sh -o glob; echo $?",
        "emulate sh -uo extendedglob; print -r -- \"${options[unset]} ${options[extendedglob]}\"",
        "emulate - sh; emulate",
    ]);
}

#[test]
fn the_current_mode_is_what_was_asked_for_rather_than_guessed_from_options() {
    assert_same_output(&[
        "emulate sh; setopt cshjunkiequotes; emulate",
        "setopt shwordsplit shoptionletters; emulate",
        "f() { emulate -L ksh; emulate; }; f; emulate",
        "emulate sh -c 'f() { g; emulate; }'; g() { emulate; }; f; emulate",
        "emulate sh -c 'functions[g]=\"emulate\"'; g; emulate",
    ]);
}

#[test]
fn emulation_changes_options_and_nothing_else() {
    assert_same_output(&[
        "alias -g G=hi; emulate sh; eval 'echo G'",
        "alias -s txt=echo; emulate sh; eval 'a.txt'",
        "emulate sh; eval 'cat <(echo ps)'",
        "emulate sh; unsetopt posixstrings; eval 'x=$'\"'a\\\\0b'\"; echo ${#x}'",
        "emulate sh; x=$'a\\0b'; echo ${#x}",
        "for m in zsh sh ksh csh; do emulate $m; x=0; echo 1 | read x; echo $x; done",
        "unsetopt interactivecomments; eval 'echo a # b'",
        "disable -p '?'; emulate zsh -c 'disable -p'; disable -p; emulate zsh; disable -p",
    ]);
}

#[test]
fn export_is_global_without_globalexport() {
    assert_same_output(&[
        "unsetopt globalexport; f() { export X=1; typeset -x Z=3; typeset -p X; echo ${(t)Z}; }; f; \
         echo \"$X|$Z\"",
        "unsetopt globalexport; X=0; f() { export X; }; f; typeset -p X",
        "unsetopt globalexport; f() { local X=0; export X=1; echo ${(t)X}; }; f; echo \"[$X]\"",
        "emulate sh; f() { export X=1; readonly Y=2; }; f; echo \"$X|$Y\"",
    ]);
}
