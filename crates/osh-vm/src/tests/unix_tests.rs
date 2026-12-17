//! Real `UnixWorld` integration tests verifying external spawn, pipelines, redirections,
//! heredocs, subshell isolation, and Zsh `MULTIOS`.

use std::path::PathBuf;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, Assignment, CmdSubstMode, FlowControl, HereDocBody,
    HirUnit, ListOp, OpenMode, ParamExpand, Redir, RedirFd, RedirId, RedirKind, SimpleCmd, Stmt,
    StmtId, Subscript, WordExpr, WordPart,
};
use osh_state::{HotOptions, ShellState, Value};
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

fn new_unix_state() -> ShellState {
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
    state
}

fn run_cmd_subst_pipeline(
    state: &mut ShellState,
    unit: &mut HirUnit,
    pipe_stmt: StmtId,
) -> (SmallBytes, ExitStatus) {
    let sym_out = state.intern_str("out");
    let w_cmdsub = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::CmdSubst {
                body: pipe_stmt,
                mode: CmdSubstMode::DollarParen,
            }],
            concat_override: None,
        },
        span(),
    );
    let assign = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_out),
                append: false,
                rhs: AssignRhs::Scalar(w_cmdsub),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(assign);

    let mut world = UnixWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let st = vm
        .exec_hir(state, &mut world, &mut builtins, &mut host, unit)
        .unwrap();
    let val = match state
        .scopes
        .get(sym_out, state.policy.scope_mode)
        .and_then(|slot| slot.value.as_ref())
    {
        Some(Value::Scalar(sb)) => sb.clone(),
        other => panic!("expected scalar assignment result, got {other:?}"),
    };
    (val, st)
}

fn open_fd_count() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|entries| entries.count())
}

fn simple_words_redirs(unit: &mut HirUnit, words: &[&str], redirs: &[RedirId]) -> StmtId {
    let args = words.iter().map(|w| lit_word(unit, w)).collect();
    unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args,
            redirs: redirs.iter().copied().collect(),
        }),
        span(),
    )
}

fn mk_pipe(unit: &mut HirUnit, stages: &[StmtId], pipe_stderr: &[bool], negated: bool) -> StmtId {
    unit.alloc_stmt(
        Stmt::Pipeline {
            stages: stages.iter().copied().collect(),
            pipe_stderr: pipe_stderr.iter().copied().collect(),
            negated,
            timed: false,
        },
        span(),
    )
}

#[test]
fn unix_cmd_subst_pipeline_capture_external_inproc_and_array_subscript() {
    let mut state = new_unix_state();
    let sym_arr = state.intern_str("arr");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_arr,
            Value::DenseArray(vec![SmallBytes::from("alpha"), SmallBytes::from("beta")]),
            AssignScope::Global,
            &policy,
        )
        .unwrap();

    // 1. All-external 2-stage pipeline.
    let mut unit = HirUnit::new(DialectId::Zsh);
    let s0 = simple_words(&mut unit, &["/bin/echo", "ext-capture"]);
    let s1 = simple_words(&mut unit, &["tr", "a-z", "A-Z"]);
    let pipe = mk_pipe(&mut unit, &[s0, s1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut unit, pipe),
        (SmallBytes::from("EXT-CAPTURE"), ExitStatus::SUCCESS)
    );

    // 2. Stage-0 in-process builtin `echo` feeding 2 external stages (3-stage pipeline).
    let mut unit3 = HirUnit::new(DialectId::Zsh);
    let p0 = simple_words(&mut unit3, &["echo", "c b a"]);
    let p1 = simple_words(&mut unit3, &["tr", " ", "\n"]);
    let p2 = simple_words(&mut unit3, &["sort"]);
    let pipe3 = mk_pipe(&mut unit3, &[p0, p1, p2], &[false, false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut unit3, pipe3),
        (SmallBytes::from("a\nb\nc"), ExitStatus::SUCCESS)
    );

    // 3. Array `Subscript::At` expansion (`"${arr[@]}"`) inside pipeline command substitution.
    let mut unit_arr = HirUnit::new(DialectId::Zsh);
    let w_echo = lit_word(&mut unit_arr, "echo");
    let mut param = ParamExpand::named(sym_arr);
    param.subscript = Some(Subscript::At);
    let w_arr_at = unit_arr.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::DoubleQuoted(vec![WordPart::Param(Box::new(
                param
            ))])],
            concat_override: None,
        },
        span(),
    );
    let a0 = unit_arr.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_echo, w_arr_at],
            redirs: smallvec![],
        }),
        span(),
    );
    let a1 = simple_words(&mut unit_arr, &["tr", "a-z", "A-Z"]);
    let pipe_arr = mk_pipe(&mut unit_arr, &[a0, a1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut unit_arr, pipe_arr),
        (SmallBytes::from("ALPHA BETA"), ExitStatus::SUCCESS)
    );
}

