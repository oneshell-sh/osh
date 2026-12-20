//! Entry points for builtins, which have values in hand rather than source text.

use osh_core::{SmallBytes, SourceId, Span};
use osh_hir::{HirUnit, ParamExpand, WordExpr, WordPart, ZshFlags};
use osh_state::ShellState;
use osh_sys::OsWorld;
use smallvec::smallvec;

use crate::error::VmError;
use crate::expand::expand_word_fields;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::{ExecCtx, ShellVm};

impl ShellVm {
    /// Returns whether `text`, a name with an optional subscript, refers to a parameter with a value.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the reference is malformed or its subscript cannot be evaluated.
    pub fn is_set<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        text: &[u8],
    ) -> Result<bool, VmError> {
        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
        crate::expand::var_ref::is_set(&mut ctx, text)
    }

    /// Does the expansions in `text`, which reads like a here-document.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if an expansion is malformed or fails.
    pub fn expand_text<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        text: SmallBytes,
    ) -> Result<SmallBytes, VmError> {
        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
        crate::expand::zsh_flags::eval_flag::eval_e_string(&mut ctx, text)
    }

    /// The elements of the parameter `name`, or its keys.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the parameter cannot be read.
    pub fn param_elements<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        name: &[u8],
        keys: bool,
    ) -> Result<Vec<SmallBytes>, VmError> {
        let mut param = ParamExpand::named(state.intern(name));
        param.zsh_flags = Some(Box::new(ZshFlags {
            keep_array: true,
            keys,
            ..ZshFlags::default()
        }));
        let mut unit = HirUnit::new(state.core.options.dialect);
        let word = unit.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::DoubleQuoted(vec![WordPart::Param(Box::new(
                    param
                ))])],
                concat_override: None,
            },
            Span::new(SourceId(0), 0, 0),
        );
        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
        expand_word_fields(&mut ctx, &unit, word)
    }
}
