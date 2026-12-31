//! Single-owner variable read/write facade over [`CoreState`]'s scope stack and options.

use std::sync::Arc;

use osh_core::{EvalPolicy, ShellOptions, SmallBytes, Symbol};
use osh_hir::AssignScope;

use crate::core::core_state::CoreState;
use crate::scope::stack::{StateError, VarSlot};
use crate::scope::value::Value;

/// Read-only view of [`CoreState`]'s variable store and active evaluation policy.
#[derive(Debug)]
pub struct VarStoreRef<'a> {
    core: &'a CoreState,
}

impl<'a> VarStoreRef<'a> {
    /// Creates a read-only variable store view borrowing `core`.
    #[inline]
    #[must_use]
    pub const fn new(core: &'a CoreState) -> Self {
        Self { core }
    }

    /// Returns the variable slot for `sym` from the innermost visible scope.
    #[inline]
    #[must_use]
    pub fn get(&self, sym: Symbol) -> Option<&'a VarSlot> {
        self.core.scopes.get(sym)
    }

    /// Returns the active value for `sym`, if set.
    #[inline]
    #[must_use]
    pub fn get_value(&self, sym: Symbol) -> Option<&'a Value> {
        self.get(sym).and_then(|slot| slot.value.as_ref())
    }

    /// Returns the scalar bytes for `sym` when it holds [`Value::Scalar`].
    #[inline]
    #[must_use]
    pub fn get_scalar(&self, sym: Symbol) -> Option<&'a SmallBytes> {
        match self.get_value(sym) {
            Some(Value::Scalar(bytes)) => Some(bytes),
            _ => None,
        }
    }

    /// Looks up a variable slot by raw byte name without mutating the interner.
    #[inline]
    #[must_use]
    pub fn get_by_name(&self, name: &[u8]) -> Option<&'a VarSlot> {
        let sym = self.core.interner.lookup(name)?;
        self.get(sym)
    }

    /// Returns whether `sym` is currently marked readonly.
    #[inline]
    #[must_use]
    pub fn is_readonly(&self, sym: Symbol) -> bool {
        self.get(sym)
            .is_some_and(|slot| slot.flags.contains(crate::VarFlags::READONLY))
    }

    /// Returns the active [`EvalPolicy`] snapshot derived from `options`.
    #[inline]
    #[must_use]
    pub const fn eval_policy(&self) -> EvalPolicy {
        self.core.options.eval_policy()
    }

    /// Returns the active [`ShellOptions`].
    #[inline]
    #[must_use]
    pub const fn options(&self) -> &ShellOptions {
        &self.core.options
    }
}

/// Exclusive single-owner facade for mutating variables inside [`CoreState`].
///
/// Automatically supplies `&self.core.options` so callers do not copy or thread
/// `ShellOptions` alongside `core.scopes`.
#[derive(Debug)]
pub struct VarStore<'a> {
    core: &'a mut CoreState,
}

impl<'a> VarStore<'a> {
    /// Creates a mutable variable store facade borrowing `core`.
    #[inline]
    pub const fn new(core: &'a mut CoreState) -> Self {
        Self { core }
    }

