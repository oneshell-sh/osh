#![forbid(unsafe_code)]

//! Wave 4 Zsh Files, Mapfile & Real `dis_*` Tables regression tests:
//! 1. `zsh/files` builtins (`zf_chown`, `zf_chgrp`, `zf_sync`) gated on `zmodload zsh/files`.
//! 2. `zsh/mapfile` read, write, append, overwrite, missing read, and `unset` unlink.
//! 3. Real `dis_functions`, `dis_aliases`, `dis_galiases`, `dis_saliases` with `disable`/`enable`
//!    `-f`/`-a`/`-s` (including bare listing, `-m` pattern matching, idempotency, and subshells).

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
    let dir = std::env::temp_dir().join(format!("osh-w4-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn zsh_files_chown_chgrp_sync_gated_and_functional() {
    let dir = make_temp_dir("files");
    let target = dir.join("sample.txt");
    let subdir = dir.join("sub");
    let nested = subdir.join("nested.txt");
    let link = dir.join("sample.lnk");
    fs::write(&target, b"hello").expect("write target");
    fs::create_dir_all(&subdir).expect("create subdir");
    fs::write(&nested, b"nested").expect("write nested");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");

    // Before zmodload zsh/files, zf_chown/zf_chgrp/zf_sync must not be active builtins.
    let pre = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            "zmodload zsh/parameter; print -r -- \"${builtins[zf_chown]:-NO}:${builtins[zf_chgrp]:-NO}:${builtins[zf_sync]:-NO}\"",
        ])
        .output()
        .expect("run pre-load check");
    assert!(pre.status.success());
    assert_eq!(String::from_utf8_lossy(&pre.stdout), "NO:NO:NO\n");

    let script = format!(
        r#"
zmodload zsh/files zsh/parameter
print -r -- "b=${{builtins[zf_chown]}}:${{builtins[zf_chgrp]}}:${{builtins[zf_sync]}}"
zf_sync
print -r -- "sync_bare=$?"
zf_sync '{}' '{}'
print -r -- "sync_args=$?"
uid=$(id -u)
gid=$(id -g)
zf_chown "${{uid}}:${{gid}}" '{}'
print -r -- "chown_file=$?"
zf_chown -R "$uid" '{}'
print -r -- "chown_rec=$?"
zf_chown -h "${{uid}}:${{gid}}" '{}'
print -r -- "chown_sym=$?"
zf_chgrp "$gid" '{}'
print -r -- "chgrp_file=$?"
zf_chgrp -R "$gid" '{}'
print -r -- "chgrp_rec=$?"
zf_chown no_such_user_xyz_999 '{}' 2>/dev/null
print -r -- "chown_bad_user=$?"
zf_chgrp no_such_group_xyz_999 '{}' 2>/dev/null
print -r -- "chgrp_bad_group=$?"
zf_chown 2>/dev/null
print -r -- "chown_noargs=$?"
zf_chgrp 2>/dev/null
print -r -- "chgrp_noargs=$?"
"#,
        target.display(),
        dir.join("missing.txt").display(),
        target.display(),
        subdir.display(),
        link.display(),
        target.display(),
        subdir.display(),
        target.display(),
        target.display(),
    );
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run zsh/files test");
    let _ = fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert_eq!(
        stdout,
        "\
b=defined:defined:defined
sync_bare=0
sync_args=0
chown_file=0
chown_rec=0
chown_sym=0
chgrp_file=0
chgrp_rec=0
chown_bad_user=1
chgrp_bad_group=1
chown_noargs=1
chgrp_noargs=1
"
    );
}

