//! Phase 3 Wave B unit tests for lazy Zsh special parameters, subscript pattern flags
//! (`[(I)]`, `[(i)]`, `[(R)]`, `[(r)]`, `[(k)]`, `[(K)]`), array filtering (`:#`, `(M)`),
//! `(e)` evaluation, and `(w)` word count.

use osh_core::{DialectId, Fd, Pid, SmallBytes};
use osh_hir::{
    AssignScope, HirUnit, LengthUnit, ParamExpand, ParamOp, ParamTarget, SimpleCmd, Stmt,
    Subscript, WordExpr, WordId, WordPart,
};
use osh_state::{ShellState, Value};
use osh_sys::{FdIo, MockWorld};
use rustc_hash::FxHashMap;
use smallvec::smallvec;
use std::sync::Arc;

use crate::tests::{TestBuiltins, flags, lit_word, span};
use crate::traits::NoopEvalHost;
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

fn run_echo(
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

#[test]
fn lazy_scalars_and_virtual_tables() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.set_hostname("zenbook");
    world.set_ids(1000, 1000, 100, 100);
    world.set_ppid(Pid(4242));
    world.set_realtime(1_700_000_123, 456_789_000);
    world.set_tty(Fd::STDIN, "/dev/pts/1");

    state.core.zsh_argzero = SmallBytes::from("/bin/zsh");
    state.core.current_lineno = 99;
    state
        .session
        .named_dirs
        .insert(SmallBytes::from("proj"), SmallBytes::from("/srv/proj"));
    state.session.dir_stack.push(SmallBytes::from("/tmp"));
    state.core.fpath.push(SmallBytes::from("/mock/fpath"));

    let sym_g = state.intern_str("L");
    state
        .aliases_mut()
        .set_global(sym_g, SmallBytes::from("| less"));
    let sym_s = state.intern_str("rs");
    state
        .aliases_mut()
        .set_suffix(sym_s, SmallBytes::from("nvim"));

    state.session.modules.load(SmallBytes::from("zsh/datetime"));
    let policy = state.core.options;
    let sym_path_upper = state.intern_str("PATH");
    state
        .core
        .scopes
        .set_var(
            sym_path_upper,
            Value::Scalar(SmallBytes::from("/usr/bin:/bin")),
            AssignScope::Export,
            &policy,
        )
        .unwrap();

    let mut unit = HirUnit::new(DialectId::Zsh);
    let scalar_words: Vec<WordId> = [
        "ZSH_VERSION",
        "ZSH_PATCHLEVEL",
        "ZSH_NAME",
        "ZSH_ARGZERO",
        "HOST",
        "UID",
        "EUID",
        "GID",
        "EGID",
        "PPID",
        "TTY",
        "LINENO",
        "EPOCHSECONDS",
        "EPOCHREALTIME",
        "FPATH",
    ]
    .iter()
    .map(|name| {
        let sym = state.intern_str(name);
        param_word(&mut unit, ParamExpand::named(sym))
    })
    .collect();
    assert_eq!(
        run_echo(&mut state, &mut world, unit, scalar_words),
        "5.9.2 osh-0.1.0 zsh /bin/zsh zenbook 1000 1000 100 100 4242 /dev/pts/1 99 1700000123 1700000123.456789 /mock/fpath"
    );

    // Check virtual tables: galiases, saliases, nameddirs, dirstack, path, options, reswords.
    let mut tunit = HirUnit::new(DialectId::Zsh);
    let sym_ga = state.intern_str("galiases");
    let sym_sa = state.intern_str("saliases");
    let sym_nd = state.intern_str("nameddirs");
    let sym_ds = state.intern_str("dirstack");
    let sym_pl = state.intern_str("path");
    let sym_opts = state.intern_str("options");
    let sym_rw = state.intern_str("reswords");

    let k_l = lit_word(&mut tunit, "L");
    let k_rs = lit_word(&mut tunit, "rs");
    let k_proj = lit_word(&mut tunit, "proj");
    let k_gassign = lit_word(&mut tunit, "globassign");
    let k_multios = lit_word(&mut tunit, "multios");
    let k_if = lit_word(&mut tunit, "(r)if");

    let words = vec![
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_l)),
                ..ParamExpand::named(sym_ga)
            },
        ),
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_rs)),
                ..ParamExpand::named(sym_sa)
            },
        ),
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_proj)),
                ..ParamExpand::named(sym_nd)
            },
        ),
        param_word(&mut tunit, ParamExpand::named(sym_ds)),
        param_word(&mut tunit, ParamExpand::named(sym_pl)),
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_gassign)),
                ..ParamExpand::named(sym_opts)
            },
        ),
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_multios)),
                ..ParamExpand::named(sym_opts)
            },
        ),
        param_word(
            &mut tunit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_if)),
                ..ParamExpand::named(sym_rw)
            },
        ),
    ];
    assert_eq!(
        run_echo(&mut state, &mut world, tunit, words),
        "| less nvim /srv/proj /tmp /usr/bin /bin off on if"
    );
}

