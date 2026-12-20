//! Shared zero-allocation CLI option parser for `osh-builtins`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{Message, ShellState};
use osh_sys::OsWorld;

use crate::usage::report_usage;
use crate::util::{parse_int_arg, write_builtin_stderr};

/// Behavior configuration for [`FlagParser`].
#[derive(Copy, Clone, Default)]
struct FlagConfig {
    single_dash_ends: bool,
    allow_plus: bool,
    skip_dash_digit: bool,
}

/// Zero-allocation iterator over bundled short options (`-abc`, `-u3`, `-u 3`, `+x`, `--`).
pub(crate) struct FlagParser<'a> {
    args: &'a [SmallBytes],
    idx: usize,
    ci: usize,
    in_arg: bool,
    is_plus: bool,
    stop_after_arg: bool,
    done: bool,
    cfg: FlagConfig,
}

impl<'a> FlagParser<'a> {
    #[inline]
    pub(crate) const fn new(args: &'a [SmallBytes]) -> Self {
        Self {
            args,
            idx: 0,
            ci: 0,
            in_arg: false,
            is_plus: false,
            stop_after_arg: false,
            done: false,
            cfg: FlagConfig {
                single_dash_ends: false,
                allow_plus: false,
                skip_dash_digit: false,
            },
        }
    }

    /// Treats a standalone `"-"` as an end-of-options marker (consumed).
    #[inline]
    pub(crate) const fn with_single_dash(mut self) -> Self {
        self.cfg.single_dash_ends = true;
        self
    }

    /// Accepts `"+x"` polarity flags in addition to `"-x"`.
    #[inline]
    pub(crate) const fn with_plus(mut self) -> Self {
        self.cfg.allow_plus = true;
        self
    }

    /// Stops option parsing when encountering `"-<digit>..."`.
    #[inline]
    pub(crate) const fn skip_dash_digit(mut self) -> Self {
        self.cfg.skip_dash_digit = true;
        self
    }

