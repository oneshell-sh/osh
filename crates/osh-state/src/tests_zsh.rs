use std::sync::Arc;

use osh_core::{DialectId, OptId, SmallBytes, SourceId, Span};
use osh_hir::{AssignScope, HirUnit};

use crate::option_table::OPTION_SPECS;
use crate::{
    AutoloadSpec, AutoloadTable, CompDefTable, HistoryStore, KeymapTable, ResolvedOption,
    ShellState, Value, VarFlags, WidgetKind, WidgetTable, ZStyleTable, resolve_option,
};

#[test]
fn autoload_and_compdef_tables() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let compinit = sh.intern_str("compinit");
    let colors = sh.intern_str("colors");

    let mut table = AutoloadTable::new();
    assert!(table.is_empty());
    let uz = AutoloadSpec {
        unaliased: true,
        zsh_style: true,
        ..AutoloadSpec::default()
    };
    let xk = AutoloadSpec {
        ksh_style: true,
        silent: true,
        ..AutoloadSpec::default()
    };
    assert_eq!(table.register(compinit, uz.clone()), None);
    assert_eq!(table.register(colors, xk.clone()), None);
    assert_eq!(table.len(), 2);
    assert!(table.contains(compinit));
    assert_eq!(table.get(compinit), Some(&uz));
    assert_eq!(table.get(colors), Some(&xk));
    assert_eq!(table.iter().count(), 2);
    assert_eq!(table.remove(compinit), Some(uz));
    assert!(!table.contains(compinit));
    table.clear();
    assert!(table.is_empty());

    let mut compdefs = CompDefTable::new();
    assert!(compdefs.is_empty());
    assert_eq!(compdefs.set("git", "_git"), None);
    assert_eq!(compdefs.set("cargo", "_cargo"), None);
    assert_eq!(compdefs.get(b"git"), Some(&SmallBytes::from("_git")));
    assert!(compdefs.contains(b"cargo"));
    assert_eq!(compdefs.len(), 2);
    assert_eq!(compdefs.iter().count(), 2);
    assert_eq!(compdefs.remove(b"git"), Some(SmallBytes::from("_git")));
    assert!(!compdefs.contains(b"git"));
    compdefs.clear();
    assert!(compdefs.is_empty());
}

#[test]
fn zstyle_table_specificity_override_delete_and_custom_matcher() {
    let mut zstyles = ZStyleTable::new();
    assert!(zstyles.is_empty());

    zstyles.set(
        ":completion:*",
        "matcher-list",
        vec!["m:{a-z}={A-Z}".into()],
    );
    zstyles.set(
        ":completion:*:descriptions",
        "format",
        vec!["%B%d%b".into()],
    );
    zstyles.set(":completion:*:git:*", "matcher-list", vec!["r:|=*".into()]);
    zstyles.set(
        ":completion::complete:git:argument-1",
        "matcher-list",
        vec!["exact-git".into()],
    );

    assert_eq!(zstyles.len(), 4);
    assert_eq!(zstyles.list().len(), 4);

    // Exact match beats wildcard matches, more specific wildcard beats generic wildcard.
    assert_eq!(
        zstyles.lookup(b":completion::complete:git:argument-1", b"matcher-list"),
        Some(&[SmallBytes::from("exact-git")][..])
    );
    assert_eq!(
        zstyles.lookup(b":completion::complete:git:options", b"matcher-list"),
        Some(&[SmallBytes::from("r:|=*")][..])
    );
    assert_eq!(
        zstyles.lookup(b":completion::complete:ls:options", b"matcher-list"),
        Some(&[SmallBytes::from("m:{a-z}={A-Z}")][..])
    );
    assert_eq!(
        zstyles.lookup(b":completion::complete:ls", b"missing"),
        None
    );

    // Override existing (pattern, style) in place without duplicating entries.
    zstyles.set(":completion:*", "matcher-list", vec!["updated".into()]);
    assert_eq!(zstyles.len(), 4);
    assert_eq!(
        zstyles.lookup(b":completion::complete:ls:options", b"matcher-list"),
        Some(&[SmallBytes::from("updated")][..])
    );

    // Custom matcher lets osh-builtins plug in osh-pattern without coupling crates.
    let custom = zstyles.lookup_with(b"anything", b"format", |pat, _| {
        pat.ends_with(b":descriptions")
    });
    assert_eq!(custom, Some(&[SmallBytes::from("%B%d%b")][..]));

    // Targeted delete by pattern + style, by pattern only, and delete all.
    assert_eq!(
        zstyles.delete(Some(b":completion:*"), Some(b"matcher-list")),
        1
    );
    assert_eq!(zstyles.delete(Some(b":completion:*:git:*"), None), 1);
    assert_eq!(zstyles.len(), 2);
    assert_eq!(zstyles.delete(None, None), 2);
    assert!(zstyles.is_empty());
}

