//! The report of the reserved word `time`.

use std::io::Write as _;
use std::time::{Duration, Instant};

use osh_core::{DialectId, Fd, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId, TimeFormat, format_zsh_stmt};
use osh_state::ShellState;
use osh_sys::{CpuTimes, OsWorld};

use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::diag::write_diag_stderr;

const ZSH_FORMAT: &[u8] = b"%J  %U user %S system %P cpu %*E total";
const BASH_FORMAT: &[u8] = b"\nreal\t%3lR\nuser\t%3lU\nsys\t%3lS";
const POSIX_FORMAT: &[u8] = b"real %2R\nuser %2U\nsys %2S";

/// The clocks when a command started.
pub(super) struct Stopwatch {
    format: TimeFormat,
    wall: Instant,
    cpu: CpuTimes,
}

struct Spent {
    real: Duration,
    cpu: CpuTimes,
}

impl Spent {
    /// How much of the time a processor was busy, in hundredths of a percent.
    fn load(&self) -> u128 {
        let busy = self.cpu.user + self.cpu.system;
        (busy.as_nanos() * 10_000)
            .checked_div(self.real.as_nanos())
            .unwrap_or(0)
    }
}

impl Stopwatch {
    pub(super) fn start<W: OsWorld>(format: TimeFormat, world: &W) -> Self {
        Self {
            format,
            wall: Instant::now(),
            cpu: world.cpu_times(),
        }
    }

    /// Writes the time that the command `stmt` took.
    pub(super) fn report<W: OsWorld, B: BuiltinDispatcher<W>>(
        &self,
        ctx: &mut ExecCtx<'_, W, B>,
        unit: &HirUnit,
        stmt: StmtId,
    ) {
        let spent = Spent {
            real: self.wall.elapsed(),
            cpu: ctx.world.cpu_times() - self.cpu,
        };
        let mut out = if ctx.state.policy.dialect == DialectId::Zsh {
            let command = format_zsh_stmt(unit, stmt, &ctx.state.interner);
            let format = format_parameter(ctx.state, b"TIMEFMT");
            let format = format.as_ref().map_or(ZSH_FORMAT, SmallBytes::as_bytes);
            zsh_report(format, &spent, &command)
        } else {
            let own_format = format_parameter(ctx.state, b"TIMEFORMAT");
            let format = match self.format {
                TimeFormat::Posix => POSIX_FORMAT,
                TimeFormat::Configured => own_format
                    .as_ref()
                    .map_or(BASH_FORMAT, SmallBytes::as_bytes),
            };
            if format.is_empty() {
                return;
            }
            match bash_report(format, &spent) {
                Ok(out) => out,
                Err(letter) => {
                    let msg = [
                        b"TIMEFORMAT: `",
                        &[letter][..],
                        b"': invalid format character",
                    ];
                    write_diag_stderr(ctx.state, ctx.world, None, &msg.concat());
                    return;
                }
            }
        };
        out.push(b'\n');
        let _ = write_all_fd(ctx.world, Fd::STDERR, &out);
    }
}

fn format_parameter(state: &ShellState, name: &[u8]) -> Option<SmallBytes> {
    let sym = state.interner.lookup(name)?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    Some(slot.value.as_ref()?.to_scalar_bytes(b' '))
}

fn zsh_report(format: &[u8], spent: &Spent, command: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(format.len() + 32);
    let mut rest = format;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'%' || rest.is_empty() {
            out.push(byte);
            continue;
        }
        let (unit, spec) = match *rest {
            [unit @ (b'm' | b'u' | b'*'), spec @ (b'E' | b'U' | b'S'), ..] => (Some(unit), spec),
            _ => (None, rest[0]),
        };
        rest = &rest[1 + usize::from(unit.is_some())..];
        let time = match spec {
            b'E' => spent.real,
            b'U' => spent.cpu.user,
            b'S' => spent.cpu.system,
            _ => Duration::ZERO,
        };
        let written = match (unit, spec) {
            (None, b'E' | b'U' | b'S') => write!(out, "{:.2}s", time.as_secs_f64()),
            (Some(b'm'), _) => write!(out, "{}ms", time.as_millis()),
            (Some(b'u'), _) => write!(out, "{}us", time.as_micros()),
            (Some(_), _) => write!(out, "{:.3}", time.as_secs_f64()),
            (None, b'%') => out.write_all(b"%"),
            (None, b'P') => write!(out, "{}%", spent.load() / 100),
            (None, b'J') => out.write_all(command),
            (None, other) => out.write_all(&[b'%', other]),
        };
        debug_assert!(written.is_ok(), "writing to a vector cannot fail");
    }
    out
}

