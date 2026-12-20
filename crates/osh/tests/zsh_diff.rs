#![forbid(unsafe_code)]

//! Differential conformance test suite comparing `osh` byte-for-byte against
//! `/usr/bin/zsh 5.9.2` on stdout and exit status across 155+ test cases.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

#[allow(dead_code, reason = "shared test harness helpers")]
mod common;
use common::{OSH_BIN, ZSH_BIN};

fn run_shell_args(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bin}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn run_shell_c(bin: &str, script: &str) -> (Vec<u8>, Vec<u8>, i32) {
    run_shell_args(bin, &["-fc", script])
}

fn run_shell_stdin(bin: &str, script: &str) -> (Vec<u8>, Vec<u8>, i32) {
    let mut child = Command::new(bin)
        .arg("-f")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn {bin}: {e}"));
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(script.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait child");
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

fn assert_zsh_stdin_parity(category: &str, cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for &(name, script) in cases {
        let (z_out, z_err, z_code) = run_shell_stdin(ZSH_BIN, script);
        let (o_out, o_err, o_code) = run_shell_stdin(OSH_BIN, script);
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
        "{} stdin differential failure(s) in {category}:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn diff_quoting_and_literals() {
    assert_zsh_parity(
        "quoting",
        &[
            ("colon_noop", ":"),
            ("single_quote", r#"print -r 'a $b * ? \n'"#),
            ("double_quote", r#"x=42; print -r "val=$x \"hi\" \\""#),
            ("backslash_escape", r#"print -r a\ b\ c"#),
            ("ansi_c_newline_tab", r#"print -r $'a\tb\nc'"#),
            ("ansi_c_hex_octal", r#"print -r $'\x41\102\103'"#),
            ("ansi_c_quotes", r#"print -r $'it\'s \"ok\"\\'"#),
            ("empty_quotes", r#"print -l '' "" a''b"#),
            (
                "comment_skip",
                "print one # comment\n# full line\nprint two",
            ),
            ("line_continuation", "print hel\\\nlo"),
            ("no_word_split_default", "x='a   b   c'; print -l $x"),
            (
                "adjacent_concat",
                "a=foo; b=bar; print \"${a}_\"'mid'\"_$b\"",
            ),
        ],
    );
    assert_zsh_stdin_parity(
        "quoting_stdin",
        &[
            ("rc_quotes", "setopt rcquotes\nprint -r 'it''s fine'\n"),
            ("alias_top_level", "alias say='print hi'\nsay there\n"),
            ("alias_global", "alias -g TWO='2 3'\nprint 1 TWO\n"),
            (
                "unalias_cmd",
                "alias foo='print x'\nunalias foo\nwhence -w foo\n",
            ),
            (
                "unalias_all",
                "alias a1='print 1' a2='print 2'\nunalias -a\nwhence -w a1\n",
            ),
        ],
    );
}

#[test]
fn diff_variables_and_arrays() {
    assert_zsh_parity(
        "vars_arrays",
        &[
            ("scalar_assign", "a=hello; b=world; print $a $b"),
            ("scalar_append", "s=foo; s+=bar; print $s"),
            (
                "array_one_based",
                "a=(x y z); print ${a[1]} ${a[2]} ${a[3]}",
            ),
            ("array_neg_index", "a=(x y z); print ${a[-1]} ${a[-2]}"),
            ("array_len", "a=(one two three); print ${#a}"),
            ("scalar_len", "s=abcdef; print ${#s}"),
            ("array_append", "a=(1 2); a+=(3 4); print ${#a} ${a[4]}"),
            ("array_slice", "a=(p q r s t); print ${a[2,4]}"),
            ("string_slice", "s=abcdef; print ${s[2,4]}"),
            (
                "assoc_keys_vals",
                "typeset -A m; m[k1]=v1; m[k2]=v2; print ${#m} ${(o)${(k)m}} ${(o)${(v)m}}",
            ),
            (
                "assoc_unset_key",
                "typeset -A m; m[a]=1; m[b]=2; unset 'm[a]'; print ${#m} ${(k)m} ${(v)m}",
            ),
            (
                "typeset_tied",
                "typeset -T MYPATH=a:b:c mypath :; print ${#mypath} ${mypath[2]}",
            ),
            (
                "typeset_tied_sync",
                "typeset -T MYP=x:y myp :; myp+=(z); print $MYP",
            ),
            ("typeset_unique", "a=(b a b c a); typeset -U a; print $a"),
            ("typeset_integer", "typeset -i n=10; (( n += 5 )); print $n"),
            ("integer_builtin", "integer n=7; (( n *= 6 )); print $n"),
            (
                "typeset_float",
                "typeset -F f=1.5; (( f += 0.25 )); printf '%.2f\n' $f",
            ),
            (
                "float_builtin",
                "float f=2.5; (( f *= 2 )); printf '%.1f\n' $f",
            ),
            (
                "typeset_lower_upper",
                "typeset -l lo=HeLLo; typeset -u up=HeLLo; print $lo $up",
            ),
            ("unset_var", "x=1; unset x; print ${x:-gone}"),
            (
                "unset_pattern",
                "foo_1=a; foo_2=b; bar_1=c; unset -m 'foo_*'; print ${foo_1:-x} ${foo_2:-x} $bar_1",
            ),
            (
                "export_to_child",
                "export OSH_TEST_ENV=hello; printenv OSH_TEST_ENV",
            ),
        ],
    );
}

#[test]
fn diff_param_expansion_and_modifiers() {
    assert_zsh_parity(
        "param_expand",
        &[
            ("trim_prefix_short", "s=foo_bar_foo; print ${s#foo_}"),
            ("trim_prefix_long", "s=/a/b/c.txt; print ${s##*/}"),
            ("trim_suffix_short", "s=hello_baz; print ${s%_baz}"),
            ("trim_suffix_long", "s=a.b.c; print ${s%%.*}"),
            ("replace_first", "s=ababa; print ${s/a/X}"),
            ("replace_all", "s=ababa; print ${s//a/X}"),
            ("replace_prefix", "s=foobar; print ${s/#foo/baz}"),
            ("replace_suffix", "s=foobar; print ${s/%bar/baz}"),
            ("default_dash", "unset u; print ${u:-fallback} ${u:-ok}"),
            ("assign_default", "unset u; print ${u:=init} $u"),
            ("alt_plus", "s=yes; unset u; print ${s:+hit} ${u:+miss}"),
            ("exists_plus", "s=1; unset u; print ${+s} ${+u}"),
            (
                "flag_lines_f",
                "s=$'a\\nb\\nc'; a=(${(f)s}); print ${#a} ${a[2]}",
            ),
            ("flag_join_j", "a=(x y z); print ${(j:,:)a}"),
            (
                "flag_split_s",
                "s='a:b:c'; a=(${(s.:.)s}); print ${#a} ${a[3]}",
            ),
            ("flag_unique_u", "a=(c a b a c); print ${(u)a}"),
            ("flag_sort_o", "a=(c a b); print ${(o)a}"),
            ("flag_rsort_O", "a=(c a b); print ${(O)a}"),
            ("flag_upper_U", "s=hello; print ${(U)s}"),
            ("flag_lower_L", "s=HELLO; print ${(L)s}"),
            (
                "flag_keys_vals",
                "typeset -A m; m[a]=1; m[b]=2; print ${(o)${(k)m}} ${(o)${(v)m}}",
            ),
            (
                "flag_type_t",
                "s=hi; typeset -i n=3; a=(1 2); print ${(t)s} ${(t)n} ${(t)a}",
            ),
            ("mod_head_tail", "p=/usr/local/bin/osh; print ${p:h} ${p:t}"),
            ("mod_root_ext", "p=archive.tar.gz; print ${p:r} ${p:e}"),
            ("mod_lower_upper", "s=MiXeD; print ${s:l} ${s:u}"),
        ],
    );
}

#[test]
fn diff_arithmetic() {
    assert_zsh_parity(
        "arithmetic",
        &[
            ("basic_prec", "print $(( 2 + 3 * 4 )) $(( (2 + 3) * 4 ))"),
            ("div_mod", "print $(( 17 / 5 )) $(( 17 % 5 ))"),
            ("power", "print $(( 2 ** 10 ))"),
            (
                "compound_assign",
                "x=10; (( x += 5, x *= 2, x -= 4 )); print $x",
            ),
            ("inc_dec", "i=3; a=$(( i++ )); b=$(( ++i )); print $a $b $i"),
            (
                "ternary",
                "x=5; print $(( x > 3 ? 100 : 200 )) $(( x < 3 ? 100 : 200 ))",
            ),
            (
                "bitwise",
                "print $(( (6 & 3) + (6 | 1) + (6 ^ 3) + (1 << 4) + (32 >> 2) ))",
            ),
            ("hex_radix", "print $(( 0xff )) $(( 16#2a )) $(( 2#1011 ))"),
            (
                "logical_short_circuit",
                "x=0; (( 0 && (x = 1) )); print $x; (( 1 || (x = 2) )); print $x",
            ),
            ("float_arith", "printf '%.2f\n' $(( 1.5 + 2.25 * 2 ))"),
            ("arith_status_true", "(( 5 )); print $?"),
            ("arith_status_false", "(( 0 )); print $?"),
            ("let_builtin", "let 'a = 3 + 4' 'b = a * 2'; print $a $b"),
            ("let_zero_status", "let '0'; print $?"),
        ],
    );
}

#[test]
fn diff_conditionals_and_test() {
    assert_zsh_parity(
        "conditionals",
        &[
            ("cond_str_eq", "[[ foo == foo ]] && print y || print n"),
            ("cond_str_neq", "[[ foo != bar ]] && print y || print n"),
            ("cond_glob", "[[ hello.rs == *.rs ]] && print y || print n"),
            (
                "cond_regex",
                "[[ abc123 =~ ^([a-z]+)([0-9]+)$ ]] && print yes || print no",
            ),
            (
                "cond_num_cmp",
                "[[ 10 -gt 2 && 3 -le 3 && 4 -ne 5 ]] && print ok",
            ),
            ("cond_empty_nonempty", "[[ -z '' && -n x ]] && print ok"),
            (
                "cond_logical_not_or",
                "[[ ! (1 -eq 2) || 0 -eq 1 ]] && print ok",
            ),
            (
                "cond_file_dir",
                "[[ -d /tmp && -e /usr/bin/zsh && ! -e /nonexistent_osh_path ]] && print ok",
            ),
            (
                "cond_option",
                "[[ ! -o shwordsplit ]] && print zsh; setopt shwordsplit; [[ -o shwordsplit ]] && print sh",
            ),
            ("test_str_and_int", "test a = a -a 4 -lt 9 && print ok"),
            (
                "test_or_not_parens",
                r#"test ! '' -a \( 2 -eq 3 -o 5 -ge 5 \) && print ok"#,
            ),
            ("test_file_dir", "test -d /tmp && print dir"),
            ("quoted_bracket_file", "'[' -d /tmp ']' && print dir"),
            ("test_empty_false", "test; print $?"),
            (
                "test_single_word",
                "test nonempty; print $?; test ''; print $?",
            ),
        ],
    );
}

#[test]
fn diff_pipelines_redirs_subshells() {
    assert_zsh_parity(
        "pipelines_redirs",
        &[
            ("simple_pipe", "print -l c a b | sort | tr '\n' ','"),
            ("pipe_negated", "! false; print $?; ! true; print $?"),
            (
                "pipestatus_vals",
                "false | true; print ${pipestatus[1]} ${pipestatus[2]}",
            ),
            ("pipefail_opt", "setopt pipefail; false | true; print $?"),
            (
                "and_or_short",
                "false && print no; true || print no; false || print yes",
            ),
            (
                "subshell_isolation",
                "x=outer; ( x=inner; print $x ); print $x",
            ),
            ("subshell_exit", "( exit 7 ); print $?"),
            ("cmd_subst", "print $(print -n hello)_$(print -n world)"),
            ("backtick_subst", "print `print -n ok`"),
            ("heredoc_expanded", "v=42; cat <<EOF\nval=$v\nEOF"),
            ("heredoc_quoted", "v=42; cat <<'EOF'\nval=$v\nEOF"),
            ("heredoc_strip_tabs", "cat <<-EOF\n\tindented\n\tEOF"),
            ("herestring", "cat <<< 'hello herestring'"),
            ("redir_stderr_to_stdout", "print -u2 err_msg 2>&1"),
            (
                "file_redir_and_append",
                "f=$(mktemp); print one >$f; print two >>$f; cat <$f; rm -f $f",
            ),
            (
                "multios_fanout",
                "f1=$(mktemp); f2=$(mktemp); print fan >$f1 >$f2; cat $f1 $f2; rm -f $f1 $f2",
            ),
        ],
    );
}

#[test]
fn diff_control_flow_and_loops() {
    assert_zsh_parity(
        "control_flow",
        &[
            (
                "if_elif_else",
                "x=2; if (( x == 1 )); then print a; elif (( x == 2 )); then print b; else print c; fi",
            ),
            (
                "while_loop",
                "i=0; s=''; while (( i < 4 )); do s+=$i; (( i++ )); done; print $s",
            ),
            (
                "until_loop",
                "i=0; until (( i == 3 )); do (( i++ )); done; print $i",
            ),
            (
                "for_in",
                "out=''; for x in a b c; do out+=$x; done; print $out",
            ),
            (
                "for_arith",
                "s=0; for (( i=1; i<=5; i++ )); do (( s += i )); done; print $s",
            ),
            (
                "repeat_loop",
                "n=0; repeat 4; do (( n += 2 )); done; print $n",
            ),
            (
                "break_loop",
                "i=0; while (( i < 10 )); do (( i++ )); (( i == 4 )) && break; done; print $i",
            ),
            (
                "break_nested",
                "out=''; for a in 1 2 3; do for b in x y; do out+=\"$a$b\"; [[ $a == 2 ]] && break 2; done; done; print $out",
            ),
            (
                "continue_loop",
                "out=''; for i in 1 2 3 4; do [[ $i == 2 ]] && continue; out+=$i; done; print $out",
            ),
            (
                "case_basic",
                "for x in foo bar baz; do case $x in foo) print 1;; bar|qux) print 2;; *) print 3;; esac; done",
            ),
            (
                "case_fallthrough",
                "case a in a) print 1;& b) print 2;; c) print 3;; esac",
            ),
            (
                "case_continue_test",
                "case ab in a*) print 1;| *b) print 2;; *) print 3;; esac",
            ),
            ("always_normal", "{ print body; } always { print clean; }"),
            (
                "always_preserves_status",
                "{ false; } always { true; }; print $?",
            ),
            ("exit_code", "print before; exit 19; print after"),
        ],
    );
}

#[test]
fn diff_functions_scoping_emulate() {
    assert_zsh_parity(
        "functions_scoping",
        &[
            ("func_basic", "greet() { print hi $1 $2 $#; }; greet a b"),
            (
                "func_kw_syntax",
                "function add { print $(( $1 + $2 )); }; add 13 29",
            ),
            ("func_return", "f() { return 7; print nope; }; f; print $?"),
            (
                "func_recursion",
                "fact() { if (( $1 <= 1 )); then print 1; else local sub=$(fact $(( $1 - 1 ))); print $(( $1 * sub )); fi; }; fact 6",
            ),
            (
                "local_shadowing",
                "x=global; f() { local x=local; print $x; }; f; print $x",
            ),
            (
                "typeset_global_in_func",
                "f() { typeset -g gx=from_fn; }; f; print $gx",
            ),
            (
                "dynamic_scoping",
                "inner() { print $x; }; outer() { local x=from_outer; inner; }; x=top; outer; print $x",
            ),
            (
                "local_options",
                "f() { setopt localoptions shwordsplit; [[ -o shwordsplit ]] && print in; }; f; [[ -o shwordsplit ]] && print leaked || print clean",
            ),
            (
                "emulate_local_sh",
                "f() { emulate -L sh; local s='a b c'; print -l $s; }; f; s='a b'; print -l $s",
            ),
            (
                "emulate_dash_c",
                "emulate sh -c 's=\"x y\"; print -l $s'; [[ -o shwordsplit ]] && print bad || print good",
            ),
            ("anon_func", "() { print $1:$2:$#; } alpha beta"),
            (
                "shift_in_func",
                "f() { shift 2; print \"$#:$*\"; }; f a b c d",
            ),
            ("shift_array", "a=(p q r s); shift 2 a; print ${#a} ${a[1]}"),
            ("func_unset", "f() { print 1; }; unset -f f; whence -w f"),
        ],
    );
}

#[test]
fn diff_builtins_eval_traps_system() {
    assert_zsh_parity(
        "builtins",
        &[
            ("eval_dynamic", "cmd='x=99'; eval $cmd; print $x"),
            ("eval_empty", "eval ''; print $?"),
            (
                "source_with_args",
                "f=$(mktemp); print -r 'print $1:$2' >$f; set -- orig; source $f x y; print $1; rm -f $f",
            ),
            (
                "dot_script",
                "f=$(mktemp); print -r 'dot_v=42' >$f; . $f; print $dot_v; rm -f $f",
            ),
            ("trap_exit", "trap 'print cleanup' EXIT; print main"),
            ("trap_exit_with_explicit", "trap 'print bye' EXIT; exit 5"),
            (
                "echo_escapes_and_flags",
                r#"echo -n 'a\tb'; echo -E ' c\nd'"#,
            ),
            ("print_sort", "print -o c a b; print -O c a b"),
            ("print_nul_count", "print -N a b | wc -c | tr -d ' '"),
            ("print_printf_flag", "print -f '%s=%02d\n' k 5"),
            (
                "printf_formats",
                "printf '%04d %x %X %o %.2f %q\n' 7 255 255 8 3.14159 'a b'",
            ),
            (
                "printf_align_char_pct",
                "printf '|%-5s|%5s|%c|%%|\n' hi ok Z",
            ),
            ("printf_v_and_cycle", "printf -v v '[%s]' a b c; print $v"),
            (
                "read_ifs_vars",
                "print 'one   two three' | { read a b; print \"$a|$b\"; }",
            ),
            (
                "read_array",
                "print 'a:b:c' | { IFS=: read -A arr; print \"${#arr}:${arr[1]}:${arr[2]}:${arr[3]}\"; }",
            ),
            (
                "read_reply_raw",
                r#"print -r 'a\nb' | { read -r; print -r "$REPLY"; }"#,
            ),
            (
                "read_delim",
                "printf 'foo:bar' | { read -d : x; print $x; }",
            ),
            (
                "read_k_chars",
                "printf 'abcdef' | { read -u 0 -k 3 x; print $x; }",
            ),
            ("whence_kinds", "whence -w print if"),
            ("command_v_builtin", "command -v print"),
            (
                "command_bypass_func_external",
                "echo() { print shadowed; }; command echo real",
            ),
            ("command_skips_zsh_builtin", "command print real"),
            (
                "builtin_force",
                "echo() { print shadowed; }; builtin echo -n real",
            ),
            ("set_positional", "set -- x y z; print $# $2"),
            (
                "zmodload_lifecycle",
                "zmodload zsh/parameter; zmodload -e zsh/parameter && print loaded; zmodload -u zsh/parameter; zmodload -e zsh/parameter || print unloaded",
            ),
            ("cd_pwd_oldpwd", "cd /tmp; pwd -P; cd /; pwd -P"),
            ("cd_chpwd_hook", "chpwd() { print moved:$PWD; }; cd /tmp"),
            (
                "pushd_popd",
                "cd /; pushd /tmp >/dev/null; pwd -P; popd >/dev/null; pwd -P",
            ),
            ("umask_roundtrip", "umask 077; umask; umask -S"),
            ("kill_list_sig", "kill -l 15; kill -l TERM"),
            (
                "true_false_colon",
                "true; print $?; false; print $?; :; print $?",
            ),
        ],
    );
}

#[test]
fn diff_phase2_runtime_parity_regressions() {
    assert_zsh_parity(
        "p2_regressions",
        &[
            (
                "while_loop_exit_status_zero",
                "i=0; while (( i < 3 )); do (( i++ )); done; print $?",
            ),
            (
                "while_loop_exit_status_body_fail",
                "i=0; while (( i < 3 )); do (( i++ )); false; done; print $?",
            ),
            (
                "cfor_loop_exit_status_zero",
                "for (( i=0; i<3; i++ )); do true; done; print $?",
            ),
            (
                "cfor_loop_exit_status_fail",
                "for (( i=0; i<3; i++ )); do false; done; print $?",
            ),
            (
                "cfor_loop_zero_iters_status",
                "false; for (( i=0; i<0; i++ )); do false; done; print $?",
            ),
            (
                "bare_bracket_test_dir",
                "[ -d /tmp ] && print dir || print no",
            ),
            (
                "assoc_direct_key_lookup",
                "typeset -A m; m[k1]=v1; m[k2]=v2; print ${m[k1]} ${m[k2]} ${+m[k1]} ${+m[k3]}",
            ),
            (
                "assoc_compound_literal_assign",
                "typeset -A m; m=(a 1 b 2); print ${m[a]} ${m[b]} ${#m}; m+=(c 3); print ${m[a]} ${m[c]} ${#m}",
            ),
            (
                "dynamic_return_builtin",
                "f() { c=return; $c 7; print nope; }; f; print $?",
            ),
            (
                "dynamic_break_continue_builtin",
                "i=0; out=''; while (( i < 6 )); do (( i++ )); cb=break; cc=continue; (( i == 2 )) && $cc; (( i == 5 )) && $cb; out+=$i; done; print \"$out:$?\"",
            ),
            (
                "eval_return_from_func",
                "f() { eval 'return 9'; print nope; }; f; print $?",
            ),
            (
                "set_cap_a_replace_and_overwrite",
                "set -A arr a b c; print \"${#arr}:${(j:,:)arr}\"; set +A arr X Y; print \"${#arr}:${(j:,:)arr}\"; setopt ksharrays; set -A arr -- -p -q; print \"${#arr[@]}:${(j:,:)arr[@]}\"",
            ),
            (
                "add_zsh_hook_precmd",
                "autoload -Uz add-zsh-hook; my_hook() { print hi; }; add-zsh-hook precmd my_hook; print \"${(j:,:)precmd_functions}\"; add-zsh-hook -d precmd my_hook; print \"${+precmd_functions}\"",
            ),
            (
                "cd_quiet_and_empty_test_int",
                "chpwd() { print FIRED; }; cd -q /tmp; print \"$PWD\"; [ \"\" -eq 0 ] && print empty_eq_ok",
            ),
            (
                "optind_default_and_shift",
                "print \"$OPTIND:$(( OPTIND )):${+OPTIND}\"; f() { while getopts \"ab\" o; do :; done; shift $(( OPTIND - 1 )); print \"$*\"; }; f -a x y; f p q",
            ),
            (
                "shift_array_and_pop",
                "set -A myarr a b c d; shift 1 myarr; print \"${(j:,:)myarr}\"; shift -p 1 myarr; print \"${(j:,:)myarr}\"; shift -p myarr; print \"${(j:,:)myarr}\"",
            ),
        ],
    );

    let tmp_base = std::env::temp_dir().join(format!("osh_diff_arg0_{}", std::process::id()));
    let real_dir = tmp_base.join("real/sub");
    let link_dir = tmp_base.join("link");
    let _ = std::fs::remove_dir_all(&tmp_base);
    std::fs::create_dir_all(&real_dir).expect("create temp real dir");
    std::os::unix::fs::symlink(tmp_base.join("real"), &link_dir).expect("create temp symlink");
    let plug = link_dir.join("sub/plug.zsh");
    std::fs::write(&plug, "print -r \"${0:A:h}|${0:a:h}\"\n").expect("write temp plugin");
    let script = format!("source '{}'", plug.display());
    assert_zsh_parity("source_arg0_modifiers", &[("source_arg0_A_h", &script)]);
    let _ = std::fs::remove_dir_all(&tmp_base);
}

#[test]
fn diff_phase3_hl_zshrc_parity() {
    assert_zsh_parity(
        "p3_hl_zshrc_parity",
        &[
            (
                "dquoted_param_patterns",
                r#"x="ls: command"; y="*foo*bar*"; a=(foo bar baz); unset u; print -r -- "${x##*: }|${y##*}|${y##"*"}|${y##\*}|${y##'*'}|${y//"*"/X}|${y//\*/X}|${y//*/X}|${(j:,:)${(@)a:#b*}}|${u:-it's}|${u:-\*}""#,
            ),
            (
                "exact_subscript_e_and_lazy_tables",
                r#"zmodload zsh/parameter; typeset -A m num; k='(e)foo'; m[(e)a*b]=star; m[(e)$k]=ek; m[(hello)]=p; num[(e)n]=10; (( num[(e)n] += 5 )); alias al1='echo 1'; alias -g G1='| cat'; alias -s myx='echo'; aliases[al2]='echo 2'; fn1() { :; }; print -r -- "${m[(e)a*b]}|${m[$k]}|${m[(e)$k]}|${m[(hello)]}|${+m[(e)a*b]}|$(( $+m[(e)a*b] ))|${num[(e)n]}|${+commands[(e)ls]}|$(( $+commands[(e)ls] ))|${commands[(e)ls]:+y}|${+builtins[(e)cd]}|${builtins[(e)cd]}|${+functions[(e)fn1]}|${+aliases[(e)al1]}|${+aliases[(e)al2]}|${+aliases[(e)G1]}|${+galiases[(e)G1]}|${+saliases[(e)myx]}|$(( $reswords[(Ie)if] > 0 ))|$(( $reswords[(Ie)*] ))|${options[(e)aliases]}|${parameters[(e)m]}""#,
            ),
            (
                "dquoted_array_join_and_autoload_return",
                r#"a=(one two three); f() { local s="pre $a suf"; print -r -- "$s|$(print -l "$a" | wc -l | tr -d ' ')|$(print -l "${a[@]}" | wc -l | tr -d ' ')"; }; f"#,
            ),
        ],
    );
    let tmp = std::env::temp_dir().join(format!("osh_diff_pct_n_{}.zsh", std::process::id()));
    std::fs::write(&tmp, "print -r -- \"src:${(%):-%N}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)|$(print -P %N)\"\ninner() { print -r -- \"in:${(%):-%N}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"; return 0; }\ninner\nprint -r -- \"after:${(%):-%N}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"\n").expect("write tmp");
    let script = format!(
        "outer() {{ print -r -- \"o1:${{(%):-%N}}|$0\"; source '{}'; print -r -- \"o2:${{(%):-%N}}|$0\"; () {{ print -r -- \"an:${{(%):-%N}}|$0\"; }}; }}\nouter\nsetopt no_function_argzero\nouter2() {{ print -r -- \"nf:${{(%):-%N}}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"; source '{}'; print -r -- \"nf2:${{(%):-%N}}\"; }}\nouter2",
        tmp.display(),
        tmp.display()
    );
    assert_zsh_parity("p3_prompt_n_arg0", &[("fn_source_fn_prompt_n", &script)]);
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn jit_vs_no_jit_parity_and_deopt() {
    let cases = [
        (
            "arith_10k",
            "i=0; while (( i < 10000 )); do (( i += 1 )); done; print \"$i:$?\"",
        ),
        (
            "cfor_10k",
            "s=0; for (( i=1; i<=10000; i++ )); do (( s += i )); done; print \"$s:$i:$?\"",
        ),
        (
            "trim_5k",
            "s=foo_middle_payload_longer_than_22_bytes_baz; x=hello_world_baz; i=0; while (( i < 5000 )); do a=${s#foo_}; b=${x%_baz}; c=${a%_baz}; (( i += 1 )); done; print \"$a|$b|$c|$i:$?\"",
        ),
        (
            "div_by_zero_deopt",
            "i=0; sum=0; { while (( i < 100 )); do (( i += 1 )); (( d = 50 - i )); (( sum += 100 / d )); done; } always { print \"caught:$i:$d:$sum:$TRY_BLOCK_ERROR\"; TRY_BLOCK_ERROR=0; }",
        ),
        (
            "div_by_zero_uncaught",
            "i=0; while (( i < 100 )); do (( i += 1 )); (( d = 50 - i )); (( x = 100 / d )); done",
        ),
    ];

    for (name, script) in cases {
        let (j_out, j_err, j_code) = run_shell_c(OSH_BIN, script);
        let (n_out, n_err, n_code) = run_shell_args(OSH_BIN, &["--no-jit", "-fc", script]);
        assert_eq!(
            (j_out.as_slice(), j_err.as_slice(), j_code),
            (n_out.as_slice(), n_err.as_slice(), n_code),
            "JIT vs --no-jit mismatch on {name}"
        );
        if name != "div_by_zero_uncaught" && name != "div_by_zero_deopt" {
            let (z_out, _, z_code) = run_shell_c(ZSH_BIN, script);
            assert_eq!(
                (j_out.as_slice(), j_code),
                (z_out.as_slice(), z_code),
                "JIT vs zsh mismatch on {name}"
            );
        }
    }

    // Signal deopt mid-OSR loop: SIGUSR1 fires while running native code; trap mutates state cleanly.
    let sig_script = "trap 'caught=1; stop=1; tag=from_trap' USR1; print ready; stop=0; i=0; while (( stop == 0 )); do (( i += 1 )); done; print \"done:$caught:$tag\"";
    for extra_args in [&[][..], &["--no-jit"][..]] {
        let mut child = Command::new(OSH_BIN)
            .args(extra_args)
            .args(["-fc", sig_script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn osh signal deopt child");
        let pid = child.id();
        let mut reader = BufReader::new(child.stdout.take().expect("child stdout"));
        let mut first_line = String::new();
        reader.read_line(&mut first_line).expect("read ready line");
        assert_eq!(first_line, "ready\n");

        // Let the hot loop cross OSR_THRESHOLD and enter native Forge execution.
        std::thread::sleep(Duration::from_millis(15));
        let kill_st = Command::new("/bin/kill")
            .args(["-USR1", &pid.to_string()])
            .status()
            .expect("send SIGUSR1");
        assert!(kill_st.success());
        let mut rest = String::new();
        reader.read_line(&mut rest).expect("read done line");
        let status = child.wait().expect("wait child");
        assert!(
            status.success(),
            "extra_args={extra_args:?} status={status}"
        );
        assert_eq!(rest, "done:1:from_trap\n", "extra_args={extra_args:?}");
    }
}
