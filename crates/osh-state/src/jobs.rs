//! Process job table and interactive exit/subshell snapshot state.

use std::collections::BTreeMap;

use osh_core::{ExitStatus, Fd, JobId, Pgid, Pid, Signal, SmallBytes, Symbol};
use rustc_hash::FxHashMap;

/// Execution status of a background or stopped job.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JobState {
    Running,
    Stopped(Signal),
    Done(ExitStatus),
}

/// Metadata tracked for one pipeline job in [`JobTable`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct JobEntry {
    pub id: JobId,
    pub pgid: Pgid,
    pub pids: Vec<Pid>,
    pub command: SmallBytes,
    pub cwd: SmallBytes,
    pub state: JobState,
    pub term_signal: Option<Signal>,
    pub background: bool,
    pub job_control: bool,
    pub notified: bool,
}

#[derive(Clone, Eq, PartialEq, Debug)]
struct BashCoproc {
    name: Symbol,
    pid_sym: Symbol,
    pid: Pid,
    rfd: Option<Fd>,
    wfd: Option<Fd>,
}

/// Deterministic job table tracking active, stopped, and completed jobs.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct JobTable {
    jobs: BTreeMap<JobId, JobEntry>,
    procsub_statuses: FxHashMap<Pid, ExitStatus>,
    detached_proc_subs: Vec<Pid>,
    bash_coprocs: Vec<BashCoproc>,
    next_id: u32,
    current: Option<JobId>,
    previous: Option<JobId>,
    inherited_snapshot: bool,
    warned_on_exit: bool,
    just_warned_on_exit: bool,
}

impl JobTable {
    /// Creates an empty job table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a new running job and assigns the next monotonic 1-based [`JobId`].
    pub fn insert(
        &mut self,
        pgid: Pgid,
        pids: Vec<Pid>,
        command: SmallBytes,
        background: bool,
    ) -> JobId {
        self.insert_with_context(pgid, pids, command, background, SmallBytes::empty(), true)
    }

    /// Inserts a new running job with its launch working directory and current-job tracking flag.
    ///
    /// If the table currently holds a read-only parent snapshot (inside a forked subshell),
    /// starting the subshell's first own job replaces the inherited snapshot, matching Zsh.
    pub fn insert_with_context(
        &mut self,
        pgid: Pgid,
        pids: Vec<Pid>,
        command: SmallBytes,
        background: bool,
        cwd: SmallBytes,
        track_current: bool,
    ) -> JobId {
        if self.inherited_snapshot {
            self.jobs.clear();
            self.detached_proc_subs.clear();
            self.next_id = 0;
            self.current = None;
            self.previous = None;
            self.inherited_snapshot = false;
        }
        self.next_id = self.next_id.checked_add(1).expect("job id overflow");
        let id = JobId(self.next_id);
        if track_current {
            self.previous = self.current;
            self.current = Some(id);
        }
        self.jobs.insert(
            id,
            JobEntry {
                id,
                pgid,
                pids,
                command,
                cwd,
                state: JobState::Running,
                term_signal: None,
                background,
                job_control: true,
                notified: false,
            },
        );
        id
    }

    /// Records whether job `id` was started with job control (`set -m` / `MONITOR`) enabled.
    pub fn set_job_control(&mut self, id: JobId, job_control: bool) {
        if let Some(entry) = self.jobs.get_mut(&id) {
            entry.job_control = job_control;
        }
    }

    /// Marks the current jobs as a read-only parent snapshot upon entering a forked subshell.
    pub fn mark_inherited_snapshot(&mut self) {
        self.inherited_snapshot = true;
        self.detached_proc_subs.clear();
        self.bash_coprocs.clear();
        self.warned_on_exit = false;
        self.just_warned_on_exit = false;
    }

    /// Returns `true` if entries are a read-only snapshot inherited from a parent shell.
    #[inline]
    #[must_use]
    pub const fn is_inherited_snapshot(&self) -> bool {
        self.inherited_snapshot
    }

    /// Looks up a job by [`JobId`].
    #[inline]
    #[must_use]
    pub fn get(&self, id: JobId) -> Option<&JobEntry> {
        self.jobs.get(&id)
    }

