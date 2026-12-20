#![forbid(unsafe_code)]

//! Extended Bash 5.3 runtime differential conformance suite (traps/`RETURN`, `BASH_LINENO`/
//! `caller`, `coproc`, redirections, `compgen`/`hash`/`enable`/`return`, arithmetic, control
//! flow, quoting/heredocs/IFS, and cross-dialect Zsh <-> Bash interop + Bash-only isolation).

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

use osh::DialectHost;
use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::{FdIo, ForkOutcome, FsOps, ProcessOps, UnixWorld, WaitOpts, WaitStatus};
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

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

fn run_ref_bash(script: &str, cwd: Option<&Path>) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = Command::new(BASH_BIN);
    cmd.args(["--norc", "--noprofile", "-c", script]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().expect("run /usr/bin/bash");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn run_osh_bash(script: &str, cwd: Option<&Path>) -> (Vec<u8>, Vec<u8>, i32) {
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
            let mut state = ShellState::from_env_pairs_with(DialectId::Bash, false, &pairs);
            state.core.command_source = osh_state::CommandSource::Argument;
            state.core.arg0 = SmallBytes::from("bash");
            let mut vm = ShellVm::new_lazy_jit(false);
            vm.set_runtime_parser(|_| osh_parse::bash::RUNTIME_PARSER);
            let mut builtins = BuiltinRegistry::new();
            let mut host = DialectHost::new();
            let mut status = match host.eval_incremental(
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
            state.core.last_status = status;
            if let Some(TrapAction::Run { source, dialect }) =
                state.core.traps.remove(TrapTrigger::Exit)
                && let Err(VmError::Exit(st) | VmError::Control(ControlFlow::Exit(st))) =
                    host.eval_bytes(&mut state, &mut world, dialect, source.as_bytes())
            {
                status = st;
            }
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
        let (b_out, b_err, b_code) = run_ref_bash(script, cwd);
        let (o_out, o_err, o_code) = run_osh_bash(script, cwd);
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

fn make_temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-bash-diff-rt-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn diff_bash_traps_lineno_caller_coproc() {
    let dir = make_temp_dir("traps_coproc");
    assert_bash_parity(
        "traps_caller_coproc",
        &[
            (
                "trap_return_func_local",
                r#"inner() { echo inner; }; outer() { trap 'echo OUTER_RET' RETURN; inner; echo outer_end; }; outer; echo after"#,
            ),
            (
                "trap_return_preserves_exit_status",
                r#"f() { trap 'true' RETURN; return 7; }; f; echo "rc=$?""#,
            ),
            (
                "trap_return_functrace_inherited",
                r#"set -T; trap 'echo TRACE_RET' RETURN; f() { echo in_f; }; f; set +T; trap - RETURN"#,
            ),
            (
                "trap_exit_fires_on_normal_exit",
                r#"trap 'echo BYE' EXIT; echo HI"#,
            ),
            (
                "trap_err_fires_on_failure",
                r#"trap 'echo ERR:$?' ERR; false; echo AFTER"#,
            ),
            (
                "bash_lineno_and_funcname_single_line",
                r#"g() { echo "${FUNCNAME[*]}|${BASH_LINENO[*]}"; }; f() { g; }; f"#,
            ),
            (
                "bash_lineno_multiline",
                concat!(
                    "g() {\n",
                    "  echo \"${FUNCNAME[*]}|${BASH_LINENO[*]}\"\n",
                    "}\n",
                    "f() {\n",
                    "  g\n",
                    "}\n",
                    "f\n",
                ),
            ),
            (
                "caller_frame_0_and_oob",
                concat!(
                    "g() {\n",
                    "  caller 0 | awk '{print $1, $2}'\n",
                    "  caller 1\n",
                    "  echo \"c1=$?\"\n",
                    "}\n",
                    "f() {\n",
                    "  g\n",
                    "}\n",
                    "f\n",
                ),
            ),
            (
                "caller_bare_inside_and_outside",
                concat!("caller; echo \"top=$?\"\n", "f() { caller; }\n", "f\n",),
            ),
            (
                "coproc_named_roundtrip",
                concat!(
                    "coproc MYP { read -r line; echo \"got:$line\"; }\n",
                    "pid=$MYP_PID\n",
                    "echo hello >&\"${MYP[1]}\"\n",
                    "read -r out <&\"${MYP[0]}\"\n",
                    "wait \"$pid\"\n",
                    "echo \"$out|$([[ $pid =~ ^[0-9]+$ ]] && echo pid_ok)\"\n",
                ),
            ),
            (
                "coproc_default_name_roundtrip",
                concat!(
                    "coproc { read -r l1; echo \"1:$l1\"; read -r l2; echo \"2:$l2\"; }\n",
                    "p=$COPROC_PID\n",
                    // Bash closes `COPROC` as soon as it notices that the coprocess ended.
                    "exec 7<&\"${COPROC[0]}\"\n",
                    "printf 'alpha\\nbeta\\n' >&\"${COPROC[1]}\"\n",
                    "read -r o1 <&7\n",
                    "read -r o2 <&7\n",
                    "wait \"$p\"\n",
                    "echo \"$o1|$o2\"\n",
                ),
            ),
            (
                "redir_lessand_and_var_alloc_fd",
                concat!(
                    "exec {fd}> out_fd.txt\n",
                    "echo via_fd >&\"$fd\"\n",
                    "exec {fd}>&-\n",
                    "exec {rfd}< out_fd.txt\n",
                    "read -r got <&\"$rfd\"\n",
                    "exec {rfd}<&-\n",
                    "echo \"read:$got\"\n",
                ),
            ),
            (
                "redir_append_both_out",
                concat!(
                    "echo first > append_both.txt\n",
                    "{ echo second; echo err2 >&2; } &>> append_both.txt\n",
                    "sort append_both.txt\n",
                ),
            ),
        ],
        Some(&dir),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_bash_builtins_compgen_hash_enable_return() {
    let dir = make_temp_dir("compgen_fs");
    std::fs::write(dir.join("apple.txt"), b"").expect("write apple");
    std::fs::write(dir.join("apricot.txt"), b"").expect("write apricot");
    std::fs::create_dir_all(dir.join("adir")).expect("mkdir adir");

    assert_bash_parity(
        "builtins_ext",
        &[
            (
                "compgen_wordlist_prefix",
                r#"compgen -W 'alpha beta apricot' -- a"#,
            ),
            ("compgen_builtins_prefix", r#"compgen -b -- sh"#),
            ("compgen_keywords_prefix", r#"compgen -k -- wh"#),
            (
                "compgen_prefix_suffix",
                r#"compgen -P 'pre_' -S '_suf' -W 'foo bar fob' -- f"#,
            ),
            (
                "compgen_filter_X_exclude_and_invert",
                r#"compgen -W 'a.txt b.log c.txt' -X '*.log'; echo ---; compgen -W 'a.txt b.log c.txt' -X '!*.log'"#,
            ),
            (
                "compgen_variables_and_functions",
                r#"cg_v1=1; cg_v2=2; cg_fn() { :; }; compgen -v -- cg_v | sort; compgen -A function -- cg_f"#,
            ),
            (
                "compgen_files_and_dirs",
                r#"compgen -f -- a | sort; echo ---; compgen -d -- a"#,
            ),
            (
                "compgen_no_match_returns_1",
                r#"compgen -W 'foo bar' -- zzz; echo "rc=$?""#,
            ),
            (
                "enable_disable_and_reenable",
                r#"enable -n echo; type -t echo; enable echo; type -t echo"#,
            ),
            (
                "hash_exec_t_d_p",
                r#"sh -c true; hash -t sh >/dev/null 2>&1; echo "t1=$?"; hash -d sh; hash -t sh >/dev/null 2>&1; echo "t2=$?"; hash -p /bin/sh mysh; hash -t mysh"#,
            ),
            (
                "hash_r_clears_table",
                r#"sh -c true; hash -r; hash -t sh >/dev/null 2>&1; echo "rc=$?""#,
            ),
            ("return_outside_func_rc2", r#"return 3"#),
            (
                "return_outside_func_continues",
                r#"return 3; echo "after:$?""#,
            ),
            (
                "type_t_caller_and_compgen",
                r#"type -t caller; type -t compgen"#,
            ),
        ],
        Some(&dir),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_bash_arithmetic_and_control_flow() {
    assert_bash_parity(
        "arith_control",
        &[
            (
                "arith_bases_and_bitwise",
                r#"echo "$(( 16#ff ))|$(( 2#1010 ))|$(( 36#z ))|$(( (5 << 2) | 3 ))|$(( 15 & 6 ))|$(( 5 ^ 3 ))""#,
            ),
            (
                "arith_ternary_and_comma",
                r#"a=3; echo "$(( a > 2 ? 10 : 20 ))|$(( x=1, y=x+4, y*2 ))|$x|$y""#,
            ),
            (
                "arith_pre_post_inc_dec",
                r#"i=5; echo "$(( i++ ))|$i|$(( ++i ))|$i|$(( i-- ))|$i|$(( --i ))|$i""#,
            ),
            (
                "arith_cmd_exit_status",
                r#"(( 0 )); echo "z=$?"; (( 42 )); echo "nz=$?"; (( 2 + 2 == 4 )) && echo eq"#,
            ),
            (
                "let_builtin_multiple_exprs",
                r#"let 'a=2+3' 'b=a*4'; echo "$a|$b"; let '0'; echo "rc=$?""#,
            ),
            (
                "until_loop",
                r#"i=0; until (( i >= 4 )); do printf '%d ' "$i"; (( i++ )); done; echo"#,
            ),
            (
                "nested_break_2_and_continue_2",
                concat!(
                    "for i in 1 2 3; do\n",
                    "  for j in a b c; do\n",
                    "    if [[ $j == b ]]; then continue 2; fi\n",
                    "    printf '%s%s ' \"$i\" \"$j\"\n",
                    "  done\n",
                    "done; echo\n",
                    "for i in 1 2 3; do\n",
                    "  for j in a b; do\n",
                    "    printf '%s%s ' \"$i\" \"$j\"\n",
                    "    if [[ $i == 2 ]]; then break 2; fi\n",
                    "  done\n",
                    "done; echo\n",
                ),
            ),
            (
                "for_default_positional",
                r#"set -- x "y z" w; for item; do printf '[%s]' "$item"; done; echo"#,
            ),
            (
                "if_elif_else_and_negation",
                r#"for n in 1 2 3; do if (( n == 1 )); then echo one; elif (( n == 2 )); then echo two; else echo other; fi; done; ! false; echo "neg=$?""#,
            ),
            (
                "and_or_short_circuit",
                r#"true && echo t1 || echo f1; false && echo t2 || echo f2; false || true && echo ok"#,
            ),
            (
                "subshell_isolation_vs_group",
                r#"x=1; ( x=2; echo "sub:$x" ); echo "after_sub:$x"; { x=3; echo "grp:$x"; }; echo "after_grp:$x""#,
            ),
            (
                "pipefail_exit_status",
                r#"set -o pipefail; (exit 4) | true; echo "pf1=$?"; set +o pipefail; (exit 4) | true; echo "pf0=$?""#,
            ),
            (
                "errexit_in_cond_vs_stmt",
                r#"set -e; if false; then echo no; fi; echo survived; false || echo rescued"#,
            ),
            (
                "nounset_default_guarded",
                r#"set -u; echo "${unset_v:-safe}|${unset_v-safe2}""#,
            ),
            (
                "recursion_factorial",
                r#"fact() { if (( $1 <= 1 )); then echo 1; else local p=$(fact $(( $1 - 1 ))); echo $(( $1 * p )); fi; }; fact 6"#,
            ),
            (
                "getopts_parsing",
                r#"set -- -a -b val rest; out=''; while getopts 'ab:' opt; do out+="$opt:${OPTARG-};"; done; shift $((OPTIND - 1)); echo "$out|$*""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_quoting_heredoc_and_wordsplit() {
    assert_bash_parity(
        "quoting_heredoc",
        &[
            (
                "ansi_c_quoting_escapes",
                r#"printf '%s\n' $'A\tB\nC\x41\u0042\103'"#,
            ),
            (
                "heredoc_expanded_vs_quoted",
                concat!(
                    "v=WORLD\n",
                    "cat <<EOF\n",
                    "hello $v $((1+2))\n",
                    "EOF\n",
                    "cat <<'EOF'\n",
                    "literal $v $((1+2))\n",
                    "EOF\n",
                ),
            ),
            (
                "heredoc_tab_strip",
                "cat <<-EOF\n\t\tindented\n\t  two_spaces\n\tEOF\n",
            ),
            (
                "herestring_with_expansion",
                r#"x="hello   world"; read -r a b <<< "$x"; echo "[$a][$b]""#,
            ),
            (
                "ifs_custom_colon_splitting",
                r#"IFS=:; s="a:b::c"; printf '[%s]' $s; echo"#,
            ),
            (
                "ifs_empty_disables_splitting",
                r#"IFS=''; s="a b  c"; printf '[%s]' $s; echo"#,
            ),
            (
                "at_vs_star_custom_ifs",
                r#"set -- a b c; IFS=,; printf '[%s]' "$@"; echo; printf '[%s]' "$*"; echo"#,
            ),
            (
                "empty_at_produces_zero_args",
                r#"set --; f() { echo "argc=$#"; }; f "$@""#,
            ),
            (
                "eval_dynamic_code",
                r#"name=foo; eval "$name=bar"; echo "$foo""#,
            ),
            (
                "command_subst_strips_trailing_newlines",
                r#"v=$(printf 'hi\n\n\n'); echo "[$v]""#,
            ),
            (
                "backtick_cmdsubst_and_escaping",
                r#"v=`echo "hello world"`; echo "[$v]""#,
            ),
            (
                "read_custom_ifs_and_remainder",
                r#"IFS=: read -r a b c <<< 'one:two:three:four'; echo "$a|$b|$c""#,
            ),
        ],
        None,
    );
}

#[test]
fn cross_dialect_interop_and_bash_only_isolation() {
    let dir = make_temp_dir("interop");
    let bash_lib = dir.join("lib.bash");
    let zsh_lib = dir.join("lib.zsh");
    std::fs::write(
        &bash_lib,
        "bash_fn() {\n  local a=([0]=zero [5]=five)\n  echo \"bash:${a[0]}:${a[5]}:${#a[@]}\"\n}\n",
    )
    .expect("write lib.bash");
    std::fs::write(
        &zsh_lib,
        "zsh_fn() {\n  local a=(first second third)\n  print \"zsh:${a[1]}:${a[3]}:${#a}\"\n}\n",
    )
    .expect("write lib.zsh");

    // Zsh session sourcing a Bash script via `source --dialect=bash` and calling its Bash function.
    let zsh_calls_bash = Command::new(OSH_BIN)
        .args([
            "-fc",
            &format!(
                "source --dialect=bash '{}'; bash_fn; z=(one two); print \"zsh_after:${{z[1]}}\"",
                bash_lib.display()
            ),
        ])
        .output()
        .expect("run zsh calling bash");
    assert_eq!(zsh_calls_bash.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&zsh_calls_bash.stdout),
        "bash:zero:five:2\nzsh_after:one\n"
    );

    // Bash session sourcing a Zsh script via `source --dialect=zsh` and calling its Zsh function.
    let bash_calls_zsh = Command::new(OSH_BIN)
        .args([
            "--dialect",
            "bash",
            "-c",
            &format!(
                "source --dialect=zsh '{}'; zsh_fn; b=(zero one); echo \"bash_after:${{b[0]}}\"",
                zsh_lib.display()
            ),
        ])
        .output()
        .expect("run bash calling zsh");
    assert_eq!(bash_calls_zsh.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&bash_calls_zsh.stdout),
        "zsh:first:third:3\nbash_after:zero\n"
    );

    // Bash-only builtins `caller` and `compgen` must remain invisible in Zsh and POSIX.
    let zsh_iso = Command::new(OSH_BIN)
        .env("PATH", "/nonexistent_osh_probe_dir")
        .args([
            "-fc",
            "whence caller; r1=$?; whence compgen; r2=$?; print \"$r1:$r2\"",
        ])
        .output()
        .expect("run zsh isolation");
    assert_eq!(zsh_iso.status.code(), Some(0));
    assert_eq!(zsh_iso.stdout, b"1:1\n");

    let posix_iso = Command::new(OSH_BIN)
        .env("PATH", "/nonexistent_osh_probe_dir")
        .args([
            "--dialect",
            "posix",
            "-c",
            "command -v caller; r1=$?; command -v compgen; r2=$?; echo \"$r1:$r2\"",
        ])
        .output()
        .expect("run posix isolation");
    assert_eq!(posix_iso.status.code(), Some(0));
    assert_eq!(posix_iso.stdout, b"1:1\n");

    let _ = std::fs::remove_dir_all(&dir);
}