#[test]
fn unix_cmd_subst_pipeline_pipefail_status_propagation() {
    let mut state = new_unix_state();
    let build_3stage = |unit: &mut HirUnit| {
        let s0 = simple_words(unit, &["/bin/sh", "-c", "exit 7"]);
        let s1 = simple_words(unit, &["/bin/sh", "-c", "exit 3"]);
        let s2 = simple_words(unit, &["/bin/echo", "done"]);
        mk_pipe(unit, &[s0, s1, s2], &[false, false, false], false)
    };

    // Without PIPEFAIL: last stage's status (0) wins.
    state.set_zsh_option("pipefail", false).unwrap();
    let mut u1 = HirUnit::new(DialectId::Zsh);
    let p1 = build_3stage(&mut u1);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u1, p1),
        (SmallBytes::from("done"), ExitStatus::SUCCESS)
    );

    // With PIPEFAIL: rightmost non-zero stage (3) wins.
    state.set_zsh_option("pipefail", true).unwrap();
    let mut u2 = HirUnit::new(DialectId::Zsh);
    let p2 = build_3stage(&mut u2);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u2, p2),
        (SmallBytes::from("done"), ExitStatus(3))
    );
}

#[test]
fn unix_cmd_subst_pipeline_stderr_redirs_and_pipe_stderr() {
    let dir = temp_test_dir("cmdsubst-stderr");
    let err_file = dir.join("stage1.err");
    let err_path = err_file.to_str().unwrap();
    let mut state = new_unix_state();

    // 1. Stage 0 `2>/dev/null`: stderr discarded, stdout piped and captured.
    let mut u1 = HirUnit::new(DialectId::Zsh);
    let w_null = lit_word(&mut u1, "/dev/null");
    let r_null = u1.alloc_redir(
        Redir {
            fd: RedirFd::Explicit(Fd::STDERR),
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_null,
            },
        },
        span(),
    );
    let s0 = simple_words_redirs(
        &mut u1,
        &["/bin/sh", "-c", "echo out; echo noise >&2"],
        &[r_null],
    );
    let s1 = simple_words(&mut u1, &["tr", "a-z", "A-Z"]);
    let p1 = mk_pipe(&mut u1, &[s0, s1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u1, p1),
        (SmallBytes::from("OUT"), ExitStatus::SUCCESS)
    );

    // 2. Final stage `2>&1`: stderr merges into the capture pipe.
    let mut u2 = HirUnit::new(DialectId::Zsh);
    let w_one = lit_word(&mut u2, "1");
    let r_dup = u2.alloc_redir(
        Redir {
            fd: RedirFd::Explicit(Fd::STDERR),
            kind: RedirKind::Dup {
                target: w_one,
                move_fd: false,
            },
        },
        span(),
    );
    let b0 = simple_words(&mut u2, &["echo", "base"]);
    let b1 = simple_words_redirs(
        &mut u2,
        &["/bin/sh", "-c", "cat; echo tailerr >&2"],
        &[r_dup],
    );
    let p2 = mk_pipe(&mut u2, &[b0, b1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u2, p2),
        (SmallBytes::from("base\ntailerr"), ExitStatus::SUCCESS)
    );

    // 3. Final stage `2>err_file` + inter-stage `|&` (`pipe_stderr = [true, false]`).
    let mut u3 = HirUnit::new(DialectId::Zsh);
    let w_err = lit_word(&mut u3, err_path);
    let r_err = u3.alloc_redir(
        Redir {
            fd: RedirFd::Explicit(Fd::STDERR),
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_err,
            },
        },
        span(),
    );
    let c0 = simple_words(&mut u3, &["/bin/sh", "-c", "echo s0; echo e0 >&2"]);
    let c1 = simple_words_redirs(
        &mut u3,
        &["/bin/sh", "-c", "tr a-z A-Z; echo logged >&2"],
        &[r_err],
    );
    let p3 = mk_pipe(&mut u3, &[c0, c1], &[true, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u3, p3),
        (SmallBytes::from("S0\nE0"), ExitStatus::SUCCESS)
    );
    assert_eq!(std::fs::read(&err_file).unwrap(), b"logged\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unix_cmd_subst_pipeline_fallback_parity_and_zero_fd_leak() {
    let dir = temp_test_dir("cmdsubst-fallback");
    let out_file = dir.join("redir.out");
    let out_path = out_file.to_str().unwrap();
    let mut state = new_unix_state();
    let fds_before = open_fd_count();

    // 1. Builtin in stage 1 (`cat` is a TestBuiltins builtin) -> falls back cleanly.
    let mut u1 = HirUnit::new(DialectId::Zsh);
    let s0 = simple_words(&mut u1, &["echo", "fallback-builtin"]);
    let s1 = simple_words(&mut u1, &["cat"]);
    let p1 = mk_pipe(&mut u1, &[s0, s1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u1, p1),
        (SmallBytes::from("fallback-builtin"), ExitStatus::SUCCESS)
    );

    // 2. Final stage stdout redirect (`> out_file`) -> falls back cleanly, captures empty, writes file.
    let mut u2 = HirUnit::new(DialectId::Zsh);
    let w_out = lit_word(&mut u2, out_path);
    let r_out = u2.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: w_out,
            },
        },
        span(),
    );
    let b0 = simple_words(&mut u2, &["/bin/echo", "to-file"]);
    let b1 = simple_words_redirs(&mut u2, &["/bin/cat"], &[r_out]);
    let p2 = mk_pipe(&mut u2, &[b0, b1], &[false, false], false);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u2, p2),
        (SmallBytes::empty(), ExitStatus::SUCCESS)
    );
    assert_eq!(std::fs::read(&out_file).unwrap(), b"to-file\n");

    // 3. Negated pipeline (`! /bin/false | /bin/false`) -> falls back cleanly, status negated to 0.
    let mut u3 = HirUnit::new(DialectId::Zsh);
    let n0 = simple_words(&mut u3, &["/bin/false"]);
    let n1 = simple_words(&mut u3, &["/bin/false"]);
    let p3 = mk_pipe(&mut u3, &[n0, n1], &[false, false], true);
    assert_eq!(
        run_cmd_subst_pipeline(&mut state, &mut u3, p3),
        (SmallBytes::empty(), ExitStatus::SUCCESS)
    );

    // 4. Oversized stage-0 `echo` (> 8 KiB) -> falls back cleanly without pipe deadlock.
    let big = "a".repeat(9000);
    let mut u4 = HirUnit::new(DialectId::Zsh);
    let g0 = simple_words(&mut u4, &["echo", &big]);
    let g1 = simple_words(&mut u4, &["tr", "a", "b"]);
    let p4 = mk_pipe(&mut u4, &[g0, g1], &[false, false], false);
    let (out4, st4) = run_cmd_subst_pipeline(&mut state, &mut u4, p4);
    assert_eq!(out4.as_bytes().len(), 9000);
    assert!(out4.as_bytes().iter().all(|&b| b == b'b'));
    assert_eq!(st4, ExitStatus::SUCCESS);

    // 5. Fast-path run vs XTRACE fallback -> identical result, zero FD leaks.
    let mut u5 = HirUnit::new(DialectId::Zsh);
    let f0 = simple_words(&mut u5, &["/bin/echo", "parity"]);
    let f1 = simple_words(&mut u5, &["tr", "a-z", "A-Z"]);
    let p5 = mk_pipe(&mut u5, &[f0, f1], &[false, false], false);
    let fast_res = run_cmd_subst_pipeline(&mut state, &mut u5, p5);
    state.set_zsh_option("xtrace", true).unwrap();
    assert!(state.hot_opt(HotOptions::XTRACE));
    let fork_res = run_cmd_subst_pipeline(&mut state, &mut u5, p5);
    state.set_zsh_option("xtrace", false).unwrap();
    assert_eq!(fast_res, (SmallBytes::from("PARITY"), ExitStatus::SUCCESS));
    assert_eq!(fast_res, fork_res);

    if let (Some(before), Some(after)) = (fds_before, open_fd_count()) {
        assert_eq!(
            after, before,
            "leaked file descriptors across pipeline cmd-subst"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn capture_fast_path_executes_without_fork_and_falls_back_on_builtin_stage1() {
    let mut state = osh_state::ShellState::new(osh_core::DialectId::Zsh, false);
    let sym = state.intern_str("PATH");
    let pol = state.policy.clone();
    let val = osh_state::Value::Scalar("/usr/bin:/bin".into());
    state
        .scopes
        .set_var(sym, val, osh_hir::AssignScope::Export, &pol)
        .unwrap();
    let mut world = osh_sys::UnixWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let mut ctx = crate::vm::ExecCtx {
        state: &mut state,
        world: &mut world,
        builtins: &mut builtins,
        host: &mut host,
        vm: &mut vm,
    };

    let mut unit = HirUnit::new(osh_core::DialectId::Zsh);
    let ext0 = simple_words(&mut unit, &["/bin/echo", "hello-fast"]);
    let ext1 = simple_words(&mut unit, &["tr", "a-z", "A-Z"]);
    let inproc0 = simple_words(&mut unit, &["echo", "inproc-fast"]);
    let builtin1 = simple_words(&mut unit, &["cat"]);
    let ps = [false, false];

    let r1 = crate::vm::pipeline_fast::try_exec_pipeline_capture_posix_spawn(
        &mut ctx,
        &unit,
        &[ext0, ext1],
        &ps,
    );
    assert_eq!(r1.unwrap(), Some(SmallBytes::from("HELLO-FAST")));
    let r2 = crate::vm::pipeline_fast::try_exec_pipeline_capture_posix_spawn(
        &mut ctx,
        &unit,
        &[inproc0, ext1],
        &ps,
    );
    assert_eq!(r2.unwrap(), Some(SmallBytes::from("INPROC-FAST")));
    let r3 = crate::vm::pipeline_fast::try_exec_pipeline_capture_posix_spawn(
        &mut ctx,
        &unit,
        &[inproc0, builtin1],
        &ps,
    );
    assert_eq!(r3.unwrap(), None);
}
