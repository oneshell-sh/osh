use std::collections::HashMap;

use osh_core::{Fd, Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_frontend::{AliasLookup, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{
    ArithAssignOp, ArithExpr, AssignRhs, AssignScope, AssignTarget, BraceExpr, CaseTerminator,
    CmdSubstMode, CondExpr, FlagText, GlobPart, HereDocBody, HirUnit, ListOp, LoopStmt, OpenMode,
    ParamOp, ParamTarget, ProcSubstDir, RedirFd, RedirKind, SortFlag, SpecialParam, Stmt,
    Subscript, TildePrefix, WordPart, ZshFlags, ZshGlobQualifier, ZshModifier, format_hir,
    verify_hir,
};

use crate::{ZshFrontend, parse_zsh_all};

struct MapAliases {
    normal: HashMap<Vec<u8>, Vec<u8>>,
    global: HashMap<Vec<u8>, Vec<u8>>,
}

impl AliasLookup for MapAliases {
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.normal.get(name).map(Vec::as_slice)
    }

    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.global.get(name).map(Vec::as_slice)
    }

    fn lookup_suffix(&self, _ext: &[u8]) -> Option<&[u8]> {
        None
    }

    fn fingerprint(&self) -> u64 {
        (self.normal.len() as u64) << 32 | (self.global.len() as u64)
    }
}

fn parse_one(src: &[u8]) -> (HirUnit, Interner) {
    let mut interner = Interner::new();
    let opts = SyntaxOptions::default();
    let view = SyntaxView::with_options(&opts);
    let units = parse_zsh_all(src, SourceId(0), &view, &mut interner).expect("parse succeeds");
    assert_eq!(
        units.len(),
        1,
        "expected 1 unit for {:?}",
        String::from_utf8_lossy(src)
    );
    assert_eq!(verify_hir(&units[0]), Ok(()));
    (units.into_iter().next().unwrap(), interner)
}

#[test]
fn parses_arithmetic_command_and_precedence() {
    let (unit, interner) = parse_one(b"(( i += 1 ))\n");
    let Stmt::ArithCmd { expr, redirs } = &unit.stmt(unit.root).unwrap().0 else {
        panic!("expected ArithCmd");
    };
    assert!(redirs.is_empty());
    let ArithExpr::Assign {
        op: ArithAssignOp::AddAssign,
        target,
        index: None,
        value,
    } = &unit.arith(*expr).unwrap().0
    else {
        panic!("expected i += 1");
    };
    assert_eq!(interner.resolve(*target), b"i");
    assert_eq!(unit.arith(*value).unwrap().0, ArithExpr::Int(1));

    let (radix_unit, _) = parse_one(b"(( a[1] = 16#ff + 0x10 + 010 + 2**3**2, b++ ))");
    assert_eq!(verify_hir(&radix_unit), Ok(()));
    let (float_unit, _) = parse_one(b"(( x = 3.14 + 1e2 ? -1 : ~0 ))");
    assert_eq!(verify_hir(&float_unit), Ok(()));
}

