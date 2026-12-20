//! Indexed arrays owned by native code while it writes them, with rollback on deoptimization.

use std::collections::BTreeMap;

use osh_core::SmallBytes;

use crate::osr_ops::resolve_dense_read_index;
use crate::osr_rt::OsrBridge;

/// Result of [`parse_element_int`] for text native code cannot treat as an integer. The text of
/// `i64::MIN` itself also takes this path, which only costs a deoptimization.
pub(crate) const NOT_CANONICAL_INT: i64 = i64::MIN;

/// Largest run of empty elements one dense write may add; larger gaps go to Tier-1.
const MAX_DENSE_GAP: usize = 1 << 16;

/// Indexed array moved out of the shell state for the duration of one native call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OsrArray {
    Dense(Vec<SmallBytes>),
    Sparse(Box<BTreeMap<usize, SmallBytes>>),
}

/// Inverse of one element write.
#[derive(Debug)]
pub(crate) enum ArrayUndo {
    /// The write replaced `old` at `pos`.
    Restore {
        arr: usize,
        pos: usize,
        old: SmallBytes,
    },
    /// The write grew a dense array that had `len` elements, or added key `pos` to a sparse one.
    Remove { arr: usize, pos: usize },
}

impl OsrArray {
    pub(super) fn get(&self, index: i64, one_based: bool) -> Option<&SmallBytes> {
        match self {
            Self::Dense(elems) => {
                resolve_dense_read_index(index, elems.len(), one_based).map(|pos| &elems[pos])
            }
            Self::Sparse(map) => map.get(&sparse_key(map, index, one_based)?),
        }
    }

    /// Whether `index` lies before the first element of a Bash array, which Tier-1 warns about.
    pub(super) fn is_bad_index(&self, index: i64, one_based: bool) -> bool {
        match self {
            Self::Sparse(map) => index < 0 && sparse_key(map, index, one_based).is_none(),
            Self::Dense(_) => false,
        }
    }

    /// Returns the storage position for a write, or `None` when Tier-1 must handle it.
    fn write_pos(&self, index: i64, one_based: bool) -> Option<usize> {
        match self {
            Self::Dense(elems) if index < 0 => {
                resolve_dense_read_index(index, elems.len(), one_based)
            }
            Self::Dense(elems) => {
                let pos = usize::try_from(index.checked_sub(i64::from(one_based))?).ok()?;
                // Only Zsh arrays, which are one-based, fill gaps with empty elements.
                let max_gap = if one_based { MAX_DENSE_GAP } else { 0 };
                (pos <= elems.len().saturating_add(max_gap)).then_some(pos)
            }
            Self::Sparse(map) => sparse_key(map, index, one_based),
        }
    }
}

fn sparse_key(map: &BTreeMap<usize, SmallBytes>, index: i64, one_based: bool) -> Option<usize> {
    if index < 0 {
        let end = map.keys().next_back().map_or(0, |&k| k.saturating_add(1));
        return end.checked_sub(usize::try_from(index.unsigned_abs()).ok()?);
    }
    usize::try_from(index.checked_sub(i64::from(one_based))?).ok()
}

/// Parses element text that is empty (`0`) or canonical decimal, else [`NOT_CANONICAL_INT`].
pub(super) fn parse_element_int(text: &[u8]) -> i64 {
    let (negative, digits) = match text {
        [] => return 0,
        [b'-', rest @ ..] => (true, rest),
        _ => (false, text),
    };
    // Eighteen digits cannot overflow; longer text is rare enough for Tier-1.
    if digits.is_empty()
        || digits.len() > 18
        || !digits.iter().all(u8::is_ascii_digit)
        || (digits[0] == b'0' && (negative || digits.len() > 1))
    {
        return NOT_CANONICAL_INT;
    }
    let n = digits
        .iter()
        .fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0'));
    if negative { -n } else { n }
}

impl OsrBridge<'_> {
    /// Writes one element and records how to undo it. Returns `false`, leaving the array
    /// untouched, when Tier-1 must perform the write.
    pub(super) fn set_array_element(
        &mut self,
        arr: usize,
        index: i64,
        val: SmallBytes,
        one_based: bool,
    ) -> bool {
        let Some(Some(array)) = self.owned_arrays.get_mut(arr) else {
            return false;
        };
        let Some(pos) = array.write_pos(index, one_based) else {
            return false;
        };
        let undo = match array {
            OsrArray::Dense(elems) => {
                if let Some(slot) = elems.get_mut(pos) {
                    let old = std::mem::replace(slot, val);
                    ArrayUndo::Restore { arr, pos, old }
                } else {
                    let len = elems.len();
                    elems.resize(pos, SmallBytes::empty());
                    elems.push(val);
                    ArrayUndo::Remove { arr, pos: len }
                }
            }
            OsrArray::Sparse(map) => match map.insert(pos, val) {
                Some(old) => ArrayUndo::Restore { arr, pos, old },
                None => ArrayUndo::Remove { arr, pos },
            },
        };
        self.array_undo.push(undo);
        true
    }

    /// Reverts every element write since the last `ArrayCommit`.
    pub(super) fn roll_back_array_writes(&mut self) {
        while let Some(undo) = self.array_undo.pop() {
            let (ArrayUndo::Restore { arr, .. } | ArrayUndo::Remove { arr, .. }) = undo;
            let Some(Some(array)) = self.owned_arrays.get_mut(arr) else {
                continue;
            };
            match (array, undo) {
                (OsrArray::Dense(elems), ArrayUndo::Restore { pos, old, .. }) => elems[pos] = old,
                (OsrArray::Dense(elems), ArrayUndo::Remove { pos, .. }) => elems.truncate(pos),
                (OsrArray::Sparse(map), ArrayUndo::Restore { pos, old, .. }) => {
                    map.insert(pos, old);
                }
                (OsrArray::Sparse(map), ArrayUndo::Remove { pos, .. }) => {
                    map.remove(&pos);
                }
            }
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::{NOT_CANONICAL_INT, OsrArray, parse_element_int};
    use osh_core::SmallBytes;

    #[test]
    fn element_int_accepts_only_empty_or_canonical_decimal() {
        for (text, want) in [("", 0), ("0", 0), ("7", 7), ("-12", -12), ("100", 100)] {
            assert_eq!(parse_element_int(text.as_bytes()), want, "{text:?}");
        }
        for text in [
            "-",
            "-0",
            "007",
            "0x10",
            " 5",
            "1.5",
            "abc",
            "+1",
            "1234567890123456789",
        ] {
            assert_eq!(
                parse_element_int(text.as_bytes()),
                NOT_CANONICAL_INT,
                "{text:?}"
            );
        }
    }

    #[test]
    fn write_positions_defer_invalid_subscripts_to_tier1() {
        let dense = OsrArray::Dense(vec![SmallBytes::empty(); 3]);
        assert_eq!(dense.write_pos(0, true), None);
        assert_eq!(dense.write_pos(1, true), Some(0));
        assert_eq!(dense.write_pos(6, true), Some(5));
        assert_eq!(dense.write_pos(-3, true), Some(0));
        assert_eq!(dense.write_pos(-4, true), None);
        assert_eq!(dense.write_pos(i64::MAX, true), None);
        assert_eq!(dense.write_pos(3, false), Some(3));
        assert_eq!(dense.write_pos(4, false), None);
        let sparse = OsrArray::Sparse(Box::new([(9, SmallBytes::empty())].into()));
        assert_eq!(sparse.write_pos(-1, false), Some(9));
        assert_eq!(sparse.write_pos(-11, false), None);
        assert_eq!(sparse.write_pos(500, false), Some(500));
    }
}
