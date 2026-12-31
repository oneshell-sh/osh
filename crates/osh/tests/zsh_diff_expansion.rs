#![forbid(unsafe_code)]

//! Comprehensive Zsh 5.9.2 differential conformance suite (Categories 1-3):
//! quoting & expansion, arrays & associative arrays, and parameter expansion
//! flags & modifiers.

mod common;

use common::{assert_batched_parity, assert_single_parity};

#[test]
fn diff_comp_01_quoting_and_expansion() {
    assert_batched_parity(
        "01_quoting_expansion",
        &[
            ("sq_literal_specials", r#"print -r -- 'a $b * ? \n "hi"'"#),
            (
                "dq_escapes",
                r#"local x=42; print -r -- "val=$x \"q\" \\b \$x \`cmd\` \a \n""#,
            ),
            (
                "ansi_c_basic",
                r#"print -rn -- $'a\tb\nc\rd\ve\ff\ag\bh' | od -An -tx1 | tr -s ' '"#,
            ),
            ("ansi_c_hex", r#"print -r -- $'\x41\x7a\x30\x20\x7e'"#),
            ("ansi_c_unicode", r#"print -r -- $'\u0041\u03b1\u4e2d'"#),
            (
                "ansi_c_octal",
                r#"print -rn -- $'\101\102\077\0101' | od -An -tx1 | tr -s ' '"#,
            ),
            (
                "ansi_c_escape_e_E",
                r#"print -rn -- $'\e[31mhi\E[0m' | od -An -tx1 | tr -s ' '"#,
            ),
            ("ansi_c_quotes_bs", r#"print -r -- $'it\'s \"ok\" \\end'"#),
            (
                "bs_escape_outside",
                r#"local x=9; print -r -- a\ b \* \$x \\"#,
            ),
            ("bs_line_continuation", "print -r -- foo\\\nbar"),
            (
                "nested_cmd_subst_2",
                r#"print -r -- "$(print -r -- "a:$(print -r -- "b")")""#,
            ),
            (
                "nested_cmd_subst_3",
                r#"print -r -- "$(print -r -- "$(print -r -- "$(print -n deep)")")""#,
            ),
            (
                "cmd_subst_strip_nl",
                r#"local s=$(printf 'hi\n\n\n'); print -r -- "<$s>""#,
            ),
            (
                "cmd_subst_inner_sq",
                r#"print -r -- "$(print -r -- 'a "b" $c')""#,
            ),
            ("backtick_basic", "print -r -- `print -n hello`"),
            (
                "backtick_nested",
                r#"print -r -- `print -n \`print -n inner\``"#,
            ),
            ("backtick_bs_rules", r#"print -r -- `print -r 'a\\b'`"#),
            ("tilde_home", r#"[[ ~ == "$HOME" ]] && print ok"#),
            (
                "tilde_home_subpath",
                r#"[[ ~/foo/bar == "$HOME/foo/bar" ]] && print ok"#,
            ),
            (
                "tilde_plus_pwd",
                r#"( cd /tmp; [[ ~+ == "$PWD" ]] && print ok )"#,
            ),
            (
                "tilde_minus_oldpwd",
                r#"( cd /tmp; cd /; [[ ~- == "$OLDPWD" ]] && print ok )"#,
            ),
            (
                "tilde_in_assignment",
                r#"local p=~/test; [[ $p == "$HOME/test" ]] && print ok"#,
            ),
            ("tilde_quoted_literal", r#"print -r -- "~" '~' \~"#),
            ("brace_num_asc", "print -r -- {1..5}"),
            ("brace_num_desc", "print -r -- {5..1}"),
            ("brace_num_neg", "print -r -- {-2..2}"),
            ("brace_alpha", "print -r -- {a..e} {e..a}"),
            ("brace_zero_pad", "print -r -- {01..05}"),
            ("brace_step_asc", "print -r -- {1..9..2}"),
            ("brace_step_desc_pad", "print -r -- {09..01..2}"),
            ("brace_comma_cartesian", "print -r -- pre_{a,b}_{1,2}_suf"),
            ("brace_nested_comma", "print -r -- {a,{b,c},d}"),
        ],
    );
}

#[test]
fn diff_comp_02_arrays_and_assocs() {
    assert_batched_parity(
        "02_arrays_assocs",
        &[
            (
                "arr_1based_indexing",
                r#"local -a a=(first second third); print -r -- "${a[1]}|${a[2]}|${a[3]}|${#a}""#,
            ),
            (
                "arr_neg_indexing",
                r#"local -a a=(w x y z); print -r -- "${a[-1]}|${a[-2]}|${a[-4]}|${a[-5]}""#,
            ),
            (
                "arr_slice_pos",
                r#"local -a a=(a b c d e); print -r -- "${(j:,:)a[2,4]}""#,
            ),
            (
                "arr_slice_to_end",
                r#"local -a a=(a b c d e); print -r -- "${(j:,:)a[2,-1]}""#,
            ),
            (
                "arr_slice_neg_range",
                r#"local -a a=(a b c d e); print -r -- "${(j:,:)a[-3,-2]}""#,
            ),
            (
                "arr_slice_single",
                r#"local -a a=(a b c d e); print -r -- "${a[3,3]}""#,
            ),
            (
                "arr_empty_ops",
                r#"local -a a=(); print -r -- "${#a}|${a[1]}|${a[-1]}""#,
            ),
            (
                "arr_reverse_slice",
                r#"local -a a=(a b c); print -r -- "<${(j:,:)a[3,1]}>""#,
            ),
            (
                "arr_ksharrays_0based",
                r#"setopt localoptions ksharrays; local -a a=(x y z); print -r -- "${a[0]}|${a[1]}|${#a[@]}""#,
            ),
            (
                "typeset_a_decl_empty",
                r#"typeset -a ea; print -r -- "${#ea}|${(t)ea}""#,
            ),
            (
                "typeset_a_assign_elem",
                r#"typeset -a ea; ea[1]=x; ea[3]=z; print -r -- "${#ea}|${ea[1]}|${ea[2]}|${ea[3]}""#,
            ),
            (
                "typeset_A_decl_init",
                r#"typeset -A m=(k1 v1 k2 v2); print -r -- "${#m}|${m[k1]}|${m[k2]}""#,
            ),
            (
                "assoc_empty_ops",
                r#"typeset -A m=(); print -r -- "${#m}|${#${(@kv)m}}|${+m[k]}""#,
            ),
            (
                "typeset_U_dedup",
                r#"local -a a=(b a c b a d); typeset -U a; print -r -- "${(j:,:)a}""#,
            ),
            (
                "at_flag_dquoted",
                r#"local -a a=('a b' '' 'c'); print -r -- "${#${(@)a}}" $(print -l -- "${(@)a}" | wc -l | tr -d ' ')"#,
            ),
            (
                "dquoted_scalar_vs_at",
                r#"local -a a=(one two three); print -r -- "${#a}" $(print -l -- "$a" | wc -l | tr -d ' ')"#,
            ),
            (
                "assoc_at_kv_copy",
                r#"typeset -A src=(x 1 y 2) dst; dst=("${(@kv)src}"); print -r -- "${#dst}|${dst[x]}|${dst[y]}""#,
            ),
            (
                "assoc_at_kvo_sorted",
                r#"typeset -A m=(c 3 a 1 b 2); print -r -- "${(j:,:)${(@kvo)m}}""#,
            ),
            (
                "assoc_at_kvO_rsorted",
                r#"typeset -A m=(c 3 a 1 b 2); print -r -- "${(j:,:)${(@kvO)m}}""#,
            ),
            (
                "assoc_exact_e_glob",
                r#"typeset -A m=('a*b' star 'a?b' q 'axb' x); print -r -- "${m[(e)a*b]}|${m[(e)a?b]}|${+m[(e)a*b]}|${+m[(e)nope]}""#,
            ),
            (
                "assoc_exact_e_paren",
                r#"typeset -A m=('(e)k' special); local k='(e)k'; print -r -- "${m[(e)$k]}|${+m[(e)$k]}""#,
            ),
            (
                "arr_sub_i_forward",
                r#"local -a a=(foo bar foo baz); print -r -- "${a[(i)foo]}|${a[(i)b*]}|${a[(i)nope]}""#,
            ),
            (
                "arr_sub_I_backward",
                r#"local -a a=(foo bar foo baz); print -r -- "${a[(I)foo]}|${a[(I)b*]}|${a[(I)nope]}""#,
            ),
            (
                "arr_sub_r_forward",
                r#"local -a a=(alpha beta gamma beta2); print -r -- "${a[(r)b*]}|${a[(r)zzz]}""#,
            ),
            (
                "arr_sub_R_backward",
                r#"local -a a=(alpha beta gamma beta2); print -r -- "${a[(R)b*]}|${a[(R)*a]}""#,
            ),
            (
                "assoc_sub_r_R",
                r#"typeset -A m=(k1 apple k2 banana); print -r -- "${m[(r)app*]}|${m[(R)ban*]}""#,
            ),
            (
                "assoc_sub_k_pat",
                r#"typeset -A m=('foo*' star 'bar?' qm); print -r -- "${m[(k)foobar]}|${m[(k)bar1]}|${m[(k)zzz]}""#,
            ),
            (
                "assoc_sub_K_pat",
                r#"typeset -A m=('a*' v1 'b*' v2); print -r -- "${m[(K)a1]}|${m[(K)b2]}""#,
            ),
            (
                "assoc_hyphen_keys",
                r#"typeset -A m=(foo-bar ok a-b-c deep); print -r -- "${m[foo-bar]}|${m[a-b-c]}|${+m[foo-bar]}""#,
            ),
            (
                "assoc_arith_keys",
                r#"typeset -A m=(1+2 three 10-3 seven 0x10 hex); print -r -- "${m[1+2]}|${m[10-3]}|${m[0x10]}""#,
            ),
            (
                "append_all_kinds",
                r#"local s=hi; s+=_there; local -a a=(1 2); a+=(3 4); typeset -A m=(a 1); m+=(b 2 c 3); print -r -- "$s|${(j:,:)a}|${#m}:${m[a]}:${m[c]}""#,
            ),
            (
                "set_cap_A_replace",
                r#"local -a arr; set -A arr x y z; print -r -- "${#arr}:${(j:,:)arr}"; set -A arr p q; print -r -- "${#arr}:${(j:,:)arr}""#,
            ),
            (
                "set_plus_A_overwrite",
                r#"local -a arr; set -A arr a b c d; set +A arr X Y; print -r -- "${#arr}:${(j:,:)arr}""#,
            ),
            (
                "shift_default_and_n",
                r#"local -a a=(p q r s t); shift a; print -r -- "${(j:,:)a}"; shift 2 a; print -r -- "${(j:,:)a}""#,
            ),
            (
                "shift_p_pop_arr",
                r#"local -a a=(p q r s t); shift -p a; print -r -- "${(j:,:)a}"; shift -p 2 a; print -r -- "${(j:,:)a}""#,
            ),
            (
                "assoc_unset_elem",
                r#"typeset -A m=(a 1 b 2 c 3); unset 'm[b]'; print -r -- "${#m}|${(j:,:)${(@o)${(@k)m}}}""#,
            ),
        ],
    );
}

#[test]
fn diff_comp_03_param_flags_and_modifiers() {
    assert_batched_parity(
        "03_param_flags_mods",
        &[
            (
                "flag_u_unique",
                r#"local -a a=(c a b a c b); print -r -- "${(j:,:)${(@u)a}}""#,
            ),
            (
                "flag_o_sort",
                r#"local -a a=(cherry apple banana); print -r -- "${(j:,:)${(@o)a}}""#,
            ),
            (
                "flag_O_rsort",
                r#"local -a a=(cherry apple banana); print -r -- "${(j:,:)${(@O)a}}""#,
            ),
            (
                "flag_on_numeric",
                r#"local -a a=(f10 f2 f1 f20); print -r -- "${(j:,:)${(@on)a}}""#,
            ),
            (
                "flag_oi_ci_sort",
                r#"local -a a=(d B a C); print -r -- "${(j:,:)${(@oi)a}}""#,
            ),
            (
                "flag_ou_combined",
                r#"local -a a=(b a c a b); print -r -- "${(j:,:)${(@ou)a}}""#,
            ),
            (
                "flag_Ou_combined",
                r#"local -a a=(b a c a b); print -r -- "${(j:,:)${(@Ou)a}}""#,
            ),
            (
                "flag_f_split_lines",
                r#"local s=$'l1\nl2\nl3'; local -a a=(${(f)s}); print -r -- "${#a}|${a[1]}|${a[3]}""#,
            ),
            (
                "flag_s_split_colon",
                r#"local s='a:b:c:d'; local -a a=(${(s.:.)s}); print -r -- "${#a}|${a[2]}|${a[4]}""#,
            ),
            (
                "flag_s_split_multi",
                r#"local s='one--two--three'; local -a a=(${(s:--:)s}); print -r -- "${#a}|${a[2]}""#,
            ),
            (
                "flag_j_join",
                r#"local -a a=(alpha beta gamma); print -r -- "${(j:/:)a}|${(j:, :)a}""#,
            ),
            (
                "flag_z_shell_words",
                r#"local s='echo "hello world" | grep foo'; local -a a=(${(z)s}); print -r -- "${#a}|${a[1]}|${a[2]}|${a[3]}|${a[5]}""#,
            ),
            (
                "flag_Q_unquote",
                r#"local s='"hello" '\''world'\'' a\ b'; local -a a=(${(z)s}); print -r -- "${(Q)a[1]}|${(Q)a[2]}|${(Q)a[3]}""#,
            ),
            (
                "flag_q_backslash",
                r#"local s='a b*c'; print -r -- "${(q)s}""#,
            ),
            (
                "flag_qq_single_quote",
                r#"local s='a b c'; print -r -- "${(qq)s}""#,
            ),
            (
                "flag_L_lower",
                r#"local s='HeLLo WoRLd 123'; print -r -- "${(L)s}""#,
            ),
            (
                "flag_U_upper",
                r#"local s='HeLLo WoRLd 123'; print -r -- "${(U)s}""#,
            ),
            (
                "flag_C_capitalize",
                r#"local s='hello world FOO_bar'; print -r -- "${(C)s}""#,
            ),
            (
                "flag_t_types",
                r#"local s=hi; local -i i=3; local -F f=1.5; local -a a=(1); print -r -- "${(t)s}|${(t)i}|${(t)f}|${(t)a}""#,
            ),
            (
                "flag_P_indirect",
                r#"local target=secret ref=target; print -r -- "${(P)ref}""#,
            ),
            ("flag_pct_prompt", r#"print -r -- "${(%):-%Bhi%b|%%}""#),
            (
                "flag_M_filter_array",
                r#"local -a a=(foo bar baz qux); print -r -- "${(j:,:)${(@M)a:#b*}}""#,
            ),
            (
                "flag_w_word_count",
                r#"local s='one two three'; print -r -- "${(w)#s}""#,
            ),
            (
                "flag_c_char_count",
                r#"local -a a=(ab cde); print -r -- "${(c)#a}""#,
            ),
            (
                "filter_exclude_array",
                r#"local -a a=(foo bar baz qux); print -r -- "${(j:,:)${(@)a:#b*}}""#,
            ),
            (
                "scalar_unquoted_vs_quoted_array_filter_trim",
                r#"f() { emulate -L zsh; setopt extended_glob; local -a toks=('|' '||' ';' '&' '&&' 'foo'); local -a a=('foo' 'bar' '&&' '|'); local arg='&&' c1=0 c2=0 c3=0; [[ -n ${(M)toks:#"$arg"} ]] && c1=1; arg='|'; [[ -n ${(M)toks:#"$arg"} ]] && c2=1; [[ -n "${(M)a:#'&&'}" ]] && c3=1; local x1=${(M)a:#foo} x2="${(M)a:#foo}" x3=${a:#foo} x4=pre_${(M)a:#foo}_post x5=pre_${a##f*}_post x6="pre_${a##f*}_post" "x7=${(M)a:#foo}"; print -r -- "$c1|$c2|$c3|<$x1>|<$x2>|<$x3>|<$x4>|<$x5>|<$x6>|<$x7>"; }; f"#,
            ),
            (
                "plus_var_states",
                r#"local s=val e=''; unset u; print -r -- "${+s}|${+e}|${+u}""#,
            ),
            (
                "len_scalar_utf8_arr",
                r#"local s=abcdef u='αβγ'; local -a a=(1 2 3); local -A m=(a 1 b 2); print -r -- "${#s}|${#u}|${#a}|${#m}""#,
            ),
            (
                "default_colon_vs_raw",
                r#"local e=''; unset u; print -r -- "${e:-d1}|${e-d2}|${u:-d3}|${u-d4}""#,
            ),
            (
                "assign_default",
                r#"local e=''; unset u; print -r -- "${e:=x}|$e|${u:=y}|$u""#,
            ),
            (
                "alt_colon_vs_raw",
                r#"local s=ok e=''; unset u; print -r -- "${s:+A}|${e:+B}|${e+C}|${u:+D}|${u+E}""#,
            ),
            (
                "trim_prefix",
                r#"local s=/a/b/c.tar.gz; print -r -- "${s#*/}|${s##*/}""#,
            ),
            (
                "trim_suffix",
                r#"local s=/a/b/c.tar.gz; print -r -- "${s%.*}|${s%%.*}""#,
            ),
            (
                "subst_first_all",
                r#"local s=abacaba; print -r -- "${s/a/X}|${s//a/X}""#,
            ),
            (
                "subst_anchor",
                r#"local s=foobarfoo; print -r -- "${s/#foo/X}|${s/%foo/Y}""#,
            ),
            (
                "subst_empty_repl",
                r#"local s=hello; print -r -- "${s/ll/}|${s//l/}""#,
            ),
            (
                "dquoted_trim_subst",
                r#"local v='key: val: rest' w='*a*b*'; print -r -- "${v##*: }|${v#*: }|${w//"*"/X}|${w//\*/Y}""#,
            ),
            (
                "nested_param_trim",
                r#"local v=aa_middle_bb; print -r -- "${${v#aa_}%_bb}""#,
            ),
            (
                "nested_param_flag",
                r#"local v=foo_bar_baz; print -r -- "${(U)${${v#foo_}%_baz}}""#,
            ),
            (
                "mod_h_t",
                r#"local p=/usr/local/bin/osh; print -r -- "${p:h}|${p:t}|${p:h:h}|${p:h:t}""#,
            ),
            (
                "mod_r_e",
                r#"local p=/dir/archive.tar.gz; print -r -- "${p:r}|${p:e}|${p:t:r}|${p:t:r:r}""#,
            ),
            (
                "mod_l_u",
                r#"local s='AbCdEf'; print -r -- "${s:l}|${s:u}""#,
            ),
            (
                "mod_s_first",
                r#"local s='one two one two'; print -r -- "${s:s/one/ONE/}""#,
            ),
            (
                "mod_gs_global",
                r#"local s='one two one two'; print -r -- "${s:gs/one/ONE/}""#,
            ),
            (
                "mod_a_abs",
                r#"local p=/tmp/foo/../bar/./baz; print -r -- "${p:a}""#,
            ),
            (
                "array_param_trim",
                r#"local -a a=(foo_1 foo_2 bar_3); print -r -- "${(j:,:)${(@)a#foo_}}""#,
            ),
            (
                "array_param_subst",
                r#"local -a a=(cat hat mat); print -r -- "${(j:,:)${(@)a/at/og}}""#,
            ),
        ],
    );

    let base = std::env::temp_dir().join(format!("osh_p4_modA_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("real/dir")).expect("mkdir real");
    std::os::unix::fs::symlink(base.join("real"), base.join("sym")).expect("symlink");
    let p = base.join("sym/dir/../dir");
    let script = format!(
        "typeset -A gm=(k v); p='{}'; print -r -- \"${{(t)gm}}|${{p:a}}|${{p:A}}\"",
        p.display()
    );
    assert_single_parity("03_mod_A_realpath_and_global_assoc_t", &script);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn diff_zsh_length_counts_the_result_of_operators() {
    assert_batched_parity(
        "length",
        &[
            (
                "scalar",
                "s=abcb; print ${#s%b} ${#s##*b} ${#s/b/xx} ${#s:1} ${#s:1:2} ${#s:+q} ${#s:#a*}",
            ),
            (
                "default",
                "print ${#u:-xyz} ${#u-xy} ${#:-a b c} ${#u:=abcd} $u ${#u::=qq}",
            ),
            (
                "array",
                "a=(x '' yy zzz); b=(1 2); print ${#a%z} ${#a:1} ${#a:#x} ${#a:^b} ${#a[1]%x} ${#a[2]:1}",
            ),
            (
                "quoted",
                "a=(x '' yy zzz); print \"${#a%z}\" \"${#a:1}\" \"${#a[*]:1}\" \"${#a[@]:#x}\" \"${#a:#x}\"",
            ),
            (
                "modifier",
                "s=/a/b.c; print ${#s:t} ${#s:h} ${#s:r:t}; a=(/a/b /c); print ${#a:t}",
            ),
            (
                "flags",
                "s=abc; print ${(M)#s%c} ${(S)#s%b} ${(l:5:)#s%c}; w='a b c'; print ${(w)#w} ${(w)#w%c} ${(c)#w#a}",
            ),
            (
                "words",
                "for s in a:b: a:b:: : '' ::a; do print ${(ws.:.)#s} ${(Ws.:.)#s}; done",
            ),
            (
                "map",
                "typeset -A m; m=(k abc l z); print ${#m[k]%c} ${#m[q]:-zz} ${(k)#m:#k} ${#m:#z}",
            ),
            (
                "past the end",
                "a=xyz; print \"[${a[9]-d}][${a[0]-d}][${a[-9]-d}]\"; a=(q); print \"[${a[9]-d}]\"",
            ),
        ],
    );
}

#[test]
fn diff_zsh_nounset_covers_lengths_and_elements() {
    for script in [
        "echo ${#s}; echo after",
        "echo \"${#a[*]}\"; echo after",
        "a=(1); echo ${#a[5]}; echo after",
        "typeset -A m; echo ${#m[k]}; echo after",
        "echo ${#s%x}; echo after",
        "echo \"${a[*]}\"; echo after",
        "a=x; echo ${#a[3]}; echo $a[3]; echo $a[0]; echo after",
        "echo ${#} ${#@} ${#s:-xy}; a=(); typeset v; echo ${#a} ${#v}",
        "((x = $s)); echo $?; (( ${#s} )); echo $?; while (($s)); do :; done; echo after",
        "s=ab; i=0; while ((i++ < 50)); do ((x = ${#s})); ((i == 45)) && unset s; done; echo $x",
    ] {
        let script = format!("set -u; f() {{ {script}; }}; ( f ); echo done; f");
        assert_single_parity("nounset", &script);
    }
}

#[test]
fn diff_zsh_double_star_recurses_only_before_a_slash_or_with_globstarshort() {
    let dir = std::env::temp_dir().join(format!("osh-double-star-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("a/b")).expect("create directories");
    std::fs::write(dir.join("a/b/x.c"), "").expect("create file");
    let cases = [
        "echo ** a/** *** **(/)",
        "echo **/x.c **/b ***/x.c",
        "echo **x.c(N)",
        "setopt globstarshort; echo ** a/** **(/)",
        "setopt globstarshort; echo **.c ***.c **x.c **b **/x.c",
        "setopt globstarshort; echo x**(N)",
        "emulate -L sh; echo **/x.c",
    ]
    .map(|body| format!("cd {}; {body}", dir.display()));
    let named: Vec<(&str, &str)> = cases.iter().map(|c| (c.as_str(), c.as_str())).collect();
    assert_batched_parity("double_star", &named);
    std::fs::remove_dir_all(&dir).expect("remove directories");
}

#[test]
fn diff_zsh_replace_anchors_parse_time_only_and_bash_unanchored() {
    assert_batched_parity(
        "replace_anchors",
        &[
            (
                "zsh_ysu_escaped_percent",
                r#"local m='Found existing %alias_type for "%command"'; local t=alias; m="${m//\%alias_type/$t}"; print -r -- "$m""#,
            ),
            (
                "zsh_double_slash_pct_suffix",
                r#"local s='Found %alias_type here'; print -r -- "${s//%here/END}""#,
            ),
            (
                "zsh_double_slash_escaped_pct",
                r#"local s='Found %alias_type here'; print -r -- "${s//\%alias_type/alias}""#,
            ),
            (
                "zsh_double_slash_hash_prefix",
                r#"local s='Found %alias_type here'; print -r -- "${s//#Found/X}""#,
            ),
            (
                "zsh_double_slash_escaped_hash",
                r#"local s='Found #hash here'; print -r -- "${s//\#hash/X}""#,
            ),
            (
                "zsh_whole_single_and_double",
                r#"local s='Found'; print -r -- "${s/#%Found/X}|${s//#%Found/Y}""#,
            ),
            (
                "zsh_var_expansion_not_anchor",
                r#"local s='Found %alias_type here'; local p='%here'; print -r -- "${s//$p/END}""#,
            ),
        ],
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_osh"))
        .args([
            "bash",
            "-c",
            r#"s='Found %alias_type here'; printf '%s|%s\n' "${s//#Found/X}" "${s//%here/END}""#,
        ])
        .output()
        .expect("run bash applet");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Found %alias_type here|Found %alias_type here\n"
    );
}
