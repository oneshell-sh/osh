#![forbid(unsafe_code)]

//! Core Zsh 5.9.2 and POSIX builtins with a zero-allocation static dispatch table.
//!
//! [`BuiltinRegistry`] implements [`osh_vm::BuiltinDispatcher`] over a sorted static
//! `.rodata` slice so non-interactive startup (`osh -fc ':'`) performs zero heap
//! allocations for builtin registration.
//!
//! # Examples
//!
//! ```
//! use osh_builtins::BuiltinRegistry;
//! use osh_core::{DialectId, ExitStatus, SmallBytes};
//! use osh_state::ShellState;
//! use osh_sys::MockWorld;
//! use osh_vm::{BuiltinDispatcher, NoopEvalHost};
//!
//! let mut reg = BuiltinRegistry::new();
//! let mut state = ShellState::new(DialectId::Zsh, false);
//! let mut world = MockWorld::new();
//! let mut host = NoopEvalHost;
//!
//! assert!(BuiltinRegistry::contains(b"print"));
//! assert!(BuiltinRegistry::is_special(b":"));
//!
//! let status = reg
//!     .run_builtin(
//!         b"print",
//!         &[SmallBytes::from("-r"), SmallBytes::from("hello\\nworld")],
//!         &mut state,
//!         &mut world,
//!         &mut host,
//!     )
//!     .unwrap();
//! assert_eq!(status, ExitStatus::SUCCESS);
//! assert_eq!(world.stdout_bytes(), b"hello\\nworld\n");
//! ```

pub mod bash;
mod bash_ext;
mod bash_trap;
mod comp;
pub mod control;
pub(crate) mod flags;
pub mod io;
mod io_columns;
pub mod modules;
mod printf;
#[path = "modules/private.rs"]
mod private;
pub mod registry;
mod signals;
pub mod system;
mod test_expr;
mod trap;
mod util;
mod var_target;
pub mod vars;
pub mod zle_comp;
#[path = "modules/zmodload.rs"]
mod zmodload;
#[path = "modules/zmodload_catalog.rs"]
mod zmodload_catalog;
#[path = "modules/zmodload_features.rs"]
mod zmodload_features;
pub mod zutil;

#[cfg(test)]
mod tests_modules;
#[cfg(test)]
#[path = "modules/tests_zmodload.rs"]
mod tests_zmodload;
#[cfg(test)]
mod tests_zsh;

