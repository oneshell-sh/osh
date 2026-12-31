//! Helpers for Zsh special runtime parameters (`SHLVL` startup parsing, `$SECONDS` clock).

use std::time::Instant;

use crate::shell_state::ShellState;

/// Parses a Zsh `SHLVL` environment string using leading-decimal `strtol` semantics:
/// skips leading ASCII whitespace, accepts an optional `+` or `-` sign, parses consecutive
/// ASCII decimal digits, and ignores any trailing non-digit text (e.g. `1+RANDOM` -> `1`).
/// Returns `0` when no leading decimal digits are present.
#[must_use]
pub(crate) fn parse_shlvl_strtol(raw: &[u8]) -> i32 {
    let mut i = 0usize;
    while i < raw.len() && raw[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut neg = false;
    if let Some(&sign) = raw.get(i) {
        if sign == b'-' {
            neg = true;
            i += 1;
        } else if sign == b'+' {
            i += 1;
        }
    }
    let start = i;
    let mut acc: i64 = 0;
    while i < raw.len() && raw[i].is_ascii_digit() {
        acc = acc
            .saturating_mul(10)
            .saturating_add(i64::from(raw[i] - b'0'));
        i += 1;
    }
    if i == start {
        return 0;
    }
    let signed = if neg { acc.saturating_neg() } else { acc };
    signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

impl ShellState {
    /// Returns high-resolution elapsed seconds since this [`ShellState`] was created (`$SECONDS`).
    #[inline]
    #[must_use]
    pub fn elapsed_seconds_f64(&self) -> f64 {
        self.core.seconds_start.elapsed().as_secs_f64()
    }

    /// Resets the `$SECONDS` origin instant to `now`.
    #[inline]
    pub fn reset_seconds_clock(&mut self) {
        self.core.seconds_start = Instant::now();
    }
}
