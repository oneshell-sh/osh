//! Behavioral unit tests for `zregexparse`, `zmodload` feature/alias/autoload management,
//! `private` validation, `zstyle` equal-weight tie-breaking, and `strftime` extensions.

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::HirUnit;
use osh_state::{ShellState, Value};
use osh_sys::MockWorld;
use osh_vm::{BuiltinDispatcher, EvalHost, VmError};

use crate::BuiltinRegistry;

fn sb(list: &[&str]) -> Vec<SmallBytes> {
    list.iter().map(|&s| SmallBytes::from(s)).collect()
}

struct EvalRecorder {
    evals: Vec<Vec<u8>>,
}

impl EvalRecorder {
    fn new() -> Self {
        Self { evals: Vec::new() }
    }
}

impl EvalHost<MockWorld> for EvalRecorder {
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
fn zregexparse_zmodload_features_private_zstyle_and_strftime_extensions() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut host = EvalRecorder::new();

    // `zregexparse`: pattern, lookahead, deferred actions, and positions.
    assert_eq!(
        reg.run_builtin(
            b"zregexparse",
            &sb(&[
                "p1",
                "p2",
                "abcdef",
                "/ab/",
                "%cd%",
                "{print A}",
                "/cdef/",
                "{print B}",
            ]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    let p1 = state.core.interner.lookup(b"p1").unwrap();
    let p2 = state.core.interner.lookup(b"p2").unwrap();
    assert_eq!(
        state.core.scopes.get(p1).unwrap().value,
        Some(Value::Scalar(SmallBytes::from("6")))
    );
    assert_eq!(
        state.core.scopes.get(p2).unwrap().value,
        Some(Value::Scalar(SmallBytes::from("6")))
    );
    assert_eq!(host.evals, vec![b"print A".to_vec(), b"print B".to_vec()]);

    // `zmodload -F`, `-lF`, `-Fe`, `-A`/`-R`, `-ab`/`-ub`.
    let mut w_mod = MockWorld::new();
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-F", "zsh/datetime"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-lF", "zsh/datetime"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        w_mod.stdout_bytes(),
        b"-b:strftime\n-p:EPOCHSECONDS\n-p:EPOCHREALTIME\n-p:epochtime\n"
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-F", "zsh/datetime", "b:strftime"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-Fe", "zsh/datetime", "+b:strftime", "-p:EPOCHSECONDS"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-A", "dt=zsh/datetime"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-e", "dt"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-R", "dt"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-ab", "bogus"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-ub", "bogus"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zmodload",
            &sb(&["-ub", "bogus"]),
            &mut state,
            &mut w_mod,
            &mut host,
        )
        .unwrap(),
        ExitStatus::FAILURE
    );

    // `zstyle` equal-weight patterns use definition order (first defined wins).
    assert_eq!(
        reg.run_builtin(
            b"zstyle",
            &sb(&["ctx?", "k", "one"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zstyle",
            &sb(&["ctx*", "k", "two"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"zstyle",
            &sb(&["-s", "ctx1", "k", "zout"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    let zout = state.core.interner.lookup(b"zout").unwrap();
    assert_eq!(
        state.core.scopes.get(zout).unwrap().value,
        Some(Value::Scalar(SmallBytes::from("one")))
    );

    // `private` rejects special/tied/subscript without `-h`, accepts `-h` and locals.
    let fn_sym = state.intern_str("priv_fn");
    state.push_function_frame(fn_sym, DialectId::Zsh, Vec::new());
    assert_eq!(
        reg.run_builtin(
            b"private",
            &sb(&["SECONDS"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::FAILURE
    );
    assert_eq!(
        reg.run_builtin(
            b"private",
            &sb(&["hash[k]"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::FAILURE
    );
    assert_eq!(
        reg.run_builtin(
            b"private",
            &sb(&["-h", "path"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"private",
            &sb(&["pv=ok"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(b"private", &sb(&["pv"]), &mut state, &mut world, &mut host)
            .unwrap(),
        ExitStatus::FAILURE
    );
    state.pop_function_frame();

    // `strftime` extensions: `-n`, `%#A`, `%3.` rounding, and width > 256 error.
    let mut w_dt = MockWorld::new();
    assert_eq!(
        reg.run_builtin(
            b"export",
            &sb(&["TZ=UTC"]),
            &mut state,
            &mut w_dt,
            &mut host
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        reg.run_builtin(
            b"strftime",
            &sb(&["-n", "%#A|%3.", "0", "999999"]),
            &mut state,
            &mut w_dt,
            &mut host,
        )
        .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(w_dt.stdout_bytes(), b"THURSDAY|001");
    assert_eq!(
        reg.run_builtin(
            b"strftime",
            &sb(&["%400d", "0"]),
            &mut state,
            &mut w_dt,
            &mut host,
        )
        .unwrap(),
        ExitStatus::FAILURE
    );
}
