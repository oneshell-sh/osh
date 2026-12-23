#![forbid(unsafe_code)]

//! Differential Zsh 5.9.2 parity tests for Phase 3b fixes:
//! `alias`/`unalias` flags, `${(@kv)assoc}`, hyphenated assoc keys,
//! complex glob qualifiers, `$functions` autoload stubs, and `compinit` plumbing.

use std::process::Command;

const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_shell_c(bin: &str, script: &str) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = Command::new(bin);
    if bin == OSH_BIN {
        cmd.arg("zsh");
    }
    let out = cmd
        .args(["-fc", script])
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bin}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn assert_zsh_parity(category: &str, cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for &(name, script) in cases {
        let (z_out, z_err, z_code) = run_shell_c(ZSH_BIN, script);
        let (o_out, o_err, o_code) = run_shell_c(OSH_BIN, script);
        if z_out != o_out || z_code != o_code {
            failures.push(format!(
                "[{category}/{name}]\n  script: {script:?}\n  zsh: code={z_code} stdout={:?} stderr={:?}\n  osh: code={o_code} stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&z_out),
                String::from_utf8_lossy(&z_err),
                String::from_utf8_lossy(&o_out),
                String::from_utf8_lossy(&o_err),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} differential failure(s) in {category}:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn diff_p3b_alias_and_unalias_flags() {
    assert_zsh_parity(
        "p3b_alias_unalias",
        &[
            (
                "alias_Lm_roundtrip",
                concat!(
                    "unalias -a\n",
                    "alias g='git'\n",
                    "alias -- -='cd -'\n",
                    "alias -- +x='echo plus'\n",
                    "alias -g L='| less'\n",
                    "alias -s txt='vim'\n",
                    "saved=$(builtin alias -Lm '[^+]*')\n",
                    "print -r -- \"$saved\"\n",
                    "builtin unalias -m '[^+]*'\n",
                    "print \"mid:${#aliases}:${#galiases}:${#saliases}\"\n",
                    "eval \"$saved\"\n",
                    "print \"after:${#aliases}:${#galiases}:${#saliases}:${aliases[g]}:${aliases[-]}:${galiases[L]}:${saliases[txt]}\"\n",
                ),
            ),
            (
                "alias_r_g_s_filters",
                concat!(
                    "unalias -a\n",
                    "alias g='git'\n",
                    "alias -g L='| less'\n",
                    "alias -s md='cat'\n",
                    "print '---rL---'\n",
                    "builtin alias -rL\n",
                    "print '---gL---'\n",
                    "builtin alias -gL\n",
                    "print '---sL---'\n",
                    "builtin alias -sL\n",
                    "print '---m_nomatch---'\n",
                    "builtin alias -Lm 'nomatch*'\n",
                    "print \"rc=$?\"\n",
                ),
            ),
            (
                "unalias_flags_and_dashes",
                concat!(
                    "unalias -a\n",
                    "alias -- -='cd -' foo='echo foo'\n",
                    "alias -g G='| grep'\n",
                    "alias -s log='less'\n",
                    "unalias -- -\n",
                    "print \"dash=$? ${+aliases[-]}\"\n",
                    "unalias -m 'nomatch*' 2>/dev/null\n",
                    "print \"nomatch=$?\"\n",
                    "unalias -as\n",
                    "print \"after_as:${#aliases}:${#galiases}:${#saliases}\"\n",
                    "unalias -g 'G' 2>/dev/null\n",
                    "print \"bad_g=$?\"\n",
                ),
            ),
        ],
    );
}

#[test]
fn diff_p3b_assoc_kv_and_hyphenated_keys() {
    assert_zsh_parity(
        "p3b_kv_and_assoc_keys",
        &[
            (
                "assoc_kv_vk_sort_and_copy",
                concat!(
                    "typeset -A a=(foo bar baz qux)\n",
                    "print -r -- \"kvo:${(j:,:)${(@kvo)a}}\"\n",
                    "print -r -- \"kvO:${(j:,:)${(@kvO)a}}\"\n",
                    "print -r -- \"okv:${(j:,:)${(@okv)a}}\"\n",
                    "typeset -A b c\n",
                    "b=(\"${(@kv)a}\")\n",
                    "c=(\"${(@vk)a}\")\n",
                    "print -r -- \"b:${b[foo]}:${b[baz]}:${#b}|c:${c[foo]}:${c[baz]}:${#c}\"\n",
                    "typeset -A empty=() e1=(k '') e2=()\n",
                    "e2=(\"${(@kv)e1}\")\n",
                    "print -r -- \"empty:${#${(@kv)empty}}|e2:${+e2[k]}:${#e2}:[${e2[k]}]\"\n",
                ),
            ),
            (
                "aliases_kv_backup_restore",
                concat!(
                    "unalias -a\n",
                    "alias g='git' ll='ls -la'\n",
                    "typeset -A aliases_pre\n",
                    "aliases_pre=(\"${(@kv)aliases}\")\n",
                    "unalias -a\n",
                    "aliases=(\"${(@kv)aliases_pre}\")\n",
                    "print -r -- \"restored:${#aliases}:${aliases[g]}:${aliases[ll]}\"\n",
                ),
            ),
            (
                "hyphenated_and_non_arith_assoc_keys",
                concat!(
                    "typeset -A a=(foo-bar ok 1+2 three '1,2' comma)\n",
                    "k='foo-bar'\n",
                    "print -r -- \"${a[foo-bar]}|${+a[foo-bar]}|${a[$k]}|${a[1+2]}|${+a[1+2]}|${a[1,2]}|${+a[1,2]}\"\n",
                    "typeset -a arr=(x y z)\n",
                    "i=2\n",
                    "print -r -- \"${arr[1+1]}|${arr[i-1]}|${arr[1,2]}\"\n",
                    "autoload -Uz is-at-least\n",
                    "print -r -- \"fn:${+functions[is-at-least]}|$(( $+functions[is-at-least] ))|${functions[is-at-least]}\"\n",
                ),
            ),
        ],
    );
}

#[test]
fn diff_p3b_glob_qualifiers_and_compinit_plumbing() {
    let tmp_dir = std::env::temp_dir().join(format!("osh_diff_p3b_qual_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    std::fs::write(tmp_dir.join("_ok"), "ok\n").expect("write _ok");
    std::fs::write(tmp_dir.join("_bak~"), "bak\n").expect("write _bak~");
    std::fs::write(tmp_dir.join("_ok.zwc"), "zwc\n").expect("write _ok.zwc");
    std::fs::write(tmp_dir.join("plain"), "plain\n").expect("write plain");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp_dir.join("_ok"), std::fs::Permissions::from_mode(0o644))
            .expect("chmod _ok");
        std::fs::set_permissions(
            tmp_dir.join("plain"),
            std::fs::Permissions::from_mode(0o664),
        )
        .expect("chmod plain");
    }

    let td = tmp_dir.display();
    let qual_script = format!(
        concat!(
            "setopt extendedglob\n",
            "print -r -- \"nonex:[$(print /nonexistent_osh_p3b_xyz(N))]\"\n",
            "print -r -- \"dir:[$(print '{td}'(N/))]\"\n",
            "print -r -- \"notfile:[$(print '{td}'(N.))]\"\n",
            "print -r -- \"secure:[$(print '{td}/_ok'(N-f:g+w:,-f:o+w:,-^u0u${{UID}}))]\"\n",
            "print -r -- \"gw:[$(print '{td}'/*(N-f:g+w::t))]\"\n",
            "a=('{td}'/^([^_]*|*[\\;\\|\\&]*|*~|*.zwc)(N:t))\n",
            "print -r -- \"comp:[${{(j:,:)a}}]\"\n",
        ),
        td = td
    );
    let plumbing_script = concat!(
        "if true; then FOO=kept; true &|; fi\n",
        "print -r -- \"disown_if:$FOO\"\n",
        "f() { OPTIND=2; shift OPTIND-1; print -r -- \"shift:$*\"; }\n",
        "f -na _git git\n",
        "g() { local ret=7; return ret; }\n",
        "g; print -r -- \"ret:$?\"\n",
        "h() { print -r -- \"argv1:${#argv}:${argv[1]}\"; argv=(); print -r -- \"argv2:$#\"; }\n",
        "h alpha beta\n",
    );

    assert_zsh_parity(
        "p3b_qualifiers_and_plumbing",
        &[
            ("glob_qualifiers_and_tilde", &qual_script),
            ("disown_shift_return_argv", plumbing_script),
        ],
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn real_compinit_loads_compdef_and_autoloads() {
    let (out, err, code) = run_shell_c(
        OSH_BIN,
        "autoload -U compinit; compinit -D -i; print \"compdef:${+functions[compdef]} ok:$(( ${#functions} > 500 ))\"",
    );
    assert_eq!(
        code,
        0,
        "compinit -D -i failed: stderr={}",
        String::from_utf8_lossy(&err)
    );
    assert!(
        err.is_empty(),
        "unexpected stderr from compinit -D -i: {}",
        String::from_utf8_lossy(&err)
    );
    assert_eq!(String::from_utf8_lossy(&out), "compdef:1 ok:1\n");
}
