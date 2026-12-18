#![forbid(unsafe_code)]

//! Comprehensive Zsh 5.9.2 differential conformance suite (Categories 7-9):
//! redirections, pipelines, subshells & FD/thread invariants; builtins & Zsh
//! modules; and Forge JIT vs `--no-jit` parity including deopt paths.
//!
//! Confirmed `osh` gaps discovered against `/usr/bin/zsh 5.9.2` are preserved
//! verbatim as `#[ignore = "KNOWN_GAP: ..."]` tests at the bottom so none are
//! weakened or hidden and fixes can be verified with `--run-ignored only`.

mod common;

use common::{OSH_BIN, assert_batched_parity, assert_single_parity, run_cmd};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn diff_runtime_07_redirs_pipes_subshells() {
    assert_batched_parity(
        "07_redirs_pipes_subshells",
        &[
            (
                "redir_overwrite_append",
                r#"local f=$(mktemp); print one >$f; print two >>$f; cat <$f; rm -f $f"#,
            ),
            (
                "redir_noclobber_bar",
                r#"setopt localoptions noclobber; local f=$(mktemp); ( print a >$f ) 2>/dev/null; local r1=$?; print b >|$f; local r2=$?; print -r -- "$r1|$r2|$(cat $f)"; rm -f $f"#,
            ),
            ("redir_herestring", r#"local x=world; cat <<< "hello $x""#),
            (
                "redir_heredoc_expanded",
                "local v=99\ncat <<EOF\nval=$v\nEOF",
            ),
            (
                "redir_heredoc_literal",
                "local v=99\ncat <<'EOF'\nval=$v\nEOF",
            ),
            (
                "redir_heredoc_strip_tabs",
                "cat <<-EOF\n\tline1\n\t\tline2\n\tEOF",
            ),
            (
                "redir_stderr_to_stdout",
                r#"{ print out; print -u2 err; } 2>&1 | sort"#,
            ),
            (
                "redir_amp_gt_both",
                r#"local f=$(mktemp); { print out; print -u2 err; } &>$f; sort $f; rm -f $f"#,
            ),
            (
                "redir_exec_dynamic_fd",
                r#"local f=$(mktemp) fd; exec {fd}>$f; print -u $fd first; print second >&$fd; exec {fd}>&-; cat $f; rm -f $f"#,
            ),
            ("redir_proc_sub_stdin", r#"cat < <(print -l alpha beta)"#),
            (
                "redir_multios_fanout_2",
                r#"local f1=$(mktemp) f2=$(mktemp); print fan2 >$f1 >$f2; cat $f1 $f2; rm -f $f1 $f2"#,
            ),
            (
                "redir_multios_fanout_3",
                r#"local f1=$(mktemp) f2=$(mktemp) f3=$(mktemp); print fan3 >$f1 >$f2 >$f3; cat $f1 $f2 $f3; rm -f $f1 $f2 $f3"#,
            ),
            (
                "redir_multios_fanin_2",
                r#"local f1=$(mktemp) f2=$(mktemp); print alpha >$f1; print beta >$f2; cat <$f1 <$f2; rm -f $f1 $f2"#,
            ),
            (
                "redir_multios_fanin_3",
                r#"local f1=$(mktemp) f2=$(mktemp) f3=$(mktemp); print 1 >$f1; print 2 >$f2; print 3 >$f3; cat <$f1 <$f2 <$f3; rm -f $f1 $f2 $f3"#,
            ),
            (
                "pipe_3_stage",
                r#"print -l c a b d | sort | head -n 2 | tr '\n' ':'"#,
            ),
            (
                "pipestatus_3_stage",
                r#"false | true | (exit 7); print -r -- "${pipestatus[1]}|${pipestatus[2]}|${pipestatus[3]}""#,
            ),
            (
                "pipefail_toggle",
                r#"false | true; local r1=$?; setopt localoptions pipefail; false | true; local r2=$?; print -r -- "$r1|$r2""#,
            ),
            (
                "pipe_negation",
                r#"! false; local r1=$?; ! true; local r2=$?; print -r -- "$r1|$r2""#,
            ),
            (
                "subshell_state_iso",
                r#"local x=outer; ( x=99; cd /tmp; setopt shwordsplit; print -r -- "$x:$PWD" ); print -r -- "$x:$([[ -o shwordsplit ]] && print bad || print ok)""#,
            ),
            ("subshell_exit_status", r#"( exit 42 ); print -r -- "$?""#),
            (
                "subshell_nested_iso",
                r#"local a=1; ( a=2; ( a=3; print -r -- "$a" ); print -r -- "$a" ); print -r -- "$a""#,
            ),
        ],
    );
}

#[test]
fn osh_multios_single_thread_and_zero_fd_leak() {
    let script = concat!(
        "f1=$(mktemp); f2=$(mktemp); f3=$(mktemp)\n",
        "read_threads() {\n",
        "  local line\n",
        "  while IFS= read -r line; do\n",
        "    [[ $line == Threads:* ]] && print -r -- \"$line\"\n",
        "  done < /proc/self/status\n",
        "}\n",
        "list_fds() {\n",
        "  local -a fds=(/proc/self/fd/*(:t))\n",
        "  print -r -- \"${(j:,:)${(@on)fds}}\"\n",
        "}\n",
        "t0=$(read_threads)\n",
        "fd0=$(list_fds)\n",
        "print 'line one' >$f1 >$f2\n",
        "t1=$(read_threads)\n",
        "fd1=$(list_fds)\n",
        "print 'line two' >$f3\n",
        "cat <$f1 <$f2 <$f3 >/dev/null\n",
        "t2=$(read_threads)\n",
        "fd2=$(list_fds)\n",
        "exec {dynfd}>$f1\n",
        "print -u $dynfd 'via dynamic fd'\n",
        "exec {dynfd}>&-\n",
        "t3=$(read_threads)\n",
        "fd3=$(list_fds)\n",
        "rm -f $f1 $f2 $f3\n",
        "print -r -- \"T:$t0|$t1|$t2|$t3\"\n",
        "print -r -- \"FD_EQ:$(( ${#fd0} == ${#fd1} ))|$(( ${#fd0} == ${#fd2} ))|$(( ${#fd0} == ${#fd3} ))\"\n",
        "print -r -- \"FD_STR:$([[ $fd0 == $fd1 && $fd0 == $fd2 && $fd0 == $fd3 ]] && print exact || print \"diff:$fd0 vs $fd1 vs $fd2 vs $fd3\")\"\n",
    );

    for extra in [&[][..], &["--no-jit"][..]] {
        let mut args = extra.to_vec();
        args.extend(["-fc", script]);
        let (out, err, code) = run_cmd(OSH_BIN, &args);
        assert_eq!(
            code,
            0,
            "extra={extra:?} stderr={}",
            String::from_utf8_lossy(&err)
        );
        assert!(
            err.is_empty(),
            "extra={extra:?} unexpected stderr: {}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8_lossy(&out);
        assert_eq!(
            stdout,
            "T:Threads:\t1|Threads:\t1|Threads:\t1|Threads:\t1\nFD_EQ:1|1|1\nFD_STR:exact\n",
            "extra={extra:?} thread or FD leak detected:\n{stdout}"
        );
    }
}

#[test]
fn diff_runtime_08_builtins_and_modules() {
    assert_batched_parity(
        "08_builtins_modules",
        &[
            (
                "zstyle_set_and_s",
                r#"zstyle ':p4:*' greeting hello; local out; zstyle -s ':p4:test' greeting out; print -r -- "$?|$out""#,
            ),
            (
                "zstyle_t_and_T_bool",
                r#"zstyle ':p4:b:*' yes_f true; zstyle ':p4:b:*' no_f false; local r1 r2 r3 r4 r5 r6; zstyle -t ':p4:b:x' yes_f; r1=$?; zstyle -t ':p4:b:x' no_f; r2=$?; zstyle -t ':p4:b:x' unset_f; r3=$?; zstyle -T ':p4:b:x' yes_f; r4=$?; zstyle -T ':p4:b:x' no_f; r5=$?; zstyle -T ':p4:b:x' unset_f; r6=$?; print -r -- "$r1|$r2|$r3|$r4|$r5|$r6""#,
            ),
            (
                "zstyle_t_variants",
                r#"zstyle ':p4:tv:*' a yes; zstyle ':p4:tv:*' b on; zstyle ':p4:tv:*' c 1; zstyle ':p4:tv:*' d off; zstyle ':p4:tv:*' e 0; local r=''; for k in a b c d e; do zstyle -t ':p4:tv:x' $k; r+="$?:"; done; print -r -- "$r""#,
            ),
            (
                "zstyle_a_array",
                r#"zstyle ':p4:arr:*' items one two three; local -a a; zstyle -a ':p4:arr:x' items a; print -r -- "$?|${#a}|${(j:,:)a}""#,
            ),
            (
                "zstyle_m_match",
                r#"zstyle ':p4:m:*' mode fast; local r1 r2; zstyle -m ':p4:m:x' mode 'fa*'; r1=$?; zstyle -m ':p4:m:x' mode 'sl*'; r2=$?; print -r -- "$r1|$r2""#,
            ),
            (
                "zstyle_d_delete",
                r#"zstyle ':p4:del:*' k v; zstyle -d ':p4:del:*' k; local out; zstyle -s ':p4:del:x' k out; print -r -- "$?|$out""#,
            ),
            (
                "zstyle_specificity",
                r#"zstyle ':p4:sp:*' val generic; zstyle ':p4:sp:exact' val specific; local out; zstyle -s ':p4:sp:exact' val out; print -r -- "$out""#,
            ),
            (
                "zparseopts_D_E_A",
                r#"f() { local -A opts; zparseopts -D -E -A opts -- a b: c::; print -r -- "${+opts[-a]}|${opts[-b]}|${opts[-c]}|$*"; }; f -a pos1 -b val -copt pos2"#,
            ),
            (
                "zparseopts_K_defaults",
                r#"f() { local -A opts=(-b def); zparseopts -D -K -A opts -- a b:; print -r -- "${+opts[-a]}|${opts[-b]}|$*"; }; f -a rest"#,
            ),
            (
                "zparseopts_arr_target",
                r#"f() { local -a verb out; zparseopts -D -E -- v=verb o:=out; print -r -- "${#verb}|${(j:,:)out}|$*"; }; f -v -o file.txt arg1"#,
            ),
            (
                "zformat_f_basic",
                r#"zmodload zsh/zutil; local out; zformat -f out 'user=%u host=%h %%' u:alice h:box; print -r -- "$out""#,
            ),
            (
                "zstat_hash_and_plus",
                r#"zmodload -F zsh/stat b:zstat; local f=$(mktemp); print -rn -- '1234567' >$f; local -A st; zstat -H st $f; local sz=$(zstat +size $f); print -r -- "${st[size]}|${st[nlink]}|$sz"; rm -f $f"#,
            ),
            (
                "zstat_array_A",
                r#"zmodload -F zsh/stat b:zstat; local f=$(mktemp); print -rn -- 'abcd' >$f; local -a st; zstat -A st +size $f; print -r -- "${#st}|${st[1]}"; rm -f $f"#,
            ),
            (
                "strftime_utc_epoch",
                r#"zmodload zsh/datetime; TZ=UTC strftime '%Y-%m-%d %H:%M:%S' 0; TZ=UTC strftime '%Y/%m/%d' 1700000000"#,
            ),
            (
                "strftime_var_s",
                r#"zmodload zsh/datetime; local out; TZ=UTC strftime -s out '%H:%M:%S' 3661; print -r -- "$out""#,
            ),
            (
                "getopts_flags_arg",
                r#"f() { local opt out=''; while getopts 'ab:c' opt; do out+="$opt:${OPTARG:-};"; done; shift $(( OPTIND - 1 )); print -r -- "$out|$*"; }; f -a -b val -c r1 r2"#,
            ),
            (
                "getopts_silent_unk",
                r#"f() { local opt out=''; while getopts ':a:' opt; do out+="$opt:${OPTARG};"; done; print -r -- "$out"; }; f -a ok -z"#,
            ),
            (
                "print_r_l_n",
                r#"print -rn -- 'a\nb|'; print -l -- one two"#,
            ),
            (
                "print_P_prompt",
                r#"( cd /tmp; print -P -- '%%|%/|%1/|%?' )"#,
            ),
            ("print_f_format", r#"print -f '%s=%04d\n' key 42"#),
            ("print_o_O_sort", r#"print -o c a b; print -O c a b"#),
            (
                "read_r_raw",
                r#"print -r -- 'a\nb\tc' | { local line; read -r line; print -r -- "$line"; }"#,
            ),
            (
                "read_A_ifs",
                r#"print -r -- 'p:q:r:s' | { local -a a; IFS=: read -A a; print -r -- "${#a}:${a[1]}:${a[4]}"; }"#,
            ),
            (
                "read_d_delim",
                r#"printf 'head|tail' | { local x; read -d '|' x; print -r -- "$x"; }"#,
            ),
            (
                "read_k_chars",
                r#"printf 'abcdef' | { local x; read -u 0 -k 4 x; print -r -- "$x"; }"#,
            ),
            (
                "typeset_plus_fm",
                r#"p4_fn_b() { :; }; p4_fn_a() { :; }; p4_other() { :; }; typeset +fm 'p4_fn_*'; unfunction p4_fn_a p4_fn_b p4_other"#,
            ),
            (
                "whence_w_kinds",
                r#"p4_wfn() { :; }; whence -w print if p4_wfn nonexistent_p4_cmd_xyz; unfunction p4_wfn"#,
            ),
            ("whence_v_builtin", r#"whence -v print"#),
        ],
    );

    assert_single_parity(
        "08_alias_Lm_unalias_m",
        concat!(
            "unalias -a\n",
            "alias ll='ls -l' gs='git status'\n",
            "alias -g G='| grep'\n",
            "alias -s md='cat'\n",
            "saved=$(builtin alias -Lm '[lg]*')\n",
            "print -r -- \"$saved\"\n",
            "builtin unalias -m '[lg]*'\n",
            "print -r -- \"mid:${#aliases}:${#galiases}:${#saliases}\"\n",
            "eval \"$saved\"\n",
            "print -r -- \"after:${#aliases}:${aliases[ll]}:${aliases[gs]}\"\n",
        ),
    );
    assert_single_parity(
        "08_trap_exit_and_usr1",
        "trap 'print exit_fired' EXIT; trap 'print usr1_fired' USR1; kill -USR1 $$; print body",
    );
    assert_single_parity(
        "08_typeset_p_scalar",
        "p4_sc='hello world'; typeset -p p4_sc",
    );
}

#[test]
fn diff_runtime_09_jit_vs_no_jit_and_deopt() {
    let zsh_parity_cases = [
        (
            "jit_arith_10k_while",
            "i=0; s=0; while (( i < 10000 )); do (( i += 1, s += i )); done; print -r -- \"$i:$s:$?\"",
        ),
        (
            "jit_arith_10k_cfor",
            "s=0; for (( i=1; i<=10000; i++ )); do (( s += (i * 3 - 1) )); done; print -r -- \"$s:$i:$?\"",
        ),
        (
            "jit_nested_100x100",
            "s=0; for (( i=1; i<=100; i++ )); do for (( j=1; j<=100; j++ )); do (( s += i * j )); done; done; print -r -- \"$s:$?\"",
        ),
        (
            "jit_bitwise_signed_shifts_10k",
            "i=0; acc=123456789; neg=-1048576; while (( i < 10000 )); do (( acc = ((acc ^ (i << 3)) & 65535) | (i >> 2) )); (( neg = (-1048576 - i) >> 3 )); (( i += 1 )); done; print -r -- \"$acc:$neg:$i:$?\"",
        ),
        (
            "jit_div_mod_signed_10k",
            "i=1; sum=0; while (( i <= 10000 )); do (( d = (i % 7) + 1 )); (( q = (i - 5000) / d )); (( r = (i - 5000) % d )); (( sum += q + r )); (( i += 1 )); done; print -r -- \"$sum:$i:$?\"",
        ),
        (
            "jit_trim_5k_prefix_suffix",
            "s=foo_middle_payload_longer_than_22_bytes_baz; x=hello_world_baz; i=0; while (( i < 5000 )); do a=${s#foo_}; b=${x%_baz}; c=${a%_baz}; (( i += 1 )); done; print -r -- \"$a|$b|$c|$i:$?\"",
        ),
    ];

    for (name, script) in zsh_parity_cases {
        assert_single_parity(name, script);
    }

    let deopt_cases = [
        (
            "deopt_div_zero_uncaught",
            "i=0; while (( i < 200 )); do (( i += 1 )); (( d = 100 - i )); (( x = 100 / d )); done",
        ),
        (
            "deopt_div_zero_always_caught",
            "i=0; sum=0; { while (( i < 200 )); do (( i += 1 )); (( d = 100 - i )); (( sum += 100 / d )); done; } always { print -r -- \"caught:$i:$d:$sum:$TRY_BLOCK_ERROR\"; TRY_BLOCK_ERROR=0; }",
        ),
        (
            "deopt_i64_min_div_neg1_uncaught",
            "typeset -i m q i; (( m = -9223372036854775807 - 1 )); i=0; while (( i < 200 )); do (( i += 1 )); (( d = (i == 100 ? -1 : 1) )); (( q = m / d )); done; print -r -- \"done:$i:$q\"",
        ),
        (
            "deopt_i64_min_div_neg1_caught",
            "typeset -i m q i; (( m = -9223372036854775807 - 1 )); i=0; { while (( i < 200 )); do (( i += 1 )); (( d = (i == 100 ? -1 : 1) )); (( q = m / d )); done; } always { print -r -- \"caught:$i:$TRY_BLOCK_ERROR\"; TRY_BLOCK_ERROR=0; }",
        ),
        (
            "deopt_i64_min_mod_neg1_caught",
            "typeset -i m q i; (( m = -9223372036854775807 - 1 )); i=0; { while (( i < 200 )); do (( i += 1 )); (( d = (i == 100 ? -1 : 1) )); (( q = m % d )); done; } always { print -r -- \"caught:$i:$TRY_BLOCK_ERROR\"; TRY_BLOCK_ERROR=0; }",
        ),
    ];

    for (name, script) in deopt_cases {
        let (j_out, j_err, j_code) = run_cmd(OSH_BIN, &["-fc", script]);
        let (n_out, n_err, n_code) = run_cmd(OSH_BIN, &["--no-jit", "-fc", script]);
        assert_eq!(
            (j_out.as_slice(), j_err.as_slice(), j_code),
            (n_out.as_slice(), n_err.as_slice(), n_code),
            "[{name}] JIT vs --no-jit deopt mismatch:\n  jit: rc={j_code} out={:?} err={:?}\n  nj : rc={n_code} out={:?} err={:?}",
            String::from_utf8_lossy(&j_out),
            String::from_utf8_lossy(&j_err),
            String::from_utf8_lossy(&n_out),
            String::from_utf8_lossy(&n_err),
        );
    }

    let sig_script = "trap 'caught=1; stop=1; tag=sig_ok' USR1; print ready; stop=0; i=0; while (( stop == 0 )); do (( i += 1 )); done; print -r -- \"done:$caught:$tag\"";
    for extra in [&[][..], &["--no-jit"][..]] {
        let mut child = Command::new(OSH_BIN)
            .args(extra)
            .args(["-fc", sig_script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn osh signal child");
        let pid = child.id();
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read ready");
        assert_eq!(line, "ready\n");

        std::thread::sleep(Duration::from_millis(15));
        let st = Command::new("/bin/kill")
            .args(["-USR1", &pid.to_string()])
            .status()
            .expect("send SIGUSR1");
        assert!(st.success());

        let mut done_line = String::new();
        reader.read_line(&mut done_line).expect("read done");
        let exit = child.wait().expect("wait child");
        assert!(exit.success(), "extra={extra:?} exit={exit}");
        assert_eq!(done_line, "done:1:sig_ok\n", "extra={extra:?}");
    }
}

// ============================================================================
// Zsh 5.9.2 runtime conformance regression tests (previously tracked gaps)
// ============================================================================

#[test]
fn diff_runtime_10_proc_sub_argv_and_fd_leak() {
    assert_single_parity("gap_proc_sub_argv", "cat <(print one) <(print two)");
    let script = concat!(
        "list_fds() { local -a fds=(/proc/self/fd/*(:t)); print -r -- \"${(j:,:)${(@on)fds}}\"; }\n",
        "b=$(list_fds); cat < <(print hi) >/dev/null; a=$(list_fds)\n",
        "[[ $a == $b ]] && print ok || print -r -- \"leaked:$b -> $a\"\n",
    );
    let (out, err, code) = run_cmd(OSH_BIN, &["-fc", script]);
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&err));
    assert_eq!(String::from_utf8_lossy(&out), "ok\n");
}

#[test]
fn diff_runtime_11_continue_n_nested() {
    assert_single_parity(
        "gap_continue_2",
        r#"out=''; for i in 1 2 3; do for j in a b; do [[ $j == b ]] && continue 2; out+="$i$j,"; done; out+="END,"; done; print -r -- "$out""#,
    );
}

#[test]
fn diff_runtime_12_param_flags_and_modifiers() {
    assert_batched_parity(
        "gap_param_flags",
        &[
            (
                "flag_F_newline_join",
                r#"local -a a=(x y z); print -r -- "${(F)a}" | wc -l | tr -d ' '"#,
            ),
            (
                "flag_On_reverse_numeric",
                r#"local -a a=(f10 f2 f1 f20); print -r -- "${(j:,:)${(@On)a}}""#,
            ),
            (
                "flag_oi_ci_stable",
                r#"local -a a=(b A c B a); print -r -- "${(j:,:)${(@oi)a}}""#,
            ),
            (
                "flag_qplus_quoting",
                r#"local s='a b'; print -r -- "${(q+)s}""#,
            ),
            (
                "flag_hash_codepoint",
                r#"local n=65; print -r -- "${(#)n}""#,
            ),
            (
                "flag_M_trim_matched",
                r#"local s=foobar; print -r -- "${(M)s#foo}|${(M)s%bar}""#,
            ),
            (
                "flag_pad_l_r",
                r#"local s=42; print -r -- "${(l:5::0:)s}|${(r:5::.:)s}""#,
            ),
            ("mod_q_backslash", r#"local s='a b'; print -r -- "${s:q}""#),
        ],
    );
}

#[test]
fn diff_runtime_13_arrays_and_argv() {
    assert_batched_parity(
        "gap_arrays_argv",
        &[
            (
                "typeset_U_append",
                r#"typeset -Ua u=(x y); u+=(y z x); print -r -- "${(j:,:)u}""#,
            ),
            (
                "arr_splice_assign",
                r#"local -a a=(1 2 3 4); a[2,3]=(X Y Z); print -r -- "${#a}:${(j:,:)a}""#,
            ),
            (
                "argv_elem_assign",
                r#"f() { argv[2]=MID; print -r -- "$#:$*"; }; f a b c"#,
            ),
            (
                "assoc_local_type",
                r#"local -A m=(k v); print -r -- "${(t)m}""#,
            ),
            (
                "assoc_sq_key_literal",
                r#"typeset -A m; m['foo']=1; print -r -- "${(k)m}""#,
            ),
        ],
    );
}

#[test]
fn diff_runtime_14_cond_glob_arith() {
    assert_batched_parity(
        "gap_cond_glob_arith",
        &[
            ("cond_arith_eq", r#"[[ 2+3 -eq 5 ]] && print 1 || print 0"#),
            (
                "cond_var_rhs_literal",
                r#"local p='a*'; [[ ax == $p ]] && print 1 || print 0"#,
            ),
            (
                "cond_var_rhs_tilde_glob",
                r#"local p='a*'; [[ ax == $~p ]] && print 1 || print 0"#,
            ),
            (
                "typeset_i16_radix",
                r#"typeset -i16 h=255; print -r -- "$h""#,
            ),
            (
                "ansi_c_ctrl_C_dash",
                r#"print -rn -- $'\C-A' | od -An -tx1 | tr -s ' '"#,
            ),
            (
                "i64_min_div_wrap",
                r#"typeset -i m; (( m = -9223372036854775807 - 1 )); (( q = m / -1 )); print -r -- "$q""#,
            ),
        ],
    );
    let script = concat!(
        "d=$(mktemp -d); touch -t 202001010000 $d/old; touch -t 202101010000 $d/mid; touch -t 202201010000 $d/new\n",
        "a=($d/*(om[1,2]:t)); print -r -- \"${(j:,:)a}\"; rm -rf $d\n",
    );
    assert_single_parity("gap_glob_qual_om", script);
}

#[test]
fn diff_runtime_15_builtins_and_noclobber() {
    assert_batched_parity(
        "gap_builtins",
        &[
            (
                "print_v_var",
                r#"local out; print -v out -r -- 'hi'; print -r -- "$out""#,
            ),
            (
                "zstyle_s_clears_miss",
                r#"local out=init; zstyle -s ':p4:none' k out; print -r -- "$?|$out""#,
            ),
            (
                "zstyle_L_format",
                r#"zstyle ':p4:l:*' b 2; zstyle ':p4:l:*' a 1; zstyle -L ':p4:l:*'"#,
            ),
            (
                "zformat_conditional",
                r#"zmodload zsh/zutil; local out; zformat -f out '%(a.yes.no)|%(b.yes.no)' a:1 b:; print -r -- "$out""#,
            ),
            ("typeset_p_int_flag", r#"typeset -i n=42; typeset -p n"#),
            (
                "typeset_f_body",
                r#"p4_f() { print hi; }; [[ $(typeset -f p4_f) == *'print hi'* ]] && print ok; unfunction p4_f"#,
            ),
        ],
    );
    assert_single_parity(
        "gap_noclobber_nonfatal",
        "setopt noclobber; f=$(mktemp); { print a >$f; } 2>/dev/null; r1=$?; print b >|$f; print -r -- \"$r1|$(cat $f)\"; rm -f $f",
    );
}

#[test]
fn gap_trapexit_and_whole_replace() {
    assert_single_parity(
        "gap_trapexit_fn",
        "TRAPEXIT() { print from_trapexit; }; print main",
    );
    assert_single_parity(
        "gap_colon_slash_whole_replace",
        r#"a=(. /home/xus/.oh-my-zsh /usr/share); b=(${a:/.}); c=("${(@)a:/.}"); d=(${a:/./Z}); print -r -- "${#b}:${(j:|:)b}|${#c}:${(j:|:)c}|${#d}:${(j:|:)d}""#,
    );
}

#[test]
fn gap_zsh_langinfo_module() {
    assert_single_parity(
        "zsh_langinfo_codeset_and_keys",
        concat!(
            "print -r -- \"before:${+langinfo}\"\n",
            "zmodload zsh/langinfo\n",
            "print -r -- \"after:${+langinfo}:${+langinfo[CODESET]}:${+langinfo[NO_SUCH]}\"\n",
            "LC_ALL=en_US.UTF-8; print -r -- \"utf8:$langinfo[CODESET]:$langinfo[DAY_1]:$langinfo[ABMON_1]\"\n",
            "LC_ALL=C; print -r -- \"c:$langinfo[CODESET]:$langinfo[AM_STR]:$langinfo[PM_STR]\"\n",
        ),
    );
}

#[test]
fn grammar_lexmode_reswords_and_modifiers_parity() {
    let cases: &[(&str, &str)] = &[
        (
            "lexmode_for_var_no_normal_alias",
            "alias v='other'; eval 'for v in 1 2; do print -n $v; done; print'",
        ),
        (
            "lexmode_for_var_global_alias",
            "alias -g V='x'; eval 'for V in 1 2; do print -n $x; done; print'",
        ),
        (
            "lexmode_for_paren_multiline_alias_and_brace",
            "alias x='a b'; eval $'for i (\\nx\\n{1..3}\\n); do print -n \"$i,\"; done; print'",
        ),
        (
            "lexmode_case_in_no_normal_alias",
            "alias in='BAD'; eval $'case a\\nin a) print ok;; esac'",
        ),
        (
            "lexmode_case_pat_global_alias",
            "alias -g G='a|b'; eval $'case b in\\nG) print ok;;\\nesac'",
        ),
        (
            "lexmode_prefix_assign_expands_cmd_alias",
            "alias hi='print ok'; eval 'IFS= hi'",
        ),
        (
            "lexmode_short_loop_expands_body_alias",
            "alias hi='print -n x'; eval 'i=0; while (( ++i <= 3 )) hi; print'",
        ),
        (
            "lexmode_anon_func_arg_no_normal_alias",
            "alias arg1='BAD'; eval '() { print -r -- $1; } arg1'",
        ),
        (
            "lexmode_function_kw_normal_vs_global_alias",
            "alias fn='BAD'; alias -g gfn='REN'; eval 'function fn { print a; }; function gfn { print b; }; \\fn; REN'",
        ),
        (
            "stray_closing_reswords_parse_error",
            "for kw in fi done do then else esac '}' end; do eval \"$kw\" 2>/dev/null; print -n \"$kw:$? \"; done; print",
        ),
        (
            "unbraced_and_braced_prefix_modifiers",
            r#"x="/a/b/c.txt"; y="foo bar"; z="foo:bar"; print -r -- "${x:fh}" "$x:fh" "${x:F:1:h}" "$x:F:1:h" "${y:wu}" "$y:wu" "${z:W:,:u}" "$z:W:,:u" "$x:f" "$x:F" "$x:w" "$x:W" "$x:p""#,
        ),
        (
            "braced_incomplete_prefix_modifiers_reject",
            r#"x="/a/b/c"; for m in f F w W p f:h w:u; do eval "print -r -- \${x:$m}" 2>/dev/null; print -n "$m:$? "; done; print"#,
        ),
        (
            "print_dash_termination_and_typeset_plus_f_mixed",
            r#"fn() { :; }; print --- a; print ---- b; print -r-n c; print; print '---rL---' 2>/dev/null; print "p:$?"; typeset +f fn missing_fn; print "t:$?""#,
        ),
        (
            "w10a_local_private_and_validation",
            concat!(
                "zmodload zsh/param/private\n",
                "typeset -A h=(top level)\n",
                "() { local -PA h=(in fn); () { print X ${(kv)h}; h[in]=deep; }; print Y ${(kv)h}; }\n",
                "print ${(okv)h}\n",
                "() { local -P path; } 2>/dev/null; print path:$?\n",
                "() { local x=1; local -P x=2; } 2>/dev/null; print redecl:$?\n",
                "() { local -P -g y=1; } 2>/dev/null; print localg:$?\n",
                "typeset -P z=1 2>/dev/null; print tsetp:$?",
            ),
        ),
        (
            "w10a_assoc_subscript_double_quotes_and_typeset_g",
            concat!(
                "typeset -A A\n",
                "typeset -g \"A[one\\\"two\\\"three\\\"quotes]\"=QQQ\n",
                "typeset -g 'A[one\\\"two\\\"three\\\"quotes]'=qqq\n",
                "print -R \"$A[one\\\"two\\\"three\\\"quotes]\"\n",
                "print -R $A[one\\\"two\\\"three\\\"quotes]\n",
                "A[one\"two\"three\"four\"quotes]=QqQq\n",
                "print -R $A[one\"two\"three\"four\"quotes]\n",
                "print -R $A[$A[(i)one\\\"two\\\"three\\\"quotes]]\n",
                "print -R \"$A[$A[(i)one\\\"two\\\"three\\\"quotes]]\"\n",
                "typeset -g \"G[2]=two\"; print -R \"G2=$G[2]\"",
            ),
        ),
        (
            "w10a_unbraced_colon_s_and_zmodload_s",
            concat!(
                "x=abc; (print \"$x:s\") 2>/dev/null; print dq:$?\n",
                "(print $x:s) 2>/dev/null; print unq:$?\n",
                "(print \"$x:gs\") 2>/dev/null; print gs:$?\n",
                "print \"$x:s/a/z/\" $x:foo\n",
                "zmodload -s zsh/no_such_mod_w10a; print zm:$?",
            ),
        ),
        (
            "w10a_autoload_sticky_emulation_parse_error_format",
            concat!(
                "d=$(mktemp -d)\n",
                "(\n",
                "  cd $d; setopt ignorebraces; fpath=(.)\n",
                "  print \"{ echo OK }\\n[[ -o ignorebraces ]] || print 'ignorebraces is off'\" >emufunctest\n",
                "  (autoload -z emufunctest; emufunctest) 2>&1\n",
                "  emulate zsh -c 'autoload -Uz emufunctest'\n",
                "  emufunctest\n",
                "  [[ -o ignorebraces ]] && print 'ignorebraces is still on here'\n",
                ")\n",
                "rm -rf $d",
            ),
        ),
    ];
    for &(name, script) in cases {
        assert_single_parity(name, script);
    }
}

#[test]
fn diff_runtime_w10a_cli_zwc_bg_and_readonly_diags() {
    let run = |args: &[&str]| Command::new(OSH_BIN).args(args).output().expect("run osh");

    let cli = run(&[
        "+Z",
        "-e",
        "-f",
        "-c",
        "[[ ! -o zle && -o errexit ]] && echo ok",
    ]);
    assert!(cli.status.success() && cli.stdout == b"ok\n", "cli={cli:?}");
    if std::fs::File::open("/dev/tty").is_err() {
        let mon = run(&["-fc", "setopt MONITOR"]);
        assert!(!mon.status.success() && String::from_utf8_lossy(&mon.stderr).contains("monitor"));
    }

    let ro = run(&["-fc", "readonly MY_RO_W10A=1; MY_RO_W10A=2"]);
    let ro_err = String::from_utf8_lossy(&ro.stderr);
    assert!(!ro.status.success() && ro_err.contains("MY_RO_W10A") && !ro_err.contains("symbol#"));

    let zwc = run(&[
        "-fc",
        "d=$(mktemp -d); print 'print victim ran' >$d/victim; zcompile $d/victim; \
         printf '\\x00\\x00\\x00\\x40' | dd of=$d/victim.zwc bs=1 seek=56 count=4 conv=notrunc 2>/dev/null; \
         source $d/victim; rm -rf $d",
    ]);
    let zwc_err = String::from_utf8_lossy(&zwc.stderr);
    assert!(
        zwc.status.success() && zwc.stdout == b"victim ran\n",
        "zwc={zwc:?}"
    );
    assert!(
        zwc_err.contains("victim.zwc: invalid description: victim"),
        "{zwc_err:?}"
    );

    let bg = run(&[
        "-fic",
        "setopt MONITOR; ( while :; do print line; done ) | () : & sleep 0.3; jobs -l",
    ]);
    let bg_out = String::from_utf8_lossy(&bg.stdout);
    let first = bg_out.lines().next().unwrap_or("");
    let f: Vec<&str> = first.split_whitespace().collect();
    assert!(
        bg.status.success()
            && f.len() == 3
            && f[0].starts_with('[')
            && f[1].bytes().all(|b| b.is_ascii_digit())
            && f[2].bytes().all(|b| b.is_ascii_digit()),
        "{bg_out:?}"
    );
}
