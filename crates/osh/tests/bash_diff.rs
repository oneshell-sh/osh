#![forbid(unsafe_code)]

//! Differential Bash 5.x and POSIX `sh` conformance suite comparing `osh`'s
//! `BashFrontend` + shared VM/pattern engine against `/usr/bin/bash --norc --noprofile`
//! and `/bin/sh`.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use osh::DialectHost;
use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::{FdIo, ForkOutcome, FsOps, ProcessOps, UnixWorld, WaitOpts, WaitStatus};
use osh_vm::{ControlFlow, ShellVm, VmError};

const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn read_all(world: &mut UnixWorld, fd: Fd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    out
}

fn run_ref_shell(bin: &str, args: &[&str], cwd: Option<&Path>) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to run {bin}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn run_osh_dialect(
    dialect: DialectId,
    script: &str,
    cwd: Option<&Path>,
) -> (Vec<u8>, Vec<u8>, i32) {
    let mut world = UnixWorld::new();
    let (out_r, out_w) = world.pipe_cloexec().expect("stdout pipe");
    let (err_r, err_w) = world.pipe_cloexec().expect("stderr pipe");
    match world.fork_subshell().expect("fork test child") {
        ForkOutcome::Child => {
            let _ = world.close_fd(out_r);
            let _ = world.close_fd(err_r);
            let _ = world.dup2(out_w, Fd::STDOUT);
            let _ = world.dup2(err_w, Fd::STDERR);
            let _ = world.close_fd(out_w);
            let _ = world.close_fd(err_w);
            if let Some(dir) = cwd
                && let Ok(p) = NulFreeBytes::new(dir.as_os_str().as_bytes())
            {
                let _ = world.chdir(&p);
            }
            let path_env = std::env::var_os("PATH")
                .map(|v| SmallBytes::from_slice(v.as_bytes()))
                .unwrap_or_else(|| SmallBytes::from("/usr/bin:/bin"));
            let pairs = vec![(SmallBytes::from("PATH"), path_env)];
            let mut state = ShellState::from_env_pairs_with(dialect, false, &pairs);
            state.core.command_source = osh_state::CommandSource::Argument;
            state.core.arg0 = SmallBytes::from(if dialect == DialectId::Posix {
                "sh"
            } else {
                "bash"
            });
            let mut vm = ShellVm::new_lazy_jit(false);
            vm.set_runtime_parser(|_| osh_parse::bash::RUNTIME_PARSER);
            let mut builtins = BuiltinRegistry::new();
            let mut host = DialectHost::new();
            let status = match host.eval_incremental(
                &mut state,
                &mut world,
                &mut vm,
                &mut builtins,
                script.as_bytes(),
            ) {
                Ok(st) => st,
                Err(VmError::Exit(st) | VmError::Control(ControlFlow::Exit(st))) => st,
                Err(VmError::SyntaxError(msg)) => {
                    let _ = world.write_fd(Fd::STDERR, format!("osh: {msg}\n").as_bytes());
                    ExitStatus::MISUSE
                }
                Err(err) => {
                    let _ = world.write_fd(Fd::STDERR, format!("osh: {err}\n").as_bytes());
                    ExitStatus::FAILURE
                }
            };
            world.exit_subshell(status);
        }
        ForkOutcome::Parent { child } => {
            let _ = world.close_fd(out_w);
            let _ = world.close_fd(err_w);
            let stdout = read_all(&mut world, out_r);
            let stderr = read_all(&mut world, err_r);
            let _ = world.close_fd(out_r);
            let _ = world.close_fd(err_r);
            let code = match world.wait_pid(child, WaitOpts::default()) {
                Ok(WaitStatus::Exited(st)) => st.code(),
                Ok(WaitStatus::Signaled(sig)) => 128 + sig.0,
                _ => -1,
            };
            (stdout, stderr, code)
        }
    }
}

