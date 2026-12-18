//! Zsh `zsh/mathfunc` function library and arithmetic output-base/underscore formatting.

use osh_core::SmallBytes;

use crate::arith::ArithVal;
use crate::error::VmError;

/// Formats Zsh's `wrong number of arguments: <name>(<args>)` diagnostic.
pub(crate) fn format_wrong_arity(
    name: &[u8],
    args: &[ArithVal],
    raw_args: Option<&[u8]>,
) -> String {
    let args_text = match raw_args {
        Some(raw) => String::from_utf8_lossy(raw).into_owned(),
        None => args
            .iter()
            .map(|a| String::from_utf8_lossy(a.to_small_bytes().as_bytes()).into_owned())
            .collect::<Vec<_>>()
            .join(","),
    };
    format!(
        "wrong number of arguments: {}({args_text})",
        String::from_utf8_lossy(name),
    )
}

/// Evaluates a standard Zsh `zsh/mathfunc` function in pure safe Rust.
///
/// # Errors
///
/// Returns [`VmError::Runtime`] if the function name is unknown, argument count mismatches,
/// or a domain error occurs.
pub fn eval_math_func(name: &[u8], args: &[ArithVal]) -> Result<ArithVal, VmError> {
    eval_math_func_with_raw(name, args, None)
}

/// Evaluates a standard Zsh `zsh/mathfunc` function, preserving original call-argument text
/// for Zsh's `wrong number of arguments: name(args)` diagnostic.
pub(crate) fn eval_math_func_with_raw(
    name: &[u8],
    args: &[ArithVal],
    raw_args: Option<&[u8]>,
) -> Result<ArithVal, VmError> {
    let expect_arity = |expected: usize| -> Result<(), VmError> {
        if args.len() != expected {
            return Err(VmError::Runtime(format_wrong_arity(name, args, raw_args)));
        }
        Ok(())
    };

    match name {
        b"abs" => {
            expect_arity(1)?;
            Ok(match args[0] {
                ArithVal::Int(n) => ArithVal::Int(n.wrapping_abs()),
                ArithVal::Float(f) => ArithVal::Float(f.abs()),
                other => {
                    if other.is_float() {
                        ArithVal::Float(other.to_float().abs())
                    } else {
                        ArithVal::Int(other.to_int().wrapping_abs())
                    }
                }
            })
        }
        b"fabs" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().abs()))
        }
        b"int" => {
            expect_arity(1)?;
            Ok(ArithVal::Int(args[0].to_int()))
        }
        b"float" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float()))
        }
        b"sqrt" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().sqrt()))
        }
        b"cbrt" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().cbrt()))
        }
        b"sin" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().sin()))
        }
        b"cos" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().cos()))
        }
        b"tan" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().tan()))
        }
        b"asin" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if !(-1.0..=1.0).contains(&x) {
                return Err(VmError::Runtime("math: asin domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.asin()))
        }
        b"acos" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if !(-1.0..=1.0).contains(&x) {
                return Err(VmError::Runtime("math: acos domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.acos()))
        }
        b"atan" => match args.len() {
            1 => Ok(ArithVal::Float(args[0].to_float().atan())),
            2 => Ok(ArithVal::Float(
                args[0].to_float().atan2(args[1].to_float()),
            )),
            _ => Err(VmError::Runtime(format_wrong_arity(name, args, raw_args))),
        },
        b"atan2" => {
            expect_arity(2)?;
            Ok(ArithVal::Float(
                args[0].to_float().atan2(args[1].to_float()),
            ))
        }
        b"sinh" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().sinh()))
        }
        b"cosh" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().cosh()))
        }
        b"tanh" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().tanh()))
        }
        b"asinh" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().asinh()))
        }
        b"acosh" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x < 1.0 {
                return Err(VmError::Runtime("math: acosh domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.acosh()))
        }
        b"atanh" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x <= -1.0 || x >= 1.0 {
                return Err(VmError::Runtime("math: atanh domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.atanh()))
        }
        b"log" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x <= 0.0 {
                return Err(VmError::Runtime("math: log domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.ln()))
        }
        b"log10" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x <= 0.0 {
                return Err(VmError::Runtime("math: log10 domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.log10()))
        }
        b"log2" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x <= 0.0 {
                return Err(VmError::Runtime("math: log2 domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.log2()))
        }
        b"log1p" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            if x <= -1.0 {
                return Err(VmError::Runtime("math: log1p domain error".to_owned()));
            }
            Ok(ArithVal::Float(x.ln_1p()))
        }
        b"logb" => {
            expect_arity(1)?;
            let x = args[0].to_float().abs();
            if x == 0.0 {
                Ok(ArithVal::Float(f64::NEG_INFINITY))
            } else {
                Ok(ArithVal::Float(x.log2().floor()))
            }
        }
        b"exp" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().exp()))
        }
        b"expm1" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().exp_m1()))
        }
        b"floor" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().floor()))
        }
        b"ceil" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().ceil()))
        }
        b"rint" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(args[0].to_float().round_ties_even()))
        }
        b"hypot" => {
            expect_arity(2)?;
            Ok(ArithVal::Float(
                args[0].to_float().hypot(args[1].to_float()),
            ))
        }
        b"fmod" => {
            expect_arity(2)?;
            Ok(ArithVal::Float(args[0].to_float() % args[1].to_float()))
        }
        b"copysign" => {
            expect_arity(2)?;
            Ok(ArithVal::Float(
                args[0].to_float().copysign(args[1].to_float()),
            ))
        }
        b"ldexp" | b"scalb" => {
            expect_arity(2)?;
            let x = args[0].to_float();
            let n = args[1].to_float();
            Ok(ArithVal::Float(x * 2.0_f64.powf(n)))
        }
        b"nextafter" => {
            expect_arity(2)?;
            let x = args[0].to_float();
            let y = args[1].to_float();
            let res = if x.is_nan() || y.is_nan() {
                f64::NAN
            } else if x == y {
                y
            } else if y > x {
                x.next_up()
            } else {
                x.next_down()
            };
            Ok(ArithVal::Float(res))
        }
        b"erf" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(erf_approx(args[0].to_float())))
        }
        b"erfc" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(1.0 - erf_approx(args[0].to_float())))
        }
        b"gamma" | b"tgamma" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(tgamma_lanczos(args[0].to_float())))
        }
        b"lgamma" => {
            expect_arity(1)?;
            Ok(ArithVal::Float(
                tgamma_lanczos(args[0].to_float()).abs().ln(),
            ))
        }
        b"signgam" => {
            expect_arity(1)?;
            let g = tgamma_lanczos(args[0].to_float());
            Ok(ArithVal::Float(if g < 0.0 { -1.0 } else { 1.0 }))
        }
        b"j0" | b"j1" | b"y0" | b"y1" => {
            expect_arity(1)?;
            let x = args[0].to_float();
            let v = match name {
                b"j0" => bessel_j0(x),
                b"j1" => bessel_j1(x),
                _ => f64::NAN,
            };
            Ok(ArithVal::Float(v))
        }
        b"jn" | b"yn" => {
            expect_arity(2)?;
            let n = args[0].to_int();
            let x = args[1].to_float();
            let v = if name == b"jn" {
                match n {
                    0 => bessel_j0(x),
                    1 => bessel_j1(x),
                    _ => 0.0,
                }
            } else {
                f64::NAN
            };
            Ok(ArithVal::Float(v))
        }
        _ => Err(VmError::Runtime(format!(
            "unknown function: {}",
            String::from_utf8_lossy(name)
        ))),
    }
}