#[test]
fn subscript_pattern_flags_filtering_and_word_count() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.set_hostname("zenbook");

    state.session.modules.load("zsh/parameter");
    state.session.modules.load("zsh/zle");
    state.session.modules.autoload("zsh/datetime");
    let widgets = &mut state.ensure_zle_mut().widgets;
    widgets.define_user("zle-line-init", "_my_init");
    widgets.define_user("zle-line-finish", "_my_fin");

    let sym_arr = state.intern_str("arr");
    let sym_words = state.intern_str("words_str");
    let sym_pats = state.intern_str("pats");
    let policy = state.core.options;
    let set = |st: &mut ShellState, s, v, sc| st.core.scopes.set_var(s, v, sc, &policy).unwrap();
    set(
        &mut state,
        sym_arr,
        Value::DenseArray(vec![
            SmallBytes::from("foo1"),
            SmallBytes::from("bar"),
            SmallBytes::from("foo2"),
            SmallBytes::from("baz"),
        ]),
        AssignScope::Default,
    );
    set(
        &mut state,
        sym_words,
        Value::Scalar(SmallBytes::from("  alpha   beta  gamma ")),
        AssignScope::Default,
    );

    let mut pat_map = FxHashMap::default();
    pat_map.insert(SmallBytes::from("a*"), SmallBytes::from("match_a"));
    pat_map.insert(SmallBytes::from("b*"), SmallBytes::from("match_b"));
    set(
        &mut state,
        sym_pats,
        Value::AssocArray(Arc::new(pat_map)),
        AssignScope::Assoc,
    );

    let sym_modules = state.intern_str("modules");
    let sym_widgets = state.intern_str("widgets");
    let sym_params = state.intern_str("parameters");

    let mut unit = HirUnit::new(DialectId::Zsh);
    let sub_r_loaded = lit_word(&mut unit, "(R)loaded");
    let sub_i_zle = lit_word(&mut unit, "(I)zle-*");
    let sub_arr_i = lit_word(&mut unit, "(i)foo*");
    let sub_arr_big_i = lit_word(&mut unit, "(I)foo*");
    let sub_k_abc = lit_word(&mut unit, "(k)abc");
    let sub_big_k_abc = lit_word(&mut unit, "(K)abc");
    let w_pat_foo = lit_word(&mut unit, "foo*");
    let k_arr = lit_word(&mut unit, "arr");

    let words = vec![
        // ${(k)modules[(R)loaded]}
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_r_loaded)),
                zsh_flags: flags(|f| f.keys = true),
                ..ParamExpand::named(sym_modules)
            },
        ),
        // ${(k)widgets[(I)zle-*]}
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_i_zle)),
                zsh_flags: flags(|f| f.keys = true),
                ..ParamExpand::named(sym_widgets)
            },
        ),
        // ${arr[(i)foo*]} -> 1, ${arr[(I)foo*]} -> 3
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_arr_i)),
                ..ParamExpand::named(sym_arr)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_arr_big_i)),
                ..ParamExpand::named(sym_arr)
            },
        ),
        // ${pats[(k)abc]} -> match_a, ${(k)pats[(K)abc]} -> a*
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_k_abc)),
                ..ParamExpand::named(sym_pats)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_big_k_abc)),
                zsh_flags: flags(|f| f.keys = true),
                ..ParamExpand::named(sym_pats)
            },
        ),
        // ${arr:#foo*} -> bar baz
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Filter { pattern: w_pat_foo },
                ..ParamExpand::named(sym_arr)
            },
        ),
        // ${(M)#arr:#foo*} -> 2
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Length,
                ..ParamExpand::of(ParamTarget::Nested(Box::new(ParamExpand {
                    op: ParamOp::Filter { pattern: w_pat_foo },
                    zsh_flags: flags(|f| f.report.matched = true),
                    ..ParamExpand::named(sym_arr)
                })))
            },
        ),
        // ${(w)#words_str}
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Length,
                zsh_flags: flags(|f| f.length_unit = Some(LengthUnit::Words)),
                ..ParamExpand::named(sym_words)
            },
        ),
        // $parameters[arr]
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(k_arr)),
                ..ParamExpand::named(sym_params)
            },
        ),
    ];

    assert_eq!(
        run_echo(&mut state, &mut world, unit, words),
        "zsh/main zsh/parameter zsh/zle zle-line-finish zle-line-init 1 3 match_a a* bar baz 2 3 array"
    );
}

