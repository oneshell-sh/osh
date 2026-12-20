use std::sync::Arc;

use osh_core::{
    ArrayBase, ConcatMode, DialectId, ExitStatus, NoMatchPolicy, OptId, Pgid, Pid, ShellOptions,
    Signal, SmallBytes, SourceId, Span,
};
use osh_hir::{AssignScope, HirUnit};
use rustc_hash::FxHashMap;

use super::*;

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Value>();
    assert_send_sync::<ScopeStack>();
    assert_send_sync::<ShellState>();
    assert_send_sync::<StateError>();
};

#[test]
fn value_indexing_sparse_assoc_unique_and_case_flags() {
    let mut arr = Value::DenseArray(vec![
        SmallBytes::from("alpha"),
        SmallBytes::from("beta"),
        SmallBytes::from("gamma"),
    ]);
    assert_eq!(
        arr.get_indexed(1, ArrayBase::OneBased),
        Some("alpha".into())
    );
    assert_eq!(arr.get_indexed(0, ArrayBase::OneBased), None);
    assert_eq!(
        arr.get_indexed(-1, ArrayBase::OneBased),
        Some("gamma".into())
    );
    assert_eq!(
        arr.get_indexed(-3, ArrayBase::OneBased),
        Some("alpha".into())
    );
    assert_eq!(arr.get_indexed(-4, ArrayBase::OneBased), None);
    assert_eq!(
        arr.get_indexed(0, ArrayBase::ZeroBased),
        Some("alpha".into())
    );
    assert_eq!(
        arr.get_indexed(2, ArrayBase::ZeroBased),
        Some("gamma".into())
    );
    assert_eq!(
        arr.get_indexed(-1, ArrayBase::ZeroBased),
        Some("gamma".into())
    );

    arr.set_indexed(0, ArrayBase::OneBased, SmallBytes::from("ignored"))
        .expect("in range");
    assert_eq!(
        arr.get_indexed(1, ArrayBase::OneBased),
        Some("alpha".into())
    );
    arr.set_indexed(-1, ArrayBase::OneBased, SmallBytes::from("GAMMA"))
        .expect("in range");
    assert_eq!(
        arr.get_indexed(3, ArrayBase::OneBased),
        Some("GAMMA".into())
    );
    arr.set_indexed(5, ArrayBase::OneBased, SmallBytes::from("epsilon"))
        .expect("in range");
    assert_eq!(arr.len_elements(), 5);
    assert_eq!(arr.get_indexed(4, ArrayBase::OneBased), Some("".into()));
    assert_eq!(
        arr.get_indexed(5, ArrayBase::OneBased),
        Some("epsilon".into())
    );

    let mut map = FxHashMap::default();
    map.insert(SmallBytes::from("b"), SmallBytes::from("World"));
    map.insert(SmallBytes::from("a"), SmallBytes::from("Hello"));
    let assoc = Value::AssocArray(Arc::new(map));
    assert_eq!(assoc.get_assoc(b"a"), Some("Hello".into()));
    assert_eq!(assoc.to_scalar_bytes(b','), "Hello,World");

    let mut dup = Value::DenseArray(vec![
        "/usr/bin".into(),
        "/bin".into(),
        "/usr/bin".into(),
        "/sbin".into(),
        "/bin".into(),
    ]);
    dup.apply_unique();
    assert_eq!(
        dup.as_slice_elements(),
        vec![
            SmallBytes::from("/usr/bin"),
            SmallBytes::from("/bin"),
            SmallBytes::from("/sbin"),
        ]
    );

    assert_eq!(Value::Scalar(" 0x10 ".into()).to_int(), 16);
    assert_eq!(Value::Scalar("16#ff".into()).to_int(), 255);
    assert_eq!(Value::Scalar("-42".into()).to_int(), -42);
    assert_eq!(Value::Scalar("3.5".into()).to_float(), 3.5);
}

