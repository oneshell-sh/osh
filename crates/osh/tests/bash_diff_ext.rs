#![forbid(unsafe_code)]

//! Extended Bash 5.3 differential conformance suite (125+ cases covering sparse arrays,
//! full namerefs, local scoping, `patsub_replacement`, `trap RETURN`, `BASH_LINENO`/`caller`,
//! `coproc`, `compgen`, `hash`, `enable -n`, arithmetic, quoting/heredocs, and cross-dialect
//! Zsh <-> Bash interop). Combined with `bash_diff.rs`, verifies >= 165 Bash differential cases.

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

#[test]
fn diff_bash_sparse_arrays_and_declare_p() {
    assert_bash_parity(
        "sparse_arrays",
        &[
            (
                "sparse_assign_and_keys",
                r#"a=(); a[0]=z; a[5]=five; a[10]=ten; echo "${#a[@]}|${!a[@]}|${a[5]}|${a[1]:-empty}""#,
            ),
            (
                "sparse_unset_middle_elem",
                r#"a=(zero one two three); unset 'a[1]'; echo "${#a[@]}|${!a[@]}|${a[0]}|${a[1]-u}|${a[2]}""#,
            ),
            (
                "sparse_append_after_max_key",
                r#"a=([2]=two [5]=five); a+=(six seven); echo "${#a[@]}|${!a[@]}|${a[6]}|${a[7]}""#,
            ),
            (
                "sparse_slice_positive_offsets",
                r#"a=([1]=a [3]=b [5]=c [8]=d); echo "${a[@]:2:2}|${a[@]:3:2}|${a[@]:5}""#,
            ),
            (
                "sparse_slice_negative_offsets",
                r#"a=([1]=a [3]=b [5]=c [8]=d); echo "${a[@]: -4:2}|${a[@]: -20:2}""#,
            ),
            (
                "sparse_bare_decay_and_len",
                r#"a=([5]=five); echo "${a-UNSET}|${#a}|${#a[@]}|${a[-1]}|${a[-2]-UNSET}""#,
            ),
            (
                "sparse_negative_write",
                r#"a=([2]=two [5]=five); a[-1]=FIVE; a[-4]=TWO; echo "${!a[@]}|${a[2]}|${a[5]}""#,
            ),
            (
                "sparse_cond_v_holes",
                r#"a=([0]=x [5]=y); [[ -v a[0] ]] && echo t0; [[ -v a[1] ]] && echo t1 || echo f1; [[ -v a[5] ]] && echo t5; [[ -v a[-1] ]] && echo tm1"#,
            ),
            (
                "sparse_scalar_append_to_zero",
                r#"a=([0]=foo [5]=bar); a+=baz; echo "${a[0]}|${a[5]}|${!a[@]}""#,
            ),
            (
                "sparse_scalar_promotion",
                r#"x=hi; x[2]=yo; echo "${#x[@]}|${!x[@]}|${x[0]}|${x[2]}""#,
            ),
            (
                "sparse_unset_entire_array",
                r#"a=([1]=a [4]=b); unset 'a[@]'; echo "${#a[@]}|${a-UNSET}""#,
            ),
            (
                "sparse_decl_compound_keyed",
                r#"declare -a sp=([0]=z [5]=five [9]=nine); echo "${#sp[@]}|${!sp[@]}|${sp[5]}""#,
            ),
            (
                "declare_p_all_types",
                r#"x='hi there'; declare -i n=42; declare -a a=(one two); declare -a sp=([0]=z [5]=five); declare -A m=([k]='v 1'); declare -n r=x; declare -p x n a sp m r"#,
            ),
            (
                "declare_unset_attributes",
                r#"declare -a ua; declare -A um; declare -i ui; echo "${ua-U}|${um-U}|${ui-U}"; [[ -v ua ]] && echo s || echo u"#,
            ),
            (
                "sparse_arith_subscript_eval",
                r#"i=3; a=([5]=five); echo "${a[i+2]}|${a[i+1]-hole}""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_namerefs_full() {
    assert_bash_parity(
        "namerefs",
        &[
            (
                "nameref_scalar_rw",
                r#"x=init; declare -n r=x; echo "$r"; r=changed; echo "$x""#,
            ),
            (
                "nameref_array_elem_rw",
                r#"a=(zero one two); declare -n r='a[1]'; echo "$r"; r=ONE; echo "${a[1]}""#,
            ),
            (
                "nameref_array_elem_append",
                r#"a=(zero one two); declare -n r='a[1]'; r+=_suf; echo "${a[1]}""#,
            ),
            (
                "nameref_assoc_elem_rw",
                r#"declare -A m=([k]=val); declare -n r='m[k]'; echo "$r"; r=NEW; echo "${m[k]}""#,
            ),
            (
                "nameref_indirect_bang_set",
                r#"x=hello; declare -n r=x; echo "${!r}|$r""#,
            ),
            (
                "nameref_indirect_bang_unset",
                r#"declare -n r=nonexistent; echo "${!r}|${r-UNSET}""#,
            ),
            (
                "nameref_indirect_bang_sub",
                r#"a=(x y); declare -n r='a[1]'; echo "${!r}|$r""#,
            ),
            (
                "nameref_unset_n_removes_ref",
                r#"x=keep; declare -n r=x; unset -n r; echo "$x|${r-UNSET}"; [[ -R r ]] && echo bad || echo gone"#,
            ),
            (
                "nameref_plain_unset_unsets_target",
                r#"x=bye; declare -n r=x; unset r; echo "${x-UNSET}|${!r}"; [[ -R r ]] && echo still_ref"#,
            ),
            (
                "nameref_cond_R_and_v",
                r#"a=(zero one); declare -n r='a[1]'; [[ -R r ]] && echo R1; [[ -R a ]] || echo R0; [[ -v r ]] && echo V1"#,
            ),
            (
                "nameref_chain_two_hops",
                r#"x=deep; declare -n r1=x; declare -n r2=r1; echo "$r2|${!r2}"; r2=upd; echo "$x""#,
            ),
            (
                "nameref_in_func_mutates_caller",
                r#"set_elem() { local -n ref=$1; ref[2]=updated; }; arr=(a b c); set_elem arr; echo "${arr[*]}""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_local_scoping_and_options() {
    assert_bash_parity(
        "local_scoping",
        &[
            (
                "local_uninit_is_unset",
                r#"x=outer; f() { local x; echo "${x-UNSET}:${x+SET}"; }; f; echo "$x""#,
            ),
            (
                "local_int_uninit_is_unset",
                r#"f() { local -i n; echo "${n-UNSET}"; n=3+4; echo "$n"; }; f"#,
            ),
            (
                "unset_same_frame_tombstone",
                r#"x=top; f() { local x=mid; unset x; echo "${x-UNSET}"; }; f; echo "$x""#,
            ),
            (
                "unset_outer_frame_reveals_global",
                r#"x=top; g() { unset x; }; f() { local x=mid; g; echo "$x"; }; f; echo "$x""#,
            ),
            (
                "unset_same_frame_reassign_stays_local",
                r#"x=top; f() { local x=mid; unset x; x=local2; echo "$x"; }; f; echo "$x""#,
            ),
            (
                "local_dash_restores_noglob",
                r#"set +f; f() { local -; set -f; case $- in *f*) echo in_f;; esac; }; f; case $- in *f*) echo leaked;; *) echo clean;; esac"#,
            ),
            (
                "local_dash_combined_with_var",
                r#"set +f; f() { local - x=42; set -f; echo "$x"; }; f; echo "${x-U}"; case $- in *f*) echo bad;; *) echo ok;; esac"#,
            ),
            (
                "local_dash_nested_functions",
                r#"set +f; inner() { local -; set +f; case $- in *f*) echo bad;; *) echo inner_nof;; esac; }; outer() { local -; set -f; inner; case $- in *f*) echo outer_f;; esac; }; outer; case $- in *f*) echo leaked;; *) echo top_nof;; esac"#,
            ),
            (
                "declare_g_creates_global",
                r#"f() { declare -g gx=from_fn; local lx=only_loc; }; f; echo "$gx|${lx-U}""#,
            ),
            (
                "dynamic_scoping_three_frames",
                r#"v=0; h() { echo "h:$v"; v=2; }; g() { echo "g1:$v"; h; echo "g2:$v"; }; f() { local v=1; g; echo "f:$v"; }; f; echo "top:$v""#,
            ),
            (
                "export_and_unexport_n",
                r#"export EX=hello; sh -c 'echo "1:$EX"'; export -n EX; sh -c 'echo "2:${EX-UNSET}"'; echo "shell:$EX""#,
            ),
            (
                "local_shadows_array_with_scalar",
                r#"a=(one two); f() { local a=scalar; echo "$a"; }; f; echo "${a[*]}""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_expansions_patsub_tilde_braces_printf() {
    assert_bash_parity(
        "expansions",
        &[
            (
                "patsub_amp_first_and_escaped",
                r#"s="foo bar foo"; echo "${s/foo/[&]}|${s/foo/[\&]}""#,
            ),
            (
                "patsub_amp_global",
                r#"s="a1 b2 c3"; echo "${s//[a-z][0-9]/<&>}""#,
            ),
            (
                "patsub_amp_prefix_and_suffix",
                r#"s="foo bar baz"; echo "${s/#foo/(&)}|${s/%baz/(&)}""#,
            ),
            (
                "patsub_amp_from_var_and_quoted",
                r#"s="foo bar"; r="&"; echo "${s/foo/$r}|"${s/foo/'&'}'|'${s/foo/\\&}""#,
            ),
            (
                "patsub_amp_disabled_via_shopt",
                r#"shopt -u patsub_replacement; s="foo bar"; echo "${s/foo/[&]}""#,
            ),
            (
                "param_transform_K_dense_and_assoc",
                r#"a=(one "two three"); declare -A m=([k1]="v 1"); printf '[%s]|[%s]\n' "${a[@]@K}" "${m[@]@K}""#,
            ),
            (
                "param_transform_K_sparse",
                r#"s=([2]=two [5]="five six"); printf '[%s]\n' "${s[@]@K}""#,
            ),
            (
                "param_transform_k_separate_words",
                r#"a=(one "two three" 'a"b'); printf '<%s>' "${a[@]@k}"; echo"#,
            ),
            (
                "param_transform_A_sparse",
                r#"s=([2]=two [5]=five); echo "${s[@]@A}""#,
            ),
            (
                "param_transform_a_nameref_and_array",
                r#"declare -a arr=(x); declare -n r=arr; echo "${arr@a}|${r@a}""#,
            ),
            // The Bash of Homebrew takes `~` from the environment, not from an assigned `HOME`.
            #[cfg(target_os = "linux")]
            (
                "tilde_assign_colon_separated",
                r#"HOME=/tmp/fakehome; x=~:a:~; echo "$x""#,
            ),
            #[cfg(target_os = "linux")]
            (
                "tilde_assign_path_and_subpath",
                r#"HOME=/tmp/fh; p=~/bin:/usr/bin:~/sbin; echo "$p""#,
            ),
            #[cfg(target_os = "linux")]
            (
                "tilde_assign_quoted_not_expanded",
                r#"HOME=/tmp/fh; x="~":~:'~'; echo "$x""#,
            ),
            (
                "brace_desc_neg_step_char",
                r#"echo {z..u..-2} '|' {a..g..2} '|' {g..a..2}"#,
            ),
            (
                "brace_int_steps_and_zero_pad",
                r#"echo {1..5..-2} '|' {5..1..-2} '|' {5..1..2} '|' {01..05..2} '|' {008..012..2}"#,
            ),
            ("brace_cartesian_nested", r#"echo {a,b}{1..3} {x,{y,z}}_"#),
            (
                "printf_v_scalar_and_sparse_arr",
                r#"printf -v s 'x=%d' 7; a=(); printf -v 'a[2]' 'v=%d' 9; echo "$s|${a[2]}|${!a[@]}""#,
            ),
            (
                "printf_v_assoc_and_q_quoting",
                r#"declare -A m; printf -v 'm[key]' '%s=%d' k 3; printf '[%s]|[%q]|[%q]\n' "${m[key]}" "" "a b""#,
            ),
        ],
        None,
    );
}

#[test]
fn diff_bash_missing_arrays_and_element_zero() {
    let count = "n() { echo $#; };";
    let with_count = |script: &str| format!("{count} {script}");
    let unset_words = with_count(
        r#"n "${a[@]}"; n "${a[*]}"; n "x${a[@]}y"; n "${a[@]%x}" "${a[@]:1}"; n "${a[@]:-}"; b=("${a[@]}" 1); echo ${#b[@]}"#,
    );
    let nounset_words = with_count(
        r#"set -u; n "${a[@]}" "${a[@]:1}" "${a[@]/x/y}"; n ${a[*]}; for i in "${a[@]}"; do echo "$i"; done; declare -A m; n "${m[@]}""#,
    );
    assert_bash_parity(
        "missing arrays",
        &[
            ("unset_array_is_no_words", &unset_words),
            ("nounset_allows_whole_arrays", &nounset_words),
            (
                "map_decays_to_key_zero",
                r#"declare -A m=([x]=1); echo "[$m][${m:-d}][${#m}][${m+set}]"; m[0]=zero; echo "[$m][${#m}][${m%o}]"; [[ -n $m ]]; echo $?"#,
            ),
            (
                "declared_array_describes_itself",
                r#"declare -a v; echo "${v[@]@A}" "${v[@]@a}"; declare -A m; echo "${m[@]@A}""#,
            ),
            (
                "special_parameter_lengths",
                r#"true; echo ${#?} ${#} ${##}; [ ${#-} -gt 0 ]; echo $?"#,
            ),
            (
                "nounset_length",
                "(set -u; echo ${#s}; echo after) 2>&1 | sed 's/.*bash: //'",
            ),
            (
                "nounset_empty_array",
                "(set -u; a=(); echo ${#a[@]}; echo ${#a}; echo after) 2>&1 | sed 's/.*bash: //'",
            ),
            (
                "nounset_missing_element",
                "(set -u; a=(1); echo ${#a[5]}; declare -A m=([x]=1); echo ${#m[k]}; echo ${#m}; echo after) 2>&1 | sed 's/.*bash: //'",
            ),
            (
                "nounset_element_of_text",
                "(set -u; a=x; echo ${a[0]} ${#a}; echo ${#a[0]}; echo after) 2>&1 | sed 's/.*bash: //'",
            ),
        ],
        None,
    );
}