    /// At a token boundary, peeks the next raw argument without consuming it.
    #[inline]
    pub(crate) fn peek_raw(&self) -> Option<&'a [u8]> {
        if self.done || self.in_arg {
            None
        } else {
            self.args.get(self.idx).map(SmallBytes::as_bytes)
        }
    }

    /// At a token boundary, consumes and returns the next raw argument if `pred` matches.
    pub(crate) fn take_raw_if(&mut self, pred: impl FnOnce(&[u8]) -> bool) -> Option<&'a [u8]> {
        if self.done || self.in_arg {
            return None;
        }
        let b = self.args.get(self.idx)?.as_bytes();
        if pred(b) {
            self.idx += 1;
            Some(b)
        } else {
            None
        }
    }

    /// Finishes parsing the current flag cluster, then stops parsing further option arguments.
    #[inline]
    pub(crate) fn stop_after_current_arg(&mut self) {
        if self.in_arg {
            self.stop_after_arg = true;
        } else {
            self.done = true;
        }
    }

    /// Yields the next `(is_plus, flag_byte)` option, advancing past `--` automatically.
    ///
    /// Invariant: `self.in_arg` is `true` iff unread characters remain in `self.args[self.idx]`.
    pub(crate) fn next_flag(&mut self) -> Option<(bool, u8)> {
        if self.done {
            return None;
        }
        if self.in_arg {
            let b = self.args[self.idx].as_bytes();
            let flag = b[self.ci];
            self.ci += 1;
            if self.ci >= b.len() {
                self.idx += 1;
                self.in_arg = false;
                if self.stop_after_arg {
                    self.done = true;
                }
            }
            return Some((self.is_plus, flag));
        }
        let b = self.args.get(self.idx)?.as_bytes();
        if b == b"--" || (self.cfg.single_dash_ends && b == b"-") {
            self.idx += 1;
            self.done = true;
            return None;
        }
        let valid = b.len() >= 2
            && (b[0] == b'-' || (self.cfg.allow_plus && b[0] == b'+'))
            && !(self.cfg.skip_dash_digit && b[0] == b'-' && b[1].is_ascii_digit());
        if !valid {
            self.done = true;
            return None;
        }
        self.is_plus = b[0] == b'+';
        if b.len() > 2 {
            self.in_arg = true;
            self.ci = 2;
        } else {
            self.idx += 1;
            self.in_arg = false;
        }
        Some((self.is_plus, b[1]))
    }

    /// Consumes the remainder of the current option cluster or the next argument.
    pub(crate) fn take_arg(&mut self) -> Option<&'a [u8]> {
        if self.in_arg {
            let val = &self.args[self.idx].as_bytes()[self.ci..];
            self.idx += 1;
            self.in_arg = false;
            return Some(val);
        }
        let next = self.args.get(self.idx)?;
        self.idx += 1;
        Some(next.as_bytes())
    }

    /// Consumes a required option argument or writes a standard diagnostic and returns `Err`.
    pub(crate) fn take_arg_or_err<W: OsWorld>(
        &mut self,
        state: &ShellState,
        world: &mut W,
        cmd: &str,
        flag: u8,
    ) -> Result<&'a [u8], ExitStatus> {
        self.take_arg().ok_or_else(|| {
            write_builtin_stderr(
                state,
                world,
                cmd,
                &format!("argument expected: -{}", flag as char),
            );
            ExitStatus::FAILURE
        })
    }

    /// Consumes the remainder of the current cluster if non-empty, otherwise consumes the next
    /// argument only when `pred(next)` holds.
    pub(crate) fn take_opt_arg_if(&mut self, pred: impl FnOnce(&[u8]) -> bool) -> Option<&'a [u8]> {
        if self.in_arg {
            let val = &self.args[self.idx].as_bytes()[self.ci..];
            self.idx += 1;
            self.in_arg = false;
            return Some(val);
        }
        let next = self.args.get(self.idx)?.as_bytes();
        if pred(next) {
            self.idx += 1;
            Some(next)
        } else {
            None
        }
    }

    /// Consumes an optional integer argument immediately following a flag (`-i16` or `-i 16`)
    /// without consuming adjacent non-digit bundled flags (`-iu`).
    pub(crate) fn take_opt_num(&mut self, min: i64, max: i64) -> Option<i64> {
        if self.in_arg {
            let rest = &self.args[self.idx].as_bytes()[self.ci..];
            if rest.first().is_some_and(u8::is_ascii_digit) {
                self.idx += 1;
                self.in_arg = false;
                return parse_int_arg(rest).filter(|v| (min..=max).contains(v));
            }
            return None;
        }
        let next = self.args.get(self.idx)?.as_bytes();
        if !next.is_empty() && next.iter().all(u8::is_ascii_digit) {
            self.idx += 1;
            return parse_int_arg(next).filter(|v| (min..=max).contains(v));
        }
        None
    }

    /// Consumes and parses a required file descriptor argument (e.g. `-u fd`).
    pub(crate) fn take_fd<W: OsWorld>(
        &mut self,
        state: &ShellState,
        world: &mut W,
        cmd: &str,
        flag: u8,
    ) -> Result<Fd, ExitStatus> {
        let raw = self.take_arg_or_err(state, world, cmd, flag)?;
        let is_bash = state.core.options.dialect == osh_core::DialectId::Bash;
        let Some(n) = parse_int_arg(raw) else {
            let s = String::from_utf8_lossy(raw);
            let msg = if is_bash {
                format!("{s}: invalid file descriptor specification")
            } else {
                format!("number expected after -{}: {s}", flag as char)
            };
            write_builtin_stderr(state, world, cmd, &msg);
            return Err(ExitStatus::FAILURE);
        };
        let fd = i32::try_from(n)
            .ok()
            .and_then(|fd| Fd::new(fd).ok())
            .ok_or_else(|| {
                let s = String::from_utf8_lossy(raw);
                let msg = if is_bash {
                    format!("{s}: invalid file descriptor: Bad file descriptor")
                } else {
                    format!("bad file number: {s}")
                };
                write_builtin_stderr(state, world, cmd, &msg);
                ExitStatus::FAILURE
            })?;
        if !osh_state::check_user_fd(state, fd) {
            let msg = if is_bash {
                format!(
                    "{}: invalid file descriptor: Bad file descriptor",
                    fd.as_raw()
                )
            } else {
                format!("{}: bad file descriptor", fd.as_raw())
            };
            write_builtin_stderr(state, world, cmd, &msg);
            return Err(ExitStatus::FAILURE);
        }
        if is_bash {
            match world.dup_high_cloexec(fd, Fd::new(10).unwrap_or(Fd::STDERR)) {
                Ok(probe) => {
                    let _ = world.close_fd(probe);
                }
                Err(e) => {
                    let reason = osh_sys::SysError::new(e.errno(), "").reason();
                    write_builtin_stderr(
                        state,
                        world,
                        cmd,
                        &format!("{}: invalid file descriptor: {reason}", fd.as_raw()),
                    );
                    return Err(ExitStatus::FAILURE);
                }
            }
        }
        Ok(fd)
    }

    /// Reports the option `flag`, which `cmd` does not have, and returns the status of a usage error.
    pub(crate) fn bad_option<W: OsWorld>(
        &self,
        state: &ShellState,
        world: &mut W,
        cmd: &str,
        flag: u8,
    ) -> ExitStatus {
        let p = if self.is_plus { '+' } else { '-' };
        let option = format!("{p}{}", flag as char);
        let message = state.message(Message::BadOption { option: &option });
        write_builtin_stderr(state, world, cmd, &message);
        report_usage(cmd, state, world)
    }

    /// Returns the remaining positional arguments.
    #[inline]
    pub(crate) fn rest(&self) -> &'a [SmallBytes] {
        let start = if self.in_arg { self.idx + 1 } else { self.idx };
        &self.args[start.min(self.args.len())..]
    }
}