fn assert_bash_parity(category: &str, cases: &[(&str, &str)], cwd: Option<&Path>) {
    let mut failures = Vec::new();
    for &(name, script) in cases {
        let (b_out, b_err, b_code) =
            run_ref_shell(BASH_BIN, &["--norc", "--noprofile", "-c", script], cwd);
        let (o_out, o_err, o_code) = run_osh_dialect(DialectId::Bash, script, cwd);
        if b_out != o_out || b_code != o_code {
            failures.push(format!(
                "[{category}/{name}]\n  script: {script:?}\n  bash: code={b_code} stdout={:?} stderr={:?}\n  osh:  code={o_code} stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&b_out),
                String::from_utf8_lossy(&b_err),
                String::from_utf8_lossy(&o_out),
                String::from_utf8_lossy(&o_err),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} Bash differential failure(s) in {category}:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn assert_posix_parity(category: &str, cases: &[(&str, &str)], cwd: Option<&Path>) {
    let mut failures = Vec::new();
    for &(name, script) in cases {
        let (s_out, s_err, s_code) = run_ref_shell(BASH_BIN, &["--posix", "-c", script], cwd);
        let (o_out, o_err, o_code) = run_osh_dialect(DialectId::Posix, script, cwd);
        if s_out != o_out || s_code != o_code {
            failures.push(format!(
                "[{category}/{name}]\n  script: {script:?}\n  bash --posix: code={s_code} stdout={:?} stderr={:?}\n  osh: code={o_code} stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&s_out),
                String::from_utf8_lossy(&s_err),
                String::from_utf8_lossy(&o_out),
                String::from_utf8_lossy(&o_err),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} POSIX differential failure(s) in {category}:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn make_temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-bash-diff-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn diff_bash_arrays_and_assoc() {
    assert_bash_parity(
        "arrays",
        &[
            (
                "zero_based_indexed_and_lengths",
                r#"arr=(alpha beta gamma); echo "${arr[0]}|${arr[2]}|${arr[-1]}|${#arr}|${#arr[@]}|$arr|$arr[1]""#,
            ),
            (
                "indexed_slicing_and_keys",
                r#"a=(zero one two three four); echo "${a[@]:1:2}"; echo "${a[@]: -2}"; echo "${!a[@]}""#,
            ),
            (
                "keyed_indexed_array",
                r#"a=([2]=two [0]=zero [1]=one); echo "${a[0]}:${a[1]}:${a[2]}:${#a[@]}""#,
            ),
            (
                "assoc_array_keyed_literal",
                r#"declare -A m=([k1]=v1 [k2]="two words"); echo "${m[k1]}|${m[k2]}|${#m[@]}"; keys=(${!m[@]}); printf "%s\n" "${keys[@]}" | sort"#,
            ),
            (
                "assoc_array_append_and_overwrite",
                r#"declare -A m; m[a]=1; m[a]+=2; m[b]=3; echo "${m[a]}|${m[b]}""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_parameter_expansions() {
    assert_bash_parity(
        "param_expand",
        &[
            (
                "case_mod_basic_and_toggle",
                r#"s="heLLo WoRLd"; echo "${s^}|${s^^}|${s,}|${s,,}|${s~}|${s~~}""#,
            ),
            (
                "case_mod_with_pattern",
                r#"s="hello world"; u="HELLO WORLD"; echo "${s^^[lo]}|${u,,[LO]}|${s^[h]}|${s^[x]}|${s~~[ew]}""#,
            ),
            (
                "substring_slice_positive_negative_var",
                r#"s="abcdefgh"; off=2; len=3; echo "${s:2:3}|${s:off:len}|${s: -3}|${s: -4:2}|${s:1:-2}""#,
            ),
            (
                "indirect_scalar_and_subscript",
                r#"target=42; ref=target; arr=(one "two three"); r1='arr[1]'; r2='arr[@]'; echo "${!ref}|${!r1}"; printf "[%s]" "${!r2}"; echo"#,
            ),
            (
                "prefix_var_names_star_and_at",
                r#"pfx_b=1; pfx_a=2; pfx_c=3; echo "${!pfx_*}"; printf "[%s]" "${!pfx_@}"; echo"#,
            ),
            (
                "at_transforms_Q_U_u_L_E",
                concat!(
                    "p=hello; e=''; q=\"a'b\"; nl=$'a\\nb'; esc='x\\ty'\n",
                    "echo \"${p@Q}|${e@Q}|${q@Q}|${nl@Q}\"\n",
                    "echo \"${p@U}|${p@u}|${p@L}\"\n",
                    "printf '%s\\n' \"${esc@E}\"\n",
                ),
            ),
            (
                "at_transforms_a_A_and_array_Q",
                concat!(
                    "declare -irx num=42\n",
                    "plain=hello\n",
                    "arr=(one 'two three')\n",
                    "echo \"${num@a}|${num@A}|${plain@A}\"\n",
                    "echo \"${arr[@]@Q}\"\n",
                ),
            ),
            (
                "trim_and_replace_ops",
                r#"s="foo/bar/baz/bar"; echo "${s#*/}|${s##*/}|${s%/*}|${s%%/*}|${s/bar/X}|${s//bar/X}|${s/#foo/F}|${s/%bar/B}""#,
            ),
            (
                "default_alternate_assign_ops",
                r#"unset u; e=""; echo "${u:-d1}|${u-d2}|${e:-d3}|${e-d4}|${e:+a1}|${e+a2}"; echo "${u:=assigned}|$u""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_regex_and_conditionals() {
    assert_bash_parity(
        "regex_cond",
        &[
            (
                "regex_rematch_zero_based_and_clear",
                concat!(
                    "s='abc-123-xyz'\n",
                    "[[ $s =~ ^([a-z]+)-([0-9]+)-([a-z]+)$ ]] && echo \"${BASH_REMATCH[0]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}|${BASH_REMATCH[3]}\"\n",
                    "[[ nope =~ (abc) ]] || echo \"after:${#BASH_REMATCH[@]}:${BASH_REMATCH[@]}\"\n",
                ),
            ),
            (
                "regex_quoted_literal_vs_unquoted",
                concat!(
                    "[[ 'axb' =~ 'a.b' ]] && echo q1:y || echo q1:n\n",
                    "[[ 'a.b' =~ 'a.b' ]] && echo q2:y || echo q2:n\n",
                    "[[ 'axb' =~ a.b ]] && echo q3:y || echo q3:n\n",
                ),
            ),
            (
                "nocasematch_regex_and_glob",
                concat!(
                    "shopt -s nocasematch\n",
                    "[[ Hello =~ ^hello$ ]] && echo r:y || echo r:n\n",
                    "[[ Hello == h*o ]] && echo g:y || echo g:n\n",
                    "shopt -u nocasematch\n",
                    "[[ Hello =~ ^hello$ ]] && echo r2:y || echo r2:n\n",
                ),
            ),
            (
                "cond_extglob_and_var_tests",
                concat!(
                    "shopt -s extglob\n",
                    "[[ foo == @(foo|bar) ]] && echo e1:y || echo e1:n\n",
                    "[[ baz == !(foo|bar) ]] && echo e2:y || echo e2:n\n",
                    "x=1; [[ -v x ]] && echo v1:y || echo v1:n\n",
                    "[[ -v not_set_var ]] && echo v2:y || echo v2:n\n",
                ),
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_shopt_and_globs() {
    let dir = make_temp_dir("shopt-globs");
    std::fs::write(dir.join(".hidden"), b"h").expect("write hidden");
    std::fs::write(dir.join("Alpha.txt"), b"a").expect("write Alpha");
    std::fs::write(dir.join("beta.txt"), b"b").expect("write beta");
    std::fs::write(dir.join("gamma.log"), b"g").expect("write gamma");
    std::fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
    std::fs::write(dir.join("sub/nested.txt"), b"n").expect("write nested");

    assert_bash_parity(
        "shopt_globs",
        &[
            (
                "shopt_query_set_unset_and_o",
                concat!(
                    "shopt -q extglob; echo q0:$?\n",
                    "shopt -s extglob; shopt -q extglob; echo q1:$?\n",
                    "shopt -p extglob\n",
                    "shopt -u extglob; shopt -p extglob\n",
                    "shopt -o -q pipefail; echo o0:$?\n",
                    "shopt -s -o pipefail; shopt -o -q pipefail; echo o1:$?\n",
                ),
            ),
            (
                "nullglob_vs_keep_literal",
                concat!(
                    "echo *.nope\n",
                    "shopt -s nullglob\n",
                    "arr=(*.nope)\n",
                    "echo \"count:${#arr[@]}\"\n",
                ),
            ),
            (
                "dotglob_and_nocaseglob",
                concat!(
                    "shopt -s dotglob\n",
                    "printf '%s\\n' .* | grep '^\\.hidden$'\n",
                    "shopt -u dotglob\n",
                    "shopt -s nocaseglob\n",
                    "printf '%s\\n' alpha.* | sort\n",
                ),
            ),
            (
                "extglob_pathname_expansion",
                concat!(
                    "shopt -s extglob\n",
                    "printf '%s\\n' @(Alpha|beta).txt | sort\n",
                    "printf '%s\\n' !(*.log) | sort\n",
                ),
            ),
            (
                "globstar_recursive_and_failglob",
                concat!(
                    "shopt -s globstar\n",
                    "printf '%s\\n' **/*.txt | sort\n",
                    "shopt -s failglob\n",
                    "echo *.does_not_exist 2>/dev/null; echo fail_st:$?\n",
                ),
            ),
            (
                "expand_aliases_and_lastpipe",
                concat!(
                    "shopt -s expand_aliases\n",
                    "alias hi='echo aliased_ok'\n",
                    "hi\n",
                    "shopt -s lastpipe\n",
                    "x=before\n",
                    "echo after | read x\n",
                    "echo \"lastpipe:$x\"\n",
                ),
            ),
        ],
        Some(&dir),
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_bash_builtins_mapfile_declare_read_echo() {
    assert_bash_parity(
        "builtins",
        &[
            (
                "mapfile_t_and_default_var",
                concat!(
                    "mapfile -t lines <<'EOF'\n",
                    "alpha\n",
                    "beta\n",
                    "gamma\n",
                    "EOF\n",
                    "echo \"${#lines[@]}|${lines[0]}|${lines[1]}|${lines[2]}\"\n",
                    "readarray -t <<'EOF'\n",
                    "x\n",
                    "y\n",
                    "EOF\n",
                    "echo \"${#MAPFILE[@]}|${MAPFILE[0]}|${MAPFILE[1]}\"\n",
                ),
            ),
            (
                "mapfile_skip_count_origin_delim",
                concat!(
                    "sub=(init)\n",
                    "mapfile -t -s 1 -n 2 -O 1 sub <<< $'a\\nb\\nc\\nd'\n",
                    "echo \"${#sub[@]}|${sub[0]}|${sub[1]}|${sub[2]}\"\n",
                    "mapfile -t -d : cols <<< 'one:two:three:'\n",
                    "echo \"${#cols[@]}|${cols[0]}|${cols[1]}|${cols[2]}\"\n",
                ),
            ),
            (
                "declare_nameref_case_int_global",
                concat!(
                    "target=hello\n",
                    "declare -n ref=target\n",
                    "echo \"$ref\"\n",
                    "ref=world\n",
                    "echo \"$target\"\n",
                    "declare -u up=mixed; declare -l lo=MIXED; declare -i n=2+3*4\n",
                    "echo \"$up|$lo|$n\"\n",
                    "f() { local x=loc; declare -g gvar=glob; echo \"$x\"; }\n",
                    "f; echo \"${x:-unset}|$gvar\"\n",
                ),
            ),
            (
                "echo_default_raw_and_xpg_echo",
                concat!(
                    "echo 'a\\nb'\n",
                    "echo -e 'a\\nb'\n",
                    "shopt -s xpg_echo\n",
                    "echo 'c\\td'\n",
                ),
            ),
            (
                "read_bash_array_flag",
                r#"read -ra words <<< "one two three"; echo "${#words[@]}|${words[0]}|${words[2]}""#,
            ),
            (
                "mapfile_callback_incremental_before_assign",
                concat!(
                    "cb() { echo \"idx=$1 val=<$2> len=${#a[@]} a0=<${a[0]}>\"; side+=\"$1:$2;\"; }\n",
                    "printf 'one\\ntwo\\nthree\\n' | { mapfile -t -C cb -c 1 a; echo \"c1:${#a[@]}:${a[*]}|$side\"; }\n",
                    "cb2() { echo \"c2_idx=$1 val=<$2> len=${#b[@]} b0=<${b[0]}>\"; }\n",
                    "printf 'one\\ntwo\\nthree\\nfour\\n' | { mapfile -t -C cb2 -c 2 b; echo \"c2:${#b[@]}:${b[*]}\"; }\n",
                    "cb3() { echo \"o1_idx=$1 len=${#c[@]} c0=<${c[0]}>\"; c[0]=\"seen_$1\"; }\n",
                    "c=(old0 old1 old2); mapfile -t -O 1 -C cb3 -c 1 c <<< $'one\\ntwo'; echo \"o1:${#c[@]}:${c[*]}\"\n",
                ),
            ),
            (
                "bash_type_t_reports_bash_only_builtins",
                r#"for cmd in shopt mapfile readarray; do echo "$cmd:$(type -t "$cmd")"; done"#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_syntax_control_and_redirs() {
    let dir = make_temp_dir("syntax");
    assert_bash_parity(
        "syntax",
        &[
            (
                "case_fallthrough_and_continue_test",
                concat!(
                    "out=''\n",
                    "case ab in\n",
                    "  a*) out+=1 ;;\n",
                    "esac\n",
                    "case ab in\n",
                    "  a*) out+=A ;&\n",
                    "  zz) out+=B ;;&\n",
                    "  *b) out+=C ;;\n",
                    "esac\n",
                    "echo \"$out\"\n",
                ),
            ),
            (
                "function_forms_and_funcname",
                concat!(
                    "function f1 { echo \"f1:$1:${FUNCNAME[0]}:${#FUNCNAME[@]}\"; f2 \"$1\"; }\n",
                    "function f2() { echo \"f2:$1:${FUNCNAME[0]}:${FUNCNAME[1]}:${#FUNCNAME[@]}\"; }\n",
                    "f1 hi\n",
                ),
            ),
            (
                "c_style_for_and_arith_cmd",
                concat!(
                    "sum=0\n",
                    "for (( i = 1; i <= 5; i++ )); do (( sum += i )); done\n",
                    "echo \"$sum|$(( 010 + 2**4 ))|$(( 1 | 2 == 2 ))\"\n",
                ),
            ),
            (
                "here_string_both_out_and_pipe_amp",
                concat!(
                    "cat <<< \"hello world\"\n",
                    "{ echo out; echo err >&2; } &> both.txt\n",
                    "sort both.txt\n",
                    "{ echo p_out; echo p_err >&2; } |& sort\n",
                ),
            ),
            (
                "process_substitution",
                concat!(
                    "cat <(echo from_proc_subst)\n",
                    "paste -d: <(printf 'a\\nb\\n') <(printf '1\\n2\\n')\n",
                ),
            ),
            (
                "nofork_cmdsubst",
                r#"x=10; v=${ x=20; echo "hi $x"; }; echo "$v|$x""#,
            ),
            (
                "word_splitting_and_pipestatus",
                concat!(
                    "s='a   b  c'\n",
                    "printf '[%s]' $s; echo\n",
                    "printf '[%s]' \"$s\"; echo\n",
                    "(exit 3) | (exit 0) | (exit 5)\n",
                    "echo \"${PIPESTATUS[0]}|${PIPESTATUS[1]}|${PIPESTATUS[2]}|${#PIPESTATUS[@]}\"\n",
                ),
            ),
            (
                "lineno_and_prompt_transform_P",
                concat!(
                    "echo \"L1:$LINENO\"\n",
                    "echo \"L2:$LINENO\"\n",
                    "p='line1\\nline2\\\\end'\n",
                    "printf '%s\\n' \"${p@P}\"\n",
                ),
            ),
        ],
        Some(&dir),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_posix_strict_mode_and_sh_parity() {
    assert_posix_parity(
        "posix_sh",
        &[
            (
                "posix_word_split_and_quoting",
                r#"x="one two   three"; for w in $x; do printf '[%s]' "$w"; done; echo"#,
            ),
            (
                "posix_param_and_arith",
                r#"a="foo/bar/baz"; echo "${#a}|${a#*/}|${a##*/}|${a%/*}|${a%%/*}|$(( (3 + 4) * 2 ))""#,
            ),
            (
                "posix_functions_case_and_redirs",
                concat!(
                    "greet() { case \"$1\" in h*) echo \"hi:$1\" ;; *) echo \"other:$1\" ;; esac; }\n",
                    "greet hello\n",
                    "greet world\n",
                    "echo 'raw\\nline'\n",
                ),
            ),
            (
                "posix_set_shift_and_eval",
                r#"set -- a b c; shift; echo "$#:$1:$2"; eval 'echo "$*"'"#,
            ),
            (
                "posix_nomatch_keep_literal",
                r#"echo /nonexistent_osh_posix_glob_*"#,
            ),
        ],
        None,
    );

    // Strict POSIX extensions disabled in `DialectId::Posix`:
    let (out, _, code) = run_osh_dialect(DialectId::Posix, "echo {a,b}", None);
    assert_eq!(code, 0);
    assert_eq!(
        out, b"{a,b}\n",
        "POSIX mode must keep {{a,b}} literal (ignore_braces = true)"
    );

    // `[[`, `<<<`, and `<(...)` are NOT enabled as Bash extensions in POSIX mode:
    let (_, _, code_herestr) = run_osh_dialect(DialectId::Posix, "cat <<< hi", None);
    assert_ne!(
        code_herestr, 0,
        "POSIX mode must reject Bash here-string <<<"
    );

    let (_, _, code_proc) = run_osh_dialect(DialectId::Posix, "cat <(echo hi)", None);
    assert_ne!(
        code_proc, 0,
        "POSIX mode must reject Bash process substitution <(...)"
    );

    let (_, _, code_cond) = run_osh_dialect(DialectId::Posix, "[[ 1 -eq 1 ]]", None);
    assert_ne!(
        code_cond, 0,
        "POSIX mode must not treat [[ as a compound conditional"
    );
}

#[test]
fn bash_special_version_and_argv0_symlink_dispatch() {
    let script = r#"echo "$BASH_VERSION|${BASH_VERSINFO[0]}|${BASH_VERSINFO[1]}""#;
    let (out, _, code) = run_ref_shell(OSH_BIN, &["--dialect=bash", "-fc", script], None);
    assert_eq!(code, 0);
    assert_eq!(out, b"5.3.0(1)-osh|5|3\n");

    // Verify BusyBox-style `argv[0]` symlink dispatch (`bash` and `sh`) and `--dialect`.
    let dir = make_temp_dir("argv0");
    let bash_link = dir.join("bash");
    let sh_link = dir.join("sh");
    symlink(OSH_BIN, &bash_link).expect("symlink bash");
    symlink(OSH_BIN, &sh_link).expect("symlink sh");

    let bash_out = Command::new(&bash_link)
        .args(["-c", "a=(x y); echo \"${a[0]}|${a[1]}\""])
        .output()
        .expect("run bash symlink");
    assert_eq!(bash_out.status.code(), Some(0));
    assert_eq!(bash_out.stdout, b"x|y\n");

    let sh_out = Command::new(&sh_link)
        .args(["-c", "x='a b'; printf '[%s]' $x; echo; echo {a,b}"])
        .output()
        .expect("run sh symlink");
    assert_eq!(sh_out.status.code(), Some(0));
    assert_eq!(sh_out.stdout, b"[a][b]\n{a,b}\n");

    let cli_dialect = Command::new(OSH_BIN)
        .args(["--dialect", "bash", "-c", "a=(zero one); echo ${a[0]}"])
        .output()
        .expect("run osh --dialect bash");
    assert_eq!(cli_dialect.status.code(), Some(0));
    assert_eq!(cli_dialect.stdout, b"zero\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_only_builtins_isolated_from_zsh_and_posix() {
    use std::os::unix::fs::PermissionsExt;

    // Zsh must not treat shopt/mapfile/readarray as builtins (whence, type, command -v, builtin).
    let zsh_probe = Command::new(OSH_BIN)
        .env("PATH", "/nonexistent_osh_probe_dir")
        .args([
            "-fc",
            "whence shopt; r1=$?; type mapfile >/dev/null; r2=$?; command -v readarray; r3=$?; \
             builtin shopt 2>/dev/null; r4=$?; print \"$r1:$r2:$r3:$r4\"",
        ])
        .output()
        .expect("run zsh probe");
    assert_eq!(zsh_probe.status.code(), Some(0));
    assert_eq!(zsh_probe.stdout, b"1:1:1:1\n");

    // External executables named shopt/mapfile/readarray on $PATH must run in Zsh and POSIX.
    let dir = make_temp_dir("bash-only-isolation");
    for name in ["shopt", "mapfile", "readarray"] {
        let script_path = dir.join(name);
        std::fs::write(&script_path, format!("#!/bin/sh\necho EXT_{name}:$*\n"))
            .expect("write external helper");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod helper");
    }
    let path_env = format!("{}:/usr/bin:/bin", dir.display());

    let zsh_ext = Command::new(OSH_BIN)
        .env("PATH", &path_env)
        .args(["-fc", "shopt a; mapfile b; readarray c"])
        .output()
        .expect("run zsh external fallback");
    assert_eq!(zsh_ext.status.code(), Some(0));
    assert_eq!(
        zsh_ext.stdout,
        b"EXT_shopt:a\nEXT_mapfile:b\nEXT_readarray:c\n"
    );

    let posix_ext = Command::new(OSH_BIN)
        .env("PATH", &path_env)
        .args([
            "--dialect",
            "posix",
            "-c",
            "shopt x; mapfile y; readarray z",
        ])
        .output()
        .expect("run posix external fallback");
    assert_eq!(posix_ext.status.code(), Some(0));
    assert_eq!(
        posix_ext.stdout,
        b"EXT_shopt:x\nEXT_mapfile:y\nEXT_readarray:z\n"
    );

    // Bash mode still resolves shopt/mapfile/readarray as builtins even with external scripts on $PATH.
    let bash_bi = Command::new(OSH_BIN)
        .env("PATH", &path_env)
        .args([
            "--dialect",
            "bash",
            "-c",
            "type -t shopt; type -t mapfile; type -t readarray",
        ])
        .output()
        .expect("run bash builtin check");
    assert_eq!(bash_bi.status.code(), Some(0));
    assert_eq!(bash_bi.stdout, b"builtin\nbuiltin\nbuiltin\n");

    let _ = std::fs::remove_dir_all(&dir);
}
