//! Consolidated pseudo-random generator state for Bash (`$RANDOM`), Zsh (`$RANDOM`),
//! and POSIX `rand48()` (`zsh/mathfunc`).

use crate::bash_hash::BashRandom;

/// Consolidated shell RNG state owned by [`crate::CoreState`].
///
/// Groups the three dialect-specific generators so subshell inheritance and resets live
/// in one place while preserving exact per-dialect sequences:
/// - `bash`: GNU Bash 5.3 Park-Miller LCRNG (`$RANDOM`).
/// - `zsh`: 64-bit xorshift64* state for Zsh `$RANDOM`.
/// - `rand48_seed`: POSIX 48-bit state for `zsh/mathfunc`'s `rand48()`.
#[derive(Copy, Clone, Debug)]
pub struct RngState {
    pub bash: BashRandom,
    pub zsh: u64,
    pub rand48_seed: u64,
}

impl Default for RngState {
    fn default() -> Self {
        Self::new()
    }
}

impl RngState {
    /// Creates a new RNG bundle with each dialect's default initial seed.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bash: BashRandom::new(),
            zsh: 0x9e37_79b9_7f4a_7c15,
            rand48_seed: 0x1234_ABCD_330E,
        }
    }

    /// Advances the Zsh xorshift64* generator and returns a value in `0..32768`.
    #[inline]
    pub fn next_zsh_random(&mut self) -> u16 {
        let mut x = self.zsh;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.zsh = x;
        ((x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 49) & 0x7fff) as u16
    }
}
