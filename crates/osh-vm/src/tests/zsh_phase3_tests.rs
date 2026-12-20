//! Phase 3 Wave B deterministic `MockWorld` unit tests covering Zsh 5.9.2 runtime semantics:
//! exact `-nt`/`-ot`/`-ef`, `0=` + `${(%):-%N}`, `export` non-globbing & `noglob`/`nocorrect`,
//! lazy special parameters, subscript pattern flags & array filtering, `$fpath` `autoload -Uz`,
//! and `zsh/mathfunc`.

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    ArithAssignOp, ArithExpr, AssignRhs, AssignScope, AssignTarget, Assignment, CondExpr, GlobPart,
    HirUnit, ParamExpand, ParamOp, ParamTarget, PromptFlag, SimpleCmd, SpecialParam, Stmt,
    WordExpr, WordId, WordPart,
};
use osh_state::{AutoloadSpec, ShellState, Value, VarFlags};
use osh_sys::{FsOps, MockWorld, OsWorld};
use smallvec::smallvec;

use crate::arith::{ArithVal, eval_math_func};
use crate::error::VmError;
use crate::expand::expand_prompt;
use crate::tests::{TestBuiltins, flags, lit_word, simple_words, span};
use crate::traits::{BuiltinDispatcher, EvalHost, NoopBuiltins, NoopEvalHost};
use crate::vm::ShellVm;

fn param_word(unit: &mut HirUnit, param: ParamExpand) -> WordId {
    unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(param))],
            concat_override: None,
        },
        span(),
    )
}

fn run_echo_words(
    state: &mut ShellState,
    world: &mut MockWorld,
    mut unit: HirUnit,
    words: Vec<WordId>,
) -> String {
    let mut args = smallvec![lit_word(&mut unit, "echo")];
    args.extend(words);
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args,
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);
    let before = world.stdout_bytes().len();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(state, world, &mut builtins, &mut host, &unit)
        .unwrap();
    let line = std::str::from_utf8(&world.stdout_bytes()[before..]).unwrap();
    line.trim_end_matches('\n').to_owned()
}