#[test]
fn widget_table_lazy_builtins_user_completion_alias_and_delete() {
    let fresh = WidgetTable::new();
    let mut materialized = WidgetTable::new();
    materialized.ensure_builtins();
    assert_eq!(fresh, materialized);
    assert!(!fresh.is_empty());

    for core_widget in [
        b"self-insert".as_slice(),
        b"accept-line",
        b"backward-delete-char",
        b"beginning-of-line",
        b"end-of-line",
        b"up-line-or-history",
        b"down-line-or-history",
        b"expand-or-complete",
        b"kill-line",
        b"clear-screen",
        b"history-incremental-search-backward",
    ] {
        assert_eq!(
            fresh.get(core_widget),
            Some(&WidgetKind::Builtin(SmallBytes::from_slice(core_widget)))
        );
    }

    // Dot-prefixed builtin alias resolves even when user overrides the unprefixed widget.
    let mut widgets = WidgetTable::new();
    widgets.define_user("self-insert", "_zsh_autosuggest_bound_self_insert");
    assert_eq!(
        widgets.get(b"self-insert"),
        Some(&WidgetKind::User(
            "_zsh_autosuggest_bound_self_insert".into()
        ))
    );
    assert_eq!(
        widgets.get(b".self-insert"),
        Some(&WidgetKind::Builtin("self-insert".into()))
    );

    widgets.define_completion("my-comp", "complete-word", "_my_comp");
    assert_eq!(
        widgets.get(b"my-comp"),
        Some(&WidgetKind::Completion {
            name: "_my_comp".into(),
            builtin: "complete-word".into(),
        })
    );

    assert!(widgets.alias_widget("my-accept", b"accept-line"));
    assert_eq!(
        widgets.get(b"my-accept"),
        Some(&WidgetKind::Builtin("accept-line".into()))
    );
    assert!(!widgets.alias_widget("bad-alias", b"no-such-widget"));

    assert_eq!(
        widgets.delete(b"my-accept"),
        Some(WidgetKind::Builtin("accept-line".into()))
    );
    assert_eq!(widgets.get(b"my-accept"), None);
    assert_eq!(widgets.iter().count(), widgets.len());
}