#[test]
fn dynamic_vs_lexical_scoping_and_nameref_cycle_guard() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let sym_g = sh.intern_str("g");
    let sym_outer = sh.intern_str("outer_var");
    let sym_inner = sh.intern_str("inner_var");
    let sym_fn1 = sh.intern_str("fn1");
    let sym_fn2 = sh.intern_str("fn2");

    let zsh_policy = ShellOptions::zsh();
    sh.core
        .scopes
        .set_var(
            sym_g,
            Value::Scalar("global".into()),
            AssignScope::Global,
            &zsh_policy,
        )
        .unwrap();

    sh.push_function_frame(sym_fn1, DialectId::Zsh, vec!["arg1".into()]);
    sh.core
        .scopes
        .declare_local(
            sym_outer,
            Some(Value::Scalar("from_fn1".into())),
            VarFlags::empty(),
        )
        .unwrap();
    assert_eq!(
        sh.core.scopes.positional_params(),
        &[SmallBytes::from("arg1")]
    );

    sh.push_function_frame(sym_fn2, DialectId::Zsh, vec!["arg2".into()]);
    sh.core
        .scopes
        .declare_local(
            sym_inner,
            Some(Value::Scalar("from_fn2".into())),
            VarFlags::empty(),
        )
        .unwrap();

    assert_eq!(
        sh.core.scopes.get(sym_outer).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("from_fn1".into()))
    );
    assert_eq!(
        sh.core.scopes.get(sym_inner).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("from_fn2".into()))
    );
    assert_eq!(
        sh.core.scopes.get(sym_g).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("global".into()))
    );

    // Exercise lazy index materialization above LINEAR_SCAN_LIMIT (> 8 slots).
    for i in 0..12 {
        let sym = sh.intern_str(&format!("v{i}"));
        sh.core
            .scopes
            .declare_local(sym, Some(Value::Integer(i)), VarFlags::empty())
            .unwrap();
    }
    let sym_v11 = sh.intern_str("v11");
    assert_eq!(
        sh.core.scopes.get(sym_v11).and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(11))
    );

    // Nameref chain and cycle protection.
    let sym_r1 = sh.intern_str("r1");
    let sym_r2 = sh.intern_str("r2");
    sh.core
        .scopes
        .declare_nameref(sym_r1, sym_inner, VarFlags::empty());
    assert_eq!(
        sh.core.scopes.get(sym_r1).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("from_fn2".into()))
    );
    sh.core
        .scopes
        .declare_nameref(sym_r1, sym_r2, VarFlags::empty());
    sh.core
        .scopes
        .declare_nameref(sym_r2, sym_r1, VarFlags::empty());
    assert!(matches!(
        sh.core.scopes.try_get(sym_r1),
        Err(StateError::NamerefCycle {
            hops: MAX_NAMEREF_HOPS,
            ..
        })
    ));
}

