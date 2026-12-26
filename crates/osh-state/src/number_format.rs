//! How a variable shows the number it holds, kept in the upper bits of [`VarFlags`].

use osh_core::{Interner, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;

use crate::scope::{GLOBAL_FRAME_IDX, ScopeCell, ScopeStack, StateError, VarSlot};
use crate::value::{Value, VarFlags};

const INT_BASE_SHIFT: u32 = 16;
const PRECISION_SHIFT: u32 = 23;
const FIELD: u32 = 0x3f;
const DEFAULT_PRECISION: usize = 10;

impl VarFlags {
    /// The base of `typeset -i N`, or none.
    pub const INT_BASE: Self = Self::from_bits_retain(FIELD << INT_BASE_SHIFT);
    /// Fixed-point notation for a float (`typeset -F`). For an integer, no `base#` before the
    /// digits.
    pub const FIXED: Self = Self::from_bits_retain(1 << 22);
    /// The number of digits of `typeset -F N` and `typeset -E N`.
    pub const PRECISION: Self = Self::from_bits_retain(FIELD << PRECISION_SHIFT);

    /// The flags that select `base`, if it is one.
    #[must_use]
    pub const fn of_int_base(base: u8) -> Self {
        if base >= 2 && base <= 36 {
            Self::from_bits_retain((base as u32) << INT_BASE_SHIFT)
        } else {
            Self::empty()
        }
    }

    /// The flags that select a notation and a precision for floats.
    #[must_use]
    pub fn of_float_format(is_fixed: bool, precision: Option<u8>) -> Self {
        let digits = u32::from(precision.unwrap_or(0)).min(FIELD);
        let format = Self::from_bits_retain(digits << PRECISION_SHIFT);
        if is_fixed {
            format | Self::FIXED
        } else {
            format
        }
    }

    /// The base an integer was given, which may be 10.
    #[must_use]
    pub const fn int_base(self) -> Option<u8> {
        match ((self.bits() >> INT_BASE_SHIFT) & FIELD) as u8 {
            0 => None,
            base => Some(base),
        }
    }

    /// The number of digits a float shows.
    #[must_use]
    pub const fn float_precision(self) -> usize {
        match ((self.bits() >> PRECISION_SHIFT) & FIELD) as usize {
            0 => DEFAULT_PRECISION,
            digits => digits,
        }
    }
}

impl ScopeStack {
    /// Makes `name` a new number, as an arithmetic assignment does in Zsh. Of a variable it
    /// replaces, only the scope stays. `format` has the base of an integer.
    ///
    /// # Errors
    ///
    /// Returns an error if the variable is read-only.
    pub fn create_number(
        &mut self,
        name: Symbol,
        value: Value,
        format: VarFlags,
        allexport: bool,
    ) -> Result<(), StateError> {
        let (name, frame, existing) = self.locate_assign_target(name, AssignScope::Default)?;
        let mut flags = format;
        flags |= match value {
            Value::Float(_) => VarFlags::FLOAT | VarFlags::FIXED,
            _ => VarFlags::INTEGER,
        };
        if frame > GLOBAL_FRAME_IDX {
            flags |= VarFlags::LOCAL;
        }
        if allexport {
            flags |= VarFlags::EXPORT;
        }
        if let Some(ScopeCell::Slot(old)) = existing.map(|idx| &self.frames[frame].slots[idx]) {
            if old.flags.contains(VarFlags::READONLY) {
                return Err(StateError::ReadonlyVariable { name });
            }
            flags |= old.flags & VarFlags::PRIVATE;
        }
        self.write_slot_in_frame(frame, existing, VarSlot::new(name, Some(value), flags));
        Ok(())
    }

    /// Gives an integer without a base the one that its new value was written in.
    pub fn adopt_int_base(&mut self, name: Symbol, base: u8) {
        let target = self.locate_assign_target(name, AssignScope::Default);
        let Ok((_, frame, Some(idx))) = target else {
            return;
        };
        let ScopeCell::Slot(slot) = &mut self.frames[frame].slots[idx] else {
            return;
        };
        if !slot.flags.contains(VarFlags::INTEGER) || slot.flags.int_base().is_some() {
            return;
        }
        self.note_export_sym(name);
        let ScopeCell::Slot(slot) = &mut self.frames[frame].slots[idx] else {
            return;
        };
        slot.flags.remove(VarFlags::FIXED);
        slot.flags |= VarFlags::of_int_base(base);
        if slot.flags.contains(VarFlags::EXPORT) {
            self.invalidate_env_cache();
        }
    }
}

/// Formats a float in default Zsh `$(( ... ))` style (`%.17g`, `Inf`, `-Inf`, `NaN`, trailing `.` for whole numbers).
#[must_use]
pub fn format_zsh_arith_float(f: f64, sep_group: u8) -> SmallBytes {
    if f.is_nan() {
        return SmallBytes::from_slice(b"NaN");
    }
    if f.is_infinite() {
        return SmallBytes::from_slice(if f.is_sign_negative() {
            b"-Inf"
        } else {
            b"Inf"
        });
    }
    let raw = format_float_17g(f);
    if sep_group == 0 {
        return SmallBytes::from(raw);
    }
    SmallBytes::from(insert_float_underscores(&raw, sep_group as usize))
}

fn format_float_17g(f: f64) -> String {
    let neg = f.is_sign_negative();
    let mag = f.abs();
    if mag == 0.0 {
        return if neg { "-0.".into() } else { "0.".into() };
    }
    let sci = format!("{mag:.16e}");
    let (mant, exp_str) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits: String = mant
        .bytes()
        .filter(|&b| b != b'.')
        .map(char::from)
        .collect();
    let trimmed = digits.trim_end_matches('0');
    let mut out = String::with_capacity(26);
    if neg {
        out.push('-');
    }
    if (-4..17).contains(&exp) {
        if exp < 0 {
            out.push_str("0.");
            for _ in 0..(-exp - 1) {
                out.push('0');
            }
            out.push_str(trimmed);
        } else {
            let int_len = (exp + 1) as usize;
            if int_len >= trimmed.len() {
                out.push_str(trimmed);
                for _ in 0..(int_len - trimmed.len()) {
                    out.push('0');
                }
                out.push('.');
            } else {
                out.push_str(&trimmed[..int_len]);
                out.push('.');
                out.push_str(&trimmed[int_len..]);
            }
        }
    } else {
        out.push_str(&trimmed[..1]);
        if trimmed.len() > 1 {
            out.push('.');
            out.push_str(&trimmed[1..]);
        }
        out.push('e');
        if exp >= 0 {
            out.push('+');
        } else {
            out.push('-');
        }
        let abs_exp = exp.unsigned_abs();
        if abs_exp < 10 {
            out.push('0');
        }
        out.push_str(&abs_exp.to_string());
    }
    out
}

/// Formats an integer with optional radix base, `[##]` prefix stripping, `C_BASES`, and `_` grouping.
#[must_use]
pub fn format_zsh_arith_int(
    n: i64,
    base: u8,
    no_radix: bool,
    sep_group: u8,
    c_bases: bool,
    octal_zeroes: bool,
) -> SmallBytes {
    const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let eff_base = if (2..=36).contains(&base) { base } else { 10 };
    let mut mag = n.unsigned_abs();
    let b = u64::from(eff_base);
    let mut rev = Vec::with_capacity(64);
    if mag == 0 {
        rev.push(b'0');
    } else {
        while mag > 0 {
            rev.push(DIGITS[(mag % b) as usize]);
            mag /= b;
        }
    }
    let mut digits = Vec::with_capacity(rev.len() + 16);
    if sep_group > 0 {
        let g = sep_group as usize;
        for (idx, &ch) in rev.iter().enumerate() {
            if idx > 0 && idx % g == 0 {
                digits.push(b'_');
            }
            digits.push(ch);
        }
        digits.reverse();
    } else {
        digits.extend(rev.into_iter().rev());
    }
    let mut out = Vec::with_capacity(digits.len() + 6);
    if n < 0 {
        out.push(b'-');
    }
    if !no_radix && eff_base != 10 {
        if c_bases && eff_base == 16 {
            out.extend_from_slice(b"0x");
        } else if c_bases && octal_zeroes && eff_base == 8 {
            if digits.as_slice() != b"0" {
                out.push(b'0');
            }
        } else {
            out.extend_from_slice(eff_base.to_string().as_bytes());
            out.push(b'#');
        }
    }
    out.extend_from_slice(&digits);
    SmallBytes::from(out)
}

fn insert_float_underscores(s: &str, group: usize) -> String {
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", s),
    };
    let (mantissa, exp) = match rest.find(['e', 'E']) {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, ""),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    let mut out = String::with_capacity(s.len() + 8);
    out.push_str(sign);
    for (idx, ch) in int_part.chars().enumerate() {
        let rem = int_part.len() - idx;
        if idx > 0 && rem % group == 0 {
            out.push('_');
        }
        out.push(ch);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        for (idx, ch) in frac.chars().enumerate() {
            if idx > 0 && idx % group == 0 {
                out.push('_');
            }
            out.push(ch);
        }
    }
    out.push_str(exp);
    out
}

