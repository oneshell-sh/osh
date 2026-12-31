//! Attributes of variables: the case conversion they ask for and the letters Bash shows.

use osh_core::{DialectId, SmallBytes, Symbol, int_constant_len};

use crate::scope::VarSlot;
use crate::shell_state::ShellState;
use crate::value::{Value, VarFlags};

/// How a variable's attributes change the case of its text.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CaseMap {
    Lower,
    Upper,
    /// The first character is uppercase and the rest lowercase (Bash `declare -c`).
    Capital,
}

impl CaseMap {
    /// Attributes that Bash stores for `declare -c`, which excludes `-l` and `-u`.
    pub const CAPITAL_FLAGS: VarFlags = VarFlags::LOWERCASE.union(VarFlags::UPPERCASE);

    /// The conversion that `flags` ask for. In Zsh, `-l` wins over `-u`.
    #[must_use]
    pub fn of(flags: VarFlags, dialect: DialectId) -> Option<Self> {
        if flags.contains(Self::CAPITAL_FLAGS) && dialect.caps().bash_declare_ext {
            Some(Self::Capital)
        } else if flags.contains(VarFlags::LOWERCASE) {
            Some(Self::Lower)
        } else if flags.contains(VarFlags::UPPERCASE) {
            Some(Self::Upper)
        } else {
            None
        }
    }

    /// Converts `text`. Characters whose other case is not a single character stay as they are,
    /// as with the C library.
    #[must_use]
    pub fn apply(self, text: &SmallBytes) -> SmallBytes {
        let Ok(chars) = text.as_str() else {
            let mut bytes = text.as_bytes().to_vec();
            let split = usize::from(self == Self::Capital).min(bytes.len());
            let (first, rest) = bytes.split_at_mut(split);
            first.make_ascii_uppercase();
            if self == Self::Upper {
                rest.make_ascii_uppercase();
            } else {
                rest.make_ascii_lowercase();
            }
            return SmallBytes::from(bytes);
        };
        let converted: String = chars
            .chars()
            .enumerate()
            .map(|(i, c)| {
                if self == Self::Upper || (self == Self::Capital && i == 0) {
                    single(c.to_uppercase(), c)
                } else {
                    single(c.to_lowercase(), c)
                }
            })
            .collect();
        SmallBytes::from(converted)
    }
}

fn single(mut converted: impl Iterator<Item = char>, original: char) -> char {
    match (converted.next(), converted.next()) {
        (Some(c), None) => c,
        _ => original,
    }
}

/// The option letters that `declare -p` and `${name@a}` show for a variable in Bash.
#[must_use]
pub fn bash_attribute_letters(slot: &VarSlot) -> Vec<u8> {
    let flags = slot.flags;
    let mut letters = Vec::new();
    if slot.value.as_ref().is_some_and(Value::is_indexed_array) || flags.contains(VarFlags::ARRAY) {
        letters.push(b'a');
    } else if matches!(slot.value, Some(Value::AssocArray(_))) || flags.contains(VarFlags::ASSOC) {
        letters.push(b'A');
    }
    for (flag, letter) in [
        (VarFlags::INTEGER, b'i'),
        (VarFlags::READONLY, b'r'),
        (VarFlags::TAGGED, b't'),
        (VarFlags::EXPORT, b'x'),
    ] {
        if flags.contains(flag) {
            letters.push(letter);
        }
    }
    letters.extend(CaseMap::of(flags, DialectId::Bash).map(|map| match map {
        CaseMap::Capital => b'c',
        CaseMap::Lower => b'l',
        CaseMap::Upper => b'u',
    }));
    letters
}

/// Gives the Zsh integer `sym` the base of the last number in `text`, which was assigned to it.
pub fn adopt_text_base(state: &mut ShellState, sym: Symbol, text: &[u8]) {
    if state.core.options.dialect == DialectId::Zsh
        && let Some(base) = literal_base(text)
    {
        state.core.scopes.adopt_int_base(sym, base);
    }
}

/// Returns the base of the last number in `text` that is written with one, as in `1 + 0xff`.
fn literal_base(text: &[u8]) -> Option<u8> {
    let mut last = None;
    let mut depth = 0usize;
    let mut pos = 0;
    while let Some(&b) = text.get(pos) {
        let len = int_constant_len(&text[pos..]);
        if len == 0 {
            match b {
                // Subscripts are expressions of their own.
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            let is_name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
            let name = text[pos..].iter().take_while(|b| is_name(b)).count();
            pos += name.max(1);
            continue;
        }
        let number = &text[pos..pos + len];
        let base = match number {
            [b'0', b'x' | b'X', ..] => Some(16),
            [b'0', b'b' | b'B', ..] => Some(2),
            _ => number
                .iter()
                .position(|&b| b == b'#')
                .and_then(|at| std::str::from_utf8(&number[..at]).ok()?.parse().ok()),
        };
        if depth == 0 {
            last = base.or(last);
        }
        pos += len;
    }
    last
}

#[cfg(test)]
mod tests {
    use super::literal_base;

    #[test]
    fn the_last_number_with_a_base_counts() {
        for (text, base) in [
            (&b"255"[..], None),
            (b"0xff", Some(16)),
            (b"-0b11 + 4", Some(2)),
            (b"8#17 + 16#1", Some(16)),
            (b"a0x1 + x16", None),
            (b"a[0x1]", None),
            (b"", None),
        ] {
            assert_eq!(literal_base(text), base, "{}", text.escape_ascii());
        }
    }
}