#[test]
fn readonly_tied_path_sync_local_options_and_scope_epoch() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let sym_ro = sh.intern_str("RO");
    let sym_path = sh.intern_str("PATH");
    let sym_arr = sh.intern_str("path");
    let sym_fn = sh.intern_str("f");
    let policy = ShellOptions::zsh();

    sh.core
        .scopes
        .set_var(
            sym_ro,
            Value::Scalar("locked".into()),
            AssignScope::Readonly,
            &policy,
        )
        .unwrap();
    assert_eq!(
        sh.core.scopes.set_var(
            sym_ro,
            Value::Scalar("new".into()),
            AssignScope::Default,
            &policy
        ),
        Err(StateError::ReadonlyVariable { name: sym_ro })
    );
    assert_eq!(
        sh.core.scopes.unset_var(sym_ro),
        Err(StateError::ReadonlyVariable { name: sym_ro })
    );

    // Bidirectional `typeset -T PATH path :` and post-hoc `typeset -U path`.
    sh.core
        .scopes
        .tie_vars(sym_path, sym_arr, b':', false)
        .unwrap();
    let epoch_after_tie = sh.core.scopes.scope_epoch();
    let ptr_before_move = sh.core.scopes.scope_epoch_ptr();

    sh.core
        .scopes
        .set_var(
            sym_path,
            Value::Scalar("/usr/bin:/bin:/usr/bin".into()),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert_eq!(sh.core.scopes.scope_epoch(), epoch_after_tie);
    assert_eq!(
        sh.core.scopes.get(sym_arr).and_then(|s| s.value.as_ref()),
        Some(&Value::DenseArray(vec![
            "/usr/bin".into(),
            "/bin".into(),
            "/usr/bin".into(),
        ]))
    );

    // Enabling `UNIQUE` immediately deduplicates both tied sides.
    sh.core
        .scopes
        .declare_local(sym_arr, None, VarFlags::UNIQUE)
        .unwrap();
    assert_eq!(
        sh.core.scopes.get(sym_arr).and_then(|s| s.value.as_ref()),
        Some(&Value::DenseArray(vec!["/usr/bin".into(), "/bin".into()]))
    );
    assert_eq!(
        sh.core.scopes.get(sym_path).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("/usr/bin:/bin".into()))
    );

    // Updating array side syncs back to scalar side without bumping scope_epoch.
    sh.core
        .scopes
        .set_var(
            sym_arr,
            Value::DenseArray(vec!["/opt/bin".into(), "/bin".into(), "/opt/bin".into()]),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert_eq!(sh.core.scopes.scope_epoch(), epoch_after_tie);
    assert_eq!(
        sh.core.scopes.get(sym_path).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("/opt/bin:/bin".into()))
    );

    // Moving ShellState preserves stable Box<u64> epoch pointer address.
    let mut sh = Box::new(sh);
    assert_eq!(sh.core.scopes.scope_epoch_ptr(), ptr_before_move);

    // LOCAL_OPTIONS & LOCAL_TRAPS save/restore on function frame pop.
    let e0 = sh.core.scopes.scope_epoch();
    sh.push_function_frame(sym_fn, DialectId::Zsh, vec![]);
    let e1 = sh.core.scopes.scope_epoch();
    assert!(e1 > e0);

    sh.set_zsh_option("localoptions", true).unwrap();
    sh.set_zsh_option("localtraps", true).unwrap();
    sh.set_zsh_option("SH_WORD_SPLIT", true).unwrap();
    sh.set_zsh_option("extendedglob", true).unwrap();
    sh.core.traps.set(
        TrapTrigger::Exit,
        TrapAction::Run {
            source: "echo bye".into(),
            dialect: DialectId::Zsh,
        },
    );
    assert!(sh.core.options.word_split_default());
    assert!(sh.core.options.get(OptId::ExtendedGlob));
    assert_eq!(sh.core.traps.len(), 1);

    sh.pop_function_frame().expect("function frame popped");
    assert!(sh.core.scopes.scope_epoch() > e1);
    assert!(!sh.core.options.word_split_default());
    assert!(!sh.core.options.get(OptId::ExtendedGlob));
    assert!(!sh.core.options.local_options());
    assert!(sh.core.traps.is_empty());
}