/// Returns `true` if `stmt` is a job, the only thing that `time` is about in Zsh. Builtins, functions
/// and compound commands run in the shell itself.
pub(super) fn is_zsh_job<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt: StmtId,
) -> bool {
    let cmd = match unit.stmt(stmt) {
        Some((Stmt::Simple(cmd), _)) => cmd,
        Some((Stmt::Subshell { .. }, _)) => return true,
        _ => return false,
    };
    let modifiers: [&[u8]; 3] = [b"command", b"noglob", b"nocorrect"];
    let name = cmd
        .args
        .iter()
        .map(|&word| unit.plain_text(word).unwrap_or_default())
        .find(|name| !modifiers.contains(name));
    let Some(name) = name else {
        return false;
    };
    let state = &ctx.state;
    let is_function = state
        .interner
        .lookup(name)
        .is_some_and(|sym| state.functions.contains(sym) || state.autoloads.contains(sym));
    !is_function && !ctx.builtins.is_builtin(name, DialectId::Zsh)
}

/// Fills in `$TIMEFORMAT`. Fails with the character that has no meaning.
fn bash_report(format: &[u8], spent: &Spent) -> Result<Vec<u8>, u8> {
    const MAX_DIGITS: u8 = 6;
    let mut out = Vec::with_capacity(format.len() + 32);
    let mut rest = format.iter().copied().peekable();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let Some(mut letter) = rest.next() else {
            out.push(b'%');
            break;
        };
        if letter == b'%' {
            out.push(b'%');
            continue;
        }
        if letter == b'P' {
            let load = spent.load();
            push_fmt(&mut out, format_args!("{}.{:02}", load / 100, load % 100));
            continue;
        }
        let mut digits = 3;
        if letter.is_ascii_digit() {
            digits = (letter - b'0').min(MAX_DIGITS);
            letter = rest.next().unwrap_or(0);
        }
        let with_minutes = letter == b'l';
        if with_minutes {
            letter = rest.next().unwrap_or(0);
        }
        let time = match letter {
            b'R' => spent.real,
            b'U' => spent.cpu.user,
            b'S' => spent.cpu.system,
            _ => return Err(letter),
        };
        push_seconds(&mut out, time, digits, with_minutes);
    }
    Ok(out)
}

/// Writes `time` with `digits` decimals, which Bash cuts off rather than rounds.
fn push_seconds(out: &mut Vec<u8>, time: Duration, digits: u8, with_minutes: bool) {
    let mut seconds = time.as_secs();
    if with_minutes {
        push_fmt(out, format_args!("{}m", seconds / 60));
        seconds %= 60;
    }
    push_fmt(out, format_args!("{seconds}"));
    if digits > 0 {
        let fraction = time.subsec_micros() / 10_u32.pow(6 - u32::from(digits));
        push_fmt(
            out,
            format_args!(".{fraction:0width$}", width = usize::from(digits)),
        );
    }
    if with_minutes {
        out.push(b's');
    }
}

fn push_fmt(out: &mut Vec<u8>, args: std::fmt::Arguments<'_>) {
    let written = out.write_fmt(args);
    debug_assert!(written.is_ok(), "writing to a vector cannot fail");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spent() -> Spent {
        Spent {
            real: Duration::from_micros(125_004_566),
            cpu: CpuTimes {
                user: Duration::from_micros(61_999_999),
                system: Duration::from_micros(502_284),
            },
        }
    }

    #[test]
    fn bash_formats_cut_off_the_fraction() {
        let report = bash_report(b"%lR|%2lU|%0S|%9R|%P|%%|%", &spent()).unwrap();
        let expected = "2m5.004s|1m1.99s|0|125.004566|50.00|%|%";
        assert_eq!(String::from_utf8_lossy(&report), expected);
        assert_eq!(bash_report(b"%2q", &spent()), Err(b'q'));
    }

    #[test]
    fn zsh_formats_round() {
        let report = zsh_report(b"%J %U %*S %mE %P %q", &spent(), b"cmd");
        let expected = "cmd 62.00s 0.502 125004ms 50% %q";
        assert_eq!(String::from_utf8_lossy(&report), expected);
    }
}
