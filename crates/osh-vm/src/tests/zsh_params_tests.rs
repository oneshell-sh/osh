//! Phase 3 Wave B unit tests for lazy Zsh special parameters, subscript pattern flags
//! (`[(I)]`, `[(i)]`, `[(R)]`, `[(r)]`, `[(k)]`, `[(K)]`), array filtering (`:#`, `(M)`),
//! `(e)` evaluation, and `(w)` word count.

use osh_core::{DialectId, Fd, Pid, SmallBytes};
use osh_hir::{
    AssignScope, HirUnit, ParamExpand, ParamOp, SimpleCmd, Stmt, Subscript, TrimSide, WordExpr,
    WordId, WordPart, ZshParamFlag,
};
use osh_state::{ShellState, Value};
use osh_sys::MockWorld;
use rustc_hash::FxHashMap;
use smallvec::smallvec;

use crate::tests::{TestBuiltins, lit_word, span};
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
            assigns: smallvec![],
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

    state.zsh_argzero = SmallBytes::from("/bin/zsh");
    state.current_lineno = 99;
    state
        .named_dirs
        .insert(SmallBytes::from("proj"), SmallBytes::from("/srv/proj"));
    state.dir_stack.push(SmallBytes::from("/tmp"));
    state.fpath.push(SmallBytes::from("/mock/fpath"));

    let sym_g = state.intern_str("L");
    state
        .aliases_mut()
        .set_global(sym_g, SmallBytes::from("| less"));
    let sym_s = state.intern_str("rs");
    state
        .aliases_mut()
        .set_suffix(sym_s, SmallBytes::from("nvim"));

    let policy = state.policy.clone();
    let sym_path_upper = state.intern_str("PATH");
    state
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
fn subscript_pattern_flags_filtering_eval_e_and_word_count() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.set_hostname("zenbook");

    state.modules.load("zsh/parameter");
    state.modules.load("zsh/zle");
    state.modules.autoload("zsh/datetime");
    state.widgets.define_user("zle-line-init", "_my_init");
    state.widgets.define_user("zle-line-finish", "_my_fin");

    let sym_arr = state.intern_str("arr");
    let sym_tpl = state.intern_str("tpl");
    let sym_words = state.intern_str("words_str");
    let sym_pats = state.intern_str("pats");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(
            sym_arr,
            Value::DenseArray(vec![
                SmallBytes::from("foo1"),
                SmallBytes::from("bar"),
                SmallBytes::from("foo2"),
                SmallBytes::from("baz"),
            ]),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(
            sym_tpl,
            Value::Scalar(SmallBytes::from("host=$HOST ver=$ZSH_VERSION")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(
            sym_words,
            Value::Scalar(SmallBytes::from("  alpha   beta  gamma ")),
            AssignScope::Default,
            &policy,
        )
        .unwrap();

    let mut pat_map = FxHashMap::default();
    pat_map.insert(SmallBytes::from("a*"), SmallBytes::from("match_a"));
    pat_map.insert(SmallBytes::from("b*"), SmallBytes::from("match_b"));
    state
        .scopes
        .set_var(
            sym_pats,
            Value::AssocArray(pat_map),
            AssignScope::Assoc,
            &policy,
        )
        .unwrap();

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
                zsh_flags: smallvec![ZshParamFlag::Keys],
                ..ParamExpand::named(sym_modules)
            },
        ),
        // ${(k)widgets[(I)zle-*]}
        param_word(
            &mut unit,
            ParamExpand {
                subscript: Some(Subscript::Key(sub_i_zle)),
                zsh_flags: smallvec![ZshParamFlag::Keys],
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
                zsh_flags: smallvec![ZshParamFlag::Keys],
                ..ParamExpand::named(sym_pats)
            },
        ),
        // ${arr:#foo*} -> bar baz
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Trim {
                    side: TrimSide::Prefix,
                    longest: false,
                    pattern: w_pat_foo,
                },
                zsh_flags: smallvec![ZshParamFlag::Raw(SmallBytes::from(":#"))],
                ..ParamExpand::named(sym_arr)
            },
        ),
        // ${(M)#arr:#foo*} -> 2
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Trim {
                    side: TrimSide::Prefix,
                    longest: false,
                    pattern: w_pat_foo,
                },
                zsh_flags: smallvec![
                    ZshParamFlag::Raw(SmallBytes::from("M")),
                    ZshParamFlag::Raw(SmallBytes::from("#")),
                    ZshParamFlag::Raw(SmallBytes::from(":#")),
                ],
                ..ParamExpand::named(sym_arr)
            },
        ),
        // ${(e)tpl}
        param_word(
            &mut unit,
            ParamExpand {
                zsh_flags: smallvec![ZshParamFlag::Raw(SmallBytes::from("e"))],
                ..ParamExpand::named(sym_tpl)
            },
        ),
        // ${(w)#words_str}
        param_word(
            &mut unit,
            ParamExpand {
                op: ParamOp::Length,
                zsh_flags: smallvec![ZshParamFlag::Raw(SmallBytes::from("w"))],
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
        "zsh/parameter zsh/zle zle-line-finish zle-line-init 1 3 match_a a* bar baz 2 host=zenbook ver=5.9.2 3 array"
    );
}
