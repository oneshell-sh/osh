//! Deterministic `MockWorld` tests covering arithmetic, cond, and word/parameter expansion.

use osh_core::{DialectId, ExitStatus, NulFreeBytes, SmallBytes};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, AssignScope, BraceExpr, CaseFlag, CmdSubstMode, CondExpr,
    FlagText, HirUnit, ListOp, ParamExpand, ParamOp, ReplaceMode, SimpleCmd, SortFlag, Stmt,
    TildePrefix, TrimSide, WordExpr, WordPart, ZshModifier,
};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::{MockWorld, OpenFlags, OsWorld};
use smallvec::smallvec;

use crate::tests::{TestBuiltins, flags, lit_word, simple_words, span};
use crate::traits::{NoopBuiltins, NoopEvalHost};
use crate::vm::ShellVm;

#[test]
fn arith_int_float_pow_div_zero_arrays_and_dollar_plus() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_x = state.intern_str("x");
    let sym_f = state.intern_str("f");
    let sym_arr = state.intern_str("arr");
    let sym_cmd_ok = state.intern_str("$+commands[tool]");
    let sym_fn_ok = state.intern_str("$+functions[myfn]");
    let sym_bi_ok = state.intern_str("$+builtins[echo]");
    let sym_al_ok = state.intern_str("$+aliases[ll]");

    let policy = state.policy.clone();
    state
        .scopes
        .declare_local(sym_f, Some(Value::Float(1.5)), VarFlags::FLOAT)
        .unwrap();
    state
        .scopes
        .set_var(
            sym_arr,
            Value::DenseArray(vec![SmallBytes::from("10"), SmallBytes::from("25")]),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    let sym_ll = state.intern_str("ll");
    state
        .aliases_mut()
        .set_normal(sym_ll, SmallBytes::from("ls -l"));
    let sym_myfn = state.intern_str("myfn");
    let dummy_fn = HirUnit::new(DialectId::Zsh);
    state.functions_mut().define(
        sym_myfn,
        DialectId::Zsh,
        std::sync::Arc::new(dummy_fn),
        span(),
        None,
    );

    let mut world = MockWorld::new();
    world.add_dir("/bin");
    let tool_fd = world
        .open_fd(
            &NulFreeBytes::new("/bin/tool").unwrap(),
            OpenFlags::WRITE_TRUNC,
            0o755,
        )
        .unwrap();
    world.close_fd(tool_fd).unwrap();
    let sym_path = state.intern_str("PATH");
    state
        .scopes
        .set_var(
            sym_path,
            Value::Scalar(SmallBytes::from("/bin")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();

    // (( x = (2 ** 5) + arr[2] )) -> 32 + 25 = 57; (( f = f + 2 )) -> 3.5
    let mut unit = HirUnit::new(DialectId::Zsh);
    let a2 = unit.alloc_arith(ArithExpr::Int(2), span());
    let a5 = unit.alloc_arith(ArithExpr::Int(5), span());
    let pow = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Pow,
            lhs: a2,
            rhs: a5,
        },
        span(),
    );
    let idx2 = unit.alloc_arith(ArithExpr::Int(2), span());
    let arr2 = unit.alloc_arith(
        ArithExpr::Subscript {
            var: sym_arr,
            index: idx2,
        },
        span(),
    );
    let sum = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Add,
            lhs: pow,
            rhs: arr2,
        },
        span(),
    );
    let assign_x = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target: sym_x,
            index: None,
            value: sum,
        },
        span(),
    );
    let s1 = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: assign_x,
            redirs: smallvec![],
        },
        span(),
    );
    let af_add = unit.alloc_arith(ArithExpr::Int(2), span());
    let assign_f = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_f,
            index: None,
            value: af_add,
        },
        span(),
    );
    let s2 = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: assign_f,
            redirs: smallvec![],
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::List {
            first: s1,
            op: ListOp::Seq,
            second: s2,
        },
        span(),
    );
    unit.set_root(root);

    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state
            .scopes
            .get(sym_x, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(57))
    );
    assert_eq!(
        state
            .scopes
            .get(sym_f, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Float(3.5))
    );

    // Check $+commands, $+functions, $+builtins, $+aliases in arithmetic context.
    let mut plus_unit = HirUnit::new(DialectId::Zsh);
    let mut acc = plus_unit.alloc_arith(ArithExpr::Var(sym_cmd_ok), span());
    for sym in [sym_fn_ok, sym_bi_ok, sym_al_ok] {
        let rhs = plus_unit.alloc_arith(ArithExpr::Var(sym), span());
        acc = plus_unit.alloc_arith(
            ArithExpr::Binary {
                op: ArithBinOp::Add,
                lhs: acc,
                rhs,
            },
            span(),
        );
    }
    let sym_total = state.intern_str("plus_total");
    let assign_total = plus_unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target: sym_total,
            index: None,
            value: acc,
        },
        span(),
    );
    let proot = plus_unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: assign_total,
            redirs: smallvec![],
        },
        span(),
    );
    plus_unit.set_root(proot);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &plus_unit)
        .unwrap();
    assert_eq!(
        state
            .scopes
            .get(sym_total, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(4))
    );

    // Division by zero returns clean VmError::Runtime instead of panicking.
    let mut div0 = HirUnit::new(DialectId::Zsh);
    let lhs = div0.alloc_arith(ArithExpr::Int(10), span());
    let rhs = div0.alloc_arith(ArithExpr::Int(0), span());
    let expr = div0.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Div,
            lhs,
            rhs,
        },
        span(),
    );
    let droot = div0.alloc_stmt(
        Stmt::ArithCmd {
            expr,
            redirs: smallvec![],
        },
        span(),
    );
    div0.set_root(droot);
    let st = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &div0)
        .unwrap();
    assert_eq!(st, ExitStatus(2));
    assert!(String::from_utf8_lossy(world.stderr_bytes()).contains("division by zero"));
}