#[test]
fn zsh_option_normalization_and_toggling() {
    assert_eq!(
        resolve_option("sh_word_split"),
        resolve_option("SHWORDSPLIT")
    );
    assert_eq!(
        resolve_option("no_nomatch"),
        Some(ResolvedOption {
            option: OptId::NoMatch,
            negated: true,
        })
    );
    assert_eq!(
        resolve_option("nomatch"),
        Some(ResolvedOption {
            option: OptId::NoMatch,
            negated: false,
        })
    );
    assert_eq!(resolve_option("nonexistent_opt"), None);

    let mut sh = ShellState::new(DialectId::Zsh, false);
    assert_eq!(sh.get_zsh_option("nomatch"), Some(true));
    assert_eq!(sh.get_zsh_option("no_nomatch"), Some(false));

    sh.set_zsh_option("no_nomatch", true).unwrap();
    assert_eq!(sh.core.options.glob_nomatch(), NoMatchPolicy::KeepLiteral);
    assert_eq!(sh.get_zsh_option("nomatch"), Some(false));
    assert_eq!(sh.get_zsh_option("nonomatch"), Some(true));

    sh.set_zsh_option("nullglob", true).unwrap();
    assert_eq!(sh.core.options.glob_nomatch(), NoMatchPolicy::NullGlob);

    sh.set_zsh_option("ksharrays", true).unwrap();
    assert_eq!(sh.core.options.array_base(), ArrayBase::ZeroBased);

    sh.set_zsh_option("nounset", true).unwrap();
    assert!(sh.core.options.nounset());
    assert_eq!(sh.get_zsh_option("nounset"), Some(true));
    assert_eq!(sh.get_zsh_option("unset"), Some(false));

    sh.set_zsh_option("noclobber", true).unwrap();
    assert_eq!(sh.get_zsh_option("noclobber"), Some(true));

    sh.set_zsh_option("errexit", true).unwrap();
    sh.set_zsh_option("pipefail", true).unwrap();
    sh.set_zsh_option("globdots", true).unwrap();
    sh.set_zsh_option("multios", false).unwrap();
    sh.set_zsh_option("rcquotes", true).unwrap();
    sh.set_zsh_option("shortloops", false).unwrap();
    sh.set_zsh_option("rcexpandparam", true).unwrap();
    sh.set_zsh_option("promptsubst", true).unwrap();

    assert!(sh.core.options.get(OptId::ErrExit));
    assert!(sh.core.options.get(OptId::PipeFail));
    assert!(sh.core.options.glob_dot());
    assert!(!sh.core.options.multios());
    assert!(sh.core.options.get(OptId::RcQuotes));
    assert!(!sh.core.options.get(OptId::ShortLoops));
    assert_eq!(sh.core.options.concat_mode(), ConcatMode::Cartesian);
    assert!(sh.core.options.prompt_subst());
    assert!(sh.set_zsh_option("not_a_real_option", true).is_err());
}

#[test]
fn export_env_pairs_and_fork_logical_isolation() {
    let mut sh = ShellState::from_env_pairs(&[
        ("HOME".into(), "/home/user".into()),
        ("TERM".into(), "xterm-256color".into()),
        ("DROP_ME".into(), "gone".into()),
    ]);
    let sym_path = sh.intern_str("PATH");
    let sym_term = sh.intern_str("TERM");
    let sym_drop = sh.intern_str("DROP_ME");
    let sym_bin = sh.intern_str("BIN");
    let sym_secret = sh.intern_str("SECRET");
    let policy = ShellOptions::zsh();

    sh.core
        .scopes
        .declare_local(
            sym_path,
            Some(Value::DenseArray(vec!["/usr/bin".into(), "/bin".into()])),
            VarFlags::EXPORT | VarFlags::PATH_SPLIT,
        )
        .unwrap();
    sh.core
        .scopes
        .set_var(
            sym_bin,
            Value::Scalar(SmallBytes::from(b"hi\0tail".as_slice())),
            AssignScope::Export,
            &policy,
        )
        .unwrap();
    sh.core
        .scopes
        .set_var(
            sym_secret,
            Value::Scalar("local_only".into()),
            AssignScope::Global,
            &policy,
        )
        .unwrap();
    assert!(sh.core.scopes.unset_var(sym_drop).unwrap());

    sh.core
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
    sh.core
        .scopes
        .set_var(
            sym_term,
            Value::Scalar("dumb".into()),
            AssignScope::EnvPrefix,
            &policy,
        )
        .unwrap();

    let envp = sh.core.scopes.export_env_pairs(&sh.core.interner);
    let rendered: Vec<&[u8]> = envp.iter().map(|b| b.as_bytes()).collect();
    assert_eq!(
        rendered,
        vec![
            b"BIN=hi".as_slice(),
            b"HOME=/home/user".as_slice(),
            b"PATH=/usr/bin:/bin".as_slice(),
            b"TERM=dumb".as_slice(),
        ]
    );

    let mut child = sh.fork_logical();
    assert_eq!(child.core.subshell_depth, 1);
    assert_ne!(
        child.core.scopes.scope_epoch_ptr(),
        sh.core.scopes.scope_epoch_ptr()
    );
    assert_eq!(child.core.options, sh.core.options);
    assert!(Arc::ptr_eq(&child.core.aliases, &sh.core.aliases));
    assert!(Arc::ptr_eq(&child.core.functions, &sh.core.functions));

    let sym_x = child.intern_str("CHILD_ONLY");
    let child_policy = child.core.options;
    child
        .core
        .scopes
        .set_var(
            sym_x,
            Value::Integer(99),
            AssignScope::Global,
            &child_policy,
        )
        .unwrap();
    child.set_zsh_option("errexit", true).unwrap();
    let sym_ll = child.intern_str("ll");
    child.aliases_mut().set_normal(sym_ll, "ls -la".into());

    assert!(!sh.core.options.get(OptId::ErrExit));
    assert!(sh.core.aliases.is_empty());
    assert!(sh.core.interner.lookup(b"CHILD_ONLY").is_none());
}

