#![forbid(unsafe_code)]

//! Wave 2 Bash Interactive & Runtime Parity regression tests verified against GNU Bash 5.3.

use std::path::PathBuf;
use std::process::{Command, Stdio};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-wave2-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_osh_bash(script: &str, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(OSH_BIN);
    cmd.args(["bash", "-c", script]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run osh bash")
}

fn run_gnu_bash(script: &str, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(BASH_BIN);
    cmd.args(["--norc", "--noprofile", "-c", script]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run gnu bash")
}

fn run_interactive_stdin(
    bin: &str,
    args: &[&str],
    stdin_script: &str,
    envs: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn interactive shell");
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(stdin_script.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait interactive shell")
}

#[test]
fn histappend_preserves_existing_histfile_on_exit() {
    let dir = make_temp_dir("histappend");
    let osh_hf = dir.join("osh.hist");
    let bash_hf = dir.join("bash.hist");
    std::fs::write(&osh_hf, b"old1\nold2\n").expect("seed osh hist");
    std::fs::write(&bash_hf, b"old1\nold2\n").expect("seed bash hist");

    let script = "shopt -s histappend\nhistory -s new1\nexit\n";
    let osh_out = run_interactive_stdin(
        OSH_BIN,
        &["bash", "-i"],
        script,
        &[("HISTFILE", osh_hf.to_str().expect("utf8"))],
    );
    let bash_out = run_interactive_stdin(
        BASH_BIN,
        &["--norc", "--noprofile", "-i"],
        script,
        &[("HISTFILE", bash_hf.to_str().expect("utf8"))],
    );
    assert_eq!(osh_out.status.code(), Some(0));
    assert_eq!(bash_out.status.code(), Some(0));
    let osh_bytes = std::fs::read(&osh_hf).expect("read osh hist");
    let bash_bytes = std::fs::read(&bash_hf).expect("read bash hist");
    let osh_text = String::from_utf8_lossy(&osh_bytes);
    let bash_text = String::from_utf8_lossy(&bash_bytes);
    // Both preserve pre-existing lines and append `new1`; non-TTY `osh bash -i` also logs the
    // `history -s new1` command line itself whereas GNU Bash omits that invocation line.
    assert!(
        osh_text.starts_with("old1\nold2\n") && osh_text.contains("\nnew1\n"),
        "expected osh histappend to preserve old lines and append new1, got: {osh_text:?}"
    );
    assert!(
        bash_text.starts_with("old1\nold2\n") && bash_text.contains("\nnew1\n"),
        "expected bash histappend to preserve old lines and append new1, got: {bash_text:?}"
    );

    // Without histappend, exit still replaces HISTFILE with session history.
    let osh_trunc = dir.join("trunc.hist");
    std::fs::write(&osh_trunc, b"stale\n").expect("seed trunc hist");
    let trunc_script = "shopt -u histappend\nhistory -c\nhistory -s only_new\nexit\n";
    let trunc_out = run_interactive_stdin(
        OSH_BIN,
        &["bash", "-i"],
        trunc_script,
        &[("HISTFILE", osh_trunc.to_str().expect("utf8"))],
    );
    assert_eq!(trunc_out.status.code(), Some(0));
    let trunc_bytes = std::fs::read(&osh_trunc).expect("read trunc hist");
    let trunc_text = String::from_utf8_lossy(&trunc_bytes);
    assert!(
        !trunc_text.contains("stale") && trunc_text.contains("only_new\n"),
        "expected trunc without histappend to drop stale lines and write only_new, got: {trunc_text:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn histtimeformat_honors_local_tz() {
    let dir = make_temp_dir("histtz");
    let hf = dir.join("hist");
    std::fs::write(&hf, b"#86400\nepoch_cmd\n").expect("write hist");
    for tz in ["Asia/Tokyo", "America/New_York", "UTC"] {
        let script = format!(
            "HISTTIMEFORMAT='%F %T %Z '\n\
             history -c\n\
             history -r '{}'\n\
             history 1\n",
            hf.display()
        );
        let osh_out = run_osh_bash(&script, &[("TZ", tz)]);
        let bash_out = run_gnu_bash(&script, &[("TZ", tz)]);
        assert_eq!(osh_out.status.code(), Some(0), "tz={tz}");
        assert_eq!(
            String::from_utf8_lossy(&osh_out.stdout),
            String::from_utf8_lossy(&bash_out.stdout),
            "tz={tz}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_dash_e_upper_and_dash_i_match_bash() {
    let script = concat!(
        "read -E x <<< 'alpha'; echo \"E:$?:$x\"\n",
        "read -i 'seed' y <<< 'beta'; echo \"i:$?:$y\"\n",
        "read -e -i 'seed' z <<< 'gamma'; echo \"ei:$?:$z\"\n",
        "read -i <<< 'delta' 2>/dev/null; echo \"missing_i:$?\"\n",
    );
    let osh_out = run_osh_bash(script, &[]);
    let bash_out = run_gnu_bash(script, &[]);
    assert_eq!(osh_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&bash_out.stdout)
    );

    // Zsh `read -E` preserves echoing to stdout.
    let zsh_out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "read -E x <<< 'echo_me'"])
        .output()
        .expect("run osh zsh read -E");
    assert_eq!(zsh_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&zsh_out.stdout), "echo_me\n");
}

#[test]
fn globsort_numeric_and_blocks_match_bash() {
    let dir = make_temp_dir("globsort");
    for name in ["1", "2", "10", "100", "a", "f1", "f2", "f10"] {
        std::fs::write(dir.join(name), b"").expect("create numeric test file");
    }
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("create sub");
    for name in ["1", "2", "10", "f2", "f10"] {
        std::fs::write(sub.join(name), b"").expect("create sub file");
    }
    std::fs::write(dir.join("blk0"), vec![]).expect("blk0");
    std::fs::write(dir.join("blk1"), vec![0u8; 10]).expect("blk1");
    std::fs::write(dir.join("blk2"), vec![0u8; 8192]).expect("blk2");

    let script = format!(
        "cd '{}'\n\
         GLOBSORT=numeric; echo \"num:\" *\n\
         GLOBSORT=-numeric; echo \"rnum:\" *\n\
         GLOBSORT=numeric; echo \"sub:\" sub/*\n\
         GLOBSORT=-numeric; echo \"rsub:\" sub/*\n\
         GLOBSORT=blocks; echo \"blk:\" blk*\n\
         GLOBSORT=-blocks; echo \"rblk:\" blk*\n\
         GLOBSORT=+; echo \"plus:\" *\n\
         GLOBSORT=-; echo \"minus:\" *\n",
        dir.display()
    );
    let osh_out = run_osh_bash(&script, &[]);
    let bash_out = run_gnu_bash(&script, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(osh_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&bash_out.stdout)
    );
}

#[test]
fn tier1_bash_case_honors_nocasematch() {
    let script = concat!(
        "check() { case \"$1\" in foo) echo hit;; *) echo miss;; esac; }\n",
        "check FOO\n",
        "shopt -s nocasematch\n",
        "check FOO\n",
        "check Foo\n",
        "shopt -u nocasematch\n",
        "check FOO\n",
        "check foo\n",
    );
    let osh_out = run_osh_bash(script, &[]);
    let bash_out = run_gnu_bash(script, &[]);
    assert_eq!(osh_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&bash_out.stdout)
    );
}

#[test]
fn funcnest_aborts_command_list_with_rc_1_in_bash() {
    let cases = [
        concat!(
            "FUNCNEST=2\n",
            "f() { echo \"enter $1\"; f $(($1 + 1)); echo \"after_call $1\"; }\n",
            "f 1; echo \"after_f rc=$?\"\n",
        ),
        concat!(
            "( FUNCNEST=1; f() { f; }; f || echo or_ran; echo after_or )\n",
            "echo \"or_sub_rc=$?\"\n",
        ),
        concat!(
            "( FUNCNEST=2; f() { f; }; eval 'f; echo inside_after'; echo \"outside=$?\" )\n",
            "echo \"eval_sub_rc=$?\"\n",
        ),
        concat!(
            "( FUNCNEST=1; g() { echo g; }; f() { g; echo after_g; }; f; echo after_f )\n",
            "echo \"nr_sub_rc=$?\"\n",
        ),
    ];
    for script in cases {
        let osh_out = run_osh_bash(script, &[]);
        let bash_out = run_gnu_bash(script, &[]);
        assert_eq!(
            osh_out.status.code(),
            bash_out.status.code(),
            "script: {script}\nosh stderr: {}\nbash stderr: {}",
            String::from_utf8_lossy(&osh_out.stderr),
            String::from_utf8_lossy(&bash_out.stderr),
        );
        assert_eq!(
            String::from_utf8_lossy(&osh_out.stdout),
            String::from_utf8_lossy(&bash_out.stdout),
            "script: {script}"
        );
        assert!(
            String::from_utf8_lossy(&osh_out.stderr)
                .contains("maximum function nesting level exceeded"),
            "osh stderr missing FUNCNEST diag: {:?}",
            String::from_utf8_lossy(&osh_out.stderr)
        );
    }
}

#[test]
fn globignore_enables_dotglob_and_comp_wordbreaks_default() {
    let script = concat!(
        "printf 'WB:%q\\n' \"$COMP_WORDBREAKS\"\n",
        "shopt dotglob\n",
        "GLOBIGNORE='*.tmp'\n",
        "shopt dotglob\n",
        "GLOBIGNORE=''\n",
        "shopt dotglob\n",
    );
    let osh_out = run_osh_bash(script, &[]);
    let bash_out = run_gnu_bash(script, &[]);
    assert_eq!(osh_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&bash_out.stdout)
    );

    // Pre-set COMP_WORDBREAKS from environment must be preserved.
    let preset = run_osh_bash(
        "printf '%s' \"$COMP_WORDBREAKS\"",
        &[("COMP_WORDBREAKS", ":=")],
    );
    assert_eq!(preset.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&preset.stdout), ":=");
}