#[test]
fn keymap_table_defaults_bind_unbind_links_and_main_selection() {
    let fresh = KeymapTable::new();
    let mut materialized = KeymapTable::new();
    materialized.ensure_initialized();
    assert_eq!(fresh, materialized);

    assert_eq!(fresh.main_target(), b"emacs");
    assert_eq!(
        fresh.lookup(b"main", b"\r"),
        Some(&SmallBytes::from("accept-line"))
    );
    assert_eq!(
        fresh.lookup(b"main", b"\x12"),
        Some(&SmallBytes::from("history-incremental-search-backward"))
    );
    assert_eq!(
        fresh.lookup(b"viins", b"\x1b"),
        Some(&SmallBytes::from("vi-cmd-mode"))
    );
    assert_eq!(
        fresh.lookup(b"vicmd", b"i"),
        Some(&SmallBytes::from("vi-insert"))
    );
    assert!(fresh.keymap_bindings(b"isearch").is_some());
    assert!(fresh.keymap_bindings(b".safe").is_some());
    assert!(fresh.keymap_bindings(b"command").is_some());
    assert!(fresh.keymap_bindings(b"viopp").is_some());
    assert!(fresh.keymap_bindings(b"visual").is_some());

    let mut km = KeymapTable::new();
    assert!(km.bind(b"main", b"\x12".as_slice(), "atuin-search"));
    assert_eq!(
        km.lookup(b"emacs", b"\x12"),
        Some(&SmallBytes::from("atuin-search"))
    );
    assert_eq!(
        km.unbind(b"main", b"\x12"),
        Some(crate::KeyBinding::Widget(SmallBytes::from("atuin-search")))
    );
    assert_eq!(km.lookup(b"main", b"\x12"), None);

    assert!(km.select_main("viins"));
    assert_eq!(km.main_target(), b"viins");
    assert_eq!(
        km.lookup(b"main", b"\x1b"),
        Some(&SmallBytes::from("vi-cmd-mode"))
    );

    assert!(km.new_keymap("custom"));
    assert!(!km.new_keymap("custom"));
    assert!(km.bind(b"custom", b"g".as_slice(), "accept-line"));
    assert!(km.link_keymap("custom-link", "custom"));
    assert_eq!(
        km.lookup(b"custom-link", b"g"),
        Some(&SmallBytes::from("accept-line"))
    );
    assert!(!km.link_keymap("broken", "does-not-exist"));
    assert!(km.keymap_names().contains(&SmallBytes::from("custom-link")));
}

#[test]
fn history_store_push_limit_extended_format_and_continuations() {
    let mut hist = HistoryStore::new();
    assert!(hist.is_empty());
    assert_eq!(hist.last_id(), 0);

    let id1 = hist.push(1_700_000_000, "echo hello");
    let id2 = hist.append_line(": 1700000010:0;git status");
    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(hist.len(), 2);
    assert_eq!(hist.get(1).unwrap().command, SmallBytes::from("echo hello"));
    assert_eq!(hist.get(2).unwrap().timestamp, 1_700_000_010);
    assert_eq!(hist.get(2).unwrap().command, SmallBytes::from("git status"));
    assert_eq!(hist.get(99), None);

    let raw = b": 1700000020:3;echo line1\\\nline2\n\nplain cmd\r\n";
    let loaded = hist.load_from_bytes(raw);
    assert_eq!(loaded, 2);
    assert_eq!(hist.len(), 4);
    assert_eq!(hist.get(3).unwrap().timestamp, 1_700_000_020);
    assert_eq!(
        hist.get(3).unwrap().command,
        SmallBytes::from("echo line1\nline2")
    );
    assert_eq!(hist.get(4).unwrap().timestamp, 0);
    assert_eq!(hist.get(4).unwrap().command, SmallBytes::from("plain cmd"));

    hist.set_max_entries(2);
    assert_eq!(hist.len(), 2);
    assert_eq!(hist.entries()[0].id, 3);
    assert_eq!(hist.entries()[1].id, 4);
    assert_eq!(hist.get(1), None);
    let id5 = hist.push(1_700_000_050, "ls -la");
    assert_eq!(id5, 5);
    assert_eq!(hist.len(), 2);
    assert_eq!(hist.entries()[0].id, 4);
    assert_eq!(hist.entries()[1].id, 5);
}