fn eval_cond_bin(
    state: &mut ShellState,
    world: &mut MockWorld,
    op: &str,
    l: &str,
    r: &str,
) -> bool {
    let mut unit = HirUnit::new(DialectId::Zsh);
    let lhs = lit_word(&mut unit, l);
    let rhs = lit_word(&mut unit, r);
    let cid = unit.alloc_cond(
        CondExpr::Binary {
            op: SmallBytes::from(op),
            lhs,
            rhs,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::CondCmd {
            expr: cid,
            redirs: smallvec![],
        },
        span(),
    );
    unit.set_root(root);
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(state, world, &mut builtins, &mut host, &unit)
        .unwrap()
        .is_success()
}

fn eval_cond_un(state: &mut ShellState, world: &mut MockWorld, op: &str, arg: &str) -> bool {
    let mut unit = HirUnit::new(DialectId::Zsh);
    let w = lit_word(&mut unit, arg);
    let cid = unit.alloc_cond(
        CondExpr::Unary {
            op: SmallBytes::from(op),
            arg: w,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::CondCmd {
            expr: cid,
            redirs: smallvec![],
        },
        span(),
    );
    unit.set_root(root);
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(state, world, &mut builtins, &mut host, &unit)
        .unwrap()
        .is_success()
}

#[test]
fn cond_exact_nt_ot_ef_owner_and_tty() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.set_ids(1000, 1000, 1000, 1000);
    world.add_file("/a", b"one");
    world.add_file("/b", b"two");
    world.add_file("/c", b"three");
    world.set_file_mtime("/a", 2000, 100);
    world.set_file_mtime("/b", 2000, 500);
    world.set_file_mtime("/c", 1500, 0);
    world.set_file_dev_ino("/a", 42, 777);
    world.set_file_dev_ino("/c", 42, 777);
    world.set_file_owner("/b", 2000, 2000);

    // Sub-second mtime comparison for -nt / -ot and Zsh missing-file semantics (false if either missing).
    assert!(eval_cond_bin(&mut state, &mut world, "-nt", "/b", "/a"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-nt", "/a", "/b"));
    assert!(eval_cond_bin(&mut state, &mut world, "-ot", "/a", "/b"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-ot", "/b", "/a"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-nt", "/a", "/none"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-nt", "/none", "/a"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-ot", "/none", "/a"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-ot", "/a", "/none"));
    let mut bash_state = ShellState::new(DialectId::Bash, false);
    assert!(eval_cond_bin(
        &mut bash_state,
        &mut world,
        "-nt",
        "/a",
        "/none"
    ));
    assert!(eval_cond_bin(
        &mut bash_state,
        &mut world,
        "-ot",
        "/none",
        "/a"
    ));

    // Exact dev+ino comparison for -ef.
    assert!(eval_cond_bin(&mut state, &mut world, "-ef", "/a", "/c"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-ef", "/a", "/b"));
    assert!(!eval_cond_bin(&mut state, &mut world, "-ef", "/a", "/none"));

    // Ownership (-O/-G) and TTY (-t).
    assert!(eval_cond_un(&mut state, &mut world, "-O", "/a"));
    assert!(!eval_cond_un(&mut state, &mut world, "-O", "/b"));
    assert!(eval_cond_un(&mut state, &mut world, "-G", "/a"));
    assert!(!eval_cond_un(&mut state, &mut world, "-G", "/b"));
    assert!(!eval_cond_un(&mut state, &mut world, "-t", "0"));
    world.set_tty(Fd::STDIN, "/dev/pts/3");
    assert!(eval_cond_un(&mut state, &mut world, "-t", "0"));
}

#[test]
fn arg0_assignment_and_prompt_expansion_flag() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    state.core.zsh_argzero = SmallBytes::from("/usr/bin/zsh");
    let sym_0 = state.intern_str("0");

    let mut unit = HirUnit::new(DialectId::Zsh);
    let rhs = lit_word(&mut unit, "/plugins/myplugin.zsh");
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_0),
                append: false,
                rhs: AssignRhs::Scalar(rhs),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    world.set_hostname("devbox.example.com");
    world.set_ids(1000, 1000, 1000, 1000);
    world.add_dir("/home/alice/proj");
    world
        .chdir(&NulFreeBytes::new("/home/alice/proj").unwrap())
        .unwrap();

    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();
    assert_eq!(state.core.arg0.as_bytes(), b"/plugins/myplugin.zsh");

    // Verify both `$0` and `${(%):-%N}` return updated `state.arg0`.
    let empty_sym = state.intern(b"");
    let mut punit = HirUnit::new(DialectId::Zsh);
    let w_arg0 = param_word(
        &mut punit,
        ParamExpand {
            target: ParamTarget::Special(SpecialParam::Arg0),
            ..ParamExpand::named(sym_0)
        },
    );
    let w_pct_n = lit_word(&mut punit, "%N");
    let w_prompt_n = param_word(
        &mut punit,
        ParamExpand {
            target: ParamTarget::Named(empty_sym),
            op: ParamOp::Default {
                colon_null: true,
                word: w_pct_n,
            },
            zsh_flags: flags(|f| f.prompt = Some(PromptFlag::Percent)),
            ..ParamExpand::named(empty_sym)
        },
    );
    assert_eq!(
        run_echo_words(&mut state, &mut world, punit, vec![w_arg0, w_prompt_n]),
        "/plugins/myplugin.zsh myplugin.zsh"
    );

    let policy = state.core.options;
    let sym_home = state.intern_str("HOME");
    let sym_user = state.intern_str("USER");
    state
        .core
        .scopes
        .set_var(
            sym_home,
            Value::Scalar(SmallBytes::from("/home/alice")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();
    state
        .core
        .scopes
        .set_var(
            sym_user,
            Value::Scalar(SmallBytes::from("alice")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();
    state.core.current_source_file = Some(SmallBytes::from("/etc/zshrc"));
    state.core.current_lineno = 42;
    state.core.last_status = ExitStatus::SUCCESS;

    let sym_term = state.intern_str("TERM");
    state
        .core
        .scopes
        .set_var(
            sym_term,
            Value::Scalar(SmallBytes::from("dumb")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();
    let plain = expand_prompt(
        b"%n@%m (%M) %~ %1~ %d %x:%i %? %# %% %Bhi%b %(?.ok.bad)",
        &state,
        &world,
    );
    assert_eq!(
        plain.as_bytes(),
        b"alice@devbox (devbox.example.com) ~/proj proj /home/alice/proj /etc/zshrc:42 0 % % hi ok"
    );

    state.core.interactive = true;
    state
        .core
        .scopes
        .set_var(
            sym_term,
            Value::Scalar(SmallBytes::from("xterm-256color")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();
    state.core.last_status = ExitStatus(1);
    world.set_ids(0, 0, 0, 0);
    let ansi = expand_prompt(b"%B%F{red}err%f%b %# %(?.ok.fail)", &state, &world);
    assert_eq!(ansi.as_bytes(), b"\x1b[1m\x1b[31merr\x1b[39m\x1b[0m # fail");
}

#[test]
fn export_glob_assign_suppression_and_noglob_nocorrect() {
    #[derive(Default)]
    struct CaptureBuiltins(Vec<SmallBytes>);

    impl<W: OsWorld> BuiltinDispatcher<W> for CaptureBuiltins {
        fn is_builtin(&self, name: &[u8], _dialect: DialectId) -> bool {
            matches!(name, b"export" | b"echo")
        }
        fn is_special_builtin(&self, _name: &[u8], _dialect: DialectId) -> bool {
            false
        }
        fn run_builtin(
            &mut self,
            _name: &[u8],
            args: &[SmallBytes],
            _state: &mut ShellState,
            _world: &mut W,
            _host: &mut dyn EvalHost<W>,
        ) -> Result<ExitStatus, VmError> {
            self.0 = args.to_vec();
            Ok(ExitStatus::SUCCESS)
        }
    }

    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.add_dir("/work");
    world.add_file("/work/a.rs", b"");
    world.chdir(&NulFreeBytes::new("/work").unwrap()).unwrap();

    // `export GOPRIVATE=*.byted.org` suppresses globbing when GLOB_ASSIGN is off.
    let mut unit = HirUnit::new(DialectId::Zsh);
    let w_export = lit_word(&mut unit, "export");
    let w_val = unit.alloc_word(
        WordExpr {
            parts: smallvec![
                WordPart::Literal {
                    bytes: SmallBytes::from("GOPRIVATE="),
                    quoted: false,
                },
                WordPart::Glob(GlobPart::Star),
                WordPart::Literal {
                    bytes: SmallBytes::from(".byted.org"),
                    quoted: false,
                },
            ],
            concat_override: None,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![w_export, w_val],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut builtins = CaptureBuiltins::default();
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(builtins.0, vec![SmallBytes::from("GOPRIVATE=*.byted.org")]);

    // `noglob nocorrect echo *.nomatch` suppresses globbing for the command's words.
    let mut ng = HirUnit::new(DialectId::Zsh);
    let w_ng = lit_word(&mut ng, "noglob");
    let w_nc = lit_word(&mut ng, "nocorrect");
    let w_echo = lit_word(&mut ng, "echo");
    let w_star = ng.alloc_word(
        WordExpr {
            parts: smallvec![
                WordPart::Glob(GlobPart::Star),
                WordPart::Literal {
                    bytes: SmallBytes::from(".nomatch"),
                    quoted: false,
                },
            ],
            concat_override: None,
        },
        span(),
    );
    let ng_root = ng.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![w_ng, w_nc, w_echo, w_star],
            redirs: smallvec![],
        }),
        span(),
    );
    ng.set_root(ng_root);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &ng)
        .unwrap();
    assert_eq!(builtins.0, vec![SmallBytes::from("*.nomatch")]);
}

#[test]
fn autoload_uz_loads_from_mock_fpath_and_invokes_with_args() {
    #[derive(Default)]
    struct MockAutoloadHost {
        eval_calls: usize,
    }

    impl EvalHost<MockWorld> for MockAutoloadHost {
        fn eval_bytes(
            &mut self,
            state: &mut ShellState,
            _world: &mut MockWorld,
            dialect: DialectId,
            source: &[u8],
        ) -> Result<ExitStatus, VmError> {
            self.eval_calls += 1;
            assert!(source.starts_with(b"function greet_fn {\n"));
            let sym_fn = state.intern_str("greet_fn");
            let sym_fs = state.intern_str("funcstack");
            let mut fn_unit = HirUnit::new(dialect);
            let w_echo = lit_word(&mut fn_unit, "echo");
            let w_hi = lit_word(&mut fn_unit, "hello");
            let w_p1 = param_word(
                &mut fn_unit,
                ParamExpand {
                    target: ParamTarget::Positional(1),
                    ..ParamExpand::named(sym_fn)
                },
            );
            let w_fs = param_word(&mut fn_unit, ParamExpand::named(sym_fs));
            let body = fn_unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: vec![],
                    args: smallvec![w_echo, w_hi, w_p1, w_fs],
                    redirs: smallvec![],
                }),
                span(),
            );
            fn_unit.set_root(body);
            state
                .functions_mut()
                .define(sym_fn, dialect, Arc::new(fn_unit), span(), None);
            Ok(ExitStatus::SUCCESS)
        }

        fn source_file(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _path: &SmallBytes,
            _dialect: Option<DialectId>,
            _args: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }

        fn exec_hir_unit(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _unit: &HirUnit,
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
    }

    let mut state = ShellState::new(DialectId::Zsh, false);
    state.core.fpath.push(SmallBytes::from("/mock/fpath"));
    let sym_greet = state.intern_str("greet_fn");
    state.session.autoloads.register(
        sym_greet,
        AutoloadSpec {
            unaliased: true,
            zsh_style: true,
            ..AutoloadSpec::default()
        },
    );

    let mut world = MockWorld::new();
    world.add_dir("/mock/fpath");
    world.add_file("/mock/fpath/greet_fn", b"echo hello $1 $funcstack\n");

    let mut unit = HirUnit::new(DialectId::Zsh);
    let call = simple_words(&mut unit, &["greet_fn", "world"]);
    unit.set_root(call);

    let mut builtins = TestBuiltins;
    let mut host = MockAutoloadHost::default();
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(host.eval_calls, 1);
    assert!(!state.session.autoloads.contains(sym_greet));
    assert_eq!(world.stdout_bytes(), b"hello world greet_fn\n");
    assert_eq!(
        state
            .core
            .functions
            .get(sym_greet)
            .and_then(|e| e.source_file.as_ref())
            .map(SmallBytes::as_bytes),
        Some(b"/mock/fpath/greet_fn".as_slice())
    );

    // Second invocation calls the loaded function directly without re-running `eval_bytes`.
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();
    assert_eq!(host.eval_calls, 1);
    assert_eq!(
        world.stdout_bytes(),
        b"hello world greet_fn\nhello world greet_fn\n"
    );
}

#[test]
fn zsh_mathfunc_direct_and_arith_word_evaluation() {
    assert_eq!(
        eval_math_func(b"abs", &[ArithVal::Int(-7)]).unwrap(),
        ArithVal::Int(7)
    );
    assert_eq!(
        eval_math_func(b"abs", &[ArithVal::Float(-3.25)]).unwrap(),
        ArithVal::Float(3.25)
    );
    assert_eq!(
        eval_math_func(b"int", &[ArithVal::Float(-3.9)]).unwrap(),
        ArithVal::Int(-3)
    );
    assert_eq!(
        eval_math_func(b"float", &[ArithVal::Int(5)]).unwrap(),
        ArithVal::Float(5.0)
    );
    assert_eq!(
        eval_math_func(b"sqrt", &[ArithVal::Int(16)]).unwrap(),
        ArithVal::Float(4.0)
    );
    assert_eq!(
        eval_math_func(b"sin", &[ArithVal::Float(0.0)]).unwrap(),
        ArithVal::Float(0.0)
    );
    assert_eq!(
        eval_math_func(b"cos", &[ArithVal::Float(0.0)]).unwrap(),
        ArithVal::Float(1.0)
    );
    assert_eq!(
        eval_math_func(b"tan", &[ArithVal::Float(0.0)]).unwrap(),
        ArithVal::Float(0.0)
    );
    assert_eq!(
        eval_math_func(b"log", &[ArithVal::Float(1.0)]).unwrap(),
        ArithVal::Float(0.0)
    );
    assert_eq!(
        eval_math_func(b"log10", &[ArithVal::Int(100)]).unwrap(),
        ArithVal::Float(2.0)
    );
    assert_eq!(
        eval_math_func(b"exp", &[ArithVal::Float(0.0)]).unwrap(),
        ArithVal::Float(1.0)
    );
    assert_eq!(
        eval_math_func(b"floor", &[ArithVal::Float(2.7)]).unwrap(),
        ArithVal::Float(2.0)
    );
    assert_eq!(
        eval_math_func(b"ceil", &[ArithVal::Float(2.1)]).unwrap(),
        ArithVal::Float(3.0)
    );
    assert_eq!(
        eval_math_func(b"rint", &[ArithVal::Float(2.5)]).unwrap(),
        ArithVal::Float(2.0)
    );
    assert_eq!(
        eval_math_func(b"rint", &[ArithVal::Float(3.5)]).unwrap(),
        ArithVal::Float(4.0)
    );
    assert!(matches!(
        eval_math_func(b"sqrt", &[ArithVal::Float(-1.0)]),
        Ok(ArithVal::Float(v)) if v.is_nan()
    ));

    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_x = state.intern_str("x");
    let sym_out = state.intern_str("out");
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym_x, Value::Integer(25), AssignScope::Default, &policy)
        .unwrap();
    state
        .core
        .scopes
        .declare_local(sym_out, None, VarFlags::empty())
        .unwrap();

    for (expr_str, expected) in [
        ("abs(int(-9.8))", Value::Integer(9)),
        ("sqrt(x)", Value::Float(5.0)),
    ] {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let w = lit_word(&mut unit, expr_str);
        let aw = unit.alloc_arith(ArithExpr::Word(w), span());
        let assign = unit.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::Assign,
                target: sym_out,
                index: None,
                value: aw,
            },
            span(),
        );
        let root = unit.alloc_stmt(
            Stmt::ArithCmd {
                expr: assign,
                redirs: smallvec![],
            },
            span(),
        );
        unit.set_root(root);

        let mut world = MockWorld::new();
        let mut builtins = NoopBuiltins;
        let mut host = NoopEvalHost;
        let mut vm = ShellVm::new(None);
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap();
        assert_eq!(
            state.core.scopes.get(sym_out).unwrap().value,
            Some(expected)
        );
    }
}

#[test]
fn numeric_positional_assignments_update_positional_params_not_scopes() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    state
        .core
        .scopes
        .set_positional_params(vec![SmallBytes::from("orig")]);
    let sym_0 = state.intern_str("0");
    let sym_1 = state.intern_str("1");
    let sym_2 = state.intern_str("2");
    let sym_3 = state.intern_str("3");

    let mut unit = HirUnit::new(DialectId::Zsh);
    let w0 = lit_word(&mut unit, "/new/arg0.zsh");
    let w1 = lit_word(&mut unit, "alpha");
    let w3 = lit_word(&mut unit, "gamma");
    let w2_app = lit_word(&mut unit, "_tail");
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![
                Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_0),
                    append: false,
                    rhs: AssignRhs::Scalar(w0),
                },
                Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_1),
                    append: false,
                    rhs: AssignRhs::Scalar(w1),
                },
                Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_3),
                    append: false,
                    rhs: AssignRhs::Scalar(w3),
                },
                Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_2),
                    append: true,
                    rhs: AssignRhs::Scalar(w2_app),
                },
            ],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();

    assert_eq!(state.core.arg0.as_bytes(), b"/new/arg0.zsh");
    assert_eq!(
        state.core.scopes.positional_params(),
        &[
            SmallBytes::from("alpha"),
            SmallBytes::from("_tail"),
            SmallBytes::from("gamma"),
        ]
    );
    assert!(state.core.scopes.get(sym_0).is_none());
    assert!(state.core.scopes.get(sym_1).is_none());
    assert!(state.core.scopes.get(sym_3).is_none());
}