/// Standard POSIX 48-bit linear congruential generator multiplier (`erand48`).
const RAND48_MULT: u64 = 0x0005_DEEC_E66D;
/// Standard POSIX 48-bit linear congruential generator addend (`erand48`).
const RAND48_ADD: u64 = 0xB;
/// 48-bit state mask (`2^48 - 1`).
const RAND48_MASK: u64 = (1u64 << 48) - 1;
/// Scale divisor `2^48` mapping 48-bit LCG state into `[0.0, 1.0)`.
const RAND48_SCALE: f64 = (1u64 << 48) as f64;

/// Advances a 48-bit POSIX `erand48` LCG state by one step, returning `(next_state, float)`.
#[must_use]
pub(crate) fn step_rand48(state: u64) -> (u64, f64) {
    let next = state.wrapping_mul(RAND48_MULT).wrapping_add(RAND48_ADD) & RAND48_MASK;
    (next, (next as f64) / RAND48_SCALE)
}

/// Decodes a Zsh 12-hex-digit `rand48` seed into a 48-bit `erand48` state.
///
/// Zsh stores `unsigned short xsubi[3]` in order `xsubi[0]`, `xsubi[1]`, `xsubi[2]`, where
/// `xsubi[0]` holds bits `0..16`, `xsubi[1]` holds bits `16..32`, and `xsubi[2]` holds bits `32..48`.
#[must_use]
pub(crate) fn decode_rand48_seed(raw: &[u8]) -> Option<u64> {
    if raw.len() != 12 {
        return None;
    }
    let s = std::str::from_utf8(raw).ok()?;
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let w0 = u16::from_str_radix(&s[0..4], 16).ok()?;
    let w1 = u16::from_str_radix(&s[4..8], 16).ok()?;
    let w2 = u16::from_str_radix(&s[8..12], 16).ok()?;
    Some((u64::from(w2) << 32) | (u64::from(w1) << 16) | u64::from(w0))
}

/// Encodes a 48-bit `erand48` state as a 12-lowercase-hex-digit Zsh seed string.
#[must_use]
pub(crate) fn encode_rand48_seed(state: u64) -> SmallBytes {
    let w0 = (state & 0xffff) as u16;
    let w1 = ((state >> 16) & 0xffff) as u16;
    let w2 = ((state >> 32) & 0xffff) as u16;
    SmallBytes::from(format!("{w0:04x}{w1:04x}{w2:04x}"))
}