    /// Mutably looks up a job by [`JobId`].
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self, id: JobId) -> Option<&mut JobEntry> {
        self.jobs.get_mut(&id)
    }

    /// Promotes `id` to the current (`%+`) job, demoting the old current job to `%-`.
    pub fn promote_to_current(&mut self, id: JobId) {
        if self.jobs.contains_key(&id) && self.current != Some(id) {
            self.previous = self.current;
            self.current = Some(id);
        }
    }

    /// Updates a job's state, resetting `notified` when the state changes.
    pub fn update_state(&mut self, id: JobId, state: JobState) -> bool {
        let Some(entry) = self.jobs.get_mut(&id) else {
            return false;
        };
        if entry.state != state {
            entry.state = state;
            entry.term_signal = None;
            entry.notified = false;
        }
        true
    }

    /// Updates a job to `Done`, recording any terminating signal for interactive notifications.
    pub fn update_done(
        &mut self,
        id: JobId,
        status: ExitStatus,
        term_signal: Option<Signal>,
    ) -> bool {
        let Some(entry) = self.jobs.get_mut(&id) else {
            return false;
        };
        let next = JobState::Done(status);
        if entry.state != next || entry.term_signal != term_signal {
            entry.state = next;
            entry.term_signal = term_signal;
            entry.notified = false;
        }
        true
    }

    /// Returns whether the previous interactive command already issued a `CHECK_JOBS` exit warning.
    #[inline]
    #[must_use]
    pub const fn warned_on_exit(&self) -> bool {
        self.warned_on_exit
    }

    /// Records that `exit` just issued a `CHECK_JOBS` warning on the current command turn.
    pub fn set_exit_warning(&mut self) {
        self.warned_on_exit = true;
        self.just_warned_on_exit = true;
    }

    /// Advances the exit-warning latch at the end of an interactive command turn.
    pub fn finish_command_turn(&mut self) {
        if self.just_warned_on_exit {
            self.just_warned_on_exit = false;
        } else {
            self.warned_on_exit = false;
        }
    }

    /// Finds the job owning `pid`, if any.
    #[must_use]
    pub fn find_by_pid(&self, pid: Pid) -> Option<&JobEntry> {
        self.jobs.values().find(|entry| entry.pids.contains(&pid))
    }

    /// Removes a job from the table and updates `%+` / `%-` markers.
    pub fn remove(&mut self, id: JobId) -> Option<JobEntry> {
        let removed = self.jobs.remove(&id)?;
        let was_current = self.current == Some(id);
        if was_current {
            self.current = self
                .previous
                .filter(|prev| self.jobs.contains_key(prev))
                .or_else(|| self.jobs.keys().next_back().copied());
        }
        if was_current || self.previous == Some(id) {
            self.previous = self
                .jobs
                .keys()
                .rev()
                .find(|&&k| Some(k) != self.current)
                .copied();
        }
        if self.jobs.is_empty() {
            self.next_id = 0;
        }
        Some(removed)
    }

    /// Removes and returns all jobs in [`JobState::Done`] state.
    pub fn reap_done(&mut self) -> Vec<JobEntry> {
        let done_ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter_map(|(&id, entry)| matches!(entry.state, JobState::Done(_)).then_some(id))
            .collect();
        done_ids
            .into_iter()
            .filter_map(|id| self.remove(id))
            .collect()
    }

    /// Returns the current (`%+`) job ID, if any.
    #[inline]
    #[must_use]
    pub const fn current(&self) -> Option<JobId> {
        self.current
    }

    /// Returns the previous (`%-`) job ID, if any.
    #[inline]
    #[must_use]
    pub const fn previous(&self) -> Option<JobId> {
        self.previous
    }

    /// Iterates over all tracked jobs in ascending [`JobId`] order.
    pub fn iter(&self) -> impl Iterator<Item = (&JobId, &JobEntry)> {
        self.jobs.iter()
    }

    /// Returns the number of tracked jobs.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Returns `true` if no jobs are tracked.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Records the exit status of a reaped process-substitution child (capped at 256 entries).
    pub fn record_procsub_status(&mut self, pid: Pid, status: ExitStatus) {
        if self.procsub_statuses.len() >= 256
            && let Some(&oldest) = self.procsub_statuses.keys().next()
        {
            self.procsub_statuses.remove(&oldest);
        }
        self.procsub_statuses.insert(pid, status);
    }

    /// Returns and removes the recorded exit status for a process-substitution child `pid`.
    pub fn take_procsub_status(&mut self, pid: Pid) -> Option<ExitStatus> {
        self.procsub_statuses.remove(&pid)
    }

    /// Tracks a detached `exec` process-substitution child PID for non-blocking reaping.
    pub fn push_detached_procsub(&mut self, pid: Pid) {
        self.detached_proc_subs.push(pid);
    }

    /// Returns `true` when at least one detached process-substitution child awaits reaping.
    #[must_use]
    pub fn has_detached_procsubs(&self) -> bool {
        !self.detached_proc_subs.is_empty()
    }

    /// Takes ownership of all pending detached process-substitution child PIDs.
    pub fn take_detached_procsubs(&mut self) -> Vec<Pid> {
        std::mem::take(&mut self.detached_proc_subs)
    }

    /// Restores still-running detached process-substitution PIDs, preserving any newly pushed ones.
    pub fn restore_detached_procsubs(&mut self, mut pids: Vec<Pid>) {
        if !self.detached_proc_subs.is_empty() {
            pids.append(&mut self.detached_proc_subs);
        }
        self.detached_proc_subs = pids;
    }

    /// Registers an active Bash coprocess for FD-close (`-1`) and wait cleanup.
    pub fn push_bash_coproc(&mut self, name: Symbol, pid_sym: Symbol, pid: Pid, rfd: Fd, wfd: Fd) {
        self.bash_coprocs.push(BashCoproc {
            name,
            pid_sym,
            pid,
            rfd: Some(rfd),
            wfd: Some(wfd),
        });
    }

    /// Clears any matching Bash coprocess FD and returns `(name_sym, slot_index)` if matched.
    pub fn mark_bash_coproc_fd_closed(&mut self, fd: Fd) -> Option<(Symbol, i64)> {
        for coproc in &mut self.bash_coprocs {
            if coproc.rfd == Some(fd) {
                coproc.rfd = None;
                return Some((coproc.name, 0));
            }
            if coproc.wfd == Some(fd) {
                coproc.wfd = None;
                return Some((coproc.name, 1));
            }
        }
        None
    }

    /// Removes and returns `(name_sym, pid_sym, rfd, wfd)` for the Bash coprocess owned by `pid`.
    pub fn take_bash_coproc_by_pid(
        &mut self,
        pid: Pid,
    ) -> Option<(Symbol, Symbol, Option<Fd>, Option<Fd>)> {
        let idx = self.bash_coprocs.iter().position(|c| c.pid == pid)?;
        let c = self.bash_coprocs.swap_remove(idx);
        Some((c.name, c.pid_sym, c.rfd, c.wfd))
    }
}
