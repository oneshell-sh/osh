//! Behavioral unit tests for `emulate`, `setopt`/`unsetopt`, `autoload`, `print -P`,
//! `zstyle`, `zparseopts`, `zformat`, `zle`, `bindkey`, and `compdef`/`compinit`.

use osh_core::{DialectId, ExitStatus, NulFreeBytes, ScopeLookupMode, SmallBytes};
use osh_hir::{AssignScope, HirUnit};
use osh_state::{ShellState, Value, WidgetKind};
use osh_sys::{MockWorld, OsWorld};
use osh_vm::{BuiltinDispatcher, EvalHost, NoopEvalHost, VmError};

use crate::BuiltinRegistry;

fn sb(list: &[&str]) -> Vec<SmallBytes> {
    list.iter().map(|&s| SmallBytes::from(s)).collect()
}

fn run<H: EvalHost<MockWorld>>(
    reg: &mut BuiltinRegistry,
    name: &[u8],
    args: &[&str],
    state: &mut ShellState,
    world: &mut MockWorld,
    host: &mut H,
) -> ExitStatus {
    reg.run_builtin(name, &sb(args), state, world, host)
        .expect("builtin should not return VmError")
}

fn get_var(state: &ShellState, name: &str) -> Option<Value> {
    let sym = state.interner.lookup(name.as_bytes())?;
    state
        .scopes
        .get(sym, ScopeLookupMode::Dynamic)?
        .value
        .clone()
}

struct EvalRecorder {
    evals: Vec<Vec<u8>>,
    reply_override: Option<Vec<SmallBytes>>,
}

impl EvalRecorder {
    fn new() -> Self {
        Self {
            evals: Vec::new(),
            reply_override: None,
        }
    }
}

impl EvalHost<MockWorld> for EvalRecorder {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        _world: &mut MockWorld,
        _dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        self.evals.push(source.to_vec());
        if let Some(ref vals) = self.reply_override {
            let sym = state.intern_str("reply");
            let policy = state.policy.clone();
            state.scopes.set_var(
                sym,
                Value::DenseArray(vals.clone()),
                AssignScope::Default,
                &policy,
            )?;
        }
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

#[test]
fn emulate_zero_arg_and_modes_and_setopt_listing() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut host = EvalRecorder::new();

    for (mode_args, expected) in [
        (&[][..], b"zsh\n".as_slice()),
        (&["sh"][..], b"sh\n".as_slice()),
        (&["ksh"][..], b"ksh\n".as_slice()),
        (&["csh"][..], b"csh\n".as_slice()),
        (&["-R", "zsh"][..], b"zsh\n".as_slice()),
    ] {
        if !mode_args.is_empty() {
            let mut w = MockWorld::new();
            assert_eq!(
                run(
                    &mut reg, b"emulate", mode_args, &mut state, &mut w, &mut host
                ),
                ExitStatus::SUCCESS
            );
        }
        let mut w = MockWorld::new();
        assert_eq!(
            run(&mut reg, b"emulate", &[], &mut state, &mut w, &mut host),
            ExitStatus::SUCCESS
        );
        assert_eq!(w.stdout_bytes(), expected);
    }

    let mut w_on = MockWorld::new();
    assert_eq!(
        run(&mut reg, b"setopt", &[], &mut state, &mut w_on, &mut host),
        ExitStatus::SUCCESS
    );
    let on_str = String::from_utf8_lossy(w_on.stdout_bytes());
    assert!(on_str.lines().any(|l| l == "nomatch"));
    assert!(!on_str.lines().any(|l| l == "shwordsplit"));

