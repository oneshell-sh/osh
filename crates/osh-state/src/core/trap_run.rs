//! What a shell other than Zsh knows about the traps that are running and the command that set
//! them off.

use std::sync::Arc;

use osh_core::{ExitStatus, Interner, SmallBytes};
use osh_hir::HirUnit;
use osh_hir::bash_text::{CommandPart, format_bash_command};

use crate::TrapTrigger;

/// A trap whose commands are running.
#[derive(Copy, Clone, Debug)]
pub struct RunningTrap {
    pub trigger: TrapTrigger,
    /// `$?` before the trap.
    pub status: ExitStatus,
    /// How many functions and sourced files the trap started in.
    pub call_depth: usize,
}

/// The command that `$BASH_COMMAND` shows.
#[derive(Clone, Debug)]
struct CurrentCommand {
    unit: Arc<HirUnit>,
    part: CommandPart,
}

/// The running traps, innermost last, and the current command.
#[derive(Clone, Default, Debug)]
pub struct TrapRun {
    running: Vec<RunningTrap>,
    command: Option<CurrentCommand>,
    /// Whether the code names `$BASH_COMMAND`, so that commands matter even without a trap.
    pub names_command: bool,
    /// Whether the parent process ran the `DEBUG` trap for the first command of this one.
    pub is_announced: bool,
}

impl TrapRun {
    /// Returns whether the trap for `trigger` is running. It does not set itself off.
    #[must_use]
    pub fn is_running(&self, trigger: TrapTrigger) -> bool {
        self.running.iter().any(|trap| trap.trigger == trigger)
    }

    #[must_use]
    pub fn innermost(&self) -> Option<&RunningTrap> {
        self.running.last()
    }

    pub fn enter(&mut self, trap: RunningTrap) {
        self.running.push(trap);
    }

    pub fn leave(&mut self) {
        self.running.pop();
    }

    /// Makes `part` the current command, unless it belongs to a trap.
    pub fn set_command(&mut self, unit: &Arc<HirUnit>, part: CommandPart) {
        if self.running.is_empty() {
            let unit = Arc::clone(unit);
            self.command = Some(CurrentCommand { unit, part });
        }
    }

    /// Returns the text of the current command.
    #[must_use]
    pub fn command_text(&self, interner: &Interner) -> Option<SmallBytes> {
        let command = self.command.as_ref()?;
        Some(SmallBytes::from(format_bash_command(
            &command.unit,
            command.part,
            interner,
        )))
    }
}