#[test]
fn cond_regex_glob_file_var_and_option_tests() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.add_file("/data/hello.txt", b"payload");
    world.add_dir("/data/sub");
    world.add_symlink("/data/link", "/data/hello.txt");

    let mut unit = HirUnit::new(DialectId::Zsh);
    let w_str = lit_word(&mut unit, "ver-42-beta");
    let w_re = lit_word(&mut unit, r"^ver-([0-9]+)-([a-z]+)$");
    let c_re = unit.alloc_cond(
        CondExpr::Binary {
            op: SmallBytes::from("=~"),
            lhs: w_str,
            rhs: w_re,
        },
        span(),
    );
    let w_file = lit_word(&mut unit, "/data/hello.txt");
    let c_file = unit.alloc_cond(
        CondExpr::Unary {
            op: SmallBytes::from("-f"),
            arg: w_file,
        },
        span(),
    );
    let w_opt = lit_word(&mut unit, "multios");
    let c_opt = unit.alloc_cond(
        CondExpr::Unary {
            op: SmallBytes::from("-o"),
            arg: w_opt,
        },
        span(),
    );
    let c_and1 = unit.alloc_cond(CondExpr::And(c_re, c_file), span());
    let c_and2 = unit.alloc_cond(CondExpr::And(c_and1, c_opt), span());
    let root = unit.alloc_stmt(
        Stmt::CondCmd {
            expr: c_and2,
            redirs: smallvec![],
        },
        span(),
    );
    unit.set_root(root);

    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );

    let sym_match_u = state.intern_str("MATCH");
    let sym_match_l = state.intern_str("match");
    let sym_rematch = state.intern_str("BASH_REMATCH");
    assert_eq!(
        state
            .scopes
            .get(sym_match_u, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Scalar(SmallBytes::from("ver-42-beta")))
    );
    assert_eq!(
        state
            .scopes
            .get(sym_match_l, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::DenseArray(vec![
            SmallBytes::from("42"),
            SmallBytes::from("beta")
        ]))
    );
    assert_eq!(
        state
            .scopes
            .get(sym_rematch, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::DenseArray(vec![
            SmallBytes::from("ver-42-beta"),
            SmallBytes::from("42"),
            SmallBytes::from("beta")
        ]))
    );
}

