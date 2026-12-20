//! Multi-dialect frontend dispatcher ready for zero-conflict wiring into `SessionHost`.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Interner, SmallBytes, SourceId};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{HirUnit, RuntimeParser};
use osh_parse_bash::BashFrontend;
use osh_parse_zsh::ZshFrontend;
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{ArithVal, EvalHost, ShellVm, VmError, compile_hir};

use crate::alias_snapshot::AliasSnapshot;

/// Unified shell frontend dispatching between [`ZshFrontend`] and [`BashFrontend`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AnyFrontend {
    /// Zsh 5.9+ grammar frontend.
    Zsh(ZshFrontend),
    /// Bash 5.x and POSIX `sh` grammar frontend.
    Bash(BashFrontend),
}

impl Default for AnyFrontend {
    fn default() -> Self {
        Self::Zsh(ZshFrontend::new())
    }
}

impl AnyFrontend {
    /// Selects the frontend matching `dialect`.
    #[inline]
    #[must_use]
    pub const fn for_dialect(dialect: DialectId) -> Self {
        match dialect {
            DialectId::Bash | DialectId::Posix => Self::Bash(BashFrontend::new()),
            DialectId::Zsh | DialectId::Fish => Self::Zsh(ZshFrontend::new()),
        }
    }

    /// The matching parser for text found at run time.
    #[must_use]
    pub const fn runtime_parser(dialect: DialectId) -> RuntimeParser {
        match Self::for_dialect(dialect) {
            Self::Zsh(_) => osh_parse_zsh::RUNTIME_PARSER,
            Self::Bash(_) => osh_parse_bash::RUNTIME_PARSER,
        }
    }
}

impl DialectFrontend for AnyFrontend {
    fn parse_next_unit(
        &self,
        cursor: &mut SourceCursor<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
    ) -> Result<Option<HirUnit>, Diagnostic> {
        match self {
            Self::Zsh(f) => f.parse_next_unit(cursor, view, interner),
            Self::Bash(f) => f.parse_next_unit(cursor, view, interner),
        }
    }
}

/// Lightweight multi-dialect [`EvalHost`] backed by [`AnyFrontend`] for `eval`, `source`,
/// and direct Bash/POSIX differential execution.
#[derive(Default, Debug)]
pub struct DialectHost {
    aliases: AliasSnapshot,
    next_source_id: u32,
}

impl DialectHost {
    /// Creates a new [`DialectHost`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_source_id(&mut self) -> SourceId {
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.wrapping_add(1);
        id
    }

    /// Incrementally parses and executes `source` using [`AnyFrontend::for_dialect`],
    /// refreshing [`SyntaxView`] between top-level commands so `shopt -s extglob` or
    /// `alias` updates immediately apply to subsequent statements.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on syntax or fatal runtime errors.
    pub fn eval_incremental<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut last_status = state.last_status;
        loop {
            let syntax_opts = state.syntax;
            let frontend = AnyFrontend::for_dialect(state.policy.dialect);
            let parsed = if state.aliases.is_empty() && state.disabled_reswords.is_empty() {
                let view = SyntaxView::with_options(&syntax_opts);
                let interner = Arc::make_mut(&mut state.interner);
                frontend.parse_next_unit(&mut cursor, &view, interner)
            } else {
                self.aliases.sync(&state.aliases, &state.interner);
                self.aliases
                    .sync_disabled_reswords(&state.disabled_reswords);
                let view = SyntaxView::new(&syntax_opts, &self.aliases);
                let interner = Arc::make_mut(&mut state.interner);
                frontend.parse_next_unit(&mut cursor, &view, interner)
            };
            let unit = match parsed {
                Ok(Some(u)) => u,
                Ok(None) => break,
                Err(diag) => return Err(VmError::SyntaxError(diag.to_string())),
            };
            let chunk = compile_hir(Arc::new(unit))?;
            last_status = vm.exec_chunk(state, world, builtins, self, chunk)?;
            state.last_status = last_status;
        }
        Ok(last_status)
    }
}

impl<W: OsWorld> EvalHost<W> for DialectHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let prev_dialect = state.policy.dialect;
        if prev_dialect != dialect {
            state.policy_mut().dialect = dialect;
        }
        let mut vm = ShellVm::new_lazy_jit(false);
        vm.set_runtime_parser(AnyFrontend::runtime_parser);
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_incremental(state, world, &mut vm, &mut builtins, source);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        res
    }

    fn source_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        path: &SmallBytes,
        dialect: Option<DialectId>,
        args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        let (bytes, _) =
            crate::session_host::read_file_with_meta_via_world(world, path.as_bytes())?;
        let target_dialect = dialect.unwrap_or(state.policy.dialect);
        let prev_source = state.current_source_file.replace(path.clone());
        let prev_lineno = state.current_lineno;
        state.current_lineno = 1;
        state.eval_context.push(SmallBytes::from("file"));
        let prev_pos = if args.is_empty() {
            None
        } else {
            let old = state.scopes.positional_params().to_vec();
            state.scopes.set_positional_params(args.to_vec());
            Some(old)
        };
        let saved_options = (state.policy.dialect != target_dialect).then(|| {
            let saved = state.save_options();
            state.switch_dialect_options(target_dialect);
            saved
        });
        let res = self.eval_bytes(state, world, target_dialect, &bytes);
        if let Some(saved) = saved_options {
            state.restore_options(saved);
        }
        state.eval_context.pop();
        state.current_lineno = prev_lineno;
        state.current_source_file = prev_source;
        if let Some(old) = prev_pos {
            state.scopes.set_positional_params(old);
        }
        res
    }

    fn is_set(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: &[u8],
    ) -> Result<bool, VmError> {
        let mut vm = ShellVm::new_lazy_jit(false);
        vm.set_runtime_parser(AnyFrontend::runtime_parser);
        vm.is_set(state, world, &mut BuiltinRegistry::new(), self, text)
    }

    fn eval_arith(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        text: &[u8],
    ) -> Result<ArithVal, VmError> {
        let mut vm = ShellVm::new_lazy_jit(false);
        vm.set_runtime_parser(AnyFrontend::runtime_parser);
        vm.eval_arith_text(state, world, &mut BuiltinRegistry::new(), self, text)
    }

    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        let mut vm = ShellVm::new_lazy_jit(false);
        vm.set_runtime_parser(AnyFrontend::runtime_parser);
        let mut builtins = BuiltinRegistry::new();
        vm.exec_hir(state, world, &mut builtins, self, unit)
    }
}