#[test]
fn exact_subscript_flag_lazy_tables_and_prompt_n_arg0() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    state.core.arg0 = SmallBytes::from("osh");
    let sym_m = state.intern_str("m");
    let sym_k = state.intern_str("k");
    let sym_cmds = state.intern_str("commands");
    let sym_bi = state.intern_str("builtins");
    let sym_al = state.intern_str("aliases");
    let sym_gal = state.intern_str("galiases");
    let sym_rw = state.intern_str("reswords");
    let sym_opt = state.intern_str("options");
    let sym_par = state.intern_str("parameters");

    let policy = state.core.options;
    let mut assoc = rustc_hash::FxHashMap::default();
    assoc.insert(SmallBytes::from("a*b"), SmallBytes::from("star"));
    assoc.insert(SmallBytes::from("(hello)"), SmallBytes::from("paren"));
    assoc.insert(SmallBytes::from("(e)foo"), SmallBytes::from("lit_ek"));
    let scopes = &mut state.core.scopes;
    scopes
        .set_var(
            sym_m,
            Value::AssocArray(Arc::new(assoc)),
            AssignScope::Global,
            &policy,
        )
        .unwrap();
    scopes
        .set_var(
            sym_k,
            Value::Scalar(SmallBytes::from("(e)foo")),
            AssignScope::Global,
            &policy,
        )
        .unwrap();
    let sym_ll = state.intern_str("ll");
    let sym_gg = state.intern_str("GG");
    state
        .aliases_mut()
        .set_normal(sym_ll, SmallBytes::from("ls -l"));
    state
        .aliases_mut()
        .set_global(sym_gg, SmallBytes::from("| grep"));

    let mut world = MockWorld::new();
    world.add_dir("/bin");
    let fd = world
        .open_fd(
            &osh_core::NulFreeBytes::new("/bin/mytool").unwrap(),
            osh_sys::OpenFlags::WRITE_TRUNC,
            0o755,
        )
        .unwrap();
    world.close_fd(fd).unwrap();
    let sym_path = state.intern_str("PATH");
    state
        .core
        .scopes
        .set_var(
            sym_path,
            Value::Scalar(SmallBytes::from("/bin")),
            AssignScope::Global,
            &policy,
        )
        .unwrap();

    let mut unit = HirUnit::new(DialectId::Zsh);
    let w_e_star = lit_word(&mut unit, "(e)a*b");
    let w_hello = lit_word(&mut unit, "(hello)");
    let w_var_k = param_word(&mut unit, ParamExpand::named(sym_k));
    let w_e_tool = lit_word(&mut unit, "(e)mytool");
    let w_e_echo = lit_word(&mut unit, "(e)echo");
    let w_e_ll = lit_word(&mut unit, "(e)ll");
    let w_e_gg = lit_word(&mut unit, "(e)GG");
    let w_ie_if = lit_word(&mut unit, "(Ie)if");
    let w_e_opt = lit_word(&mut unit, "(e)aliases");
    let w_e_par = lit_word(&mut unit, "(e)m");

    let words = vec![
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_star)),
                ..ParamExpand::named(sym_m)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_hello)),
                ..ParamExpand::named(sym_m)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_var_k)),
                ..ParamExpand::named(sym_m)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_tool)),
                ..ParamExpand::named(sym_cmds)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_echo)),
                ..ParamExpand::named(sym_bi)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_ll)),
                exists_test: true,
                ..ParamExpand::named(sym_al)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_gg)),
                exists_test: true,
                ..ParamExpand::named(sym_al)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_gg)),
                exists_test: true,
                ..ParamExpand::named(sym_gal)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_ie_if)),
                ..ParamExpand::named(sym_rw)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_opt)),
                ..ParamExpand::named(sym_opt)
            },
        ),
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(w_e_par)),
                ..ParamExpand::named(sym_par)
            },
        ),
    ];
    let out = run_echo(&mut state, &mut world, unit, words);
    let parts: Vec<&str> = out.split_whitespace().collect();
    assert_eq!(parts[0], "star");
    assert_eq!(parts[1], "paren");
    assert_eq!(parts[2], "lit_ek");
    assert_eq!(parts[3], "/bin/mytool");
    assert_eq!(parts[4], "defined");
    assert_eq!(parts[5], "1");
    assert_eq!(parts[6], "0");
    assert_eq!(parts[7], "1");
    assert!(parts[8].parse::<usize>().unwrap() > 0);
    assert_eq!(parts[9], "on");
    assert_eq!(parts[10], "association");

    // Verify `push_function_frame` / `pop_function_frame` update and restore `arg0` and `%N`.
    let outer_sym = state.intern_str("outer");
    let inner_sym = state.intern_str("inner");
    state.push_function_frame(outer_sym, DialectId::Zsh, Vec::new());
    assert_eq!(state.core.arg0.as_bytes(), b"outer");
    assert_eq!(
        crate::expand_prompt(b"%N", &state, &world).as_bytes(),
        b"outer"
    );
    // Simulate `source /tmp/plug.zsh` inside `outer`.
    let prev_sn = state
        .core
        .script_name
        .replace(SmallBytes::from("/tmp/plug.zsh"));
    let prev_a0 = std::mem::replace(&mut state.core.arg0, SmallBytes::from("/tmp/plug.zsh"));
    assert_eq!(
        crate::expand_prompt(b"%N", &state, &world).as_bytes(),
        b"/tmp/plug.zsh"
    );
    state.push_function_frame(inner_sym, DialectId::Zsh, Vec::new());
    assert_eq!(state.core.arg0.as_bytes(), b"inner");
    assert_eq!(
        crate::expand_prompt(b"%N", &state, &world).as_bytes(),
        b"inner"
    );
    state.pop_function_frame();
    assert_eq!(state.core.arg0.as_bytes(), b"/tmp/plug.zsh");
    assert_eq!(
        crate::expand_prompt(b"%N", &state, &world).as_bytes(),
        b"/tmp/plug.zsh"
    );
    state.core.script_name = prev_sn;
    state.core.arg0 = prev_a0;
    assert_eq!(state.core.arg0.as_bytes(), b"outer");
    state.pop_function_frame();
    assert_eq!(state.core.arg0.as_bytes(), b"osh");
    assert_eq!(
        crate::expand_prompt(b"%N", &state, &world).as_bytes(),
        b"osh"
    );
}

