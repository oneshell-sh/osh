//! The parameters that Bash and `sh` set when they start.
//!
//! Parameters whose value changes on its own are not here. `osh-vm` makes them when they are read.

use osh_core::{BashQuoter, SmallBytes};

use crate::scope::{GLOBAL_FRAME_IDX, ScopeCell, VarSlot};
use crate::shell_state::{CommandSource, ShellState};
use crate::value::{Value, VarFlags};

const READONLY_INT: VarFlags = VarFlags::READONLY.union(VarFlags::INTEGER);

/// What the parameters say about the process and the computer.
#[derive(Debug, Clone)]
pub struct HostFacts {
    /// The path of the program.
    pub shell: SmallBytes,
    pub hostname: SmallBytes,
    pub uid: u32,
    pub euid: u32,
    pub ppid: i32,
}

/// The value of `$MACHTYPE`.
#[must_use]
pub fn machine_type() -> String {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "linux" => format!("{arch}-pc-linux-gnu"),
        "macos" => format!("{arch}-apple-darwin"),
        os => format!("{arch}-unknown-{os}"),
    }
}

/// The value of `$OSTYPE`.
#[must_use]
pub const fn os_type() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux-gnu"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    }
}

/// Returns `true` if `locale` names a UTF-8 encoding.
#[inline]
fn names_utf8_bytes(bytes: &[u8]) -> bool {
    if bytes == b"C" || bytes == b"POSIX" {
        return false;
    }
    if bytes.ends_with(b".UTF-8")
        || bytes.ends_with(b".utf8")
        || bytes.ends_with(b".utf-8")
        || bytes.ends_with(b".UTF8")
    {
        return true;
    }
    bytes
        .windows(4)
        .any(|part| part.eq_ignore_ascii_case(b"utf8"))
        || bytes
            .windows(5)
            .any(|part| part.eq_ignore_ascii_case(b"utf-8"))
}

/// Returns the shell that the user `uid` logs in with.
fn login_shell(uid: u32) -> SmallBytes {
    let uid = uid.to_string();
    let users = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let shell = users.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.get(2) == Some(&uid.as_str())).then(|| fields.get(6).copied())?
    });
    SmallBytes::from(shell.filter(|path| !path.is_empty()).unwrap_or("/bin/sh"))
}

/// The stack of calls as Bash has it, from the innermost one on.
#[derive(Debug, Default)]
pub struct BashCalls {
    /// `$FUNCNAME`, which only exists in a function.
    pub names: Vec<SmallBytes>,
    /// `$BASH_LINENO`: where each of the names was called.
    pub lines: Vec<u32>,
    /// `$BASH_SOURCE`: the file of each of the names.
    pub files: Vec<SmallBytes>,
}

impl ShellState {
    /// Returns the calls that run, above a script `main` if one runs.
    #[must_use]
    pub fn bash_calls(&self) -> BashCalls {
        let is_script = self.core.command_source == CommandSource::File;
        let sites = self.core.call_trace.iter().rev();
        let mut calls = BashCalls::default();
        let files =
            std::iter::once(&self.core.current_source_file).chain(sites.clone().map(|s| &s.file));
        let count = sites.len() + usize::from(is_script);
        let unknown = if self.core.command_source == CommandSource::Argument {
            &self.core.arg0
        } else {
            &SmallBytes::empty()
        };
        calls.files = files
            .take(count)
            .map(|file| file.as_ref().filter(|file| !file.is_empty()))
            .map(|file| file.unwrap_or(unknown).clone())
            .collect();
        for site in sites {
            let name = site
                .callee
                .and_then(|name| self.core.interner.try_resolve(name));
            calls
                .names
                .push(name.map_or_else(|| SmallBytes::from("source"), SmallBytes::from_slice));
            calls.lines.push(site.line);
        }
        if is_script {
            calls.names.push(SmallBytes::from("main"));
            calls.lines.push(0);
        }
        calls
    }