#[test]
fn zsh_mapfile_read_write_append_and_unset() {
    let dir = make_temp_dir("mapfile");
    let file = dir.join("data.txt");
    let missing = dir.join("missing.txt");
    let gated = dir.join("gated.txt");

    // Before zmodload zsh/mapfile, reading returns empty and writing fails without creating a file
    // (matching /usr/bin/zsh's `bad math expression`).
    let pre_read = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!(
                "print -r -- \"val=[${{mapfile['{}']}}]:exists=${{+mapfile['{}']}}:ptype=${{parameters[mapfile]:-UNSET}}\"",
                missing.display(),
                missing.display(),
            ),
        ])
        .output()
        .expect("run pre-load mapfile read");
    assert!(pre_read.status.success());
    assert_eq!(
        String::from_utf8_lossy(&pre_read.stdout),
        "val=[]:exists=0:ptype=UNSET\n"
    );
    let pre_write = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!("mapfile['{}']='should_not_exist'", gated.display()),
        ])
        .output()
        .expect("run pre-load mapfile write");
    assert!(
        !pre_write.status.success(),
        "mapfile assignment must fail before zmodload zsh/mapfile"
    );
    assert!(
        !gated.exists(),
        "mapfile assignment must be gated before zmodload zsh/mapfile"
    );

    let script = format!(
        r#"
zmodload zsh/mapfile zsh/parameter
f='{}'
m='{}'
print -r -- "ptype=${{parameters[mapfile]:-UNSET}}"
print -r -- "exists_pre=${{+mapfile[$f]}}:miss_exists=${{+mapfile[$m]}}"
mapfile[$f]='hello'
print -r -- "exists_post=${{+mapfile[$f]}}"
print -r -- "r1=[${{mapfile[$f]}}]"
mapfile[$f]+=$'\nworld'
print -r -- "r2=[${{mapfile[$f]}}]"
mapfile[$f]='replaced'
print -r -- "r3=[${{mapfile[$f]}}]"
print -r -- "miss=[${{mapfile[$m]}}]"
unset "mapfile[$f]"
print -r -- "unset_rc=$?"
print -r -- "after_unset=[${{mapfile[$f]}}]:exists_after=${{+mapfile[$f]}}"
"#,
        file.display(),
        missing.display(),
    );
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run mapfile test");
    let file_still_exists = file.exists();
    let _ = fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    assert!(!file_still_exists, "unset mapfile[path] must unlink file");
    assert_eq!(
        stdout,
        "\
ptype=association
exists_pre=0:miss_exists=0
exists_post=1
r1=[hello]
r2=[hello
world]
r3=[replaced]
miss=[]
unset_rc=0
after_unset=[]:exists_after=0
"
    );
}