#[test]
fn alias_fingerprint_func_job_hook_and_module_tables() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let a = sh.intern_str("ll");
    let b = sh.intern_str("G");
    let c = sh.intern_str("md");

    let mut t1 = AliasTable::new();
    t1.set_normal(a, "ls -l".into());
    t1.set_global(b, "| rg".into());
    t1.set_suffix(c, "glow".into());

    let mut t2 = AliasTable::new();
    t2.set_suffix(c, "glow".into());
    t2.set_normal(a, "ls -l".into());
    t2.set_global(b, "| rg".into());
    assert_eq!(t1.fingerprint(), t2.fingerprint());
    assert_ne!(t1.fingerprint(), 0);

    t2.remove_normal(a);
    t2.remove_global(b);
    t2.remove_suffix(c);
    assert_eq!(t2.fingerprint(), 0);

    let span = Span::new(SourceId(0), 0, 4);
    let hir = Arc::new(HirUnit::new(DialectId::Zsh));
    let f1 = sh
        .functions_mut()
        .define(a, DialectId::Zsh, Arc::clone(&hir), span, None);
    let f2 = sh
        .functions_mut()
        .define(b, DialectId::Zsh, hir, span, None);
    assert!(f2.id > f1.id);
    assert_eq!(sh.functions_mut().record_call(a), Some(1));
    assert_eq!(sh.functions_mut().record_call(a), Some(2));

    let j1 = sh
        .session
        .jobs
        .insert(Pgid(100), vec![Pid(100)], "sleep 10".into(), true);
    let j2 = sh
        .session
        .jobs
        .insert(Pgid(200), vec![Pid(200)], "sleep 20".into(), true);
    assert_eq!(sh.session.jobs.current(), Some(j2));
    assert_eq!(sh.session.jobs.previous(), Some(j1));
    assert!(
        sh.session
            .jobs
            .update_state(j1, JobState::Done(ExitStatus::SUCCESS))
    );
    assert!(
        sh.session
            .jobs
            .update_state(j2, JobState::Stopped(Signal::TSTP))
    );
    let reaped = sh.session.jobs.reap_done();
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].id, j1);
    assert_eq!(sh.session.jobs.len(), 1);

    sh.session
        .hooks
        .add_hook(ZshHookKind::Precmd, "p10k_precmd".into());
    sh.session
        .hooks
        .add_hook(ZshHookKind::Precmd, "p10k_precmd".into());
    assert_eq!(sh.session.hooks.hooks(ZshHookKind::Precmd).len(), 1);

    sh.session.modules.autoload("zsh/parameter");
    assert_eq!(
        sh.session.modules.state(b"zsh/parameter"),
        Some(ModuleState::Autoloaded)
    );
    sh.session.modules.load("zsh/parameter");
    assert!(sh.session.modules.is_loaded(b"zsh/parameter"));
}

