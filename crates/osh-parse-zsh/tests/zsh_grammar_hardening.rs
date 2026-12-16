use osh_core::{Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_frontend::SyntaxView;
use osh_hir::{
    AssignRhs, AssignScope, CmdSubstMode, CondExpr, HirUnit, ListOp, LoopStmt, OpenMode, ParamOp,
    ParamTarget, ProcSubstDir, RedirKind, Stmt, Subscript, WordPart, ZshParamFlag, verify_hir,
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