#[test]
fn zsh_disable_enable_functions_aliases_and_dis_tables() {
    let script = r#"
zmodload zsh/parameter

# Functions: disable, bare list, dis_functions lookup, idempotency, enable, -m pattern
alpha() { print -r -- "ALPHA:$1"; }
beta() { print -r -- "BETA"; }
pre_one() { print -r -- "P1"; }
pre_two() { print -r -- "P2"; }

disable -f beta alpha
print -r -- "bare_f=$(disable -f | paste -sd, -)"
print -r -- "dis_f_len=${#dis_functions}"
print -r -- "active_alpha=${functions[alpha]:-GONE}"
print -r -- "dis_alpha_has_body=$(( ${+dis_functions} ))"
print -r -- "dis_alpha_exists=${+dis_functions[alpha]}:${+dis_functions[no_such_fn]}"
print -r -- "dis_f_ptype=${parameters[dis_functions]:-UNSET}"
print -r -- "dis_alpha_val=[${dis_functions[alpha]}]"
alpha hi 2>/dev/null
print -r -- "call_disabled_rc=$?"
disable -f alpha
print -r -- "redis_rc=$?"
enable -f alpha
print -r -- "en_rc=$?"
print -r -- "call_enabled=$(alpha ok)"
enable -f alpha
print -r -- "reen_rc=$?"
print -r -- "dis_f_after_alpha=$(disable -f)"
enable -f beta
disable -f -m 'pre_*'
print -r -- "pat_dis_f=$(disable -f | paste -sd, -)"
enable -f -m 'pre_*'
print -r -- "pat_en_f_len=${#dis_functions}"
disable -f no_such_fn 2>/dev/null
print -r -- "missing_fn_rc=$?"

# Aliases & global aliases
alias zz='echo ZZ'
alias aa='echo AA'
alias -g GG='| cat'
alias my_a='echo MA'
alias my_b='echo MB'

disable -a zz aa GG
print -r -- "bare_a=$(disable -a | paste -sd, -)"
print -r -- "dis_a_vals=${dis_aliases[aa]}|${dis_aliases[zz]}|${dis_galiases[GG]}"
print -r -- "active_a=${aliases[aa]:-GONE}|${galiases[GG]:-GONE}"
enable -a aa zz GG
print -r -- "en_a_lens=${#dis_aliases}:${#dis_galiases}"
disable -a -m 'my_*'
print -r -- "pat_dis_a=$(disable -a | paste -sd, -)"
enable -a -m 'my_*'
print -r -- "pat_en_a_len=${#dis_aliases}"
disable -a no_such_alias 2>/dev/null
print -r -- "missing_alias_rc=$?"

# Suffix aliases
alias -s log='tail'
alias -s txt='cat'
disable -s txt log
print -r -- "bare_s=$(disable -s | paste -sd, -)"
print -r -- "dis_s_vals=${dis_saliases[txt]}|${dis_saliases[log]}"
print -r -- "active_s=${saliases[txt]:-GONE}"
enable -s txt log
print -r -- "en_s_len=${#dis_saliases}"
disable -s -m 't*'
print -r -- "pat_dis_s=$(disable -s)"
enable -s -m 't*'
disable -s no_such_salias 2>/dev/null
print -r -- "missing_salias_rc=$?"

# Subshell isolation
( disable -f alpha; print -r -- "sub=$(disable -f)" )
print -r -- "parent_after_sub=${#dis_functions}"
print -r -- "final_lens=${#dis_aliases}:${#dis_galiases}:${#dis_saliases}:${#dis_functions}"
"#;
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run dis_* tables test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr}\nstdout={stdout}");
    let lines: Vec<&str> = stdout.lines().collect();
    let get = |prefix: &str| -> &str {
        lines
            .iter()
            .find_map(|l| l.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("missing line {prefix:?} in stdout:\n{stdout}"))
    };
    assert_eq!(get("bare_f="), "alpha,beta");
    assert_eq!(get("dis_f_len="), "2");
    assert_eq!(get("dis_alpha_exists="), "1:0");
    assert_eq!(get("dis_f_ptype="), "association");
    assert_eq!(get("active_alpha="), "GONE");
    assert!(get("dis_alpha_val=").contains("ALPHA"), "stdout:\n{stdout}");
    assert_ne!(get("call_disabled_rc="), "0");
    assert_eq!(get("redis_rc="), "0");
    assert_eq!(get("en_rc="), "0");
    assert_eq!(get("call_enabled="), "ALPHA:ok");
    assert_eq!(get("reen_rc="), "0");
    assert_eq!(get("dis_f_after_alpha="), "beta");
    assert_eq!(get("pat_dis_f="), "pre_one,pre_two");
    assert_eq!(get("pat_en_f_len="), "0");
    assert_eq!(get("missing_fn_rc="), "1");
    assert_eq!(get("bare_a="), "GG,aa,zz");
    assert_eq!(get("dis_a_vals="), "echo AA|echo ZZ|| cat");
    assert_eq!(get("active_a="), "GONE|GONE");
    assert_eq!(get("en_a_lens="), "0:0");
    assert_eq!(get("pat_dis_a="), "my_a,my_b");
    assert_eq!(get("pat_en_a_len="), "0");
    assert_eq!(get("missing_alias_rc="), "1");
    assert_eq!(get("bare_s="), "log,txt");
    assert_eq!(get("dis_s_vals="), "cat|tail");
    assert_eq!(get("active_s="), "GONE");
    assert_eq!(get("en_s_len="), "0");
    assert_eq!(get("pat_dis_s="), "txt");
    assert_eq!(get("missing_salias_rc="), "1");
    assert_eq!(get("sub="), "alpha");
    assert_eq!(get("parent_after_sub="), "0");
    assert_eq!(get("final_lens="), "0:0:0:0");
}

#[test]
fn zsh_mapfile_exists_and_fresh_unset_without_prior_ref() {
    let dir = make_temp_dir("mapfile-fresh");
    let existing = dir.join("existing.txt");
    let missing = dir.join("missing.txt");
    fs::write(&existing, b"keep-until-unset").expect("write existing file");

    // Pre-load check against an existing file: ${+mapfile[path]} must still be 0 before zmodload.
    let pre = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!(
                "zmodload zsh/parameter; print -r -- \"${{+mapfile['{}']}}:${{+mapfile['{}']}}:${{parameters[mapfile]:-UNSET}}\"",
                existing.display(),
                missing.display(),
            ),
        ])
        .output()
        .expect("run pre-load existing mapfile check");
    assert!(pre.status.success());
    assert_eq!(String::from_utf8_lossy(&pre.stdout), "0:0:UNSET\n");

    // Fresh shell: never references `mapfile` prior to `unset "mapfile[path]"`.
    let unset_out = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!(
                "zmodload zsh/mapfile; unset 'mapfile[{}]'",
                existing.display(),
            ),
        ])
        .output()
        .expect("run fresh-session mapfile unset");
    let still_exists = existing.exists();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        unset_out.status.success(),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&unset_out.stderr),
        String::from_utf8_lossy(&unset_out.stdout),
    );
    assert!(
        !still_exists,
        "fresh-session unset 'mapfile[path]' must unlink file without prior reference"
    );
}