    /// Sets the parameters that Bash and `sh` start with, after the environment was read.
    pub fn init_bash_params(&mut self, host: &HostFacts) {
        let scalar = |text: &str| Value::Scalar(SmallBytes::from(text));
        let int = |number: i64| Value::Integer(number);
        if self.core.options.dialect.caps().bash_ext {
            self.seed("BASH", Value::Scalar(host.shell.clone()), VarFlags::empty());
            self.seed("BASH_VERSION", scalar("5.3.0(1)-osh"), VarFlags::empty());
            let machine = machine_type();
            let version = ["5", "3", "0", "1", "osh", &machine].map(SmallBytes::from);
            let version = Value::DenseArray(version.to_vec());
            self.seed("BASH_VERSINFO", version, VarFlags::READONLY);
            let bashopts = self
                .list_bash_shopts()
                .into_iter()
                .filter_map(|(name, on)| on.then_some(name))
                .collect::<Vec<_>>()
                .join(":");
            let shellopts = self
                .list_bash_options()
                .filter_map(|(name, on)| on.then_some(name))
                .collect::<Vec<_>>()
                .join(":");
            self.seed("BASHOPTS", scalar(&bashopts), VarFlags::READONLY);
            self.seed("SHELLOPTS", scalar(&shellopts), VarFlags::READONLY);
            self.seed_if_unset("COMP_WORDBREAKS", || scalar(" \t\n\"'@><=;|&(:"));
            self.seed_if_unset("BASH_LOADABLES_PATH", || {
                scalar("/usr/local/lib/bash:/usr/lib/bash:/opt/local/lib/bash:/usr/pkg/lib/bash:/opt/pkg/lib/bash:.")
            });
        }
        self.seed("IFS", scalar(" \t\n"), VarFlags::empty());
        self.seed("OPTIND", int(1), VarFlags::INTEGER);
        self.seed("PPID", int(i64::from(host.ppid)), READONLY_INT);
        self.seed("UID", int(i64::from(host.uid)), READONLY_INT);
        self.seed("EUID", int(i64::from(host.euid)), READONLY_INT);
        self.seed_if_unset("OPTERR", || scalar("1"));
        self.seed_if_unset("HOSTNAME", || Value::Scalar(host.hostname.clone()));
        self.seed_if_unset("HOSTTYPE", || scalar(std::env::consts::ARCH));
        self.seed_if_unset("MACHTYPE", || scalar(&machine_type()));
        self.seed_if_unset("OSTYPE", || scalar(os_type()));
        self.seed_if_unset("SHELL", || Value::Scalar(login_shell(host.uid)));
        self.seed_if_unset("TERM", || scalar("dumb"));
    }

    /// Returns how Bash quotes text in the current locale.
    #[must_use]
    pub fn bash_quoter(&self) -> BashQuoter {
        BashQuoter {
            utf8: self.locale_is_utf8(false),
        }
    }

    /// Returns `true` unless the locale is one without UTF-8. Without a locale, text is UTF-8.
    #[inline]
    #[must_use]
    pub fn is_utf8_locale(&self) -> bool {
        self.locale_is_utf8(true)
    }

    #[inline]
    fn locale_is_utf8(&self, default_when_unset: bool) -> bool {
        for sym in self.core.interner.locale_ctype_syms().into_iter().flatten() {
            if let Some(slot) = self.core.scopes.get(sym)
                && let Some(ref val) = slot.value
            {
                if let Value::Scalar(sb) = val {
                    let bytes = sb.as_bytes();
                    if !bytes.is_empty() {
                        return names_utf8_bytes(bytes);
                    }
                } else {
                    let text = val.to_scalar_bytes(b' ');
                    if !text.is_empty() {
                        return names_utf8_bytes(text.as_bytes());
                    }
                }
            }
        }
        default_when_unset
    }

    pub(crate) fn seed(&mut self, name: &str, value: Value, flags: VarFlags) {
        let name = self.intern_str(name);
        self.core.scopes.note_export_sym(name);
        let slot = ScopeCell::Slot(VarSlot::new(name, Some(value), flags));
        let frame = &mut self.core.scopes.frames[GLOBAL_FRAME_IDX];
        if let Some(index) = frame.find_slot(name) {
            frame.slots[index] = slot;
        } else if let ScopeCell::Slot(slot) = slot {
            frame.push_slot(slot);
        }
        self.core.scopes.mark_export_change(GLOBAL_FRAME_IDX);
    }

    fn seed_if_unset(&mut self, name: &str, value: impl FnOnce() -> Value) {
        let symbol = self.intern_str(name);
        if self.core.scopes.get(symbol).is_none() {
            self.seed(name, value(), VarFlags::empty());
        }
    }

    /// Returns `true` when Bash dynamic variable `name` was disabled via `unset`.
    #[inline]
    #[must_use]
    pub fn is_bash_dynamic_unset(&self, name: &[u8]) -> bool {
        self.session.bash_unset_dynamic.contains(name)
    }

    /// Records `name` as disabled if it is an unsettable Bash dynamic variable.
    pub fn mark_bash_dynamic_unset(&mut self, name: &[u8]) {
        const UNSETTABLE: &[&[u8]] = &[
            b"BASHPID",
            b"BASH_ALIASES",
            b"BASH_ARGV0",
            b"BASH_CMDS",
            b"BASH_COMMAND",
            b"BASH_MONOSECONDS",
            b"BASH_SUBSHELL",
            b"BASH_TRAPSIG",
            b"DIRSTACK",
            b"EPOCHREALTIME",
            b"EPOCHSECONDS",
            b"FUNCNAME",
            b"GROUPS",
            b"HISTCMD",
            b"LINENO",
            b"PIPESTATUS",
            b"RANDOM",
            b"SECONDS",
            b"SRANDOM",
        ];
        if UNSETTABLE.contains(&name) {
            self.session
                .bash_unset_dynamic
                .insert(SmallBytes::from_slice(name));
        }
    }