#[test]
fn function_entry_source_metadata_and_shell_state_fields() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    assert!(sh.core.arg0.is_empty());
    assert!(sh.core.zsh_argzero.is_empty());
    assert_eq!(sh.core.current_source_file, None);
    assert_eq!(sh.core.current_lineno, 0);
    assert!(sh.session.autoloads.is_empty());
    assert!(sh.session.zstyles.is_empty());
    assert!(sh.session.completion.is_none());
    assert!(sh.session.history.is_empty());
    assert!(sh.session.named_dirs.is_empty());
    assert!(sh.core.disabled_builtins.is_empty());
    assert!(sh.core.disabled_reswords.is_empty());
    assert!(sh.core.options.explicit.is_empty());

    let sym = sh.intern_str("my_func");
    let hir = Arc::new(HirUnit::new(DialectId::Zsh));
    let span = Span::new(SourceId(0), 0, 10);
    let entry = sh
        .functions_mut()
        .define(sym, DialectId::Zsh, hir, span, None);
    assert_eq!(entry.source_file, None);
    assert_eq!(entry.source_line, 0);

    assert!(
        sh.functions_mut()
            .set_source(sym, Some(SmallBytes::from("/home/user/.zshrc")), 42,)
    );
    let updated = sh.core.functions.get(sym).unwrap();
    assert_eq!(
        updated.source_file,
        Some(SmallBytes::from("/home/user/.zshrc"))
    );
    assert_eq!(updated.source_line, 42);
}

#[test]
fn extended_zsh_options_polarity_aliases_list_and_localoptions() {
    // OPTION_SPECS must be strictly sorted so binary search never misses an entry.
    for pair in OPTION_SPECS.windows(2) {
        assert!(
            pair[0].name < pair[1].name,
            "OPTION_SPECS out of order: {} >= {}",
            pair[0].name,
            pair[1].name
        );
    }

    let mut sh = ShellState::new(DialectId::Zsh, false);
    let listed = sh.list_zsh_options();
    assert_eq!(listed.len(), OPTION_SPECS.len());
    for (name, val) in &listed {
        let name_str = std::str::from_utf8(name.as_bytes()).unwrap();
        assert_eq!(sh.get_zsh_option(name_str), Some(*val));
    }

    // Check key extended options and polarity defaults matching Zsh 5.9.2.
    assert_eq!(sh.get_zsh_option("prompt_subst"), Some(false));
    assert_eq!(sh.get_zsh_option("promptvars"), Some(false));
    assert_eq!(sh.get_zsh_option("beep"), Some(true));
    assert_eq!(sh.get_zsh_option("no_beep"), Some(false));
    assert_eq!(sh.get_zsh_option("glob_assign"), Some(false));
    assert_eq!(sh.get_zsh_option("function_argzero"), Some(true));
    assert_eq!(sh.get_zsh_option("bsd_echo"), Some(false));
    assert_eq!(sh.get_zsh_option("brace_expand"), Some(true));
    assert_eq!(sh.get_zsh_option("ignore_braces"), Some(false));
    assert_eq!(sh.get_zsh_option("log"), Some(true));
    assert_eq!(sh.get_zsh_option("hist_no_functions"), Some(false));
    assert_eq!(sh.get_zsh_option("interactive"), Some(false));
    assert_eq!(sh.get_zsh_option("zle"), Some(false));
    assert_eq!(sh.get_zsh_option("monitor"), Some(false));
    assert_eq!(sh.get_zsh_option("rcs"), Some(true));
    assert_eq!(sh.get_zsh_option("global_rcs"), Some(true));

    // Interactive defaults turn on interactive/zle/monitor/hashdirs.
    let interactive_sh = ShellState::new(DialectId::Zsh, true);
    assert_eq!(interactive_sh.get_zsh_option("interactive"), Some(true));
    assert_eq!(interactive_sh.get_zsh_option("zle"), Some(true));
    assert_eq!(interactive_sh.get_zsh_option("monitor"), Some(true));
    assert_eq!(interactive_sh.get_zsh_option("hashdirs"), Some(true));

    // Negation and alias synchronization.
    sh.set_zsh_option("no_beep", true).unwrap();
    assert_eq!(sh.get_zsh_option("beep"), Some(false));
    assert_eq!(sh.get_zsh_option("no_beep"), Some(true));

    sh.set_zsh_option("prompt_subst", true).unwrap();
    assert_eq!(sh.get_zsh_option("promptvars"), Some(true));
    assert!(sh.core.options.prompt_subst());

    sh.set_zsh_option("nobraceexpand", true).unwrap();
    assert_eq!(sh.get_zsh_option("brace_expand"), Some(false));
    assert_eq!(sh.get_zsh_option("ignore_braces"), Some(true));

    sh.set_zsh_option("nolog", true).unwrap();
    assert_eq!(sh.get_zsh_option("log"), Some(false));
    assert_eq!(sh.get_zsh_option("hist_no_functions"), Some(true));

    sh.set_zsh_option("hist_append", false).unwrap();
    assert_eq!(sh.get_zsh_option("append_history"), Some(false));

    sh.set_zsh_option("physical", true).unwrap();
    assert_eq!(sh.get_zsh_option("chase_links"), Some(true));

    sh.set_zsh_option("glob_assign", true).unwrap();
    sh.set_zsh_option("bsd_echo", true).unwrap();
    sh.set_zsh_option("no_function_argzero", true).unwrap();
    assert_eq!(sh.get_zsh_option("glob_assign"), Some(true));
    assert_eq!(sh.get_zsh_option("bsd_echo"), Some(true));
    assert_eq!(sh.get_zsh_option("function_argzero"), Some(false));

    // Verify OptId resolution preserves Copy semantics.
    assert_eq!(
        resolve_option("no_beep"),
        Some(ResolvedOption {
            option: OptId::Beep,
            negated: true,
        })
    );

    // LOCAL_OPTIONS restores options and prompt_subst on function exit.
    let fn_sym = sh.intern_str("scoped_opts");
    sh.push_function_frame(fn_sym, DialectId::Zsh, Vec::new());
    sh.set_zsh_option("local_options", true).unwrap();
    sh.set_zsh_option("prompt_subst", false).unwrap();
    sh.set_zsh_option("auto_cd", true).unwrap();
    assert_eq!(sh.get_zsh_option("auto_cd"), Some(true));
    assert_eq!(sh.get_zsh_option("prompt_subst"), Some(false));
    sh.pop_function_frame();
    assert_eq!(sh.get_zsh_option("auto_cd"), Some(false));
    assert_eq!(sh.get_zsh_option("prompt_subst"), Some(true));
}

