#![forbid(unsafe_code)]

//! Wave 6 Zsh Module parity regression tests:
//! 1. Default autoload for `zsh/termcap` (`$termcap`) and `zsh/terminfo` (`$terminfo`)
//!    with `$TERM` reactivity, load-on-access (`zmodload -e`: `1 -> 0`), unload, and `-F`/`-Fa`.
//! 2. Unprefixed `zsh/files` builtins (`chgrp`, `chmod`, `chown`, `ln`, `mkdir`, `mv`, `rm`,
//!    `rmdir`, `sync`) strictly gated on `zmodload zsh/files` and isolated from Bash.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-w6-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn zsh_termcap_and_terminfo_default_autoload_and_term_reactivity() {
    let script = r#"
# Before any access, neither module is loaded yet.
zmodload -e zsh/termcap; print -r -- "tc_pre=$?"
zmodload -e zsh/terminfo; print -r -- "ti_pre=$?"

# Accessing termcap[Co] triggers autoload and respects TERM=xterm-256color.
export TERM=xterm-256color
print -r -- "tc_Co=${termcap[Co]}"
zmodload -e zsh/termcap; print -r -- "tc_post_cap=$?"
zmodload -e zsh/terminfo; print -r -- "ti_still_pre=$?"

# termcap[me] and terminfo[sgr0] both resolve the sgr0 sequence and autoload zsh/terminfo.
[[ -n ${termcap[me]} && ${termcap[me]} == ${terminfo[sgr0]} ]]
print -r -- "me_eq_sgr0=$?"
print -r -- "ti_colors=${terminfo[colors]}"
zmodload -e zsh/terminfo; print -r -- "ti_post_ti=$?"

# Changing $TERM dynamically updates live lookups.
export TERM=dumb
print -r -- "dumb_Co=${termcap[Co]:-NONE}:dumb_colors=${terminfo[colors]:-NONE}"
export TERM=xterm-256color
print -r -- "xterm_Co_again=${termcap[Co]}:xterm_colors_again=${terminfo[colors]}"

# Unloading resets zmodload -e to 1; matching zsh 5.9, default autoload re-enables on ${+termcap}.
zmodload -u zsh/termcap
zmodload -e zsh/termcap; print -r -- "tc_after_u=$?"
print -r -- "tc_plus_after_u=${+termcap}"
zmodload -e zsh/termcap; print -r -- "tc_reloaded=$?"

# Disabling the feature via zmodload -F (loaded) or -Fa (autoload) yields ${+...}=0.
zmodload -F zsh/terminfo -p:terminfo
print -r -- "ti_plus_after_F=${+terminfo}"
zmodload -u zsh/termcap
zmodload -Fa zsh/termcap -p:termcap
print -r -- "tc_plus_after_Fa=${+termcap}"
zmodload -e zsh/termcap; print -r -- "tc_still_unloaded=$?"
"#;
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run termcap/terminfo autoload test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert_eq!(
        stdout,
        "\
tc_pre=1
ti_pre=1
tc_Co=256
tc_post_cap=0
ti_still_pre=1
me_eq_sgr0=0
ti_colors=256
ti_post_ti=0
dumb_Co=NONE:dumb_colors=NONE
xterm_Co_again=256:xterm_colors_again=256
tc_after_u=1
tc_plus_after_u=1
tc_reloaded=0
ti_plus_after_F=0
tc_plus_after_Fa=0
tc_still_unloaded=1
"
    );
}

#[test]
fn zsh_termcap_plus_triggers_autoload_on_fresh_shell() {
    let script = r#"
zmodload -e zsh/termcap; print -r -- "pre_tc=$?"
print -r -- "plus_tc=${+termcap}"
zmodload -e zsh/termcap; print -r -- "post_tc=$?"
zmodload -e zsh/terminfo; print -r -- "pre_ti=$?"
print -r -- "plus_ti_k=${+terminfo[colors]}"
zmodload -e zsh/terminfo; print -r -- "post_ti=$?"
"#;
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .env("TERM", "xterm-256color")
        .output()
        .expect("run termcap +autoload test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert_eq!(
        stdout,
        "\
pre_tc=1
plus_tc=1
post_tc=0
pre_ti=1
plus_ti_k=1
post_ti=0
"
    );
}

