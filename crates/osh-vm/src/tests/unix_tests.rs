//! Real `UnixWorld` integration tests verifying external spawn, pipelines, redirections,
//! heredocs, subshell isolation, and Zsh `MULTIOS`.

use std::path::PathBuf;

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, Assignment, CmdSubstMode, FlowControl, HereDocBody,
    HirUnit, ListOp, OpenMode, Redir, RedirFd, RedirKind, SimpleCmd, Stmt, WordExpr, WordPart,
};
use osh_state::{ShellState, Value};
use osh_sys::{OsWorld, UnixWorld};
use smallvec::smallvec;

use crate::tests::{TestBuiltins, lit_word, simple_words, span};
use crate::traits::{NoopBuiltins, NoopEvalHost};
use crate::vm::ShellVm;

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/osh-vm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn unix_external_spawn_path_cache_and_redir_restore() {
    let dir = temp_test_dir("spawn");
    let out_file = dir.join("echo.txt");
    let out_path = out_file.to_str().unwrap();

    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_path = state.intern_str("PATH");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_path,
            Value::Scalar(SmallBytes::from("/usr/bin:/bin")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();

    // /bin/true && echo hello-unix > out_path
    let mut unit = HirUnit::new(DialectId::Zsh);
    let s_true = simple_words(&mut unit, &["/bin/true"]);
    let w_echo = lit_word(&mut unit, "echo");
    let w_arg = lit_word(&mut unit, "hello-unix");
    let w_out = lit_word(&mut unit, out_path);
    let r_out = unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_out,
            },
        },
        span(),
    );
    let s_echo = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_echo, w_arg],
            redirs: smallvec![r_out],
        }),
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::List {
            first: s_true,
            op: ListOp::And,
            second: s_echo,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = UnixWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );

    assert_eq!(std::fs::read(&out_file).unwrap(), b"hello-unix\n");
    let sym_echo = state.intern_str("echo");
    assert!(state.path_cache.contains_key(&sym_echo));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unix_pipeline_cmd_subst_subshell_and_multios() {
    let dir = temp_test_dir("pipe-multio");
    let f1 = dir.join("a.txt");
    let f2 = dir.join("b.txt");
    let f1_s = f1.to_str().unwrap();
    let f2_s = f2.to_str().unwrap();

    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_path = state.intern_str("PATH");
    let sym_res = state.intern_str("res");
    let sym_sub = state.intern_str("sub_only");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_path,
            Value::Scalar(SmallBytes::from("/usr/bin:/bin")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();

    // 1. Real Unix pipeline inside $(...): res=$(/bin/echo hello-pipe | /usr/bin/tr a-z A-Z)
    let mut unit = HirUnit::new(DialectId::Zsh);
    let stage1 = simple_words(&mut unit, &["/bin/echo", "hello-pipe"]);
    let stage2 = simple_words(&mut unit, &["tr", "a-z", "A-Z"]);
    let pipe = unit.alloc_stmt(
        Stmt::Pipeline {
            stages: smallvec![stage1, stage2],
            pipe_stderr: smallvec![false, false],
            negated: false,
            timed: false,
        },
        span(),
    );
    let w_cmdsub = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::CmdSubst {
                body: pipe,
                mode: CmdSubstMode::DollarParen,
            }],
            concat_override: None,
        },
        span(),
    );
    let s_assign = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_res),
                append: false,
                rhs: AssignRhs::Scalar(w_cmdsub),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );

    // 2. Zsh MULTIOS output fanout: /bin/echo fanout > f1 > f2
    let w_e = lit_word(&mut unit, "/bin/echo");
    let w_fo = lit_word(&mut unit, "fanout");
    let w_f1 = lit_word(&mut unit, f1_s);
    let w_f2 = lit_word(&mut unit, f2_s);
    let r1 = unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_f1,
            },
        },
        span(),
    );
    let r2 = unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_f2,
            },
        },
        span(),
    );
    let s_multio = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_e, w_fo],
            redirs: smallvec![r1, r2],
        }),
        span(),
    );

    // 3. Real forked subshell exit status isolation: ( sub_only=1; exit 9 )
    let w_one = lit_word(&mut unit, "1");
    let s_sub_var = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_sub),
                append: false,
                rhs: AssignRhs::Scalar(w_one),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    let w_nine = lit_word(&mut unit, "9");
    let s_sub_exit = unit.alloc_stmt(Stmt::Flow(FlowControl::Exit(Some(w_nine))), span());
    let sub_body = unit.alloc_stmt(
        Stmt::List {
            first: s_sub_var,
            op: ListOp::Seq,
            second: s_sub_exit,
        },
        span(),
    );
    let s_subshell = unit.alloc_stmt(
        Stmt::Subshell {
            body: sub_body,
            redirs: smallvec![],
        },
        span(),
    );

    let l1 = unit.alloc_stmt(
        Stmt::List {
            first: s_assign,
            op: ListOp::Seq,
            second: s_multio,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::List {
            first: l1,
            op: ListOp::Seq,
            second: s_subshell,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = UnixWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let final_st = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();

    assert_eq!(final_st, ExitStatus(9));
    assert_eq!(
        state
            .scopes
            .get(sym_res, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Scalar(SmallBytes::from("HELLO-PIPE")))
    );
    assert_eq!(std::fs::read(&f1).unwrap(), b"fanout\n");
    assert_eq!(std::fs::read(&f2).unwrap(), b"fanout\n");
    assert!(state.scopes.get(sym_sub, state.policy.scope_mode).is_none());

    // 4. Real Unix heredoc into external `/bin/cat` captured via `read_into`.
    let mut hd_unit = HirUnit::new(DialectId::Zsh);
    let r_hd = hd_unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::HereDoc {
                strip_tabs: false,
                delimiter: SmallBytes::from("EOF"),
                body: HereDocBody::Literal(SmallBytes::from("unix-heredoc-ok\n")),
            },
        },
        span(),
    );
    let w_cat = lit_word(&mut hd_unit, "cat");
    let s_cat = hd_unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_cat],
            redirs: smallvec![r_hd],
        }),
        span(),
    );
    let s_read = simple_words(&mut hd_unit, &["read_into", "hd_out"]);
    let hd_pipe = hd_unit.alloc_stmt(
        Stmt::Pipeline {
            stages: smallvec![s_cat, s_read],
            pipe_stderr: smallvec![false, false],
            negated: false,
            timed: false,
        },
        span(),
    );
    hd_unit.set_root(hd_pipe);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &hd_unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    let sym_hd = state.intern_str("hd_out");
    assert_eq!(
        state
            .scopes
            .get(sym_hd, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Scalar(SmallBytes::from("unix-heredoc-ok")))
    );
    let _ = world.getcwd().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