/// Abramowitz & Stegun 7.1.26 error function approximation (max error < 1.5e-7).
fn erf_approx(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * ax);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    sign * (1.0 - poly * (-ax * ax).exp())
}

/// Lanczos approximation for Gamma(z).
fn tgamma_lanczos(z: f64) -> f64 {
    const COEFFS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if z < 0.5 {
        std::f64::consts::PI / ((std::f64::consts::PI * z).sin() * tgamma_lanczos(1.0 - z))
    } else {
        let z1 = z - 1.0;
        let mut x = COEFFS[0];
        for (i, &c) in COEFFS.iter().enumerate().skip(1) {
            x += c / (z1 + i as f64);
        }
        let t = z1 + 7.5;
        (2.0 * std::f64::consts::PI).sqrt() * t.powf(z1 + 0.5) * (-t).exp() * x
    }
}

fn bessel_j0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half_x2 = -0.25 * x * x;
    for k in 1..=25 {
        let kf = k as f64;
        term *= half_x2 / (kf * kf);
        sum += term;
        if term.abs() < 1e-15 {
            break;
        }
    }
    sum
}

fn bessel_j1(x: f64) -> f64 {
    let mut sum = 0.5 * x;
    let mut term = 0.5 * x;
    let half_x2 = -0.25 * x * x;
    for k in 1..=25 {
        let kf = k as f64;
        term *= half_x2 / (kf * (kf + 1.0));
        sum += term;
        if term.abs() < 1e-15 {
            break;
        }
    }
    sum
}

/// Formats a float in default Zsh `$(( ... ))` style (`%.17g`, `Inf`, `-Inf`, `NaN`, trailing `.` for whole numbers).
pub(crate) fn format_zsh_arith_float(f: f64, sep_group: u8) -> SmallBytes {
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
pub(crate) fn format_zsh_arith_int(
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

const INT_BASE_SHIFT: u32 = 16;
const INT_BASE_MASK: u32 = 0x3f << INT_BASE_SHIFT;
const FLOAT_FIXED_BIT: u32 = 1 << 22;
const FLOAT_PREC_SHIFT: u32 = 23;
const FLOAT_PREC_MASK: u32 = 0x3f << FLOAT_PREC_SHIFT;

/// Formats a `Value::Integer` parameter according to its `VarFlags` base and `C_BASES`/`OCTAL_ZEROES`.
pub(crate) fn format_var_int(
    n: i64,
    flags: osh_state::VarFlags,
    c_bases: bool,
    octal_zeroes: bool,
) -> SmallBytes {
    let base = ((flags.bits() & INT_BASE_MASK) >> INT_BASE_SHIFT) as u8;
    if !(2..=36).contains(&base) || base == 10 {
        return SmallBytes::from(n.to_string());
    }
    if c_bases && octal_zeroes && base == 8 {
        return format_zsh_arith_int(n, 8, false, 0, true, true);
    }
    format_zsh_arith_int(n, base, false, 0, c_bases, octal_zeroes)
}

/// Formats a `Value::Float` parameter according to Zsh `typeset -F` (fixed) or `typeset -E` (scientific).
pub(crate) fn format_var_float(f: f64, flags: osh_state::VarFlags) -> SmallBytes {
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
    if !flags.contains(osh_state::VarFlags::FLOAT) {
        return format_zsh_arith_float(f, 0);
    }
    let fixed = (flags.bits() & FLOAT_FIXED_BIT) != 0;
    let raw_prec = ((flags.bits() & FLOAT_PREC_MASK) >> FLOAT_PREC_SHIFT) as usize;
    let prec = if raw_prec == 0 { 10 } else { raw_prec };
    if fixed {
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

#[cfg(test)]
mod rand48_tests {
    use super::{decode_rand48_seed, encode_rand48_seed, step_rand48};

    #[test]
    fn rand48_matches_zsh_erand48_sequence() {
        let s0 = decode_rand48_seed(b"f45677a6cbe4").expect("valid 12-hex seed");
        let (s1, v1) = step_rand48(s0);
        assert_eq!(encode_rand48_seed(s1).as_bytes(), b"4ca9c4e3ef40");
        assert!((v1 - 0.934_582_047_932_654_1).abs() < 1e-12);

        let (s2, v2) = step_rand48(s1);
        assert_eq!(encode_rand48_seed(s2).as_bytes(), b"7a0045732cca");
        assert!((v2 - 0.174_961_415_0).abs() < 1e-9);

        let (s3, v3) = step_rand48(s2);
        assert_eq!(encode_rand48_seed(s3).as_bytes(), b"f20bc9c658c5");
        assert!((v3 - 0.346_768_008_3).abs() < 1e-9);

        // Uppercase hex decodes identically.
        assert_eq!(decode_rand48_seed(b"F45677A6CBE4"), Some(s0));
        // Invalid lengths or non-hex digits return None.
        assert_eq!(decode_rand48_seed(b"abc"), None);
        assert_eq!(decode_rand48_seed(b"zzzzzzzzzzzz"), None);
    }
}