#[test]
fn init_default_fpath_ties_path_and_fpath_idempotently() {
    let mut sh = ShellState::from_env_pairs(&[
        ("PATH".into(), "/usr/local/bin:/usr/bin".into()),
        ("FPATH".into(), "/custom/funcs:/more/funcs".into()),
    ]);
    sh.init_default_fpath();

    let sym_path_upper = sh.intern_str("PATH");
    let sym_path_lower = sh.intern_str("path");
    let sym_fpath_upper = sh.intern_str("FPATH");
    let sym_fpath_lower = sh.intern_str("fpath");

    let path_arr = sh
        .core
        .scopes
        .get(sym_path_lower)
        .and_then(|s| s.value.as_ref())
        .unwrap()
        .as_slice_elements();
    assert_eq!(
        path_arr,
        vec![
            SmallBytes::from("/usr/local/bin"),
            SmallBytes::from("/usr/bin")
        ]
    );

    assert_eq!(
        sh.core.fpath,
        vec![
            SmallBytes::from("/custom/funcs"),
            SmallBytes::from("/more/funcs")
        ]
    );

    // Mutating `path` updates `PATH`; mutating `fpath` updates `FPATH`.
    let policy = sh.core.options;
    sh.core
        .scopes
        .set_var(
            sym_path_lower,
            Value::DenseArray(vec!["/opt/bin".into(), "/bin".into()]),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert_eq!(
        sh.core
            .scopes
            .get(sym_path_upper)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("/opt/bin:/bin".into()))
    );

    sh.core
        .scopes
        .set_var(
            sym_fpath_lower,
            Value::DenseArray(vec!["/a".into(), "/b".into()]),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert_eq!(
        sh.core
            .scopes
            .get(sym_fpath_upper)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("/a:/b".into()))
    );

    // Second call is idempotent and preserves existing tied values.
    sh.init_default_fpath();
    assert_eq!(
        sh.core
            .scopes
            .get(sym_fpath_upper)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("/a:/b".into()))
    );
}

