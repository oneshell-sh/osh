use osh_core::{Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_frontend::SyntaxView;
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, BlockScopeKind, BraceExpr, CmdSubstMode, CondExpr,
    HirUnit, ListOp, LoopStmt, OpenMode, ParamOp, ParamTarget, ProcSubstDir, RedirKind,
    SpecialParam, Stmt, Subscript, TildePrefix, TrimSide, WordPart, ZshParamFlag, verify_hir,
};
use osh_parse_zsh::parse_zsh_all;

fn parse_ok(src: &[u8]) -> (Vec<HirUnit>, Interner) {
    let mut interner = Interner::new();
    let opts = SyntaxOptions::default();
    let view = SyntaxView::with_options(&opts);
    let units = parse_zsh_all(src, SourceId(0), &view, &mut interner).unwrap_or_else(|e| {
        panic!(
            "expected parse success for {:?}, got: {}",
            String::from_utf8_lossy(src),
            e.message
        )
    });
    assert!(!units.is_empty(), "expected at least one unit");
    for u in &units {
        assert_eq!(verify_hir(u), Ok(()));
    }
    (units, interner)
}

fn parse_one(src: &[u8]) -> (HirUnit, Interner) {
    let (units, interner) = parse_ok(src);
    assert_eq!(units.len(), 1);
    (units.into_iter().next().unwrap(), interner)
}