    /// Reborrows this facade as a read-only [`VarStoreRef`].
    #[inline]
    #[must_use]
    pub const fn as_ref(&self) -> VarStoreRef<'_> {
        VarStoreRef::new(self.core)
    }

    /// Writes `value` to `sym` under `scope`, applying active options and tied-variable sync.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the variable is readonly or fails type/attribute validation.
    #[inline]
    pub fn set(&mut self, sym: Symbol, value: Value, scope: AssignScope) -> Result<(), StateError> {
        let options = self.core.options;
        self.core.scopes.set_var(sym, value, scope, &options)
    }

    /// Writes scalar bytes to `sym` under `scope`.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the variable is readonly or fails type/attribute validation.
    #[inline]
    pub fn set_scalar(
        &mut self,
        sym: Symbol,
        value: SmallBytes,
        scope: AssignScope,
    ) -> Result<(), StateError> {
        self.set(sym, Value::Scalar(value), scope)
    }

    /// Interns `name` (if needed) and writes a scalar value under `scope`.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the variable is readonly or fails type/attribute validation.
    #[inline]
    pub fn set_str(
        &mut self,
        name: &str,
        value: impl Into<SmallBytes>,
        scope: AssignScope,
    ) -> Result<Symbol, StateError> {
        let sym = Arc::make_mut(&mut self.core.interner).intern(name.as_bytes());
        self.set_scalar(sym, value.into(), scope)?;
        Ok(sym)
    }

    /// Interns `name` (if needed) and writes `value` under `scope`.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the variable is readonly or fails type/attribute validation.
    #[inline]
    pub fn set_bytes(
        &mut self,
        name: &[u8],
        value: Value,
        scope: AssignScope,
    ) -> Result<Symbol, StateError> {
        let sym = Arc::make_mut(&mut self.core.interner).intern(name);
        self.set(sym, value, scope)?;
        Ok(sym)
    }

    /// Writes decimal integer text to `sym` under `scope`.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the variable is readonly or fails type/attribute validation.
    #[inline]
    pub fn set_arith_int(
        &mut self,
        sym: Symbol,
        val: i64,
        scope: AssignScope,
    ) -> Result<(), StateError> {
        self.set_scalar(sym, SmallBytes::from(val.to_string()), scope)
    }

    /// Unsets `sym` in the innermost visible scope.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::ReadonlyVariable`] if `sym` is readonly.
    #[inline]
    pub fn unset(&mut self, sym: Symbol) -> Result<bool, StateError> {
        self.core.scopes.unset_var(sym)
    }

    /// Returns whether `allexport` (`set -a`) is currently active.
    #[inline]
    #[must_use]
    pub const fn effective_allexport(&self) -> bool {
        self.core.options.allexport()
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, OptId, SmallBytes};
    use osh_hir::AssignScope;

    use crate::{ShellState, StateError, Value, VarFlags};

    #[test]
    fn var_store_set_get_arith_and_readonly() {
        let mut sh = ShellState::new(DialectId::Zsh, false);
        let sym = sh
            .vars_mut()
            .set_str("GREETING", "hello", AssignScope::Default)
            .expect("set_str");
        assert_eq!(sh.vars().get_scalar(sym), Some(&SmallBytes::from("hello")));
        assert!(sh.vars().get_by_name(b"GREETING").is_some());
        assert!(sh.vars().get_by_name(b"MISSING").is_none());

        sh.vars_mut()
            .set_arith_int(sym, 42, AssignScope::Default)
            .expect("set_arith_int");
        assert_eq!(sh.vars().get_scalar(sym), Some(&SmallBytes::from("42")));

        sh.core
            .scopes
            .declare_local(sym, None, VarFlags::READONLY)
            .expect("mark readonly");
        assert!(sh.vars().is_readonly(sym));
        assert!(matches!(
            sh.vars_mut()
                .set_scalar(sym, SmallBytes::from("no"), AssignScope::Default),
            Err(StateError::ReadonlyVariable { .. })
        ));
        assert!(matches!(
            sh.vars_mut().unset(sym),
            Err(StateError::ReadonlyVariable { .. })
        ));
    }

    #[test]
    fn var_store_allexport_and_tied_vars_and_unset() {
        let mut sh = ShellState::new(DialectId::Zsh, false);
        let sym_path = sh.intern_str("PATH");
        let sym_arr = sh.intern_str("path");
        sh.core
            .scopes
            .tie_vars(sym_path, sym_arr, b':', false)
            .expect("tie_vars");
        sh.vars_mut()
            .set_scalar(
                sym_path,
                SmallBytes::from("/usr/bin:/bin"),
                AssignScope::Default,
            )
            .expect("set tied PATH");
        assert_eq!(
            sh.vars().get_value(sym_arr).map(Value::as_slice_elements),
            Some(vec![SmallBytes::from("/usr/bin"), SmallBytes::from("/bin")])
        );

        sh.core.options_mut().set(OptId::AllExport, true);
        assert!(sh.vars_mut().effective_allexport());
        let exp = sh
            .vars_mut()
            .set_str("AUTO_EXP", "yes", AssignScope::Default)
            .expect("set allexport var");
        assert!(
            sh.vars()
                .get(exp)
                .is_some_and(|slot| slot.flags.contains(VarFlags::EXPORT))
        );

        assert!(sh.vars_mut().unset(exp).expect("unset"));
        assert!(sh.vars().get(exp).is_none());
        assert!(!sh.vars_mut().unset(exp).expect("unset missing"));
    }
}