#[test]
fn default_fpath_starts_with_zsh_site_functions_order() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    sh.init_default_fpath();
    assert!(sh.core.fpath.len() >= 2);
    assert_eq!(
        sh.core.fpath[0],
        SmallBytes::from("/usr/local/share/zsh/site-functions")
    );
    assert_eq!(
        sh.core.fpath[1],
        SmallBytes::from("/usr/share/zsh/site-functions")
    );
}

#[test]
fn syntax_options_and_noexec_project_through_zsh_options() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    for (opt, check) in [
        (
            "shglob",
            (|s: &ShellState| s.syntax_view().sh_glob) as fn(&ShellState) -> bool,
        ),
        ("posixaliases", |s| s.syntax_view().posix_aliases),
        ("posixstrings", |s| s.syntax_view().posix_strings),
        ("aliasfuncdef", |s| s.syntax_view().alias_func_def),
        ("ignoreclosebraces", |s| s.syntax_view().ignore_close_braces),
        ("cshjunkieloops", |s| s.syntax_view().csh_junkie_loops),
        ("cshjunkiequotes", |s| s.syntax_view().csh_junkie_quotes),
        ("shortrepeat", |s| s.syntax_view().short_repeat),
        ("kshtypeset", |s| s.syntax_view().ksh_typeset),
    ] {
        assert!(!check(&sh), "{opt} should default false in Zsh");
        sh.set_zsh_option(opt, true).unwrap();
        assert!(check(&sh), "{opt} should project true");
        assert_eq!(sh.get_zsh_option(opt), Some(true));
        sh.set_zsh_option(opt, false).unwrap();
        assert!(!check(&sh), "{opt} should project false");
    }

    assert!(!sh.core.options.no_exec());
    assert_eq!(sh.get_zsh_option("exec"), Some(true));
    assert_eq!(sh.get_zsh_option("noexec"), Some(false));
    sh.set_zsh_option("noexec", true).unwrap();
    assert!(sh.core.options.no_exec());
    assert_eq!(sh.get_zsh_option("exec"), Some(false));
    sh.set_zsh_option("exec", true).unwrap();
    assert!(!sh.core.options.no_exec());
}

#[test]
fn private_var_visibility_hides_from_nested_functions_and_preserves_exports() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    let policy = sh.core.options;
    let x = sh.intern_str("x");
    let exp = sh.intern_str("exp_priv");
    let outer_fn = sh.intern_str("outer");
    let inner_fn = sh.intern_str("inner");

    sh.core
        .scopes
        .set_var(
            x,
            Value::Scalar("global".into()),
            AssignScope::Global,
            &policy,
        )
        .unwrap();

    sh.push_function_frame(outer_fn, DialectId::Zsh, Vec::new());
    sh.core
        .scopes
        .declare_local(x, Some(Value::Scalar("in_outer".into())), VarFlags::PRIVATE)
        .unwrap();
    sh.core
        .scopes
        .declare_local(
            exp,
            Some(Value::Scalar("exported".into())),
            VarFlags::PRIVATE | VarFlags::EXPORT,
        )
        .unwrap();
    assert_eq!(
        sh.core.scopes.get(x).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("in_outer".into()))
    );

    sh.push_function_frame(inner_fn, DialectId::Zsh, Vec::new());
    // Inner function cannot see outer's private `x`; it sees global `x`.
    assert_eq!(
        sh.core.scopes.get(x).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("global".into()))
    );
    // Inner function cannot see outer's private `exp_priv`, but child envp still exports it.
    assert!(sh.core.scopes.get(exp).is_none());
    let envp = sh.core.scopes.export_env_pairs(&sh.core.interner);
    assert!(envp.iter().any(|e| e.as_bytes() == b"exp_priv=exported"));

    // Mutating `x` in inner updates global `x`, leaving outer's private `x` untouched.
    sh.core
        .scopes
        .set_var(
            x,
            Value::Scalar("mutated".into()),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    sh.pop_function_frame();

    assert_eq!(
        sh.core.scopes.get(x).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("in_outer".into()))
    );
    sh.pop_function_frame();
    assert_eq!(
        sh.core.scopes.get(x).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("mutated".into()))
    );
}

