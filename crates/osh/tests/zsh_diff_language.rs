#![forbid(unsafe_code)]

//! Comprehensive Zsh 5.9.2 differential conformance suite (Categories 4-6):
//! arithmetic, conditionals & pattern matching, and control flow & scoping.

mod common;

use common::{assert_batched_parity, assert_single_parity};

#[test]
fn diff_comp_04_arithmetic() {
    assert_batched_parity(
        "04_arithmetic",
        &[
            (
                "arith_precedence",
                r#"print -r -- "$(( 2 + 3 * 4 ))|$(( (2 + 3) * 4 ))|$(( -5 + 2 ))""#,
            ),
            (
                "arith_div_mod_signed",
                r#"print -r -- "$(( 17 / 5 ))|$(( 17 % 5 ))|$(( -17 / 5 ))|$(( -17 % 5 ))""#,
            ),
            (
                "arith_power",
                r#"print -r -- "$(( 2 ** 0 ))|$(( 2 ** 10 ))|$(( 3 ** 4 ))""#,
            ),
            (
                "arith_float_ops",
                r#"printf '%.3f|%.3f|%.3f\n' $(( 1.5 + 2.25 )) $(( 10.0 / 4 )) $(( 2.5 * 3.0 - 1.25 ))"#,
            ),
            (
                "arith_float_cmp",
                r#"print -r -- "$(( 1.5 < 2.0 ))|$(( 2.5 == 2.5 ))|$(( 3.1 > 3.2 ))""#,
            ),
            ("arith_float_sci", r#"printf '%.2f\n' $(( 1e2 + 2.5e1 ))"#),
            (
                "arith_bases",
                r#"print -r -- "$(( 16#ff ))|$(( 2#1010 ))|$(( 8#77 ))|$(( 0x2a ))|$(( 36#z ))""#,
            ),
            (
                "arith_ternary",
                r#"local x=5; print -r -- "$(( x > 3 ? 10 : 20 ))|$(( x < 3 ? 10 : x == 5 ? 30 : 40 ))""#,
            ),
            (
                "arith_ternary_side",
                r#"local x=0 y=0; print -r -- "$(( 1 ? (x=5) : (y=9) ))|$x|$y""#,
            ),
            (
                "arith_bitwise",
                r#"print -r -- "$(( 12 & 10 ))|$(( 12 | 10 ))|$(( 12 ^ 10 ))""#,
            ),
            (
                "arith_bitwise_not",
                r#"print -r -- "$(( ~0 ))|$(( ~5 ))|$(( ~(-1) ))""#,
            ),
            (
                "arith_shifts",
                r#"print -r -- "$(( 1 << 5 ))|$(( 64 >> 3 ))|$(( -16 >> 2 ))""#,
            ),
            (
                "arith_compound_add",
                r#"local x=10; (( x += 5 )); (( x -= 3 )); (( x *= 4 )); print -r -- "$x""#,
            ),
            (
                "arith_compound_div",
                r#"local x=50; (( x /= 7 )); (( x %= 4 )); print -r -- "$x""#,
            ),
            (
                "arith_compound_shift",
                r#"local x=3; (( x <<= 4 )); (( x >>= 2 )); print -r -- "$x""#,
            ),
            (
                "arith_compound_bit",
                r#"local x=15; (( x &= 6 )); (( x |= 8 )); (( x ^= 3 )); print -r -- "$x""#,
            ),
            (
                "arith_inc",
                r#"local i=5 a b; a=$(( i++ )); b=$(( ++i )); print -r -- "$a|$b|$i""#,
            ),
            (
                "arith_dec",
                r#"local i=5 a b; a=$(( i-- )); b=$(( --i )); print -r -- "$a|$b|$i""#,
            ),
            (
                "arith_short_and",
                r#"local x=0 r1 r2; (( 0 && (x = 1) )); r1=$?; (( 1 && (x = 2) )); r2=$?; print -r -- "$x|$r1|$r2""#,
            ),
            (
                "arith_short_or",
                r#"local x=0 r1 r2; (( 1 || (x = 1) )); r1=$?; (( 0 || (x = 2) )); r2=$?; print -r -- "$x|$r1|$r2""#,
            ),
            (
                "arith_comma",
                r#"local a b; print -r -- "$(( a = 2, b = a + 5, a * b ))|$a|$b""#,
            ),
            (
                "arith_plus_var",
                r#"local v=10 e=''; unset u; print -r -- "$(( $+v ))|$(( $+e ))|$(( $+u ))""#,
            ),
            (
                "arith_plus_assoc_e",
                r#"typeset -A m=('a*b' 1 'x-y' 2); print -r -- "$(( $+m[(e)a*b] ))|$(( $+m[(e)x-y] ))|$(( $+m[(e)missing] ))""#,
            ),
            (
                "arith_arr_read",
                r#"local -a a=(10 20 30 40); local i=2; print -r -- "$(( a[1] + a[i] + a[-1] ))""#,
            ),
            (
                "arith_arr_mutate",
                r#"local -a a=(10 20 30); (( a[2] += 15 )); (( a[3] *= 2 )); print -r -- "${a[1]}|${a[2]}|${a[3]}""#,
            ),
            (
                "arith_relational",
                r#"print -r -- "$(( 3 < 5 ))|$(( 5 <= 5 ))|$(( 5 > 5 ))|$(( 5 >= 5 ))|$(( 4 == 4 ))|$(( 4 != 4 ))""#,
            ),
            (
                "arith_logical_not",
                r#"print -r -- "$(( !0 ))|$(( !1 ))|$(( !42 ))""#,
            ),
            (
                "arith_exit_status",
                r#"local r0 r1 rn; (( 0 )); r0=$?; (( 1 )); r1=$?; (( -3 )); rn=$?; print -r -- "$r0|$r1|$rn""#,
            ),
            (
                "arith_var_chain",
                r#"local a=3 b=a; print -r -- "$(( b + 4 ))""#,
            ),
            (
                "arith_assign_chain",
                r#"local a b c; (( a = b = c = 7 )); print -r -- "$a|$b|$c""#,
            ),
            (
                "arith_unary_ops",
                r#"local x=5; print -r -- "$(( +x ))|$(( -x ))|$(( -(-x) ))""#,
            ),
            (
                "arith_let_multi",
                r#"local x y; let 'x=2+3' 'y=x*x' 'y-=4'; print -r -- "$x|$y""#,
            ),
            (
                "arith_nested_parens",
                r#"print -r -- "$(( ((1 + 2) * (3 + 4)) - (10 / (1 + 1)) ))""#,
            ),
        ],
    );
}

#[test]
fn diff_comp_05_conditionals_and_patterns() {
    assert_batched_parity(
        "05_conditionals_patterns",
        &[
            (
                "cond_eq_neq_exact",
                r#"local r1 r2 r3; [[ abc == abc ]] && r1=1 || r1=0; [[ abc != xyz ]] && r2=1 || r2=0; [[ abc == xyz ]] && r3=1 || r3=0; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "cond_single_eq",
                r#"[[ hello = h*o && hello != h*x ]] && print ok"#,
            ),
            (
                "cond_glob_class",
                r#"local r1 r2; [[ file12.rs == file[0-9]?.rs ]] && r1=1 || r1=0; [[ file12.rs == "file*.rs" ]] && r2=1 || r2=0; print -r -- "$r1|$r2""#,
            ),
            (
                "cond_regex_groups",
                r#"[[ foo123bar45 =~ ([a-z]+)([0-9]+)([a-z]+) ]] && print -r -- "$MATCH|$MBEGIN|$MEND|${match[1]}|${match[2]}|${match[3]}""#,
            ),
            (
                "cond_regex_plain",
                r#"[[ abc999 =~ [0-9]+ ]] && print -r -- "$MATCH|$MBEGIN|$MEND""#,
            ),
            (
                "cond_regex_nomatch",
                r#"[[ 12345 =~ ^[a-z]+$ ]] && print y || print n"#,
            ),
            (
                "cond_regex_semver",
                r#"[[ 'v1.2.3' =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] && print -r -- "${match[1]}:${match[2]}:${match[3]}""#,
            ),
            (
                "cond_str_lt_gt",
                r#"local r1 r2 r3; [[ apple < banana ]] && r1=1 || r1=0; [[ zebra > mango ]] && r2=1 || r2=0; [[ a > b ]] && r3=1 || r3=0; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "cond_num_eq_ne",
                r#"local r1 r2; [[ 42 -eq 42 ]] && r1=1 || r1=0; [[ 42 -ne 43 ]] && r2=1 || r2=0; print -r -- "$r1|$r2""#,
            ),
            (
                "cond_num_lt_le_gt_ge",
                r#"[[ 2 -lt 10 && 5 -le 5 && 9 -gt 3 && 4 -ge 4 ]] && print ok"#,
            ),
            (
                "cond_num_neg",
                r#"[[ -5 -lt -2 && -2 -gt -10 ]] && print ok"#,
            ),
            (
                "cond_z_n",
                r#"local e='' s='x'; [[ -z $e && -n $s && ! -z $s && ! -n $e ]] && print ok"#,
            ),
            (
                "cond_bool_parens",
                r#"[[ (1 -eq 2 || 3 -eq 3) && ! (4 -gt 5) ]] && print ok"#,
            ),
            (
                "extglob_caret_neg",
                r#"setopt localoptions extendedglob; local r1 r2; [[ foo == ^bar ]] && r1=1 || r1=0; [[ bar == ^bar ]] && r2=1 || r2=0; print -r -- "$r1|$r2""#,
            ),
            (
                "extglob_tilde_excl",
                r#"setopt localoptions extendedglob; local r1 r2; [[ foo.txt == *.txt~bar.* ]] && r1=1 || r1=0; [[ bar.txt == *.txt~bar.* ]] && r2=1 || r2=0; print -r -- "$r1|$r2""#,
            ),
            (
                "extglob_hash_0plus",
                r#"setopt localoptions extendedglob; local r1 r2 r3; [[ '' == a# ]] && r1=1 || r1=0; [[ aaa == a# ]] && r2=1 || r2=0; [[ b == a# ]] && r3=1 || r3=0; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "extglob_dhash_1plus",
                r#"setopt localoptions extendedglob; local r1 r2 r3; [[ '' == a## ]] && r1=1 || r1=0; [[ a == a## ]] && r2=1 || r2=0; [[ aaa == a## ]] && r3=1 || r3=0; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "extglob_alternation",
                r#"setopt localoptions extendedglob; local r1 r2 r3; [[ cat == (cat|dog) ]] && r1=1 || r1=0; [[ dog == (cat|dog) ]] && r2=1 || r2=0; [[ bird == (cat|dog) ]] && r3=1 || r3=0; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "extglob_nested_grp",
                r#"setopt localoptions extendedglob; [[ abcd == (a(b|x)cd) ]] && print ok"#,
            ),
            (
                "glob_qual_nullglob",
                r#"local -a a=(/nonexistent_osh_p4_glob_*(N)); print -r -- "${#a}""#,
            ),
            (
                "cond_option_o",
                r#"[[ -o aliases && ! -o shwordsplit ]] && print ok"#,
            ),
            (
                "cond_glob_neg_class",
                r#"local r1 r2; [[ x == [^0-9] ]] && r1=1 || r1=0; [[ 5 == [^0-9] ]] && r2=1 || r2=0; print -r -- "$r1|$r2""#,
            ),
            (
                "cond_test_bracket",
                r#"[ 3 -lt 5 -a "ab" = "ab" ] && print ok"#,
            ),
            (
                "cond_var_glob_tilde",
                r#"local p='a*'; [[ ax == $~p ]] && print ok"#,
            ),
        ],
    );

    let dir = std::env::temp_dir().join(format!("osh_p4_cond_fs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
    std::fs::write(dir.join("empty"), "").expect("write empty");
    std::fs::write(dir.join("nonempty.txt"), "hello\n").expect("write nonempty");
    std::fs::write(dir.join("skip.bak"), "bak\n").expect("write bak");
    std::fs::write(dir.join("run.sh"), "#!/bin/sh\n").expect("write run.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod run.sh");
    }
    std::fs::hard_link(dir.join("nonempty.txt"), dir.join("hard.txt")).expect("hardlink");
    std::os::unix::fs::symlink(dir.join("nonempty.txt"), dir.join("sym.txt")).expect("symlink");

    let d = dir.display();
    let fs_script = format!(
        concat!(
            "setopt extendedglob\n",
            "touch -t 202001010000 '{d}/empty'\n",
            "touch -t 202201010000 '{d}/nonempty.txt'\n",
            "print -r -- \"e:$([[ -e '{d}/empty' ]] && print 1 || print 0)\"\n",
            "print -r -- \"f:$([[ -f '{d}/empty' && ! -f '{d}/sub' ]] && print 1 || print 0)\"\n",
            "print -r -- \"d:$([[ -d '{d}/sub' && ! -d '{d}/empty' ]] && print 1 || print 0)\"\n",
            "print -r -- \"L:$([[ -L '{d}/sym.txt' && ! -L '{d}/empty' ]] && print 1 || print 0)\"\n",
            "print -r -- \"rwx:$([[ -r '{d}/run.sh' && -w '{d}/run.sh' && -x '{d}/run.sh' ]] && print 1 || print 0)\"\n",
            "print -r -- \"s:$([[ -s '{d}/nonempty.txt' && ! -s '{d}/empty' ]] && print 1 || print 0)\"\n",
            "print -r -- \"nt:$([[ '{d}/nonempty.txt' -nt '{d}/empty' ]] && print 1 || print 0)\"\n",
            "print -r -- \"ot:$([[ '{d}/empty' -ot '{d}/nonempty.txt' ]] && print 1 || print 0)\"\n",
            "print -r -- \"ef:$([[ '{d}/nonempty.txt' -ef '{d}/hard.txt' && ! '{d}/empty' -ef '{d}/hard.txt' ]] && print 1 || print 0)\"\n",
            "a=('{d}'/*(.:t)); print -r -- \"qdot:${{(j:,:)${{(@o)a}}}}\"\n",
            "b=('{d}'/*(/:t)); print -r -- \"qdir:${{(j:,:)b}}\"\n",
            "c=('{d}'/*(@:t)); print -r -- \"qsym:${{(j:,:)c}}\"\n",
            "e=('{d}'/*~*.bak(N.:t)); print -r -- \"excl:${{(j:,:)${{(@o)e}}}}\"\n",
            "g=('{d}'/^*.bak(N.:t)); print -r -- \"neg:${{(j:,:)${{(@o)g}}}}\"\n",
            "h=('{d}'/*(on[1,2]:t)); print -r -- \"slice:${{(j:,:)h}}\"\n",
        ),
        d = d
    );
    assert_single_parity("05_cond_fs_and_glob_qualifiers", &fs_script);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_comp_06_control_flow_and_scoping() {
    assert_batched_parity(
        "06_control_flow_scoping",
        &[
            (
                "if_elif_else_all",
                r#"f() { if (( $1 == 1 )); then print a; elif (( $1 == 2 )); then print b; else print c; fi; }; print -r -- "$(f 1)|$(f 2)|$(f 3)""#,
            ),
            (
                "if_nested",
                r#"local x=2 y=3; if (( x == 2 )); then if (( y == 3 )); then print hit; else print no; fi; fi"#,
            ),
            (
                "case_double_semi",
                r#"case foo in f*) print 1;; foo) print 2;; esac"#,
            ),
            (
                "case_fallthrough",
                r#"case a in a) print 1;& b) print 2;; c) print 3;; esac"#,
            ),
            (
                "case_continue_test",
                r#"case ab in a*) print 1;| *b) print 2;| z*) print 3;; *) print 4;; esac"#,
            ),
            (
                "case_multi_pat_glob",
                r#"for w in alpha beta gamma; do case $w in a*|b*) print ab;; *) print other;; esac; done"#,
            ),
            (
                "for_in_list",
                r#"local out=''; for x in p q r; do out+="$x:"; done; print -r -- "$out""#,
            ),
            (
                "for_default_pos",
                r#"f() { local out=''; for x; do out+="$x,"; done; print -r -- "$out"; }; f one two three"#,
            ),
            (
                "for_short_parens",
                r#"local out=''; for x (a b c); do out+="$x|"; done; print -r -- "$out""#,
            ),
            (
                "for_c_style_basic",
                r#"local s=0 i; for ((i=0; i<5; i++)); do (( s += i )); done; print -r -- "$s|$i""#,
            ),
            (
                "for_c_style_multi",
                r#"local s=0 i j; for ((i=1, j=10; i<=4; i++, j-=2)); do (( s += i * j )); done; print -r -- "$s""#,
            ),
            (
                "while_loop",
                r#"local i=0 s=''; while (( i < 4 )); do s+=$i; (( i++ )); done; print -r -- "$s|$?""#,
            ),
            (
                "until_loop",
                r#"local i=3 s=''; until (( i == 0 )); do s+=$i; (( i-- )); done; print -r -- "$s|$?""#,
            ),
            (
                "repeat_pos_and_zero",
                r#"local n=0; repeat 5; do (( n++ )); done; repeat 0; do (( n += 100 )); done; print -r -- "$n""#,
            ),
            (
                "always_normal",
                r#"{ true; } always { print cln; }; print -r -- "rc=$?""#,
            ),
            (
                "always_nonzero",
                r#"{ false; } always { print cln; }; print -r -- "rc=$?""#,
            ),
            (
                "always_try_err_zero",
                r#"{ true; } always { print -r -- "err=$TRY_BLOCK_ERROR"; }; print -r -- "rc=$?""#,
            ),
            (
                "always_on_return",
                r#"f() { { return 7; } always { print cln; }; print never; }; f; print -r -- "rc=$?""#,
            ),
            (
                "anon_func_args",
                r#"() { print -r -- "$#:$1:$2:$*"; return 4; } alpha beta; print -r -- "rc=$?""#,
            ),
            (
                "anon_func_local_iso",
                r#"local x=top; () { local x=anon; print -r -- "$x"; }; print -r -- "$x""#,
            ),
            (
                "local_dynamic_3lvl",
                r#"l3() { print -r -- "$v"; v=mut; }; l2() { local v=mid; l3; print -r -- "$v"; }; local v=top; l2; print -r -- "$v""#,
            ),
            (
                "typeset_g_in_func",
                r#"f() { typeset -g p4_gvar=created; }; f; print -r -- "$p4_gvar"; unset p4_gvar"#,
            ),
            (
                "emulate_L_zsh",
                r#"setopt localoptions shwordsplit; f() { emulate -L zsh; local s='a b'; print -l -- $s | wc -l | tr -d ' '; }; local r1=$(f); local s='a b'; local r2=$(print -l -- $s | wc -l | tr -d ' '); print -r -- "$r1|$r2""#,
            ),
            (
                "emulate_L_sh",
                r#"f() { emulate -L sh; local s='a b c'; print -l -- $s | wc -l | tr -d ' '; }; local r1=$(f); [[ -o shwordsplit ]] && print bad || print -r -- "$r1|clean""#,
            ),
            (
                "local_options_rest",
                r#"f() { setopt localoptions extendedglob; [[ -o extendedglob ]] && print in; }; local r1=$(f); [[ -o extendedglob ]] && print leaked || print -r -- "$r1|clean""#,
            ),
            (
                "break_1_nested",
                r#"local out=''; for i in 1 2; do for j in a b c; do [[ $j == b ]] && break 1; out+="$i$j,"; done; done; print -r -- "$out""#,
            ),
            (
                "break_2_nested",
                r#"local out=''; for i in 1 2 3; do for j in a b c; do out+="$i$j,"; [[ $i == 2 && $j == b ]] && break 2; done; done; print -r -- "$out""#,
            ),
            (
                "continue_single",
                r#"local out=''; for i in 1 2 3 4; do (( i == 2 )) && continue; out+=$i; done; print -r -- "$out""#,
            ),
            (
                "return_default_rc",
                r#"f() { ( exit 13 ); return; }; f; print -r -- "$?""#,
            ),
            (
                "return_from_source",
                r#"local f=$(mktemp); print -r -- 'print before; return 5; print after' >$f; source $f; print -r -- "rc=$?"; rm -f $f"#,
            ),
            (
                "argv_tied_ops",
                r#"f() { print -r -- "${#argv}:${argv[2]}"; argv+=(END); print -r -- "$#:$*"; argv=(x y); print -r -- "$#:$*"; argv=(); print -r -- "$#"; }; f a b c"#,
            ),
        ],
    );

    let tmp = std::env::temp_dir().join(format!("osh_p4_argzero_{}.zsh", std::process::id()));
    std::fs::write(
        &tmp,
        "print -r -- \"src:${(%):-%N}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"\nfn_in_src() { print -r -- \"in:${(%):-%N}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"; }\nfn_in_src\n",
    )
    .expect("write temp source");
    let script = format!(
        concat!(
            "outer() {{ print -r -- \"o1:${{(%):-%N}}|$0\"; source '{p}'; print -r -- \"o2:${{(%):-%N}}|$0\"; }}\n",
            "outer\n",
            "setopt no_function_argzero\n",
            "outer2() {{ print -r -- \"nf1:${{(%):-%N}}|$([[ $0 == $ZSH_ARGZERO ]] && print top || print -r -- $0)\"; source '{p}'; print -r -- \"nf2:${{(%):-%N}}\"; }}\n",
            "outer2\n",
        ),
        p = tmp.display()
    );
    assert_single_parity("06_function_argzero_and_source", &script);
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn diff_subshells_keep_changes_to_shared_tables_to_themselves() {
    assert_single_parity(
        "subshell_table_isolation",
        r#"zmodload zsh/zle
bindkey -e; bindkey '^Xq' kept; zle -N kept; zstyle ':a' kept yes; autoload -U kept_fn
( bindkey '^Xq' lost; zle -D kept; zle -N lost; zstyle -d ':a'; zstyle ':b' lost yes
  unfunction kept_fn; autoload -U lost_fn
  bindkey '^Xq'; print -r -- ${+widgets[kept]} ${+widgets[lost]} ${+functions[kept_fn]}; zstyle -L )
bindkey '^Xq'; print -r -- ${+widgets[kept]} ${+widgets[lost]} ${+functions[kept_fn]} ${+functions[lost_fn]}
zstyle -L"#,
    );
}

#[test]
fn diff_prompt_and_pwd_keep_the_path_through_a_symbolic_link() {
    assert_single_parity(
        "prompt_logical_directory",
        r#"d=$(mktemp -d); mkdir -p $d/real/sub; ln -s real $d/link; cd $d/link
print -P '%1/ %1~ %1d'; print ${PWD:t}; cd sub; print -P '%2/'; cd -P ..; print -P '%1/'
HOME=$d; cd $d/link/sub; print -P '%~'; rm -rf $d"#,
    );
}

#[test]
fn diff_trap_functions_run_for_every_signal() {
    assert_single_parity(
        "trap_functions",
        r#"for s in CONT URG IO VTALRM; do
  functions[TRAP$s]="print $s"; kill -$s $$
done"#,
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

/// Zsh knows the second names only on Linux.
#[cfg(target_os = "linux")]
#[test]
fn diff_trap_functions_and_trap_share_the_names_of_a_signal() {
    assert_single_parity(
        "trap_function_aliases",
        r#"TRAPIO() { print io $1 }; kill -IO $$
TRAPPOLL() { print poll $1 }; kill -IO $$; print ${(ok)functions}
trap 'print text' IO; kill -IO $$; print "[${(ok)functions}]"
TRAPCLD() { : }; TRAPIOT() { print iot $1 }; kill -ABRT $$; print ${(ok)functions}
trap - CHLD ABRT; print "[${(ok)functions}]""#,
    );
}

#[test]
fn diff_ksh_arrays_bare_name_is_one_element() {
    assert_single_parity(
        "ksh_arrays_bare_name",
        r#"setopt ksharrays
typeset -A h=(key value); a=(one three)
print -rl -- $h "$h" ${(k)h} ${(kv)h} ${#h} ${h:-z} ${h/val/VAL} $a ${#a} ${(k)a} ${h[@]} ${(k)h[@]} ${#h[@]} ${#a[@]}
alias -g only=alias
for name in options aliases parameters commands; do
  eval "x=(\$$name); print \$name \${#x[@]}; x=(\"\${(k)$name}\"); print \${#x[@]}"
done"#,
    );
}

/// Commands after `true|false`, each followed by a look at the statuses it left. Pipelines in blocks
/// and functions are missing, because Zsh itself treats them differently at the top level.
#[test]
fn diff_pipestatus_after_each_command() {
    for command in [
        "true",
        "x=1",
        "x=$(exit 3)",
        "[[ a = b ]]",
        "(( 0 ))",
        "typeset y=1",
        "x=1 true",
        "if true; then :; fi",
        "if false; then :; fi",
        "for i in 1 2; do true|false; done",
        "for i in; do :; done",
        "{ false; }",
        "case a in b) false;; esac",
        "(exit 4)",
        "f() { return 3; }; f",
        "! true",
        "while false; do :; done",
        "eval 'true|true|false'",
        "true && false",
        "f() { :; }",
    ] {
        assert_single_parity(
            command,
            &format!("true|false; {command}\nprint -r -- $pipestatus"),
        );
    }
}