#[test]
fn zsh_termcap_and_terminfo_listed_in_default_autoloads() {
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "zmodload -LaF"])
        .output()
        .expect("run zmodload -LaF");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l == "zmodload -Fa zsh/termcap b:echotc p:termcap"),
        "missing zsh/termcap in zmodload -LaF:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l == "zmodload -Fa zsh/terminfo b:echoti p:terminfo"),
        "missing zsh/terminfo in zmodload -LaF:\n{stdout}"
    );
}

#[test]
fn zsh_files_unprefixed_builtins_strictly_gated_on_zmodload() {
    let dir = make_temp_dir("files");
    let sub = dir.join("sub");
    let f1 = sub.join("a.txt");
    let f2 = sub.join("b.txt");
    let lnk = sub.join("c.lnk");

    let script = format!(
        r#"
for cmd in chgrp chmod chown ln mkdir mv rm rmdir sync; do
    print -r -- "pre_$cmd=$(whence -w $cmd)"
done

zmodload zsh/files
for cmd in chgrp chmod chown ln mkdir mv rm rmdir sync; do
    print -r -- "mid_$cmd=$(whence -w $cmd)"
done

mkdir -p '{sub}'
print -r -- "payload" > '{f1}'
chmod 644 '{f1}'
print -r -- "chmod_rc=$?"
ln -s '{f1}' '{lnk}'
print -r -- "ln_rc=$?"
mv '{f1}' '{f2}'
print -r -- "mv_rc=$?"
sync
print -r -- "sync_rc=$?"
uid=$(id -u)
gid=$(id -g)
chown "${{uid}}:${{gid}}" '{f2}'
print -r -- "chown_rc=$?"
chgrp "$gid" '{f2}'
print -r -- "chgrp_rc=$?"
rm '{lnk}' '{f2}'
print -r -- "rm_rc=$?"
rmdir '{sub}'
print -r -- "rmdir_rc=$?"

zmodload -u zsh/files
for cmd in chgrp chmod chown ln mkdir mv rm rmdir sync; do
    print -r -- "post_$cmd=$(whence -w $cmd)"
done
"#,
        sub = sub.display(),
        f1 = f1.display(),
        f2 = f2.display(),
        lnk = lnk.display(),
    );

    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run unprefixed zsh/files test");
    let _ = fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");

    for cmd in [
        "chgrp", "chmod", "chown", "ln", "mkdir", "mv", "rm", "rmdir", "sync",
    ] {
        assert!(
            stdout.contains(&format!("pre_{cmd}={cmd}: command\n")),
            "expected external command before load for {cmd}, stdout:\n{stdout}"
        );
        assert!(
            stdout.contains(&format!("mid_{cmd}={cmd}: builtin\n")),
            "expected builtin after load for {cmd}, stdout:\n{stdout}"
        );
        assert!(
            stdout.contains(&format!("post_{cmd}={cmd}: command\n")),
            "expected external command after unload for {cmd}, stdout:\n{stdout}"
        );
    }
    for key in [
        "chmod_rc=0",
        "ln_rc=0",
        "mv_rc=0",
        "sync_rc=0",
        "chown_rc=0",
        "chgrp_rc=0",
        "rm_rc=0",
        "rmdir_rc=0",
    ] {
        assert!(
            stdout.contains(&format!("{key}\n")),
            "missing {key} in stdout:\n{stdout}"
        );
    }

    // Ensure unprefixed zsh/files builtins never leak into Bash mode.
    let bash_out = Command::new(OSH_BIN)
        .args(["bash", "-c", "type -t rm"])
        .output()
        .expect("check bash rm type");
    assert!(bash_out.status.success());
    assert_eq!(String::from_utf8_lossy(&bash_out.stdout), "file\n");
}