    let mut w_off = MockWorld::new();
    assert_eq!(
        run(
            &mut reg,
            b"unsetopt",
            &[],
            &mut state,
            &mut w_off,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    let off_str = String::from_utf8_lossy(w_off.stdout_bytes());
    assert!(off_str.lines().any(|l| l == "shwordsplit"));
    assert!(off_str.lines().any(|l| l == "extendedhistory"));
}

#[test]
fn autoload_registers_lazy_and_plus_x_loads_from_fpath() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = EvalRecorder::new();

    state.fpath.push(SmallBytes::from("/fpath"));
    world.add_dir("/fpath");
    world.add_file("/fpath/myfn", b"echo from_fpath\n".to_vec());

    assert_eq!(
        run(
            &mut reg,
            b"autoload",
            &["-Uz", "myfn"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    let sym = state.interner.lookup(b"myfn").unwrap();
    let spec = state.autoloads.get(sym).unwrap();
    assert!(spec.unaliased && spec.zsh_style && !spec.ksh_style);
    assert!(host.evals.is_empty());

    assert_eq!(
        run(
            &mut reg,
            b"autoload",
            &["+X", "myfn"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(host.evals.len(), 1);
    assert!(host.evals[0].starts_with(b"myfn () {\necho from_fpath"));
    assert!(!state.autoloads.contains(sym));

    assert_eq!(
        run(
            &mut reg,
            b"autoload",
            &["-w", "/tmp/dummy.zwc"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
}

#[test]
fn print_dash_p_expands_prompt_escapes() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = NoopEvalHost;

    world.add_dir("/home/alice/proj");
    world
        .chdir(&NulFreeBytes::new("/home/alice/proj").unwrap())
        .unwrap();
    world.set_hostname("devbox.local");
    state.current_source_file = Some(SmallBytes::from("init.zsh"));
    let policy = state.policy.clone();
    let u = state.intern_str("USER");
    let h = state.intern_str("HOME");
    state
        .scopes
        .set_var(
            u,
            Value::Scalar(SmallBytes::from("alice")),
            AssignScope::Global,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(
            h,
            Value::Scalar(SmallBytes::from("/home/alice")),
            AssignScope::Global,
            &policy,
        )
        .unwrap();

    assert_eq!(
        run(
            &mut reg,
            b"print",
            &["-Pn", "%N:%n@%m:%~:%F{red}hi%f:%%"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        world.stdout_bytes(),
        b"init.zsh:alice@devbox:~/proj:\x1b[31mhi\x1b[39m:%"
    );
}

#[test]
fn zstyle_full_lifecycle_lookup_test_eval_list_delete() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = EvalRecorder::new();

    let s = |r: &mut BuiltinRegistry,
             a: &[&str],
             st: &mut ShellState,
             w: &mut MockWorld,
             h: &mut EvalRecorder| { run(r, b"zstyle", a, st, w, h) };

    assert_eq!(
        s(
            &mut reg,
            &[":completion:*", "completer", "_complete", "_approximate"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        s(
            &mut reg,
            &[":completion:*:git:*", "menu", "yes"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        s(
            &mut reg,
            &["-s", ":completion:x", "completer", "out_s", ","],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "out_s"),
        Some(Value::Scalar(SmallBytes::from("_complete,_approximate")))
    );

    assert_eq!(
        s(
            &mut reg,
            &["-a", ":completion:x", "completer", "out_a"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "out_a"),
        Some(Value::DenseArray(sb(&["_complete", "_approximate"])))
    );

    assert_eq!(
        s(
            &mut reg,
            &["-b", ":completion:x:git:sub", "menu", "b_yes"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "b_yes"),
        Some(Value::Scalar(SmallBytes::from("yes")))
    );
    assert_eq!(
        s(
            &mut reg,
            &["-t", ":completion:x:git:sub", "menu"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        s(
            &mut reg,
            &["-t", ":completion:x", "missing"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus(2)
    );
    assert_eq!(
        s(
            &mut reg,
            &["-T", ":completion:x", "missing"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        s(
            &mut reg,
            &["-m", ":completion:x", "completer", "_approx*"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );

    assert_eq!(
        s(
            &mut reg,
            &["-e", ":dyn:*", "hosts", "reply=(a b)"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    host.reply_override = Some(sb(&["h1", "h2"]));
    assert_eq!(
        s(
            &mut reg,
            &["-a", ":dyn:x", "hosts", "dyn_out"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "dyn_out"),
        Some(Value::DenseArray(sb(&["h1", "h2"])))
    );

    assert_eq!(
        s(&mut reg, &["-g", "pats"], &mut state, &mut world, &mut host),
        ExitStatus::SUCCESS
    );
    assert!(matches!(get_var(&state, "pats"), Some(Value::DenseArray(v)) if v.len() == 3));

    let mut w_list = MockWorld::new();
    assert_eq!(
        s(
            &mut reg,
            &["-L", ":dyn:*"],
            &mut state,
            &mut w_list,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert!(String::from_utf8_lossy(w_list.stdout_bytes()).starts_with("zstyle -e ':dyn:*'"));

    assert_eq!(
        s(
            &mut reg,
            &["-d", ":dyn:*", "hosts"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        s(
            &mut reg,
            &["-s", ":dyn:x", "hosts", "should_fail"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::FAILURE
    );
}

#[test]
fn zparseopts_and_zformat_behavior() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = NoopEvalHost;

    state.scopes.set_positional_params(sb(&[
        "-v", "-v", "-o", "out.txt", "-cOpt", "--long", "val", "pos1",
    ]));
    assert_eq!(
        run(
            &mut reg,
            b"zparseopts",
            &[
                "-D",
                "-E",
                "-a",
                "opts",
                "--",
                "v+",
                "o:",
                "c::",
                "-long:=larr"
            ],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "opts"),
        Some(Value::DenseArray(sb(&[
            "-v", "-v", "-o", "out.txt", "-c", "Opt"
        ])))
    );
    assert_eq!(
        get_var(&state, "larr"),
        Some(Value::DenseArray(sb(&["--long", "val"])))
    );
    assert_eq!(state.scopes.positional_params(), sb(&["pos1"]).as_slice());

    state.scopes.set_positional_params(sb(&["-z"]));
    assert_eq!(
        run(
            &mut reg,
            b"zparseopts",
            &["-F", "-a", "opts", "a"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::FAILURE
    );

    assert_eq!(
        run(
            &mut reg,
            b"zformat",
            &["-f", "msg", "hi %n (%5m) %%", "n:osh", "m:42"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "msg"),
        Some(Value::Scalar(SmallBytes::from("hi osh (42   ) %")))
    );

    assert_eq!(
        run(
            &mut reg,
            b"zformat",
            &["-a", "aligned", " -- ", "a:one", "longer:two"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "aligned"),
        Some(Value::DenseArray(sb(&["a      -- one", "longer -- two"])))
    );
}

#[test]
fn zle_bindkey_and_compdef_builtins() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = NoopEvalHost;

    assert_eq!(
        run(&mut reg, b"zle", &[], &mut state, &mut world, &mut host),
        ExitStatus::FAILURE
    );
    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["-N", "my-widget", "my_fn"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state.widgets.get(b"my-widget"),
        Some(&WidgetKind::User(SmallBytes::from("my_fn")))
    );
    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["-N", "--", "hook-widget"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state.widgets.get(b"hook-widget"),
        Some(&WidgetKind::User(SmallBytes::from("hook-widget")))
    );
    struct CaptureHost(Vec<Vec<u8>>);
    impl EvalHost<MockWorld> for CaptureHost {
        fn eval_bytes(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: DialectId,
            _: &[u8],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
        fn call_function(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            name: &[u8],
            args: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            let args: Vec<_> = args.iter().map(SmallBytes::as_bytes).collect();
            self.0.push([name, &args.join(&b' ')].join(&b' '));
            Ok(ExitStatus::SUCCESS)
        }
        fn source_file(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &SmallBytes,
            _: Option<DialectId>,
            _: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
        fn exec_hir_unit(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &HirUnit,
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
    }
    let mut cap_host = CaptureHost(Vec::new());
    state.zle_active = true;
    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["hook-widget", "-f", "nolast", "-Nw", "--", "arg1"],
            &mut state,
            &mut world,
            &mut cap_host
        ),
        ExitStatus::SUCCESS
    );
    state.zle_active = false;
    assert_eq!(
        cap_host.0.last().map(Vec::as_slice),
        Some(b"hook-widget arg1".as_slice())
    );
    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["-A", "my-widget", "alias-widget"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state.widgets.get(b"alias-widget"),
        Some(&WidgetKind::User(SmallBytes::from("my_fn")))
    );

    let mut w_list = MockWorld::new();
    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["-lL"],
            &mut state,
            &mut w_list,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert!(String::from_utf8_lossy(w_list.stdout_bytes()).contains("zle -N my-widget my_fn\n"));

    assert_eq!(
        run(
            &mut reg,
            b"zle",
            &["-D", "alias-widget"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert!(state.widgets.get(b"alias-widget").is_none());

    assert_eq!(
        run(
            &mut reg,
            b"bindkey",
            &["-v"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(state.keymaps.main_target(), b"viins");
    assert_eq!(
        run(
            &mut reg,
            b"bindkey",
            &["-e"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(state.keymaps.main_target(), b"emacs");

    assert_eq!(
        run(
            &mut reg,
            b"bindkey",
            &["^X^E", "my-widget"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state.keymaps.lookup(b"main", b"\x18\x05"),
        Some(&SmallBytes::from("my-widget"))
    );
    assert_eq!(
        run(
            &mut reg,
            b"bindkey",
            &["-r", "^X^E"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert!(state.keymaps.lookup(b"main", b"\x18\x05").is_none());

    assert_eq!(
        run(
            &mut reg,
            b"compinit",
            &["-u"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        run(
            &mut reg,
            b"compdef",
            &["_git", "git", "g"],
            &mut state,
            &mut world,
            &mut host
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(state.compdefs.get(b"g"), Some(&SmallBytes::from("_git")));
}