pub use registry::{BuiltinFn, BuiltinRegistry};

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, ScopeLookupMode, SmallBytes};
    use osh_hir::HirUnit;
    use osh_state::{ShellState, TrapAction, TrapTrigger, Value};
    use osh_sys::{MockWorld, OsWorld};
    use osh_vm::{BuiltinDispatcher, EvalHost, NoopEvalHost, VmError};

    use super::*;
    use crate::registry::{ALL_BUILTIN_NAMES, SPECIAL_BUILTINS, static_table_names};
    use crate::zmodload_catalog::MODULE_CATALOG;

    fn sb(list: &[&str]) -> Vec<SmallBytes> {
        list.iter().map(|&s| SmallBytes::from(s)).collect()
    }

    struct RecordingHost {
        evals: Vec<Vec<u8>>,
        sourced: Vec<Vec<u8>>,
    }

    impl RecordingHost {
        fn new() -> Self {
            Self {
                evals: Vec::new(),
                sourced: Vec::new(),
            }
        }
    }

    impl EvalHost<MockWorld> for RecordingHost {
        fn eval_bytes(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _dialect: DialectId,
            source: &[u8],
        ) -> Result<ExitStatus, VmError> {
            self.evals.push(source.to_vec());
            Ok(ExitStatus::SUCCESS)
        }

        fn source_file(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            path: &SmallBytes,
            _dialect: Option<DialectId>,
            _args: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            self.sourced.push(path.as_bytes().to_vec());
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
    fn static_tables_are_strictly_sorted_and_zero_sized() {
        assert_eq!(std::mem::size_of::<BuiltinRegistry>(), 0);

        let entry_names = static_table_names::<MockWorld>();
        assert_eq!(entry_names.as_slice(), ALL_BUILTIN_NAMES);
        assert!(entry_names.windows(2).all(|w| w[0] < w[1]));
        assert!(SPECIAL_BUILTINS.windows(2).all(|w| w[0] < w[1]));
        assert!(MODULE_CATALOG.windows(2).all(|w| w[0].name < w[1].name));

        let reg = BuiltinRegistry::new();
        for &name in ALL_BUILTIN_NAMES {
            assert!(
                <BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_builtin(
                    &reg,
                    name,
                    DialectId::Bash
                )
            );
        }
        for &bash_only in &[b"shopt".as_slice(), b"mapfile", b"readarray"] {
            assert!(
                !<BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_builtin(
                    &reg,
                    bash_only,
                    DialectId::Zsh
                )
            );
            assert!(
                !<BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_builtin(
                    &reg,
                    bash_only,
                    DialectId::Posix
                )
            );
        }
        assert!(
            !<BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_builtin(
                &reg,
                b"definitely_not_a_builtin",
                DialectId::Zsh
            )
        );
        assert!(
            <BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_special_builtin(
                &reg,
                b"eval",
                DialectId::Posix
            )
        );
        assert!(
            !<BuiltinRegistry as BuiltinDispatcher<MockWorld>>::is_special_builtin(
                &reg,
                b"echo",
                DialectId::Posix
            )
        );
    }

    #[test]
    fn io_builtins_echo_print_printf_read_over_mock_world() {
        let mut reg = BuiltinRegistry::new();
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;

        assert_eq!(
            reg.run_builtin(b"echo", &sb(&["a\\nb"]), &mut state, &mut world, &mut host)
                .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.stdout_bytes(), b"a\nb\n");

        let mut world = MockWorld::new();
        assert_eq!(
            reg.run_builtin(
                b"echo",
                &sb(&["-nE", "a\\nb"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.stdout_bytes(), b"a\\nb");

        let mut world = MockWorld::new();
        assert_eq!(
            reg.run_builtin(
                b"print",
                &sb(&["-l", "x", "y"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.stdout_bytes(), b"x\ny\n");

        let mut world = MockWorld::new();
        assert_eq!(
            reg.run_builtin(
                b"printf",
                &sb(&["%03d:%x:%q", "7", "255", "a b"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.stdout_bytes(), b"007:ff:a\\ b");

        // `printf -v` stores into variable without writing stdout.
        let mut world = MockWorld::new();
        assert_eq!(
            reg.run_builtin(
                b"printf",
                &sb(&["-v", "outvar", "%s=%d", "k", "9"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(world.stdout_bytes().is_empty());
        let sym = state.interner.lookup(b"outvar").unwrap();
        assert_eq!(
            state
                .scopes
                .get(sym, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Scalar(SmallBytes::from("k=9")))
        );

        // `read` from a pipe via `-u fd` with IFS splitting and `-A`.
        let mut world = MockWorld::new();
        let (rfd, wfd) = world.pipe_cloexec().unwrap();
        world.write_fd(wfd, b"alpha beta gamma\n").unwrap();
        world.close_fd(wfd).unwrap();
        let fd_str = rfd.as_raw().to_string();
        assert_eq!(
            reg.run_builtin(
                b"read",
                &sb(&["-r", "-u", &fd_str, "first", "rest"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        world.close_fd(rfd).unwrap();
        let first_sym = state.interner.lookup(b"first").unwrap();
        let rest_sym = state.interner.lookup(b"rest").unwrap();
        assert_eq!(
            state
                .scopes
                .get(first_sym, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Scalar(SmallBytes::from("alpha")))
        );
        assert_eq!(
            state
                .scopes
                .get(rest_sym, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Scalar(SmallBytes::from("beta gamma")))
        );
    }

    #[test]
    fn vars_typeset_tied_unique_shift_set_and_emulate() {
        let mut reg = BuiltinRegistry::new();
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut world = MockWorld::new();
        let mut host = RecordingHost::new();

        // `typeset -T -U FOO=a:b:a foo :`
        assert_eq!(
            reg.run_builtin(
                b"typeset",
                &sb(&["-T", "-U", "FOO=a:b:a", "foo", ":"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        let sym_s = state.interner.lookup(b"FOO").unwrap();
        let sym_a = state.interner.lookup(b"foo").unwrap();
        assert_eq!(
            state
                .scopes
                .get(sym_s, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Scalar(SmallBytes::from("a:b")))
        );
        assert_eq!(
            state
                .scopes
                .get(sym_a, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::DenseArray(sb(&["a", "b"])))
        );

        // `set -- a b c` + `shift 2`
        assert_eq!(
            reg.run_builtin(
                b"set",
                &sb(&["--", "a", "b", "c"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            reg.run_builtin(b"shift", &sb(&["2"]), &mut state, &mut world, &mut host)
                .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(state.scopes.positional_params(), sb(&["c"]).as_slice());

        // `typeset -gi X=` / `typeset -gF F=` / `typeset -gE E=` treat empty RHS as 0 without math error.
        assert_eq!(
            reg.run_builtin(
                b"typeset",
                &sb(&["-gi", "EMPTY_I=", "WS_I=  "]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            reg.run_builtin(
                b"typeset",
                &sb(&["-gF", "EMPTY_F="]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            reg.run_builtin(
                b"typeset",
                &sb(&["-gE", "EMPTY_E="]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(world.stderr_bytes().is_empty());
        assert!(host.evals.is_empty());
        let sym_i = state.interner.lookup(b"EMPTY_I").unwrap();
        assert_eq!(
            state
                .scopes
                .get(sym_i, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Integer(0))
        );
        let sym_f = state.interner.lookup(b"EMPTY_F").unwrap();
        assert_eq!(
            state
                .scopes
                .get(sym_f, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Float(0.0))
        );
        let sym_e = state.interner.lookup(b"EMPTY_E").unwrap();
        assert_eq!(
            state
                .scopes
                .get(sym_e, ScopeLookupMode::Dynamic)
                .unwrap()
                .value,
            Some(Value::Float(0.0))
        );

        // `emulate -L sh` inside function frame restores options on pop.
        let fn_sym = state.intern_str("f");
        state.push_function_frame(fn_sym, DialectId::Zsh, Vec::new());
        assert_eq!(
            reg.run_builtin(
                b"emulate",
                &sb(&["-L", "sh"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(state.policy.word_split_default);
        assert!(state.policy.local_options);
        state.pop_function_frame();
        assert!(!state.policy.word_split_default);

        // `emulate sh -c 'code'` forwards to host and restores options.
        assert_eq!(
            reg.run_builtin(
                b"emulate",
                &sb(&["sh", "-c", "echo ok"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            host.evals.last().map(Vec::as_slice),
            Some(b"echo ok".as_slice())
        );
        assert!(!state.policy.word_split_default);
    }

    #[test]
    fn control_test_trap_alias_exit_and_system_zmodload_cd() {
        let mut reg = BuiltinRegistry::new();
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut world = MockWorld::new();
        let mut host = RecordingHost::new();

        // `exit 7`
        assert_eq!(
            reg.run_builtin(b"exit", &sb(&["7"]), &mut state, &mut world, &mut host),
            Err(VmError::Exit(ExitStatus(7)))
        );

        // `test` / `[`
        world.add_dir("/work");
        world.add_file("/work/a.txt", b"hi".to_vec());
        assert_eq!(
            reg.run_builtin(
                b"[",
                &sb(&["-f", "/work/a.txt", "-a", "3", "-lt", "5", "]"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            reg.run_builtin(
                b"test",
                &sb(&["!", "-z", ""]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::FAILURE
        );

        // `trap`
        assert_eq!(
            reg.run_builtin(
                b"trap",
                &sb(&["echo bye", "EXIT"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(matches!(
            state.traps.get(TrapTrigger::Exit),
            Some(TrapAction::Run { source, .. }) if source.as_bytes() == b"echo bye"
        ));

        // `cd` + `pwd` + `pushd`/`popd`
        assert_eq!(
            reg.run_builtin(b"cd", &sb(&["/work"]), &mut state, &mut world, &mut host)
                .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.getcwd().unwrap(), NulFreeBytes::new("/work").unwrap());

        // `zmodload` supports `-e`, `-i`, `-u`, `-F` and standard Zsh modules.
        for module in [
            "zsh/parameter",
            "zsh/zle",
            "zsh/datetime",
            "zsh/stat",
            "zsh/system",
            "zsh/regex",
            "zsh/mathfunc",
            "zsh/terminfo",
            "zsh/zutil",
            "zsh/computil",
            "zsh/complete",
            "zsh/complist",
            "zsh/files",
            "zsh/mapfile",
            "zsh/zpty",
        ] {
            assert_eq!(
                reg.run_builtin(
                    b"zmodload",
                    &sb(&[module]),
                    &mut state,
                    &mut world,
                    &mut host
                )
                .unwrap(),
                ExitStatus::SUCCESS
            );
            assert_eq!(
                reg.run_builtin(
                    b"zmodload",
                    &sb(&["-e", module]),
                    &mut state,
                    &mut world,
                    &mut host
                )
                .unwrap(),
                ExitStatus::SUCCESS
            );
        }
        assert_eq!(
            reg.run_builtin(
                b"zmodload",
                &sb(&["-u", "zsh/stat"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            reg.run_builtin(
                b"zmodload",
                &sb(&["-e", "zsh/stat"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::FAILURE
        );
        assert_eq!(
            reg.run_builtin(
                b"zmodload",
                &sb(&["-F", "zsh/stat", "b:zstat"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(state.modules.is_loaded(b"zsh/stat"));

        // `whence -w`
        let mut world = MockWorld::new();
        assert_eq!(
            reg.run_builtin(
                b"whence",
                &sb(&["-w", "print", "if"]),
                &mut state,
                &mut world,
                &mut host
            )
            .unwrap(),
            ExitStatus::SUCCESS
        );
        assert_eq!(world.stdout_bytes(), b"print: builtin\nif: reserved\n");
        let _ = Fd::STDOUT;
    }
}
