//! 4-slot lazy persistent multi-shell runtime for `osh mcp`.

use std::borrow::Cow;
use std::collections::BTreeMap;

use osh_core::{DialectId, Fd, NulFreeBytes, SmallBytes};
use osh_state::{ExecPolicy, ShellState};
use osh_sys::{FsOps, UnixWorld};

use super::capture::TruncateMode;
use super::proto::{StaticPolicyCache, build_static_policy};
use super::runtime_env::{
    PersistentFds, apply_temp_env, restore_saved_cwd, restore_temp_env, set_shell_pwd,
    sorted_alias_names, sorted_function_names,
};
use super::{
    AgentSessionConfig, TurnOptions, build_slot_session, capture_initial_env, current_cwd,
    exec_turn_raw, resolve_cwd, snapshot_exported_env, write_all_raw,
};
use crate::agent_cli::resolve_agent_shell;
use crate::agent_inspect::inspect_source;
use crate::agent_json::JsonWriter;
use crate::session::ShellSession;

const MAX_SNAPSHOTS: usize = 16;
const SLOT_COUNT: usize = 4;
pub(crate) const WRITER_INIT_CAP: usize = 4096;
pub(crate) const WRITER_MAX_CAP: usize = 256 * 1024;

/// Borrowed temporary environment override pair for one `exec` turn.
pub(crate) type EnvOverride<'a> = (Cow<'a, str>, Cow<'a, str>);

/// Fixed slot index for each shell dialect supported by `osh mcp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ShellSlot {
    Bash = 0,
    Zsh = 1,
    Sh = 2,
    Dash = 3,
}

impl ShellSlot {
    #[inline]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Sh => "sh",
            Self::Dash => "dash",
        }
    }

    pub(crate) fn dialect(self) -> DialectId {
        crate::invocation::resolve_applet(self.as_str().as_bytes())
            .map(|id| id.dialect)
            .unwrap_or(DialectId::Bash)
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let (_, name) = resolve_agent_shell(raw)?;
        match name.as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "sh" => Ok(Self::Sh),
            "dash" => Ok(Self::Dash),
            _ => Err(format!(
                "invalid shell '{raw}': expected zsh, bash, sh, or dash"
            )),
        }
    }
}

/// Per-turn execution parameters accepted by [`AgentRuntime::write_exec`].
pub(crate) struct ExecTurnParams<'a> {
    pub(crate) command: &'a str,
    pub(crate) shell: Option<ShellSlot>,
    pub(crate) stdin: Option<&'a str>,
    pub(crate) max_output: Option<u64>,
    pub(crate) timeout_ms: Option<u64>,
    pub(crate) truncate: Option<&'a str>,
    pub(crate) cwd: Option<&'a str>,
    pub(crate) env: Option<&'a [EnvOverride<'a>]>,
}

/// Writes an MCP-native runtime tool error JSON object into `writer`.
pub(crate) fn write_tool_error(writer: &mut JsonWriter, shell: &str, msg: &str) {
    writer.clear();
    writer.raw("{\"ok\":false,\"shell\":");
    writer.write_str(shell);
    writer.raw(",\"error\":");
    writer.write_str(msg);
    writer.raw("}");
}

/// Emits a startup error message on stderr and returns CLI exit code `2`.
pub(crate) fn startup_err(msg: &str) -> i32 {
    let mut world = UnixWorld::new();
    let line = format!("osh: {msg}\n");
    let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
    2
}

struct ShellSlotState {
    session: ShellSession<UnixWorld>,
    cwd_cache: (u64, String),
    snapshots: BTreeMap<String, (ShellState, String)>,
}

/// 4-slot lazy persistent shell runtime, snapshot store, static policy cache, and isolated stdio.
pub(crate) struct AgentRuntime<'a> {
    cfg: &'a AgentSessionConfig,
    env_pairs: Vec<(SmallBytes, SmallBytes)>,
    initial_cwd: String,
    default_slot: ShellSlot,
    active_slot: ShellSlot,
    slots: [Option<ShellSlotState>; SLOT_COUNT],
    fds: Option<PersistentFds>,
    static_policy: Option<ExecPolicy>,
    static_policy_cache: StaticPolicyCache,
}

