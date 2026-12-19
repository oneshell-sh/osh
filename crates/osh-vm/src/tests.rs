//! Unit and integration tests for `osh-vm` across `MockWorld` and `UnixWorld`.

mod bc_codec_tests;
mod eval_tests;
mod extra_tests;
mod flow_tests;
mod osr_tests;
#[cfg(unix)]
mod unix_tests;
mod zsh_params_tests;
mod zsh_phase3_tests;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, SourceId, Span};
use osh_hir::{HirUnit, SimpleCmd, Stmt, StmtId, WordExpr, WordId};
use osh_state::ShellState;
use osh_sys::OsWorld;
use smallvec::smallvec;

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::traits::{BuiltinDispatcher, EvalHost};

pub(super) fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

pub(super) fn flags(set: impl FnOnce(&mut osh_hir::ZshFlags)) -> Option<Box<osh_hir::ZshFlags>> {
    let mut flags = osh_hir::ZshFlags::default();
    set(&mut flags);
    Some(Box::new(flags))
}

pub(super) fn lit_word(unit: &mut HirUnit, s: &str) -> WordId {
    unit.alloc_word(WordExpr::literal(s, false), span())
}

pub(super) fn simple_words(unit: &mut HirUnit, words: &[&str]) -> StmtId {
    let args = words.iter().map(|w| lit_word(unit, w)).collect();
    unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args,
            redirs: smallvec![],
        }),
        span(),
    )
}

/// Minimal test builtins (`echo`, `cat`, `true`, `false`, `setopt`, `read_var`, `return_code`).
#[derive(Default, Debug)]
pub(super) struct TestBuiltins;

impl<W: OsWorld> BuiltinDispatcher<W> for TestBuiltins {
    fn is_builtin(&self, name: &[u8], _dialect: DialectId) -> bool {
        matches!(
            name,
            b"echo" | b"cat" | b"true" | b"false" | b"setopt" | b"read_into" | b"set_var"
        )
    }

    fn is_special_builtin(&self, _name: &[u8], _dialect: DialectId) -> bool {
        false
    }

    fn run_builtin(
        &mut self,
        name: &[u8],
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &mut W,
        _host: &mut dyn EvalHost<W>,
    ) -> Result<ExitStatus, VmError> {
        match name {
            b"true" => Ok(ExitStatus::SUCCESS),
            b"false" => Ok(ExitStatus::FAILURE),
            b"echo" => {
                let mut line = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        line.push(b' ');
                    }
                    line.extend_from_slice(a.as_bytes());
                }
                line.push(b'\n');
                write_all_fd(world, Fd::STDOUT, &line)?;
                Ok(ExitStatus::SUCCESS)
            }
            b"cat" => {
                let mut buf = [0u8; 1024];
                loop {
                    match world.read_fd(Fd::STDIN, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => write_all_fd(world, Fd::STDOUT, &buf[..n])?,
                        Err(e) if e.is_interrupted() => continue,
                        Err(e) => return Err(VmError::Sys(e)),
                    }
                }
                Ok(ExitStatus::SUCCESS)
            }
            b"setopt" => {
                for a in args {
                    if let Ok(opt) = a.as_str() {
                        state.set_zsh_option(opt, true)?;
                    }
                }
                Ok(ExitStatus::SUCCESS)
            }
            b"read_into" => {
                let mut data = Vec::new();
                let mut buf = [0u8; 256];
                loop {
                    match world.read_fd(Fd::STDIN, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                        Err(e) if e.is_interrupted() => continue,
                        Err(e) => return Err(VmError::Sys(e)),
                    }
                }
                while data.last() == Some(&b'\n') {
                    data.pop();
                }
                if let Some(var_name) = args.first() {
                    let sym = state.intern(var_name.as_bytes());
                    let policy = state.policy.clone();
                    state.scopes.set_var(
                        sym,
                        osh_state::Value::Scalar(SmallBytes::from(data)),
                        osh_hir::AssignScope::Default,
                        &policy,
                    )?;
                }
                Ok(ExitStatus::SUCCESS)
            }
            b"set_var" => {
                if args.len() >= 2 {
                    let sym = state.intern(args[0].as_bytes());
                    let policy = state.policy.clone();
                    state.scopes.set_var(
                        sym,
                        osh_state::Value::Scalar(args[1].clone()),
                        osh_hir::AssignScope::Default,
                        &policy,
                    )?;
                }
                Ok(ExitStatus::SUCCESS)
            }
            _ => Err(VmError::Runtime("unknown test builtin".to_owned())),
        }
    }
}