#[test]
fn module_registry_feature_gating_and_zsh_defaults() {
    let mut sh = ShellState::new(DialectId::Zsh, false);
    assert!(sh.session.modules.is_builtin_enabled(b"print"));
    assert!(!sh.session.modules.is_builtin_enabled(b"strftime"));
    assert!(!sh.session.modules.is_param_feature_enabled(b"EPOCHSECONDS"));
    assert!(sh.session.modules.is_builtin_enabled(b"zstyle"));
    assert!(sh.session.modules.is_param_feature_enabled(b"options"));

    sh.session.modules.load("zsh/datetime");
    sh.session.modules.features.set_enabled_features(
        SmallBytes::from("zsh/datetime"),
        vec![crate::ModuleFeature::new(
            crate::ModuleFeatureKind::Param,
            "EPOCHSECONDS",
        )],
    );
    assert!(!sh.session.modules.is_builtin_enabled(b"strftime"));
    assert!(sh.session.modules.is_param_feature_enabled(b"EPOCHSECONDS"));
    assert!(
        !sh.session
            .modules
            .is_param_feature_enabled(b"EPOCHREALTIME")
    );

    sh.init_defaults();
    let nullcmd = sh.core.interner.lookup(b"NULLCMD").unwrap();
    let readnullcmd = sh.core.interner.lookup(b"READNULLCMD").unwrap();
    let run_help = sh.core.interner.lookup(b"run-help").unwrap();
    assert_eq!(
        sh.core.scopes.get(nullcmd).and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("cat".into()))
    );
    assert_eq!(
        sh.core
            .scopes
            .get(readnullcmd)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar("more".into()))
    );
    assert_eq!(
        sh.core
            .aliases
            .get_normal(run_help)
            .map(SmallBytes::as_bytes),
        Some(b"man".as_slice())
    );
}

#[test]
fn shlvl_strtol_parsing_unset_preserves_export_and_arrays_do_not_export() {
    let mut sh =
        ShellState::from_env_pairs(&[(SmallBytes::from("SHLVL"), SmallBytes::from("1+RANDOM"))]);
    sh.init_defaults();
    let sym_shlvl = sh.core.interner.lookup(b"SHLVL").unwrap();
    let slot = sh.core.scopes.get(sym_shlvl).unwrap();
    assert_eq!(slot.value, Some(Value::Integer(2)));
    assert!(
        slot.flags
            .contains(VarFlags::EXPORT | VarFlags::INTEGER | VarFlags::SPECIAL)
    );

    assert!(sh.core.scopes.unset_var(sym_shlvl).unwrap());
    assert!(
        sh.core
            .scopes
            .export_env_pairs(&sh.core.interner)
            .iter()
            .all(|p| !p.as_bytes().starts_with(b"SHLVL="))
    );

    let policy = sh.core.options;
    sh.core
        .scopes
        .set_var(
            sym_shlvl,
            Value::Scalar("1".into()),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    assert!(
        sh.core
            .scopes
            .export_env_pairs(&sh.core.interner)
            .iter()
            .any(|p| p.as_bytes() == b"SHLVL=1")
    );

    let sym_arr = sh.intern_str("ARR_NO_EXPORT");
    sh.core
        .scopes
        .declare_local(
            sym_arr,
            Some(Value::DenseArray(vec!["whaat".into()])),
            VarFlags::EXPORT | VarFlags::ARRAY,
        )
        .unwrap();
    assert!(
        sh.core
            .scopes
            .export_env_pairs(&sh.core.interner)
            .iter()
            .all(|p| !p.as_bytes().starts_with(b"ARR_NO_EXPORT="))
    );
    assert!(sh.elapsed_seconds_f64() >= 0.0);
}
