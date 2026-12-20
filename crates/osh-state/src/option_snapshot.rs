//! Saving, restoring and switching every shell option at once.

use std::sync::Arc;

use osh_core::{DialectId, SemanticsPolicy, SmallBytes, SyntaxOptions};
use rustc_hash::FxHashMap;

use crate::emulation::EmulationMode;
use crate::hot_options::HotOptions;
use crate::shell_state::{ShellState, empty_extra_options};

/// Options besides `restricted` that describe the session rather than the dialect.
const SESSION_OPTIONS: &[&str] = &["privileged", "login", "shinstdin", "singlecommand"];

/// The value of every shell option at one moment.
#[derive(Clone, Debug)]
pub struct OptionSnapshot {
    policy: Arc<SemanticsPolicy>,
    syntax: SyntaxOptions,
    hot_opts: HotOptions,
    explicit_hot_opts: HotOptions,
    extra_options: Arc<FxHashMap<SmallBytes, bool>>,
    prompt_subst: bool,
    no_exec: bool,
    emulation: EmulationMode,
}

impl OptionSnapshot {
    /// The dialect that was active.
    #[must_use]
    pub fn dialect(&self) -> DialectId {
        self.policy.dialect
    }
}

impl ShellState {
    /// Records the value of every option.
    #[must_use]
    pub fn save_options(&self) -> OptionSnapshot {
        OptionSnapshot {
            policy: Arc::clone(&self.policy),
            syntax: self.syntax,
            hot_opts: self.hot_opts,
            explicit_hot_opts: self.explicit_hot_opts,
            extra_options: Arc::clone(&self.extra_options),
            prompt_subst: self.prompt_subst,
            no_exec: self.no_exec,
            emulation: self.emulation,
        }
    }

    /// Gives every option the value it had in `saved`.
    pub fn restore_options(&mut self, saved: OptionSnapshot) {
        let OptionSnapshot {
            policy,
            syntax,
            hot_opts,
            explicit_hot_opts,
            extra_options,
            prompt_subst,
            no_exec,
            emulation,
        } = saved;
        self.policy = policy;
        self.syntax = syntax;
        self.hot_opts = hot_opts;
        self.explicit_hot_opts = explicit_hot_opts;
        self.extra_options = extra_options;
        self.prompt_subst = prompt_subst;
        self.no_exec = no_exec;
        self.emulation = emulation;
        self.scopes.allexport = self.hot_opt(HotOptions::ALL_EXPORT);
    }

    /// Gives every option its default in `target`, apart from `noexec` and those that describe the
    /// session, such as `restricted`.
    pub fn switch_dialect_options(&mut self, target: DialectId) {
        let restricted = self.hot_opts & HotOptions::RESTRICTED;
        self.policy = Arc::new(SemanticsPolicy::for_dialect(target));
        self.syntax = SyntaxOptions::for_dialect(target, self.interactive);
        self.hot_opts = HotOptions::for_dialect(target, self.interactive) | restricted;
        self.explicit_hot_opts = restricted;
        self.emulation = EmulationMode::for_dialect(target);
        self.prompt_subst = false;
        self.scopes.allexport = false;
        if !self.extra_options.is_empty() {
            let mut kept = empty_extra_options();
            for &name in SESSION_OPTIONS {
                if let Some(&on) = self.extra_options.get(name.as_bytes()) {
                    Arc::make_mut(&mut kept).insert(SmallBytes::from(name), on);
                }
            }
            self.extra_options = kept;
        }
    }
}