#[test]
fn parses_parameter_expansions_trim_flags_nested_and_modifiers() {
    let (u1, interner1) = parse_one(b"print ${s#foo} ${x%_baz} ${y##a*} ${z%%*b}");
    let formatted = format_hir(&u1, &interner1);
    assert!(formatted.contains(":trim(prefix,longest=false)"));
    assert!(formatted.contains(":trim(suffix,longest=false)"));
    assert!(formatted.contains(":trim(prefix,longest=true)"));
    assert!(formatted.contains(":trim(suffix,longest=true)"));

    let (u2, _) = parse_one(b"lines=(${(f)$(<file)})\n");
    let Stmt::Simple(cmd) = &u2.stmt(u2.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(cmd.assigns.len(), 1);
    let AssignRhs::Array(items) = &cmd.assigns[0].rhs else {
        panic!("expected array rhs");
    };
    let osh_hir::ArrayInitItem::Value(wid) = items[0] else {
        panic!("expected array value");
    };
    let WordPart::Param(param) = &u2.word(wid).unwrap().0.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(param.flags().split, Some(FlagText::literal("\n")));
    let ParamOp::Default { word: inner_w, .. } = param.op else {
        panic!("expected embedded cmd subst in Default");
    };
    let WordPart::CmdSubst { body, mode } = &u2.word(inner_w).unwrap().0.parts[0] else {
        panic!("expected CmdSubst");
    };
    assert_eq!(*mode, CmdSubstMode::DollarParen);
    let Stmt::Simple(inner_cmd) = &u2.stmt(*body).unwrap().0 else {
        panic!("expected Simple inside $(<file)");
    };
    assert_eq!(inner_cmd.redirs.len(), 1);
    assert!(matches!(
        u2.redir(inner_cmd.redirs[0]).unwrap().0.kind,
        RedirKind::File {
            mode: OpenMode::Read,
            ..
        }
    ));

    let (u3, _) = parse_one(
        b"echo ${(s:,:uo)arr[1,3]} ${+foo} ${#bar} ${=baz} ${~pat} ${^rc} ${${(L)p}:h:t}",
    );
    let Stmt::Simple(cmd3) = &u3.stmt(u3.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::Param(p0) = &u3.word(cmd3.args[1]).unwrap().0.parts[0] else {
        panic!("expected Param");
    };
    assert_eq!(
        *p0.flags(),
        ZshFlags {
            split: Some(FlagText::literal(",")),
            unique: true,
            sort: Some(SortFlag::default()),
            ..ZshFlags::default()
        }
    );
    assert!(matches!(p0.subscript, Some(Subscript::Slice { .. })));

    let WordPart::Param(p_nested) = &u3.word(cmd3.args[7]).unwrap().0.parts[0] else {
        panic!("expected nested param");
    };
    assert!(matches!(p_nested.target, ParamTarget::Nested(_)));
    assert_eq!(
        p_nested.modifiers.as_slice(),
        &[ZshModifier::Head, ZshModifier::Tail]
    );
}

#[test]
fn parses_words_quotes_ansi_c_tilde_globs_braces_and_substitutions() {
    let (u, _) = parse_one(b"echo 'raw' $'a\\nb\\x41\\u0042\\0103' \"hi $name $(echo $(pwd))\" `date` $((1+2)) ~/src ~+ ~- *.rs(.) {a,b} {01..10..2} {a..z} <(ls) >(cat) =(echo x)");
    let Stmt::Simple(cmd) = &u.stmt(u.root).unwrap().0 else {
        panic!("expected Simple");
    };
    // ANSI-C literal: `\0103` consumes at most 3 octal digits (`\010` = 0x08) then literal `'3'`.
    assert_eq!(
        u.word(cmd.args[2]).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("a\nbAB\x083"),
            quoted: true,
        }
    );
    // Tilde
    assert_eq!(
        u.word(cmd.args[6]).unwrap().0.parts[0],
        WordPart::Tilde(TildePrefix::Home)
    );
    assert_eq!(
        u.word(cmd.args[7]).unwrap().0.parts[0],
        WordPart::Tilde(TildePrefix::Pwd)
    );
    assert_eq!(
        u.word(cmd.args[8]).unwrap().0.parts[0],
        WordPart::Tilde(TildePrefix::OldPwd)
    );
    // Glob + qualifier
    let glob_parts = &u.word(cmd.args[9]).unwrap().0.parts;
    assert!(matches!(glob_parts[0], WordPart::Glob(GlobPart::Star)));
    assert!(matches!(
        glob_parts.last(),
        Some(WordPart::Glob(GlobPart::ZshQualifiers(q))) if q.as_slice() == [ZshGlobQualifier::PlainFile]
    ));
    // Braces
    assert!(matches!(
        &u.word(cmd.args[10]).unwrap().0.parts[0],
        WordPart::Brace(b) if matches!(b.as_ref(), BraceExpr::Alternation(_))
    ));
    assert_eq!(
        u.word(cmd.args[11]).unwrap().0.parts[0],
        WordPart::Brace(Box::new(BraceExpr::IntSeq {
            start: 1,
            end: 10,
            step: Some(2),
            pad_width: 2,
        }))
    );
    assert_eq!(
        u.word(cmd.args[12]).unwrap().0.parts[0],
        WordPart::Brace(Box::new(BraceExpr::CharSeq {
            start: 'a',
            end: 'z',
            step: None,
        }))
    );
    // Process substitutions
    assert!(matches!(
        u.word(cmd.args[13]).unwrap().0.parts[0],
        WordPart::ProcSubst {
            dir: ProcSubstDir::ReadFrom,
            ..
        }
    ));
    assert!(matches!(
        u.word(cmd.args[14]).unwrap().0.parts[0],
        WordPart::ProcSubst {
            dir: ProcSubstDir::WriteTo,
            ..
        }
    ));
    assert!(matches!(
        u.word(cmd.args[15]).unwrap().0.parts[0],
        WordPart::ProcSubst {
            dir: ProcSubstDir::TempFile,
            ..
        }
    ));
}

#[test]
fn parses_heredocs_fifo_quoted_and_expanded() {
    let src = b"cat <<EOF <<- 'END'\nhello $user\nEOF\n\tliteral $not_expanded\n\tEND\n";
    let (unit, _) = parse_one(src);
    let Stmt::Simple(cmd) = &unit.stmt(unit.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(cmd.redirs.len(), 2);
    let r0 = &unit.redir(cmd.redirs[0]).unwrap().0;
    assert!(matches!(
        r0.kind,
        RedirKind::HereDoc {
            strip_tabs: false,
            body: HereDocBody::Expanded(_),
            ..
        }
    ));
    let r1 = &unit.redir(cmd.redirs[1]).unwrap().0;
    assert_eq!(
        r1.kind,
        RedirKind::HereDoc {
            strip_tabs: true,
            delimiter: SmallBytes::from("END"),
            body: HereDocBody::Literal(SmallBytes::from("literal $not_expanded\n")),
        }
    );
}

#[test]
fn parses_conditionals_regex_and_logical_ops() {
    let (u, _) = parse_one(b"[[ $a =~ ^foo(bar|baz)$ && ( -f /etc/hosts || ! $b -eq 3 ) ]]");
    let Stmt::CondCmd { expr, .. } = &u.stmt(u.root).unwrap().0 else {
        panic!("expected CondCmd");
    };
    let CondExpr::And(lhs, rhs) = &u.cond(*expr).unwrap().0 else {
        panic!("expected And");
    };
    let CondExpr::Binary { op, .. } = &u.cond(*lhs).unwrap().0 else {
        panic!("expected Binary =~");
    };
    assert_eq!(op.as_bytes(), b"=~");
    assert!(matches!(u.cond(*rhs).unwrap().0, CondExpr::Or(_, _)));
}

#[test]
fn parses_try_always_anon_func_cfor_case_and_short_loops() {
    let (u_try, _) = parse_one(b"{ risky } always { cleanup }");
    assert!(matches!(
        u_try.stmt(u_try.root).unwrap().0,
        Stmt::TryAlways { .. }
    ));

    let (u_anon, _) = parse_one(b"() { echo $1 $2; } foo bar >out");
    let Stmt::AnonFunc { args, redirs, .. } = &u_anon.stmt(u_anon.root).unwrap().0 else {
        panic!("expected AnonFunc");
    };
    assert_eq!(args.len(), 2);
    assert_eq!(redirs.len(), 1);

    let (u_cfor, _) = parse_one(b"for (( i=0; i<10; i++ )); do (( sum += i )); done");
    assert!(matches!(
        u_cfor.stmt(u_cfor.root).unwrap().0,
        Stmt::Loop(LoopStmt::CFor {
            init: Some(_),
            cond: Some(_),
            step: Some(_),
            ..
        })
    ));

    let (u_empty_cfor, _) = parse_one(b"for ((;;)) { break; }");
    assert!(matches!(
        u_empty_cfor.stmt(u_empty_cfor.root).unwrap().0,
        Stmt::Loop(LoopStmt::CFor {
            init: None,
            cond: None,
            step: None,
            ..
        })
    ));

    let (u_case, _) = parse_one(b"case $x in a|b) echo 1;& c) echo 2;| *) echo 3;; esac");
    let Stmt::Case { arms, .. } = &u_case.stmt(u_case.root).unwrap().0 else {
        panic!("expected Case");
    };
    assert_eq!(arms.len(), 3);
    assert_eq!(arms[0].terminator, CaseTerminator::Fallthrough);
    assert_eq!(arms[1].terminator, CaseTerminator::ContinueTest);
    assert_eq!(arms[2].terminator, CaseTerminator::Break);

    let (u_short_for, _) = parse_one(b"for x (a b c) echo $x");
    assert!(matches!(
        u_short_for.stmt(u_short_for.root).unwrap().0,
        Stmt::Loop(LoopStmt::ForIn { items: Some(_), .. })
    ));

    let (u_short_if, _) = parse_one(b"if [[ -n $x ]] echo yes");
    assert!(matches!(
        u_short_if.stmt(u_short_if.root).unwrap().0,
        Stmt::If { .. }
    ));

    let (u_short_while, _) = parse_one(b"while (( i < 3 )) (( i++ ))");
    assert!(matches!(
        u_short_while.stmt(u_short_while.root).unwrap().0,
        Stmt::Loop(LoopStmt::While { .. })
    ));

    let (u_repeat, _) = parse_one(b"repeat 3 echo hi");
    assert!(matches!(
        u_repeat.stmt(u_repeat.root).unwrap().0,
        Stmt::Loop(LoopStmt::Repeat { .. })
    ));
}

#[test]
fn parses_pipelines_redirs_assignments_and_multi_name_funcdef() {
    let (u_pipe, _) = parse_one(b"time ! cmd1 |& cmd2 | cmd3 && echo ok || echo fail &");
    let Stmt::List {
        op: ListOp::Async, ..
    } = &u_pipe.stmt(u_pipe.root).unwrap().0
    else {
        panic!("expected Async list");
    };

    let (u_redir, interner) = parse_one(b"FOO=1 BAR+=2 arr[1]=x cmd {fd}>out 2>&1 &>>log <<<'hi'");
    let Stmt::Simple(cmd) = &u_redir.stmt(u_redir.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(cmd.assigns.len(), 3);
    assert_eq!(cmd.assigns[0].scope, AssignScope::EnvPrefix);
    assert!(cmd.assigns[1].append);
    assert!(matches!(
        cmd.assigns[2].target,
        AssignTarget::Subscript { .. }
    ));
    assert_eq!(cmd.redirs.len(), 4);
    assert_eq!(
        u_redir.redir(cmd.redirs[0]).unwrap().0.fd,
        RedirFd::VarAlloc(interner.lookup(b"fd").unwrap())
    );
    assert_eq!(
        u_redir.redir(cmd.redirs[1]).unwrap().0.fd,
        RedirFd::Explicit(Fd::STDERR)
    );
    let (u_sp, i_sp) = parse_one(b"exec {_fd} </dev/null");
    let Stmt::Simple(sp_cmd) = &u_sp.stmt(u_sp.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(sp_cmd.redirs.len(), 1);
    assert_eq!(
        u_sp.redir(sp_cmd.redirs[0]).unwrap().0.fd,
        RedirFd::VarAlloc(i_sp.lookup(b"_fd").unwrap())
    );
    let (u_sp2, i_sp2) = parse_one(b"echo {a} >/dev/null");
    let Stmt::Simple(sp2_cmd) = &u_sp2.stmt(u_sp2.root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(sp2_cmd.redirs.len(), 1);
    assert_eq!(
        u_sp2.redir(sp2_cmd.redirs[0]).unwrap().0.fd,
        RedirFd::VarAlloc(i_sp2.lookup(b"a").unwrap())
    );

    let (u_fn, _) = parse_one(b"f g () { echo $0; }");
    let Stmt::FuncDef { names, .. } = &u_fn.stmt(u_fn.root).unwrap().0 else {
        panic!("expected FuncDef");
    };
    assert_eq!(names.len(), 2);

    let (u_special, _) = parse_one(b"echo $? $$ $! $# $@ $* $- $0 $1");
    let Stmt::Simple(scmd) = &u_special.stmt(u_special.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::Param(p) = &u_special.word(scmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected $?");
    };
    assert_eq!(p.target, ParamTarget::Special(SpecialParam::Status));
}

#[test]
fn alias_expansion_with_global_chaining_and_cycle_guard() {
    let mut normal = HashMap::new();
    normal.insert(b"ll".to_vec(), b"ls -la".to_vec());
    normal.insert(b"ls".to_vec(), b"ls --color=auto".to_vec());
    normal.insert(b"a".to_vec(), b"b".to_vec());
    normal.insert(b"b".to_vec(), b"a".to_vec());
    normal.insert(b"sudo".to_vec(), b"sudo ".to_vec());

    let mut global = HashMap::new();
    global.insert(b"G".to_vec(), b"| grep foo".to_vec());

    let aliases = MapAliases { normal, global };
    let opts = SyntaxOptions::default();
    let view = SyntaxView::new(&opts, &aliases);
    let mut interner = Interner::new();

    // Self-recursive + global alias expansion terminates cleanly.
    let units = parse_zsh_all(b"ll G\na\nsudo ll\n", SourceId(1), &view, &mut interner)
        .expect("alias expansion succeeds");
    assert_eq!(units.len(), 3);
    for u in &units {
        assert_eq!(verify_hir(u), Ok(()));
    }

    // Unit 0: `ls --color=auto -la | grep foo`
    assert!(matches!(
        units[0].stmt(units[0].root).unwrap().0,
        Stmt::Pipeline { .. }
    ));

    // Unit 1: mutual recursion `a -> b -> a` terminates as command `a`
    let fmt1 = format_hir(&units[1], &interner);
    assert!(fmt1.contains("(lit \"a\")"));

    // Unit 2: trailing space on `sudo ` expands next word `ll` -> `ls --color=auto -la`
    let fmt2 = format_hir(&units[2], &interner);
    assert!(fmt2.contains("\"sudo\""));
    assert!(fmt2.contains("\"ls\""));
    assert!(fmt2.contains("\"--color=auto\""));
    assert!(fmt2.contains("\"-la\""));
}

#[test]
fn incremental_frontend_and_syntax_errors() {
    let frontend = ZshFrontend::new();
    let opts = SyntaxOptions::default();
    let view = SyntaxView::with_options(&opts);
    let mut interner = Interner::new();
    let mut cursor = SourceCursor::new(SourceId(2), b"# comment\n\necho 1\necho 2\n");

    let u1 = frontend
        .parse_next_unit(&mut cursor, &view, &mut interner)
        .unwrap()
        .expect("first unit");
    assert_eq!(verify_hir(&u1), Ok(()));
    let u2 = frontend
        .parse_next_unit(&mut cursor, &view, &mut interner)
        .unwrap()
        .expect("second unit");
    assert_eq!(verify_hir(&u2), Ok(()));
    assert_eq!(
        frontend
            .parse_next_unit(&mut cursor, &view, &mut interner)
            .unwrap(),
        None
    );

    // Unterminated quote produces Diagnostic error, not panic.
    let err = parse_zsh_all(b"echo 'unterminated", SourceId(3), &view, &mut interner)
        .expect_err("expected syntax error");
    assert!(err.message.contains("unterminated"));
}

#[test]
fn parses_rc_quotes_ksh_glob_nested_subshell_and_full_param_ops() {
    let opts = SyntaxOptions {
        rc_quotes: true,
        ksh_glob: true,
        ..SyntaxOptions::default()
    };
    let view = SyntaxView::with_options(&opts);
    let mut interner = Interner::new();

    let units = parse_zsh_all(
        b"echo 'it''s' +(foo|bar) !(baz) \\\n  ${a:-def} ${b:=x} ${c:?err} ${d:+alt} ${e//old/new} ${f/#p/r} ${g/%s/r} ${!arr[@]} ${p:r:e:l:u:q:Q:gs/a/b/}\n",
        SourceId(4),
        &view,
        &mut interner,
    )
    .expect("parse succeeds");
    assert_eq!(units.len(), 1);
    assert_eq!(verify_hir(&units[0]), Ok(()));

    let Stmt::Simple(cmd) = &units[0].stmt(units[0].root).unwrap().0 else {
        panic!("expected Simple");
    };
    assert_eq!(
        units[0].word(cmd.args[1]).unwrap().0.parts[0],
        WordPart::Literal {
            bytes: SmallBytes::from("it's"),
            quoted: true,
        }
    );
    assert!(matches!(
        units[0].word(cmd.args[2]).unwrap().0.parts[0],
        WordPart::Glob(GlobPart::ExtGlob { .. })
    ));

    // Nested subshell `((echo a); echo b)` must NOT be misparsed as arithmetic `((...))`.
    let (u_sub, _) = parse_one(b"((echo a); echo b)\n");
    let Stmt::Subshell { body, .. } = &u_sub.stmt(u_sub.root).unwrap().0 else {
        panic!("expected outer Subshell");
    };
    let Stmt::List { first, .. } = &u_sub.stmt(*body).unwrap().0 else {
        panic!("expected List inside Subshell");
    };
    assert!(matches!(
        u_sub.stmt(*first).unwrap().0,
        Stmt::Subshell { .. }
    ));

    // Full if/elif/else/fi, until, select, function keyword, coproc, and keyed array literal.
    let (u_if, _) = parse_one(b"if true; then echo 1; elif false; then echo 2; else echo 3; fi");
    let Stmt::If {
        branches,
        else_body,
        ..
    } = &u_if.stmt(u_if.root).unwrap().0
    else {
        panic!("expected If");
    };
    assert_eq!(branches.len(), 2);
    assert!(else_body.is_some());

    let (u_kv, _) = parse_one(b"map=([a]=1 [b]=2)\n");
    let Stmt::Simple(kcmd) = &u_kv.stmt(u_kv.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let AssignRhs::Array(items) = &kcmd.assigns[0].rhs else {
        panic!("expected keyed Array");
    };
    assert_eq!(items.len(), 2);
    assert!(matches!(items[0], osh_hir::ArrayInitItem::Keyed { .. }));

    let (u_fn_kw, _) = parse_one(b"function greet { echo hi; }");
    assert!(matches!(
        u_fn_kw.stmt(u_fn_kw.root).unwrap().0,
        Stmt::FuncDef { .. }
    ));

    let (u_until, _) = parse_one(b"until false; do break; done");
    assert!(matches!(
        u_until.stmt(u_until.root).unwrap().0,
        Stmt::Loop(LoopStmt::Until { .. })
    ));

    let (u_select, _) = parse_one(b"select opt in a b; do echo $opt; done");
    assert!(matches!(
        u_select.stmt(u_select.root).unwrap().0,
        Stmt::Loop(LoopStmt::Select { .. })
    ));

    let (u_coproc, _) = parse_one(b"coproc cat");
    assert!(matches!(
        u_coproc.stmt(u_coproc.root).unwrap().0,
        Stmt::Coproc { .. }
    ));
}

#[test]
fn dquoted_param_pattern_operators_and_exact_arith_subscript() {
    // 1. "${x##*: }" keeps unescaped `*` unquoted in the trim pattern.
    let (u_trim, _) = parse_one(br#"print "${x##*: }""#);
    let Stmt::Simple(cmd) = &u_trim.stmt(u_trim.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::DoubleQuoted(dq) = &u_trim.word(cmd.args[1]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted");
    };
    let WordPart::Param(p) = &dq[0] else {
        panic!("expected Param");
    };
    let osh_hir::ParamOp::Trim {
        side: osh_hir::TrimSide::Prefix,
        longest: true,
        pattern,
    } = p.op
    else {
        panic!("expected longest prefix Trim");
    };
    assert!(matches!(
        &u_trim.word(pattern).unwrap().0.parts[0],
        WordPart::Literal { bytes, quoted: false } if bytes.as_bytes() == b"*: "
    ));

    // 2. "${x##\*}" and "${x##"*"}" and "${x##'*'}" mark `*` as quoted literal.
    for src in [&br#"print "${x##\*}""#[..], &br#"print "${x##'*'}""#[..]] {
        let (u, _) = parse_one(src);
        let Stmt::Simple(c) = &u.stmt(u.root).unwrap().0 else {
            panic!("expected Simple");
        };
        let WordPart::DoubleQuoted(dq) = &u.word(c.args[1]).unwrap().0.parts[0] else {
            panic!("expected DoubleQuoted");
        };
        let WordPart::Param(p) = &dq[0] else {
            panic!("expected Param");
        };
        let osh_hir::ParamOp::Trim { pattern, .. } = p.op else {
            panic!("expected Trim");
        };
        assert!(matches!(
            &u.word(pattern).unwrap().0.parts[0],
            WordPart::Literal { bytes, quoted: true } if bytes.as_bytes() == b"*"
        ));
    }

    let (u_dq_star, _) = parse_one(br#"print "${x##"*"}""#);
    let Stmt::Simple(c) = &u_dq_star.stmt(u_dq_star.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::DoubleQuoted(dq) = &u_dq_star.word(c.args[1]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted");
    };
    let WordPart::Param(p) = &dq[0] else {
        panic!("expected Param");
    };
    let osh_hir::ParamOp::Trim { pattern, .. } = p.op else {
        panic!("expected Trim");
    };
    assert!(matches!(
        &u_dq_star.word(pattern).unwrap().0.parts[0],
        WordPart::DoubleQuoted(_)
    ));

    // 3. Default word "${u:-it's}" still keeps single quote literal and quoted.
    let (u_def, _) = parse_one(br#"print "${u:-it's}""#);
    let Stmt::Simple(c) = &u_def.stmt(u_def.root).unwrap().0 else {
        panic!("expected Simple");
    };
    let WordPart::DoubleQuoted(dq) = &u_def.word(c.args[1]).unwrap().0.parts[0] else {
        panic!("expected DoubleQuoted");
    };
    let WordPart::Param(p) = &dq[0] else {
        panic!("expected Param");
    };
    let osh_hir::ParamOp::Default { word, .. } = p.op else {
        panic!("expected Default");
    };
    assert!(matches!(
        &u_def.word(word).unwrap().0.parts[0],
        WordPart::Literal { bytes, quoted: true } if bytes.as_bytes() == b"it's"
    ));

    // 4. Arithmetic assignment with exact subscript flag `(( num[(e)k] += 5 ))` parses as Assign.
    let (u_arith, _) = parse_one(b"(( num[(e)k] += 5 ))");
    let Stmt::ArithCmd { expr: aid, .. } = &u_arith.stmt(u_arith.root).unwrap().0 else {
        panic!("expected ArithCmd");
    };
    assert!(matches!(
        u_arith.arith(*aid).unwrap().0,
        osh_hir::ArithExpr::Assign {
            op: osh_hir::ArithAssignOp::AddAssign,
            index: Some(_),
            ..
        }
    ));
}