#[test]
fn expand_trim_replace_zsh_flags_braces_tilde_and_cmd_subst() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_s = state.intern_str("s");
    let sym_lines = state.intern_str("lines");
    let sym_home = state.intern_str("HOME");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_s,
            Value::Scalar(SmallBytes::from("foo_middle_baz")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(
            sym_lines,
            Value::Scalar(SmallBytes::from("beta\nalpha\nbeta\n")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(
            sym_home,
            Value::Scalar(SmallBytes::from("/home/tester")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();

    let mut unit = HirUnit::new(DialectId::Zsh);
    // echo ${s#foo_} ${s%_baz} ${(f)(u)(o)(U)lines} ~/{1..2} $(echo sub)
    let w_echo = lit_word(&mut unit, "echo");
    let p_foo = lit_word(&mut unit, "foo_");
    let w_trim_pre = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                op: ParamOp::Trim {
                    side: TrimSide::Prefix,
                    longest: false,
                    pattern: p_foo,
                },
                ..ParamExpand::named(sym_s)
            }))],
            concat_override: None,
        },
        span(),
    );
    let p_baz = lit_word(&mut unit, "_baz");
    let w_trim_suf = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                op: ParamOp::Trim {
                    side: TrimSide::Suffix,
                    longest: false,
                    pattern: p_baz,
                },
                ..ParamExpand::named(sym_s)
            }))],
            concat_override: None,
        },
        span(),
    );
    let w_flags = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                zsh_flags: flags(|f| {
                    f.split = Some(FlagText::literal("\n"));
                    f.unique = true;
                    f.sort = Some(SortFlag::default());
                    f.case = Some(CaseFlag::Upper);
                }),
                ..ParamExpand::named(sym_lines)
            }))],
            concat_override: None,
        },
        span(),
    );
    let w_tilde_brace = unit.alloc_word(
        WordExpr {
            parts: smallvec![
                WordPart::Tilde(TildePrefix::Home),
                WordPart::Literal {
                    bytes: SmallBytes::from("/"),
                    quoted: false,
                },
                WordPart::Brace(BraceExpr::IntSeq {
                    start: 1,
                    end: 2,
                    step: None,
                    pad_width: 0,
                }),
            ],
            concat_override: None,
        },
        span(),
    );
    let sub_cmd = simple_words(&mut unit, &["echo", "sub"]);
    let w_cmdsub = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::CmdSubst {
                body: sub_cmd,
                mode: CmdSubstMode::DollarParen,
            }],
            concat_override: None,
        },
        span(),
    );
    // Also test :t modifier and replace on /dir/file.tar.gz -> file.tar
    let sym_p = state.intern_str("p");
    state
        .scopes
        .set_var(
            sym_p,
            Value::Scalar(SmallBytes::from("/dir/file.tar.gz")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    let w_mod = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                modifiers: smallvec![ZshModifier::Tail, ZshModifier::Root],
                ..ParamExpand::named(sym_p)
            }))],
            concat_override: None,
        },
        span(),
    );
    let rep_pat = lit_word(&mut unit, "_");
    let rep_val = lit_word(&mut unit, "-");
    let w_rep = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                op: ParamOp::Replace {
                    mode: ReplaceMode::All,
                    pattern: rep_pat,
                    replacement: rep_val,
                },
                ..ParamExpand::named(sym_s)
            }))],
            concat_override: None,
        },
        span(),
    );

    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![
                w_echo,
                w_trim_pre,
                w_trim_suf,
                w_flags,
                w_tilde_brace,
                w_cmdsub,
                w_mod,
                w_rep
            ],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();
    assert_eq!(
        std::str::from_utf8(world.stdout_bytes()).unwrap(),
        "middle_baz foo_middle ALPHA BETA /home/tester/1 /home/tester/2 sub file.tar foo-middle-baz\n"
    );
}

#[test]
fn proc_subst_tempfile_close_error_unlinks_closes_dirfd_and_registers_nothing() {
    use crate::error::VmError;
    use osh_hir::ProcSubstDir;

    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.add_dir("/tmp");
    const EIO: i32 = 5;
    let baseline_fds = world.open_fd_count();
    world.fail_next_file_close(EIO);

    let mut unit = HirUnit::new(DialectId::Zsh);
    let body = simple_words(&mut unit, &["echo", "payload"]);
    let w_echo = lit_word(&mut unit, "echo");
    let w_temp = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::ProcSubst {
                dir: ProcSubstDir::TempFile,
                body,
            }],
            concat_override: None,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_echo, w_temp],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let res = vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit);

    assert!(
        matches!(res, Err(VmError::Sys(err)) if err.errno() == EIO && err.context() == "close"),
        "expected EIO from close_fd, got {res:?}"
    );
    let tmp_entries = world
        .read_dir(&NulFreeBytes::new("/tmp").unwrap())
        .expect("read /tmp");
    assert!(
        tmp_entries.is_empty(),
        "tempfile should be unlinked immediately on close_fd error, found {tmp_entries:?}"
    );
    assert_eq!(
        world.open_fd_count(),
        baseline_fds,
        "both tempfile fd and dirfd must be closed on close_fd error"
    );
    assert!(
        vm.temp_file_scopes.is_empty(),
        "failed tempfile must not be registered in temp_file_scopes"
    );
    assert!(
        world.stdout_bytes().is_empty(),
        "consuming command must not run when =(..) fails"
    );
}