#[test]
fn export_env_pairs_cached_hits_on_non_export_and_invalidates_on_export_changes() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let policy = sh.core.options;
    let foo = sh.intern_str("FOO");
    let loc = sh.intern_str("LOC");

    sh.core
        .scopes
        .set_var(foo, Value::Scalar("1".into()), AssignScope::Export, &policy)
        .unwrap();
    let e1 = sh.core.scopes.export_env_pairs_cached(&sh.core.interner);
    assert_eq!(e1.len(), 1);
    assert_eq!(e1[0].as_bytes(), b"FOO=1");

    // Non-exported global mutation keeps the cached Arc identical (zero rebuild).
    let epoch_before = sh.core.scopes.export_epoch();
    sh.core
        .scopes
        .set_var(
            loc,
            Value::Scalar("x".into()),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert_eq!(sh.core.scopes.export_epoch(), epoch_before);
    let e2 = sh.core.scopes.export_env_pairs_cached(&sh.core.interner);
    assert!(Arc::ptr_eq(&e1, &e2));

    // Exported mutation invalidates and rebuilds.
    sh.core
        .scopes
        .set_var(
            foo,
            Value::Scalar("2".into()),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    let e3 = sh.core.scopes.export_env_pairs_cached(&sh.core.interner);
    assert!(!Arc::ptr_eq(&e1, &e3));
    assert_eq!(e3[0].as_bytes(), b"FOO=2");

    // TempEnv overlay and pop both invalidate cleanly.
    sh.core
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
    sh.core
        .scopes
        .set_var(
            foo,
            Value::Scalar("tmp".into()),
            AssignScope::EnvPrefix,
            &policy,
        )
        .unwrap();
    let e4 = sh.core.scopes.export_env_pairs_cached(&sh.core.interner);
    assert_eq!(e4[0].as_bytes(), b"FOO=tmp");
    let _ = sh.core.scopes.pop_frame();
    let e5 = sh.core.scopes.export_env_pairs_cached(&sh.core.interner);
    assert_eq!(e5[0].as_bytes(), b"FOO=2");
}

#[test]
fn value_size_and_mutate_var_in_place_invariants() {
    assert_eq!(std::mem::size_of::<Value>(), 32);

    let mut sh = ShellState::new(DialectId::Zsh, false);
    let policy = sh.core.options;
    let sym_comps = sh.intern_str("_comps");
    let sym_ro = sh.intern_str("RO_ARR");
    let sym_fn = sh.intern_str("f");

    sh.core
        .scopes
        .set_var(
            sym_comps,
            Value::AssocArray(Arc::default()),
            AssignScope::Assoc,
            &policy,
        )
        .unwrap();
    let epoch_before = sh.core.scopes.scope_epoch();
    let outcome = sh
        .core
        .scopes
        .mutate_var_in_place(sym_comps, AssignScope::Default, false, |val| {
            val.set_assoc(SmallBytes::from("git"), SmallBytes::from("_git"));
            true
        })
        .unwrap();
    assert_eq!(outcome, InPlaceOutcome::Mutated);
    assert_eq!(sh.core.scopes.scope_epoch(), epoch_before);
    assert_eq!(
        sh.core
            .scopes
            .get(sym_comps)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(b"git")),
        Some(SmallBytes::from("_git"))
    );

    // Readonly rejection must never invoke closure or mutate slot.
    sh.core
        .scopes
        .set_var(
            sym_ro,
            Value::DenseArray(vec![SmallBytes::from("a")]),
            AssignScope::Readonly,
            &policy,
        )
        .unwrap();
    let err = sh
        .core
        .scopes
        .mutate_var_in_place(sym_ro, AssignScope::Default, false, |val| {
            if let Value::DenseArray(v) = val {
                v.push(SmallBytes::from("mutated"));
            }
            true
        });
    assert_eq!(err, Err(StateError::ReadonlyVariable { name: sym_ro }));
    assert_eq!(
        sh.core.scopes.get(sym_ro).and_then(|s| s.value.as_ref()),
        Some(&Value::DenseArray(vec![SmallBytes::from("a")]))
    );

    // `AssignScope::Local` in a function frame must not mutate an outer frame slot.
    sh.push_function_frame(sym_fn, DialectId::Zsh, vec![]);
    let local_outcome = sh
        .core
        .scopes
        .mutate_var_in_place(sym_comps, AssignScope::Local, false, |val| {
            val.set_assoc(SmallBytes::from("bad"), SmallBytes::from("leaked"));
            true
        })
        .unwrap();
    assert_eq!(local_outcome, InPlaceOutcome::Fallback);
    assert_eq!(
        sh.core
            .scopes
            .get(sym_comps)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(b"bad")),
        None
    );
}