/// Formats a `Value::Integer` parameter according to its `VarFlags` base and `C_BASES`/`OCTAL_ZEROES`.
#[must_use]
pub fn format_var_int(n: i64, flags: VarFlags, c_bases: bool, octal_zeroes: bool) -> SmallBytes {
    let Some(base) = flags.int_base().filter(|&base| base != 10) else {
        return SmallBytes::from(n.to_string());
    };
    let no_radix = flags.contains(VarFlags::FIXED);
    format_zsh_arith_int(n, base, no_radix, 0, c_bases, octal_zeroes)
}

/// Formats a `Value::Float` parameter according to Zsh `typeset -F` (fixed) or `typeset -E` (scientific).
#[must_use]
pub fn format_var_float(f: f64, flags: VarFlags) -> SmallBytes {
    if f.is_nan() {
        return SmallBytes::from_slice(b"NaN");
    }
    if f.is_infinite() {
        return SmallBytes::from_slice(if f.is_sign_negative() {
            b"-Inf"
        } else {
            b"Inf"
        });
    }
    if !flags.contains(VarFlags::FLOAT) {
        return format_zsh_arith_float(f, 0);
    }
    let prec = flags.float_precision();
    if flags.contains(VarFlags::FIXED) {
        return SmallBytes::from(format!("{f:.prec$}"));
    }
    let frac = prec.saturating_sub(1);
    let raw = format!("{f:.frac$e}");
    // Normalize Rust exponent `e0`, `e-3`, `e12` to Zsh C `%e` format `e+00`, `e-03`, `e+12`.
    if let Some((mant, exp_str)) = raw.split_once('e') {
        let (sign, digits) = if let Some(d) = exp_str.strip_prefix('-') {
            ('-', d)
        } else if let Some(d) = exp_str.strip_prefix('+') {
            ('+', d)
        } else {
            ('+', exp_str)
        };
        let exp_val: i32 = digits.parse().unwrap_or(0);
        return SmallBytes::from(format!("{mant}e{sign}{exp_val:02}"));
    }
    SmallBytes::from(raw)
}

pub(crate) fn format_exported_slot(slot: &VarSlot, interner: &Interner) -> Option<NulFreeBytes> {
    let val = slot.value.as_ref()?;
    if matches!(
        val,
        Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_)
    ) && !slot.flags.contains(VarFlags::PATH_SPLIT)
    {
        return None;
    }
    let key = interner.try_resolve(slot.name)?;
    if key.is_empty() || key.contains(&0) || key.contains(&b'=') {
        return None;
    }
    let sep = if slot.flags.contains(VarFlags::PATH_SPLIT) {
        slot.tied_peer.map_or(b':', |(_, delim)| delim)
    } else {
        b' '
    };
    let scalar = match val {
        Value::Integer(n) => format_var_int(*n, slot.flags, false, false),
        Value::Float(f) => format_var_float(*f, slot.flags),
        _ => val.to_scalar_bytes(sep),
    };
    let raw_val = scalar.as_bytes();
    let val_end = raw_val
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_val.len());
    let mut pair = Vec::with_capacity(key.len() + 1 + val_end);
    pair.extend_from_slice(key);
    pair.push(b'=');
    pair.extend_from_slice(&raw_val[..val_end]);
    NulFreeBytes::new(pair).ok()
}