#[test]
fn interactive_bash_source_hits_bc_cache_without_histexpand_while_direct_script_expands() {
    let dir = make_temp_dir("bash-bc-hist");
    let cache_dir = dir.join("bc-v1");
    let sourced = dir.join("lib.sh");
    let mut src = String::from("echo first\necho !!\n");
    while src.len() < 2600 {
        src.push_str("# padding line to exceed the bc-v1 admission threshold\n");
    }
    std::fs::write(&sourced, &src).expect("write sourced script");

    let source_cmd = format!(
        "set -o history -o histexpand; source '{}'",
        sourced.display()
    );
    let run_osh = || {
        Command::new(OSH_BIN)
            .args(["bash", "--norc", "-ic", &source_cmd])
            .env("HOME", &dir)
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("run osh bash -ic")
    };
    let bash_src = Command::new(BASH_BIN)
        .args(["--norc", "--noprofile", "-ic", &source_cmd])
        .env("HOME", &dir)
        .output()
        .expect("run gnu bash -ic");
    let osh1 = run_osh();
    assert_eq!(osh1.status.code(), Some(0));
    assert_eq!(bash_src.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&osh1.stdout),
        String::from_utf8_lossy(&bash_src.stdout)
    );
    assert_eq!(String::from_utf8_lossy(&osh1.stdout), "first\n!!\n");

    let snap_cache = || -> std::collections::BTreeMap<_, _> {
        std::fs::read_dir(&cache_dir)
            .expect("read cache dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "oshbc"))
            .map(|e| {
                (
                    e.file_name(),
                    e.metadata().expect("stat").modified().expect("mtime"),
                )
            })
            .collect()
    };
    let cache1 = snap_cache();
    assert_eq!(cache1.len(), 1, "expected 1 .oshbc cache entry for lib.sh");

    std::thread::sleep(std::time::Duration::from_millis(20));
    let osh2 = run_osh();
    assert_eq!(osh2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&osh2.stdout), "first\n!!\n");
    let cache2 = snap_cache();
    assert_eq!(
        cache1, cache2,
        "warm interactive source should reuse .oshbc without rewriting"
    );

    // Direct non-interactive script with explicit `set -o history -o histexpand` still expands `!!`.
    let direct = dir.join("direct.sh");
    std::fs::write(
        &direct,
        "set -o history -o histexpand\necho first\necho !!\n",
    )
    .expect("write direct script");
    let osh_direct = Command::new(OSH_BIN)
        .args(["bash", direct.to_str().expect("utf8")])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh bash direct");
    let bash_direct = Command::new(BASH_BIN)
        .args(["--norc", "--noprofile", direct.to_str().expect("utf8")])
        .output()
        .expect("run gnu bash direct");
    assert_eq!(osh_direct.status.code(), bash_direct.status.code());
    assert_eq!(
        String::from_utf8_lossy(&osh_direct.stdout),
        String::from_utf8_lossy(&bash_direct.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