impl<'a> AgentRuntime<'a> {
    /// Initializes `default_slot` eagerly and binds high `FD_CLOEXEC` protocol descriptors.
    pub(crate) fn open(cfg: &'a AgentSessionConfig) -> Result<Self, i32> {
        let default_slot = ShellSlot::parse(&cfg.shell).map_err(|msg| startup_err(&msg))?;
        let env_pairs = capture_initial_env(cfg);
        let (mut session, initial_cwd) = build_slot_session(
            cfg,
            default_slot.dialect(),
            default_slot.as_str(),
            &env_pairs,
            cfg.cwd.as_deref(),
            None,
        )
        .map_err(|msg| startup_err(&msg))?;
        let fds = PersistentFds::open(&mut session.world).map_err(|msg| startup_err(&msg))?;
        fds.bind_stdio(&mut session.world);
        let cwd_cache = (session.world.cwd_epoch(), initial_cwd.clone());
        let mut slots: [Option<ShellSlotState>; SLOT_COUNT] = [None, None, None, None];
        slots[default_slot.index()] = Some(ShellSlotState {
            session,
            cwd_cache,
            snapshots: BTreeMap::new(),
        });
        Ok(Self {
            cfg,
            env_pairs,
            initial_cwd,
            default_slot,
            active_slot: default_slot,
            slots,
            fds: Some(fds),
            static_policy: build_static_policy(&cfg.policy),
            static_policy_cache: StaticPolicyCache::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn open_headless(cfg: &'a AgentSessionConfig) -> Result<Self, String> {
        let default_slot = ShellSlot::parse(&cfg.shell)?;
        let env_pairs = capture_initial_env(cfg);
        let (session, initial_cwd) = build_slot_session(
            cfg,
            default_slot.dialect(),
            default_slot.as_str(),
            &env_pairs,
            cfg.cwd.as_deref(),
            None,
        )?;
        let cwd_cache = (session.world.cwd_epoch(), initial_cwd.clone());
        let mut slots: [Option<ShellSlotState>; SLOT_COUNT] = [None, None, None, None];
        slots[default_slot.index()] = Some(ShellSlotState {
            session,
            cwd_cache,
            snapshots: BTreeMap::new(),
        });
        Ok(Self {
            cfg,
            env_pairs,
            initial_cwd,
            default_slot,
            active_slot: default_slot,
            slots,
            fds: None,
            static_policy: build_static_policy(&cfg.policy),
            static_policy_cache: StaticPolicyCache::new(),
        })
    }

    /// Returns whether `slot` has been lazily initialized (test helper).
    #[cfg(test)]
    pub(crate) fn is_slot_initialized(&self, slot: ShellSlot) -> bool {
        self.slots[slot.index()].is_some()
    }

    /// Returns the duplicated protocol stdin descriptor when stdio isolation is active.
    pub(crate) fn proto_in(&self) -> Option<Fd> {
        self.fds.as_ref().map(|f| f.proto_in)
    }

    /// Borrows the active slot's [`UnixWorld`] for protocol reads.
    pub(crate) fn world_mut(&mut self) -> Option<&mut UnixWorld> {
        self.slots[self.active_slot.index()]
            .as_mut()
            .map(|s| &mut s.session.world)
    }

    /// Appends a newline, writes `writer` to `proto_out`, and shrinks oversized buffers.
    pub(crate) fn write_line(&mut self, writer: &mut JsonWriter) -> bool {
        let ok = match (
            self.fds.as_ref(),
            self.slots[self.active_slot.index()].as_mut(),
        ) {
            (Some(fds), Some(slot_state)) => {
                writer.push_newline();
                write_all_raw(
                    &mut slot_state.session.world,
                    fds.proto_out,
                    writer.as_bytes(),
                )
                .is_ok()
            }
            _ => false,
        };
        if writer.out.capacity() > WRITER_MAX_CAP {
            writer.out = Vec::with_capacity(WRITER_INIT_CAP);
        } else {
            writer.clear();
        }
        ok
    }

    fn build_new_slot(&self, slot: ShellSlot, do_chdir: bool) -> Result<ShellSlotState, String> {
        let chdir_to = do_chdir.then_some(self.initial_cwd.as_str());
        let (session, cwd) = build_slot_session(
            self.cfg,
            slot.dialect(),
            slot.as_str(),
            &self.env_pairs,
            chdir_to,
            Some(self.initial_cwd.as_str()),
        )?;
        let cwd_cache = (session.world.cwd_epoch(), cwd);
        Ok(ShellSlotState {
            session,
            cwd_cache,
            snapshots: BTreeMap::new(),
        })
    }

    fn active_cwd(&mut self) -> String {
        if let Some(prev_state) = self.slots[self.active_slot.index()].as_mut() {
            resolve_cwd(&prev_state.session.world, Some(&mut prev_state.cwd_cache))
        } else {
            self.initial_cwd.clone()
        }
    }

    fn activate_slot(&mut self, target: ShellSlot) -> Result<&mut ShellSlotState, String> {
        // Fast path: same active slot avoids all extra syscalls and chdir.
        if self.active_slot == target && self.slots[target.index()].is_some() {
            return self.slots[target.index()]
                .as_mut()
                .ok_or_else(|| "active shell slot missing".to_owned());
        }

        let prev_cwd = self.active_cwd();
        let idx = target.index();
        if self.slots[idx].is_none() {
            let need_chdir = self.initial_cwd != prev_cwd;
            let state = self.build_new_slot(target, need_chdir)?;
            self.slots[idx] = Some(state);
        } else if let Some(state) = self.slots[idx].as_mut() {
            let target_cwd = state.cwd_cache.1.clone();
            if target_cwd != prev_cwd {
                let nfb = NulFreeBytes::new(target_cwd.as_bytes())
                    .map_err(|_| "saved cwd contains NUL byte".to_owned())?;
                state
                    .session
                    .world
                    .chdir(&nfb)
                    .map_err(|e| format!("cannot enter cwd '{target_cwd}': {}", e.reason()))?;
            }
            state.cwd_cache.0 = state.session.world.cwd_epoch();
        }
        self.active_slot = target;
        self.slots[idx]
            .as_mut()
            .ok_or_else(|| "activated shell slot missing".to_owned())
    }

    /// Writes an MCP-native `inspect` result without initializing or switching any shell slot.
    pub(crate) fn write_inspect(
        &self,
        writer: &mut JsonWriter,
        command: &str,
        shell: Option<ShellSlot>,
    ) -> bool {
        let target = shell.unwrap_or(self.default_slot);
        let report = inspect_source(
            command.as_bytes(),
            target.dialect(),
            target.as_str(),
            &self.cfg.policy,
        );
        let allowed = report.ok && report.policy.allowed;
        writer.clear();
        writer.raw("{\"ok\":");
        writer.write_bool(report.ok);
        writer.raw(",");
        report.write_fields(writer);
        writer.raw("}");
        allowed
    }

    /// Executes `params.command` in `params.shell` (or default) and writes the result object.
    pub(crate) fn write_exec(
        &mut self,
        writer: &mut JsonWriter,
        params: ExecTurnParams<'_>,
    ) -> bool {
        let target = params.shell.unwrap_or(self.default_slot);
        let stdin_data = params.stdin.filter(|s| !s.is_empty());
        let max_output = params
            .max_output
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(self.cfg.max_output);
        let timeout_ms = params.timeout_ms.unwrap_or(self.cfg.timeout_ms);
        let truncate = match params.truncate {
            Some(raw) => match TruncateMode::parse_str(raw) {
                Some(mode) => mode,
                None => {
                    write_tool_error(
                        writer,
                        target.as_str(),
                        "invalid truncate mode: expected head, tail, or middle",
                    );
                    return false;
                }
            },
            None => self.cfg.truncate,
        };

        let cfg_policy = self.cfg.policy.clone();
        let persistent_stdio = self.fds.is_some();
        let reuse_fds = self.fds.as_ref().map(|f| (f.cap_out, f.cap_err, f.devnull));

        if let Err(msg) = self.activate_slot(target) {
            write_tool_error(writer, target.as_str(), &msg);
            return false;
        }
        let static_policy = self.static_policy.as_ref();
        let Some(slot_state) = self.slots[target.index()].as_mut() else {
            write_tool_error(writer, target.as_str(), "shell slot unavailable");
            return false;
        };

        let saved_cwd = match params.cwd {
            Some(dir) => {
                let prev = resolve_cwd(&slot_state.session.world, Some(&mut slot_state.cwd_cache));
                let nfb = match NulFreeBytes::new(dir.as_bytes()) {
                    Ok(b) => b,
                    Err(_) => {
                        write_tool_error(writer, target.as_str(), "cwd contains NUL byte");
                        return false;
                    }
                };
                if let Err(e) = slot_state.session.world.chdir(&nfb) {
                    write_tool_error(
                        writer,
                        target.as_str(),
                        &format!("cannot enter cwd '{dir}': {}", e.reason()),
                    );
                    return false;
                }
                let resolved = current_cwd(&slot_state.session.world);
                slot_state.cwd_cache.0 = slot_state.session.world.cwd_epoch();
                slot_state.cwd_cache.1.clone_from(&resolved);
                set_shell_pwd(&mut slot_state.session, &resolved);
                Some(prev)
            }
            None => None,
        };

        let saved_env = match params.env {
            Some(entries) => match apply_temp_env(&mut slot_state.session, entries) {
                Ok(s) => Some(s),
                Err(msg) => {
                    if let Some(prev) = saved_cwd {
                        restore_saved_cwd(
                            &mut slot_state.session,
                            &prev,
                            &mut slot_state.cwd_cache,
                        );
                    }
                    write_tool_error(writer, target.as_str(), &msg);
                    return false;
                }
            },
            None => None,
        };

        let outcome = exec_turn_raw(
            &mut slot_state.session,
            params.command,
            target.as_str(),
            &cfg_policy,
            TurnOptions {
                stdin: stdin_data,
                max_output,
                timeout_ms,
                truncate,
                persistent_stdio,
                reuse_fds,
                cached_cwd: Some(&mut slot_state.cwd_cache),
                static_policy,
                static_policy_cache: Some(&mut self.static_policy_cache),
            },
        );
        if let Some(saved) = saved_env {
            restore_temp_env(&mut slot_state.session, saved);
        }
        if let Some(prev) = saved_cwd {
            restore_saved_cwd(&mut slot_state.session, &prev, &mut slot_state.cwd_cache);
        }
        let ok = outcome.ok;
        writer.clear();
        writer.raw("{");
        outcome.write_fields(writer, target.as_str());
        writer.raw("}");
        slot_state
            .session
            .world
            .restore_agent_capture_bufs(outcome.out_buf, outcome.err_buf);
        ok
    }

    /// Writes the current shell state object for `shell` (or default).
    pub(crate) fn write_state(
        &mut self,
        writer: &mut JsonWriter,
        shell: Option<ShellSlot>,
        include_env: bool,
    ) -> bool {
        let target = shell.unwrap_or(self.default_slot);
        let slot_state = match self.activate_slot(target) {
            Ok(s) => s,
            Err(msg) => {
                write_tool_error(writer, target.as_str(), &msg);
                return false;
            }
        };
        let cwd = resolve_cwd(&slot_state.session.world, Some(&mut slot_state.cwd_cache));
        let exit_code = slot_state.session.state.core.last_status.code();
        let env_map = snapshot_exported_env(&slot_state.session);
        let funcs = sorted_function_names(&slot_state.session);
        let aliases = sorted_alias_names(&slot_state.session);
        writer.clear();
        writer.raw("{\"ok\":true,\"shell\":");
        writer.write_str(target.as_str());
        writer.raw(",\"cwd\":");
        writer.write_str(&cwd);
        writer.raw(",\"exit_code\":");
        writer.write_i64(i64::from(exit_code));
        writer.raw(",\"exported_env_count\":");
        writer.write_u64(u64::try_from(env_map.len()).unwrap_or(u64::MAX));
        writer.raw(",\"functions\":");
        writer.write_str_array(&funcs);
        writer.raw(",\"aliases\":");
        writer.write_str_array(&aliases);
        writer.raw(",\"env\":");
        if include_env {
            writer.write_kv_map(&env_map);
        } else {
            writer.write_null();
        }
        writer.raw("}");
        true
    }

    /// Saves a named snapshot in `shell`'s slot (or default) and writes the result object.
    pub(crate) fn write_snapshot(
        &mut self,
        writer: &mut JsonWriter,
        shell: Option<ShellSlot>,
        name: &str,
    ) -> bool {
        let target = shell.unwrap_or(self.default_slot);
        let slot_state = match self.activate_slot(target) {
            Ok(s) => s,
            Err(msg) => {
                write_tool_error(writer, target.as_str(), &msg);
                return false;
            }
        };
        if !slot_state.snapshots.contains_key(name) && slot_state.snapshots.len() >= MAX_SNAPSHOTS {
            write_tool_error(writer, target.as_str(), "snapshot limit reached (max 16)");
            return false;
        }
        let cwd = resolve_cwd(&slot_state.session.world, Some(&mut slot_state.cwd_cache));
        slot_state.snapshots.insert(
            name.to_owned(),
            (slot_state.session.state.clone(), cwd.clone()),
        );
        writer.clear();
        writer.raw("{\"ok\":true,\"shell\":");
        writer.write_str(target.as_str());
        writer.raw(",\"name\":");
        writer.write_str(name);
        writer.raw(",\"cwd\":");
        writer.write_str(&cwd);
        writer.raw(",\"snapshot_count\":");
        writer.write_u64(u64::try_from(slot_state.snapshots.len()).unwrap_or(u64::MAX));
        writer.raw("}");
        true
    }

    /// Restores a named snapshot in `shell`'s slot (or default) and writes the result object.
    pub(crate) fn write_restore(
        &mut self,
        writer: &mut JsonWriter,
        shell: Option<ShellSlot>,
        name: &str,
    ) -> bool {
        let target = shell.unwrap_or(self.default_slot);
        let slot_state = match self.activate_slot(target) {
            Ok(s) => s,
            Err(msg) => {
                write_tool_error(writer, target.as_str(), &msg);
                return false;
            }
        };
        let Some((saved_state, saved_cwd)) = slot_state.snapshots.get(name) else {
            write_tool_error(
                writer,
                target.as_str(),
                &format!("unknown snapshot: {name}"),
            );
            return false;
        };
        if *saved_cwd != slot_state.cwd_cache.1 {
            let nfb = match NulFreeBytes::new(saved_cwd.as_bytes()) {
                Ok(b) => b,
                Err(_) => {
                    write_tool_error(writer, target.as_str(), "saved cwd contains NUL byte");
                    return false;
                }
            };
            if let Err(e) = slot_state.session.world.chdir(&nfb) {
                write_tool_error(
                    writer,
                    target.as_str(),
                    &format!("cannot restore cwd '{saved_cwd}': {}", e.reason()),
                );
                return false;
            }
            slot_state.cwd_cache.0 = slot_state.session.world.cwd_epoch();
            slot_state.cwd_cache.1.clone_from(saved_cwd);
        }
        slot_state.session.state = saved_state.clone();
        writer.clear();
        writer.raw("{\"ok\":true,\"shell\":");
        writer.write_str(target.as_str());
        writer.raw(",\"name\":");
        writer.write_str(name);
        writer.raw(",\"cwd\":");
        writer.write_str(saved_cwd);
        writer.raw("}");
        true
    }

    /// Lists saved snapshot names for `shell` (or default) without initializing an unused slot.
    pub(crate) fn write_snapshots(&self, writer: &mut JsonWriter, shell: Option<ShellSlot>) {
        let target = shell.unwrap_or(self.default_slot);
        writer.clear();
        writer.raw("{\"ok\":true,\"shell\":");
        writer.write_str(target.as_str());
        writer.raw(",\"snapshots\":");
        if let Some(slot_state) = self.slots[target.index()].as_ref() {
            let names: Vec<String> = slot_state.snapshots.keys().cloned().collect();
            writer.write_str_array(&names);
        } else {
            writer.raw("[]");
        }
        writer.raw("}");
    }

    /// Resets one shell slot when `shell` is `Some`, or all slots when `shell` is `None`.
    pub(crate) fn write_reset(
        &mut self,
        writer: &mut JsonWriter,
        shell: Option<ShellSlot>,
    ) -> bool {
        match shell {
            Some(target) => {
                if target == self.default_slot || target == self.active_slot {
                    let do_chdir = target == self.active_slot;
                    match self.build_new_slot(target, do_chdir) {
                        Ok(state) => {
                            self.slots[target.index()] = Some(state);
                        }
                        Err(msg) => {
                            write_tool_error(writer, target.as_str(), &msg);
                            return false;
                        }
                    }
                } else {
                    self.slots[target.index()] = None;
                }
                writer.clear();
                writer.raw("{\"ok\":true,\"shell\":");
                writer.write_str(target.as_str());
                writer.raw(",\"cwd\":");
                writer.write_str(&self.initial_cwd);
                writer.raw("}");
                true
            }
            None => {
                let default = self.default_slot;
                let rebuilt = match self.build_new_slot(default, true) {
                    Ok(state) => state,
                    Err(msg) => {
                        write_tool_error(writer, default.as_str(), &msg);
                        return false;
                    }
                };
                for (idx, slot) in self.slots.iter_mut().enumerate() {
                    if idx != default.index() {
                        *slot = None;
                    }
                }
                self.slots[default.index()] = Some(rebuilt);
                self.active_slot = default;
                writer.clear();
                writer.raw("{\"ok\":true,\"shell\":");
                writer.write_str(default.as_str());
                writer.raw(",\"cwd\":");
                writer.write_str(&self.initial_cwd);
                writer.raw("}");
                true
            }
        }
    }

    /// Releases descriptors or skips recursive teardown on process exit.
    pub(crate) fn finish(mut self, fast_exit: bool) {
        if fast_exit {
            std::mem::forget(self.slots);
            std::process::exit(0);
        }
        if let Some(fds) = self.fds.take()
            && let Some(slot_state) = self.slots[self.active_slot.index()].as_mut()
        {
            fds.close(&mut slot_state.session.world);
        }
    }
}