#[test]
fn ansi_c_octal_escapes_consume_at_most_three_digits_total() {
    let (u, _) = parse_one(b"print -r $'\\0103' $'\\103' $'\\010' $'\\07' $'\\0' $'\\0077'\n");
    let Stmt::Simple(cmd) = &u.stmt(u.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let expected: [&[u8]; 6] = [
        b"\x083", // \010 (0x08) + literal '3'
        b"C",     // \103 (0x43 = 'C')
        b"\x08",  // \010 (0x08)
        b"\x07",  // \07  (0x07)
        b"\x00",  // \0   (0x00)
        b"\x077", // \007 (0x07) + literal '7'
    ];
    for (idx, exp) in expected.iter().enumerate() {
        assert_eq!(
            u.word(cmd.args[idx + 2]).unwrap().0.parts[0],
            WordPart::Literal {
                bytes: SmallBytes::from_slice(exp),
                quoted: true,
            },
            "mismatch at octal test case {idx}"
        );
    }
}

#[test]
fn parses_conditionals_semicolon_patterns_ranges_and_completion_ops() {
    let snippets: &[&[u8]] = &[
        b"if [[ $1 = :* ]]; then echo ok; fi\n",
        b"if [[ -n $warnstr ]]; then echo ok; fi\n",
        b"if [[ $x == (foo|bar) ]]; then echo ok; fi\n",
        b"if [[ $line = (#b)([^$'\\n']##)($'\\n'*) ]]; then echo ok; fi\n",
        b"if [[ ( CURRENT -ne 2 || (-n $words[2] && $words[2] != <->) ) ]]; then echo ok; fi\n",
        b"if [[ -n $zfrglob || $pat != *[(|)#^]* ]]; then echo ok; fi\n",
        b"if [[ -n $1(#qmw+1N) ]]; then echo ok; fi\n",
        b"if [[ -prefix - ]]; then echo ok; fi\n",
        b"if [[ -prefix //(127.0.0.1|localhost)/ ]]; then echo ok; fi\n",
        b"if [[ -prefix 1 (f|ht)tp(|s):// ]]; then echo ok; fi\n",
        b"if [[ $CURRENT -eq ((offset+4)) ]] && [[ $CURRENT -gt (( argcount + 2 )) ]]; then echo ok; fi\n",
        b"if [[ $x == \\([' *:-']##\\)* ]]; then echo ok; fi\n",
        b"if [[ $a == on ]] && cmd -P '\\#'; then echo ok; fi\n",
        b"if (( ${+opts[-u]} )) || (( ${+opts[-l]} )); then echo ok; fi\n",
        b"if [[ ${#words[1]} -gt 0 ]] {\n  echo yes\n} else {\n  echo no\n}\n",
        b"if [[ $x == -* ]]; then; echo ok; fi\n",
    ];
    for src in snippets {
        let _ = parse_ok(src);
    }

    let (u, _) = parse_one(b"[[ $x == (foo|bar) ]]\n");
    let Stmt::CondCmd { expr, .. } = &u.stmt(u.root).unwrap().0 else {
        panic!("expected CondCmd");
    };
    let CondExpr::Binary { op, rhs, .. } = &u.cond(*expr).unwrap().0 else {
        panic!("expected Binary ==");
    };
    assert_eq!(op.as_bytes(), b"==");
    assert!(!u.word(*rhs).unwrap().0.parts.is_empty());
}

#[test]
fn parses_declaration_inline_array_literals_and_proc_subst_assign() {
    let (u_local, interner) = parse_one(b"local -a x=(1 2 3)\n");
    let Stmt::Simple(cmd) = &u_local.stmt(u_local.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(cmd.args.is_empty());
    assert_eq!(cmd.assigns.len(), 1);
    assert_eq!(cmd.assigns[0].scope, AssignScope::Local);
    assert!(matches!(cmd.assigns[0].rhs, AssignRhs::Array(ref v) if v.len() == 3));
    assert!(interner.lookup(b"x").is_some());

    let (u_assoc, _) = parse_one(b"typeset -A m=(k1 v1 k2 v2)\n");
    let Stmt::Simple(acmd) = &u_assoc.stmt(u_assoc.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(acmd.assigns[0].scope, AssignScope::Assoc);
    assert!(matches!(acmd.assigns[0].rhs, AssignRhs::Array(ref v) if v.len() == 4));

    // Mixed array and scalar arguments on the same declaration builtin.
    let (u_mixed, _) = parse_one(b"local words=(\"$words[@]\") CURRENT=$CURRENT\n");
    assert!(matches!(
        u_mixed.stmt(u_mixed.root).unwrap().0,
        Stmt::List {
            op: ListOp::Seq,
            ..
        }
    ));

    // Multi-line array literal, glob-group elements, qualifiers, and semicolon separators.
    let _ = parse_ok(
        b"local -ar pre=(- builtin eval)\n\
          trylist=( (#a$approx)\"$file\"(N) (../)#main.aap(N[-1]) )\n\
          oldp=( \"$1\"(Nmw+0) $1(#qmw+1N) )\n\
          attrs=(a;b c)\n",
    );

    // Temp-file process substitution on the RHS of a declaration assignment.
    let (u_proc, _) = parse_one(b"local tmpfile==(:)\n");
    let Stmt::Simple(pcmd) = &u_proc.stmt(u_proc.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(pcmd.args.len(), 2);
    let _ = parse_one(b"tmpfile==(:)\n");
    let (u_direct, _) = parse_one(b"tmpfile==(:)\n");
    let Stmt::Simple(dcmd) = &u_direct.stmt(u_direct.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let AssignRhs::Scalar(wid) = dcmd.assigns[0].rhs else {
        panic!("expected scalar rhs");
    };
    assert!(matches!(
        u_direct.word(wid).unwrap().0.parts[0],
        WordPart::ProcSubst {
            dir: ProcSubstDir::TempFile,
            ..
        }
    ));
}

#[test]
fn parses_zsh_param_flags_subscripts_slices_and_quoted_nested_expansions() {
    let (u_eval, _) = parse_one(b"print ${(e)var} ${var:1:3} ${@:2} ${var: -2:1}\n");
    let Stmt::Simple(cmd) = &u_eval.stmt(u_eval.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::Param(p_eval) = &u_eval.word(cmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(
        p_eval.zsh_flags.as_slice(),
        &[ZshParamFlag::Raw(SmallBytes::from("e"))]
    );
    let WordPart::Param(p_slice) = &u_eval.word(cmd.args[2]).unwrap().0.parts[0] else {
        panic!("expected Param slice");
    };
    assert!(matches!(
        p_slice.subscript,
        Some(Subscript::Slice { end: Some(_), .. })
    ));

    // Chained subscripts `${argv[opti][2]}` lower to nested ParamExpand.
    let (u_chain, _) = parse_one(b"opt=${argv[opti][2]}\n");
    let Stmt::Simple(ccmd) = &u_chain.stmt(u_chain.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let AssignRhs::Scalar(cwid) = ccmd.assigns[0].rhs else {
        panic!("expected scalar");
    };
    let WordPart::Param(cp) = &u_chain.word(cwid).unwrap().0.parts[0] else {
        panic!("expected Param");
    };
    assert!(matches!(cp.target, ParamTarget::Nested(_)));
    assert!(cp.subscript.is_some());

    // Real-world Zsh parameter syntax: quoted targets, subscript flags, filter/set ops,
    // double-quoted literal braces and apostrophes, empty target with padding flags.
    let snippets: &[&[u8]] = &[
        b"lines=(${(f)\"$(<$file)\"})\n",
        b"x=${(l:11:: :)} y=\"${(pl.COLUMNS..\\b.)}\"\n",
        b"x=${(s:):)foo}\n",
        b"p=(${${prune:#^pattern:*}##pattern:})\n",
        b"m=(${(M)arr:%<*>})\n",
        b"r=(${@:/(#b):(*)/\":_ra_comp ${(qqqq)match[1]}\"})\n",
        b"d=(${a:|b} ${a:*b} ${a:^b} ${a:^^b} ${x::=val})\n",
        b"k=(${arr[(r)pat]} ${arr[(I)*-(a|b)]} ${arr[(w)2]} ${arr[2,(i)pat]})\n",
        b"n=$opt_args[(i)(-d|--dir)]\n",
        b"args=($words[1,$(($first_opt - 1))] $words[$first_opt,-1])\n",
        b"pms=( ${pms:r:fs#/#::#} )\n",
        b"no_color=\"${base_prompt//(%K{[^\\\\\\}]#\\}|%k)/}\"\n",
        b"colors+=( \"($grp)=${c}=${${${${(%):-%F{$c\\}}#?\\[}%m}//:/;}\" )\n",
        b"msg=\"${1:-Hit enter or \\`q' to quit}\"\n",
        b"conns=( ${(@)tmp%%['[{']<->['}]']} )\n",
        b"p4info[${a// /_}]=\"${b## #}\"\n",
        b"msgs[$(( maxexports + 1 )),-1]=()\n",
    ];
    for src in snippets {
        let _ = parse_ok(src);
    }
}

#[test]
fn parses_zsh_arithmetic_extensions_and_subscripts() {
    let snippets: &[&[u8]] = &[
        b"(( $+commands[foo] ))\n",
        b"(( $+words[(r)-([DEXQ]|-(detail|query))] ))\n",
        b"(( my_date = $parse_new[time] ))\n",
        b"(( $#funcstack > _tags_level ))\n",
        b"(( ! $#* ))\n",
        b"(( i = words[(ib.i.)-m|--match] + 1 ))\n",
        b"pos=$(( words[(b:pos-1:I)$eofstr] ))\n",
        b"(( b >>= 1, c <<= 2 ))\n",
        b"(( ? ))\n",
        b"x=$(( [##8] 65 ))\n",
        b"x=$(( [##8] ##$PREFIX ))\n",
        b"(( hash += (hash << 5) + ##$chr ))\n",
        b"(( pri = #pri + 1 ))\n",
        b"(( ri = LINES * .${ri%%%} ))\n",
        b"t=$(( int(100*timeout_all + 0.5) ))\n",
        b"x=$(( 8#${MATCH[2,-1]} ))\n",
        b"x=$(( $_base $1 ))\n",
        b"x=$(( ${_defbase} ans ))\n",
        b"(( ${_line##\\>} = ${stack[1]} ))\n",
    ];
    for src in snippets {
        let _ = parse_ok(src);
    }
}

#[test]
fn parses_multivar_for_foreach_case_patterns_empty_redirs_and_anon_func() {
    // Multi-variable `for` and positional-parameter `for`.
    let (u_for, interner) = parse_one(b"for k v in a 1 b 2; do print $k $v; done\n");
    assert!(matches!(
        u_for.stmt(u_for.root).unwrap().0,
        Stmt::Loop(LoopStmt::ForIn {
            var,
            items: Some(ref items),
            ..
        }) if interner.resolve(var) == b"k" && items.len() == 4
    ));
    let _ = parse_ok(
        b"for k v (a 1 b 2) print $k $v\n\
          for 1; do echo $1; done\n\
          for 2 3 4 in \"$@[7,-1]\"; do echo $2 $3 $4; done\n\
          foreach c ($list); do echo $c; done\n\
          foreach opt (${=excludes[$long[i]]})\n  echo $opt\nend\n",
    );

    // Complex Zsh `case` patterns: glob groups, numeric ranges, spaces in `(...)`, `; in`, `($x)`.
    let _ = parse_ok(
        b"case $os in\n\
            (free|net|open)bsd*) echo bsd;;\n\
            freebsd<-12>.*|solaris2.<11->) echo old;;\n\
            (<1->|\\*) echo num;;\n\
            ((#b)([0-9a-f]##) ##(*)) echo hex;;\n\
            (''(x|exec) *) echo exec;;\n\
            (|empty) echo empty;;\n\
          esac\n\
          case $word; in a) echo a;; esac\n\
          case ($words[CURRENT]) in (?*' '*) echo two;; esac\n",
    );

    // Empty command redirection `< file` and fast file-read `$(<file)`.
    let (u_redir, _) = parse_one(b"< input.txt\n");
    let Stmt::Simple(rcmd) = &u_redir.stmt(u_redir.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(rcmd.args.is_empty());
    assert_eq!(rcmd.redirs.len(), 1);
    assert!(matches!(
        u_redir.redir(rcmd.redirs[0]).unwrap().0.kind,
        RedirKind::File {
            mode: OpenMode::Read,
            ..
        }
    ));

    let (u_fast, _) = parse_one(b"content=$(<input.txt)\n");
    let Stmt::Simple(fcmd) = &u_fast.stmt(u_fast.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let AssignRhs::Scalar(fwid) = fcmd.assigns[0].rhs else {
        panic!("expected scalar");
    };
    let WordPart::CmdSubst { body, mode } = &u_fast.word(fwid).unwrap().0.parts[0] else {
        panic!("expected CmdSubst");
    };
    assert_eq!(*mode, CmdSubstMode::DollarParen);
    let Stmt::Simple(inner) = &u_fast.stmt(*body).unwrap().0 else {
        panic!("expected Simple inside $(<input.txt)");
    };
    assert!(inner.args.is_empty());
    assert_eq!(inner.redirs.len(), 1);

    // Anonymous `function () { ... }`, disown followed by `;`, and glob qualifiers with `#q`.
    let _ = parse_ok(
        b"function () { echo $1; } arg1\n\
          function clipcopy() { cat | wl-copy &>/dev/null &|; }\n\
          print /tmp/.s.PGSQL.<->(#qN:e) # trailing comment\n",
    );

    // Ensure ParamOp::None on unbraced subscripted parameter works cleanly.
    let (u_unbr, _) = parse_one(b"print $arr[1]\n");
    let Stmt::Simple(ucmd) = &u_unbr.stmt(u_unbr.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::Param(up) = &u_unbr.word(ucmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected Param");
    };
    assert!(matches!(up.op, ParamOp::None));
    assert!(matches!(up.subscript, Some(Subscript::Index(_))));
}

#[test]
fn parses_zero_assignment_idiom_prompt_flag_and_anon_func() {
    // Plain `0=...` and `0+=...` lower to AssignTarget::Var("0").
    let (u_simple, interner) = parse_one(b"0=my_script\n");
    let Stmt::Simple(cmd) = &u_simple.stmt(u_simple.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(cmd.args.is_empty());
    assert_eq!(cmd.assigns.len(), 1);
    assert_eq!(cmd.assigns[0].scope, AssignScope::Default);
    assert!(!cmd.assigns[0].append);
    assert_eq!(
        cmd.assigns[0].target,
        AssignTarget::Var(interner.lookup(b"0").unwrap())
    );

    let (u_append, interner_app) = parse_one(b"0+=.zsh\n");
    let Stmt::Simple(acmd) = &u_append.stmt(u_append.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(acmd.args.is_empty());
    assert_eq!(acmd.assigns.len(), 1);
    assert!(acmd.assigns[0].append);
    assert_eq!(
        acmd.assigns[0].target,
        AssignTarget::Var(interner_app.lookup(b"0").unwrap())
    );

    // Non-identifier LHS mixing leading digits and letters remains a command word.
    let (u_bad, _) = parse_one(b"1a=foo\n");
    let Stmt::Simple(ncmd) = &u_bad.stmt(u_bad.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(ncmd.assigns.is_empty());
    assert_eq!(ncmd.args.len(), 1);

    // Zsh plugin standard idiom: `0=${${ZERO:-${0:#$ZSH_ARGZERO}}:-${(%):-%N}}`
    let (u_idiom, interner_id) = parse_one(b"0=${${ZERO:-${0:#$ZSH_ARGZERO}}:-${(%):-%N}}\n");
    let Stmt::Simple(icmd) = &u_idiom.stmt(u_idiom.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(icmd.args.is_empty());
    assert_eq!(icmd.assigns.len(), 1);
    assert_eq!(
        icmd.assigns[0].target,
        AssignTarget::Var(interner_id.lookup(b"0").unwrap())
    );
    let AssignRhs::Scalar(rhs_id) = icmd.assigns[0].rhs else {
        panic!("expected scalar RHS");
    };
    let WordPart::Param(outer) = &u_idiom.word(rhs_id).unwrap().0.parts[0] else {
        panic!("expected outer Param");
    };
    let ParamTarget::Nested(inner_zero) = &outer.target else {
        panic!("expected nested ZERO param");
    };
    assert_eq!(
        inner_zero.target,
        ParamTarget::Named(interner_id.lookup(b"ZERO").unwrap())
    );
    let ParamOp::Default {
        colon_null: true,
        word: arg0_trim_wid,
    } = inner_zero.op
    else {
        panic!("expected ZERO:-... Default op");
    };
    let WordPart::Param(arg0_trim) = &u_idiom.word(arg0_trim_wid).unwrap().0.parts[0] else {
        panic!("expected nested ${{0:#...}}");
    };
    assert_eq!(arg0_trim.target, ParamTarget::Special(SpecialParam::Arg0));
    assert!(
        arg0_trim
            .zsh_flags
            .contains(&ZshParamFlag::Raw(SmallBytes::from(":#")))
    );
    assert!(matches!(
        arg0_trim.op,
        ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            ..
        }
    ));

    let ParamOp::Default {
        colon_null: true,
        word: fallback_wid,
    } = outer.op
    else {
        panic!("expected outer :- fallback");
    };
    let WordPart::Param(pct_param) = &u_idiom.word(fallback_wid).unwrap().0.parts[0] else {
        panic!("expected ${{(%):-%N}}");
    };
    assert_eq!(
        pct_param.zsh_flags.as_slice(),
        &[ZshParamFlag::Raw(SmallBytes::from("%"))]
    );
    let ParamOp::Default {
        colon_null: true,
        word: pct_n_wid,
    } = pct_param.op
    else {
        panic!("expected :-%%N default op");
    };
    assert_eq!(
        u_idiom.word(pct_n_wid).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("%N"),
            quoted: false,
        }
    );

    // Double-quoted `${(%):-%N}` also preserves `(%)`.
    let (u_dq, _) = parse_one(b"print \"${(%):-%N}\"\n");
    let Stmt::Simple(dq_cmd) = &u_dq.stmt(u_dq.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::DoubleQuoted(dq_parts) = &u_dq.word(dq_cmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted");
    };
    let WordPart::Param(dq_param) = &dq_parts[0] else {
        panic!("expected Param inside DoubleQuoted");
    };
    assert_eq!(
        dq_param.zsh_flags.as_slice(),
        &[ZshParamFlag::Raw(SmallBytes::from("%"))]
    );

    // Anonymous functions with `0=...` inside.
    let (u_anon, interner_an) =
        parse_one(b"() { 0=${${ZERO:-${0:#$ZSH_ARGZERO}}:-${(%):-%N}}; echo ${0:A:h}; } arg1\n");
    let Stmt::AnonFunc { body, args, .. } = &u_anon.stmt(u_anon.root).unwrap().0 else {
        panic!("expected AnonFunc");
    };
    assert_eq!(args.len(), 1);
    let Stmt::Block { body: blk_body, .. } = &u_anon.stmt(*body).unwrap().0 else {
        panic!("expected Block");
    };
    let Stmt::List { first, .. } = &u_anon.stmt(*blk_body).unwrap().0 else {
        panic!("expected List");
    };
    let Stmt::Simple(first_cmd) = &u_anon.stmt(*first).unwrap().0 else {
        panic!("expected Simple assignment");
    };
    assert!(first_cmd.args.is_empty());
    assert_eq!(
        first_cmd.assigns[0].target,
        AssignTarget::Var(interner_an.lookup(b"0").unwrap())
    );
    let _ = parse_one(b"function () { 0=custom; print $0; }\n");
}

#[test]
fn parses_decl_scalar_no_glob_and_cond_v_subscript() {
    // `export FOO=*.bar` suppresses globbing and brace expansion on assignment RHS.
    let (u_exp, _) = parse_one(b"export FOO=*.bar PAT={a,b} DIR=~/sub VAL=$x*.baz\n");
    let Stmt::Simple(ecmd) = &u_exp.stmt(u_exp.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(ecmd.args.len(), 5);
    assert_eq!(
        u_exp.word(ecmd.args[1]).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("FOO=*.bar"),
            quoted: true,
        }
    );
    assert_eq!(
        u_exp.word(ecmd.args[2]).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("PAT={a,b}"),
            quoted: true,
        }
    );
    let WordPart::DoubleQuoted(dir_parts) = &u_exp.word(ecmd.args[3]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted for DIR=~/sub");
    };
    assert!(
        dir_parts
            .iter()
            .any(|p| matches!(p, WordPart::Tilde(TildePrefix::Home)))
    );
    let WordPart::DoubleQuoted(val_parts) = &u_exp.word(ecmd.args[4]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted for VAL=$x*.baz");
    };
    assert!(val_parts.iter().any(|p| matches!(p, WordPart::Param(_))));
    assert!(!val_parts.iter().any(|p| matches!(p, WordPart::Glob(_))));

    // `local tmpfile==(:)` preserves TempFile process substitution on the RHS.
    let (u_proc, _) = parse_one(b"local tmpfile==(:)\n");
    let Stmt::Simple(pcmd) = &u_proc.stmt(u_proc.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::DoubleQuoted(proc_parts) = &u_proc.word(pcmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted for local tmpfile==(:)");
    };
    assert!(proc_parts.iter().any(|p| matches!(
        p,
        WordPart::ProcSubst {
            dir: ProcSubstDir::TempFile,
            ..
        }
    )));

    // `[[ -v arr[key] ]]`, `[[ -v arr[$k] ]]`, and `[[ -v arr[!bang] ]]` avoid glob CharClass.
    let (u_v1, _) = parse_one(b"[[ -v arr[key] ]]\n");
    let Stmt::CondCmd { expr, .. } = &u_v1.stmt(u_v1.root).unwrap().0 else {
        panic!("expected CondCmd");
    };
    let CondExpr::Unary { op, arg } = &u_v1.cond(*expr).unwrap().0 else {
        panic!("expected Unary -v");
    };
    assert_eq!(op.as_bytes(), b"-v");
    assert_eq!(
        u_v1.word(*arg).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("arr[key]"),
            quoted: true,
        }
    );

    let (u_v2, _) = parse_one(b"[[ -v arr[$k] ]]\n");
    let Stmt::CondCmd { expr: expr2, .. } = &u_v2.stmt(u_v2.root).unwrap().0 else {
        panic!("expected CondCmd");
    };
    let CondExpr::Unary { arg: arg2, .. } = &u_v2.cond(*expr2).unwrap().0 else {
        panic!("expected Unary -v");
    };
    let parts2 = &u_v2.word(*arg2).unwrap().0.parts;
    assert!(parts2.iter().any(|p| matches!(p, WordPart::Param(_))));
    assert!(!parts2.iter().any(|p| matches!(p, WordPart::Glob(_))));

    let (u_v3, _) = parse_one(b"[[ -v arr[!bang] ]]\n");
    let Stmt::CondCmd { expr: expr3, .. } = &u_v3.stmt(u_v3.root).unwrap().0 else {
        panic!("expected CondCmd");
    };
    let CondExpr::Unary { arg: arg3, .. } = &u_v3.cond(*expr3).unwrap().0 else {
        panic!("expected Unary -v");
    };
    assert_eq!(
        u_v3.word(*arg3).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("arr[!bang]"),
            quoted: true,
        }
    );
}

#[test]
fn parses_plugin_hardening_braces_cmdsubst_case_and_nested_if() {
    // Quoted comma inside braces must NOT split as brace alternation.
    let (u_brace_lit, _) = parse_one(b"PROMPT=$'a'%D{\"%a %b %d, %H:%M\"}$'b'\n");
    let Stmt::Simple(bcmd) = &u_brace_lit.stmt(u_brace_lit.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let AssignRhs::Scalar(bwid) = bcmd.assigns[0].rhs else {
        panic!("expected scalar");
    };
    assert!(
        !u_brace_lit
            .word(bwid)
            .unwrap()
            .0
            .parts
            .iter()
            .any(|p| matches!(p, WordPart::Brace(_)))
    );

    // Unquoted comma alongside a quoted comma inside braces still forms a 2-arm alternation.
    let (u_brace_alt, _) = parse_one(b"echo {\"a,b\",c}\n");
    let Stmt::Simple(alt_cmd) = &u_brace_alt.stmt(u_brace_alt.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::Brace(BraceExpr::Alternation(alts)) =
        &u_brace_alt.word(alt_cmd.args[1]).unwrap().0.parts[0]
    else {
        panic!("expected BraceExpr::Alternation");
    };
    assert_eq!(alts.len(), 2);

    // `case ... esac` inside `$(...)` with bare `)`, optional `(pat)`, glob groups,
    // `[)]` char classes, literal `esac` arguments, and nested `case`.
    let case_snippets: &[&[u8]] = &[
        b"local x=$(\n  case \"${v:-}\" in\n  a) echo 1 ;;\n  *) echo 2 ;;\n  esac\n)\n",
        b"x=$(case $v in (a|b) echo 1;; (c|d)e) echo 2;; [)]) echo 3;; esac)\n",
        b"x=$(case $v in a) echo esac;; esac)\n",
        b"x=$(case $v in a) case $w in b) echo 1;; esac;; esac)\n",
        b"x=\"$(case $v in a) echo hi;; esac)\"\n",
    ];
    for src in case_snippets {
        let _ = parse_ok(src);
    }

    // Ksh extglob `*(case|in)` must NOT confuse plain paren matching with `case ... in`.
    let opts = SyntaxOptions {
        ksh_glob: true,
        ..SyntaxOptions::default()
    };
    let view = SyntaxView::with_options(&opts);
    let mut interner = Interner::new();
    let units = parse_zsh_all(b"echo *(case|in)\n", SourceId(0), &view, &mut interner)
        .expect("extglob *(case|in) parses");
    assert_eq!(units.len(), 1);
    assert_eq!(verify_hir(&units[0]), Ok(()));

    // Zsh `if <cond>` without `then` inside an enclosing compound construct.
    let nested_if_snippets: &[&[u8]] = &[
        b"f() {\n  if [[ $a -gt 0 ]]; then\n    echo 1\n  else\n    if ! [[ -n $b ]] && echo 2\n    local c=3\n  fi\n}\n",
        b"f() {\n  if [[ $a -gt 0 ]]; then\n    echo 1\n  else\n    if [[ -n $b ]] && echo 2\n    local c=3\n  fi\n}\n",
        b"f() { if true; echo hi; }\n",
        b"while false; do if true; echo hi; done\n",
    ];
    for src in nested_if_snippets {
        let _ = parse_ok(src);
    }

    // Top-level `if` without `then` must still fail with a syntax diagnostic.
    let default_opts = SyntaxOptions::default();
    let default_view = SyntaxView::with_options(&default_opts);
    let mut err_interner = Interner::new();
    let err = parse_zsh_all(
        b"if true; echo hi; fi\n",
        SourceId(0),
        &default_view,
        &mut err_interner,
    );
    assert!(err.is_err(), "expected top-level missing 'then' to fail");
}

#[test]
fn parses_empty_brace_fn_numeric_pos_assigns_and_len_filter() {
    let is_empty_block = |u: &HirUnit, id| {
        matches!(
            &u.stmt(id).unwrap().0,
            Stmt::Block { body: inner, scope: BlockScopeKind::Shared, .. }
                if matches!(u.stmt(*inner).unwrap().0, Stmt::Empty)
        )
    };
    for src in [
        b"_zsh_highlight_bind_widgets(){}\n".as_slice(),
        b"function foo {}\n",
        b"function bar() {}\n",
    ] {
        let (u, _) = parse_one(src);
        let Stmt::FuncDef { names, body, .. } = &u.stmt(u.root).unwrap().0 else {
            panic!("expected FuncDef");
        };
        assert_eq!(names.len(), 1);
        assert!(is_empty_block(&u, *body));
    }
    for src in [b"() {}\n".as_slice(), b"function () {}\n", b"function {}\n"] {
        let (u, _) = parse_one(src);
        let Stmt::AnonFunc { body, .. } = &u.stmt(u.root).unwrap().0 else {
            panic!("expected AnonFunc");
        };
        assert!(is_empty_block(&u, *body));
    }
    let (u_quoted, _) = parse_one(b"baz() \"{}\"\n");
    assert!(matches!(
        &u_quoted.stmt(u_quoted.root).unwrap().0,
        Stmt::FuncDef { body, .. } if matches!(u_quoted.stmt(*body).unwrap().0, Stmt::Simple(_))
    ));

    let (u_pos, int_p) = parse_one(b"1=foo; 4=0\n");
    let Stmt::List {
        first,
        op: ListOp::Seq,
        second,
    } = &u_pos.stmt(u_pos.root).unwrap().0
    else {
        panic!("expected Seq list");
    };
    for (stmt_id, expected) in [(*first, b"1".as_slice()), (*second, b"4".as_slice())] {
        let Stmt::Simple(cmd) = &u_pos.stmt(stmt_id).unwrap().0 else {
            panic!("expected Simple");
        };
        assert!(cmd.args.is_empty() && cmd.assigns.len() == 1);
        assert_eq!(
            cmd.assigns[0].target,
            AssignTarget::Var(int_p.lookup(expected).unwrap())
        );
    }
    let (u_app, int_a) = parse_one(b"12+=baz\n");
    let Stmt::Simple(acmd) = &u_app.stmt(u_app.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert!(acmd.args.is_empty() && acmd.assigns[0].append);
    assert_eq!(
        acmd.assigns[0].target,
        AssignTarget::Var(int_a.lookup(b"12").unwrap())
    );

    let (u_f, int_f) = parse_one(b"print ${#arr:#pat} ${(M)#functions:#_zsh_*}\n");
    let Stmt::Simple(fcmd) = &u_f.stmt(u_f.root).unwrap().0 else {
        panic!("expected Simple");
    };
    for (idx, var, flags) in [
        (1, b"arr".as_slice(), &["#", ":#"][..]),
        (2, b"functions".as_slice(), &["M", "#", ":#"][..]),
    ] {
        let WordPart::Param(p) = &u_f.word(fcmd.args[idx]).unwrap().0.parts[0] else {
            panic!("expected Param");
        };
        assert_eq!(p.target, ParamTarget::Named(int_f.lookup(var).unwrap()));
        let want: Vec<_> = flags
            .iter()
            .map(|s| ZshParamFlag::Raw(SmallBytes::from(*s)))
            .collect();
        assert_eq!(p.zsh_flags.as_slice(), want.as_slice());
        assert!(matches!(
            p.op,
            ParamOp::Trim { side: TrimSide::Prefix, longest: false, pattern }
                if !u_f.word(pattern).unwrap().0.parts.is_empty()
        ));
    }
}