#[test]
fn proc_subst_tempfile_relative_cleanup_without_getcwd_and_across_chdir() {
    use crate::error::VmError;
    use crate::traits::{BuiltinDispatcher, EvalHost};
    use osh_hir::ProcSubstDir;

    struct InspectAndChdir {
        observed_leaf: Option<Vec<u8>>,
        inner: TestBuiltins,
    }

    impl BuiltinDispatcher<MockWorld> for InspectAndChdir {
        fn is_builtin(&self, name: &[u8], dialect: DialectId) -> bool {
            name == b"inspect_temp"
                || <TestBuiltins as BuiltinDispatcher<MockWorld>>::is_builtin(
                    &self.inner,
                    name,
                    dialect,
                )
        }
        fn is_special_builtin(&self, name: &[u8], dialect: DialectId) -> bool {
            <TestBuiltins as BuiltinDispatcher<MockWorld>>::is_special_builtin(
                &self.inner,
                name,
                dialect,
            )
        }
        fn run_builtin(
            &mut self,
            name: &[u8],
            args: &[SmallBytes],
            state: &mut ShellState,
            world: &mut MockWorld,
            host: &mut dyn EvalHost<MockWorld>,
        ) -> Result<ExitStatus, VmError> {
            if name != b"inspect_temp" {
                return self.inner.run_builtin(name, args, state, world, host);
            }
            let arg = args.first().expect("tempfile arg").as_bytes();
            assert!(
                arg.starts_with(b"sub/p"),
                "expected relative arg starting with sub/p, got {:?}",
                String::from_utf8_lossy(arg)
            );
            let leaf = arg.rsplit(|&b| b == b'/').next().expect("leaf").to_vec();
            let real_path = format!("/work/sub/{}", std::str::from_utf8(&leaf).unwrap());
            let fd = world
                .open_fd(
                    &NulFreeBytes::new(real_path.as_str()).unwrap(),
                    OpenFlags::READ_ONLY,
                    0,
                )
                .expect("open real tempfile");
            let mut buf = [0u8; 64];
            let n = world.read_fd(fd, &mut buf).expect("read tempfile");
            world.close_fd(fd).expect("close read fd");
            assert_eq!(&buf[..n], b"hello_dirfd\n");

            let decoy_path = format!("/elsewhere/sub/{}", std::str::from_utf8(&leaf).unwrap());
            world.add_file(decoy_path.as_bytes(), b"DECOY_KEEP".to_vec());
            world
                .chdir(&NulFreeBytes::new("/elsewhere").unwrap())
                .expect("chdir /elsewhere");
            self.observed_leaf = Some(leaf);
            Ok(ExitStatus::SUCCESS)
        }
    }

    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_tmpprefix = state.intern_str("TMPPREFIX");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_tmpprefix,
            Value::Scalar(SmallBytes::from("sub/p")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();

    let mut world = MockWorld::new();
    world.add_dir("/work/sub");
    world.add_dir("/elsewhere/sub");
    world
        .chdir(&NulFreeBytes::new("/work").unwrap())
        .expect("chdir /work");
    world.set_fail_getcwd(true);
    assert!(world.getcwd().is_err(), "getcwd fault injection active");
    let baseline_fds = world.open_fd_count();

    let mut unit = HirUnit::new(DialectId::Zsh);
    let body = simple_words(&mut unit, &["echo", "hello_dirfd"]);
    let w_cmd = lit_word(&mut unit, "inspect_temp");
    let w_temp = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::ProcSubst {
                dir: ProcSubstDir::TempFile,
                body,
            }],
            concat_override: None,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_cmd, w_temp],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut builtins = InspectAndChdir {
        observed_leaf: None,
        inner: TestBuiltins,
    };
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let st = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .expect("exec_hir succeeds without getcwd");
    assert_eq!(st, ExitStatus::SUCCESS);

    let leaf = builtins.observed_leaf.expect("observed leaf");
    let work_sub = world
        .read_dir(&NulFreeBytes::new("/work/sub").unwrap())
        .expect("read /work/sub");
    assert!(
        work_sub.is_empty(),
        "real tempfile in /work/sub must be unlinked via dirfd even when getcwd fails: {work_sub:?}"
    );
    let decoy = format!("/elsewhere/sub/{}", std::str::from_utf8(&leaf).unwrap());
    assert!(
        world
            .stat(&NulFreeBytes::new(decoy.as_str()).unwrap())
            .is_ok(),
        "decoy file in /elsewhere/sub must survive untouched"
    );
    assert_eq!(
        world.open_fd_count(),
        baseline_fds,
        "dirfd must be closed after tempfile cleanup"
    );
}