    /// Returns names of active Bash dynamic special variables not shadowed as unset.
    #[must_use]
    pub fn bash_dynamic_var_names(&self) -> Vec<&'static [u8]> {
        const ALWAYS: &[&[u8]] = &[
            b"BASHOPTS",
            b"BASHPID",
            b"BASH_ALIASES",
            b"BASH_ARGC",
            b"BASH_ARGV",
            b"BASH_ARGV0",
            b"BASH_CMDS",
            b"BASH_COMMAND",
            b"BASH_LINENO",
            b"BASH_MONOSECONDS",
            b"BASH_SOURCE",
            b"BASH_SUBSHELL",
            b"DIRSTACK",
            b"EPOCHREALTIME",
            b"EPOCHSECONDS",
            b"GROUPS",
            b"HISTCMD",
            b"LINENO",
            b"PIPESTATUS",
            b"RANDOM",
            b"SECONDS",
            b"SHELLOPTS",
            b"SRANDOM",
        ];
        let is_unset_shadow = |name: &[u8]| -> bool {
            let Some(sym) = self.core.interner.lookup(name) else {
                return false;
            };
            for frame in self.core.scopes.frames.iter().rev() {
                if let Some(idx) = frame.find_slot(sym) {
                    return match &frame.slots[idx] {
                        ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => true,
                        ScopeCell::Slot(slot) => slot.value.is_none(),
                        ScopeCell::Nameref { .. } => false,
                    };
                }
            }
            false
        };
        let mut names: Vec<&'static [u8]> = ALWAYS
            .iter()
            .copied()
            .filter(|n| !self.is_bash_dynamic_unset(n) && !is_unset_shadow(n))
            .collect();
        if self.in_function()
            && !self.is_bash_dynamic_unset(b"FUNCNAME")
            && !is_unset_shadow(b"FUNCNAME")
        {
            names.push(b"FUNCNAME");
        }
        if self.core.trap_run.innermost().is_some()
            && !self.is_bash_dynamic_unset(b"BASH_TRAPSIG")
            && !is_unset_shadow(b"BASH_TRAPSIG")
        {
            names.push(b"BASH_TRAPSIG");
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{ScopeFrame, ScopeKind};
    use osh_core::DialectId;
    use osh_hir::AssignScope;

    fn set_global_str(state: &mut ShellState, name: &str, val: &str) {
        let sym = state.intern_str(name);
        let opts = state.core.options;
        state
            .core
            .scopes
            .set_var(sym, Value::Scalar(val.into()), AssignScope::Global, &opts)
            .unwrap();
    }

    #[test]
    fn locale_utf8_precedence_and_tempenv() {
        let mut sh = ShellState::new(DialectId::Bash, false);
        assert!(sh.is_utf8_locale());
        assert!(!sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "C.UTF-8");
        assert!(sh.is_utf8_locale());
        assert!(sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "en_US.UTF-8");
        assert!(sh.is_utf8_locale());
        assert!(sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "en_US.UTF-8@euro");
        assert!(sh.is_utf8_locale());
        assert!(sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "C");
        assert!(!sh.is_utf8_locale());
        assert!(!sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "POSIX");
        assert!(!sh.is_utf8_locale());
        assert!(!sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LANG", "en_US.UTF-8");
        set_global_str(&mut sh, "LC_CTYPE", "C");
        assert!(!sh.is_utf8_locale());
        assert!(!sh.bash_quoter().utf8);

        set_global_str(&mut sh, "LC_ALL", "en_US.UTF-8");
        assert!(sh.is_utf8_locale());
        assert!(sh.bash_quoter().utf8);

        let lc_all = sh.intern_str("LC_ALL");
        let mut frame = ScopeFrame::new(ScopeKind::TempEnv);
        frame.push_slot(VarSlot::new(
            lc_all,
            Some(Value::Scalar("C".into())),
            VarFlags::EXPORT,
        ));
        sh.core.scopes.push_frame(frame);
        assert!(!sh.is_utf8_locale());
        assert!(!sh.bash_quoter().utf8);

        let _ = sh.core.scopes.pop_frame();
        assert!(sh.is_utf8_locale());
        assert!(sh.bash_quoter().utf8);
    }
}