#[test]
fn zsh_w5a_modifiers_codepoint_subscript_brace_and_always() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let pol = state.core.options;

    let sym_w = state.intern_str("W");
    state
        .core
        .scopes
        .set_var(
            sym_w,
            Value::Scalar("FOOBAR".into()),
            AssignScope::Global,
            &pol,
        )
        .unwrap();
    let sym_s = state.intern_str("string");
    state
        .core
        .scopes
        .set_var(
            sym_s,
            Value::Scalar(SmallBytes::from_slice(b"foo\0bar")),
            AssignScope::Global,
            &pol,
        )
        .unwrap();
    let sym_lc = state.intern_str("LC_ALL");
    state
        .core
        .scopes
        .set_var(sym_lc, Value::Scalar("C".into()), AssignScope::Global, &pol)
        .unwrap();

    // 1. `:W_B_l` splits on `B`, preserves `B`, lowercases each word -> `fooBar`.
    let mut unit = HirUnit::new(DialectId::Zsh);
    let w_mod = param_word(
        &mut unit,
        ParamExpand {
            modifiers: smallvec![osh_hir::ZshModifier::WordApply {
                sep: Some(SmallBytes::from("B")),
                inner: Box::new(osh_hir::ZshModifier::Lower),
            }],
            ..ParamExpand::named(sym_w)
        },
    );
    // 2. `${string[(pws:\0:)1]}` splits on decoded NUL byte -> `foo`.
    let w_sub_key = unit.alloc_word(WordExpr::literal("(pws:\\0:)1", false), span());
    let w_sub = param_word(
        &mut unit,
        ParamExpand {
            subscript: Some(Subscript::Key(w_sub_key)),
            ..ParamExpand::named(sym_s)
        },
    );
    // 3. `${(#)unset_x}` evaluates unset -> 0 -> NUL byte.
    let sym_unset = state.intern_str("unset_x");
    let w_nul = param_word(
        &mut unit,
        ParamExpand {
            zsh_flags: flags(|f| f.char_codes = true),
            ..ParamExpand::named(sym_unset)
        },
    );
    // 4. `${(#X):-@}` fails with bad math expression; `${(#X):-0x80}` fails out-of-range under LC_ALL=C.
    let w_at = unit.alloc_word(WordExpr::literal("@", false), span());
    let w_bad_math = param_word(
        &mut unit,
        ParamExpand {
            op: ParamOp::Default {
                colon_null: true,
                word: w_at,
            },
            zsh_flags: flags(|f| {
                f.char_codes = true;
                f.strict = true;
            }),
            ..ParamExpand::named(sym_unset)
        },
    );
    let w_80 = unit.alloc_word(WordExpr::literal("0x80", false), span());
    let w_oor = param_word(
        &mut unit,
        ParamExpand {
            op: ParamOp::Default {
                colon_null: true,
                word: w_80,
            },
            zsh_flags: flags(|f| {
                f.char_codes = true;
                f.strict = true;
            }),
            ..ParamExpand::named(sym_unset)
        },
    );
    // 5. `{$'\x80'..$'\x81'}` under `no_multibyte` + `LC_ALL=C` -> `["\\M-^@", "\\M-^A"]`.
    let inner_b = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Literal {
                bytes: SmallBytes::from_slice(b"\x80..\x81"),
                quoted: true,
            }],
            concat_override: None,
        },
        span(),
    );
    let w_brace = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Brace(Box::new(osh_hir::BraceExpr::Ccl(inner_b)))],
            concat_override: None,
        },
        span(),
    );

    let mut ctx = crate::vm::ExecCtx {
        state: &mut state,
        world: &mut world,
        builtins: &mut builtins,
        host: &mut host,
        vm: &mut vm,
    };
    assert_eq!(
        crate::expand::expand_word_scalar(&mut ctx, &unit, w_mod)
            .unwrap()
            .as_bytes(),
        b"fooBar"
    );
    assert_eq!(
        crate::expand::expand_word_scalar(&mut ctx, &unit, w_sub)
            .unwrap()
            .as_bytes(),
        b"foo"
    );
    assert_eq!(
        crate::expand::expand_word_scalar(&mut ctx, &unit, w_nul)
            .unwrap()
            .as_bytes(),
        b"\0"
    );
    assert!(crate::expand::expand_word_scalar(&mut ctx, &unit, w_bad_math).is_err());
    assert!(crate::expand::expand_word_scalar(&mut ctx, &unit, w_oor).is_err());

    ctx.state.set_zsh_option("multibyte", false).unwrap();
    let brace_fields = crate::expand::expand_word_fields(&mut ctx, &unit, w_brace).unwrap();
    assert_eq!(
        brace_fields,
        vec![SmallBytes::from("\\M-^@"), SmallBytes::from("\\M-^A")]
    );

    // 6. `${lines[(f)2]}` splits a scalar on newlines (`(f)` flag).
    let sym_lines = ctx.state.intern_str("lines");
    ctx.state
        .core
        .scopes
        .set_var(
            sym_lines,
            Value::Scalar("/dev/sda\n\n/dev/sdb\n".into()),
            AssignScope::Global,
            &pol,
        )
        .unwrap();
    let w_f_key = unit.alloc_word(WordExpr::literal("(f)2", false), span());
    let w_f_sub = param_word(
        &mut unit,
        ParamExpand {
            subscript: Some(Subscript::Key(w_f_key)),
            ..ParamExpand::named(sym_lines)
        },
    );
    assert_eq!(
        crate::expand::expand_word_scalar(&mut ctx, &unit, w_f_sub)
            .unwrap()
            .as_bytes(),
        b"/dev/sdb"
    );
}
