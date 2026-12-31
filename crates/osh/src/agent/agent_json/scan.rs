//! Safe SWAR 8-byte scanners and fast JSON primitive formatters.

const LO_BITS: u64 = 0x0101_0101_0101_0101;
const HI_BITS: u64 = 0x8080_8080_8080_8080;
const CTRL_LIMIT: u64 = 0x2020_2020_2020_2020;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const UTF8_REPLACEMENT: [u8; 3] = [0xEF, 0xBF, 0xBD];

#[inline]
const fn has_byte(w: u64, b: u8) -> u64 {
    let x = w ^ (LO_BITS * (b as u64));
    x.wrapping_sub(LO_BITS) & !x & HI_BITS
}

/// Scans `bytes[start..]` in 8-byte SWAR chunks for the first byte requiring JSON escaping
/// in already-validated UTF-8 (`< 0x20`, `'"'`, or `'\\'`).
#[inline]
#[must_use]
pub(super) fn find_json_escape_utf8(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut rest = &bytes[start..];
    while let Some(chunk) = rest.first_chunk::<8>() {
        let w = u64::from_ne_bytes(*chunk);
        let mask =
            (w.wrapping_sub(CTRL_LIMIT) & !w & HI_BITS) | has_byte(w, b'"') | has_byte(w, b'\\');
        if mask != 0 {
            break;
        }
        i += 8;
        rest = &rest[8..];
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == b'"' || b == b'\\' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

/// Scans `bytes[start..]` in 8-byte SWAR chunks for the first byte requiring JSON escaping
/// or UTF-8 validation (`< 0x20`, `'"'`, `'\\'`, or `>= 0x80`).
#[inline]
#[must_use]
pub(super) fn find_json_escape_ascii(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut rest = &bytes[start..];
    while let Some(chunk) = rest.first_chunk::<8>() {
        let w = u64::from_ne_bytes(*chunk);
        let mask = (w & HI_BITS)
            | (w.wrapping_sub(CTRL_LIMIT) & !w & HI_BITS)
            | has_byte(w, b'"')
            | has_byte(w, b'\\');
        if mask != 0 {
            break;
        }
        i += 8;
        rest = &rest[8..];
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == b'"' || b == b'\\' || b >= 0x80 {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

/// Finds the first occurrence of `needle` in `bytes` using 8-byte SWAR scanning.
#[inline]
#[must_use]
pub(crate) fn find_byte_swar(bytes: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0;
    let mut rest = bytes;
    while let Some(chunk) = rest.first_chunk::<8>() {
        let w = u64::from_ne_bytes(*chunk);
        if has_byte(w, needle) != 0 {
            for (j, &b) in chunk.iter().enumerate() {
                if b == needle {
                    return Some(i + j);
                }
            }
        }
        i += 8;
        rest = &rest[8..];
    }
    for (j, &b) in rest.iter().enumerate() {
        if b == needle {
            return Some(i + j);
        }
    }
    None
}

/// Appends decimal digits for `v` without `std::fmt::Write` overhead.
#[inline]
pub(super) fn push_u64_decimal(out: &mut Vec<u8>, mut v: u64) {
    if v == 0 {
        out.push(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    out.extend_from_slice(&buf[pos..]);
}

/// Appends decimal digits for signed `v` without `std::fmt::Write` overhead.
#[inline]
pub(super) fn push_i64_decimal(out: &mut Vec<u8>, v: i64) {
    if v < 0 {
        out.push(b'-');
        push_u64_decimal(out, v.unsigned_abs());
    } else {
        push_u64_decimal(out, v as u64);
    }
}

#[inline]
fn push_escaped_ascii_byte(out: &mut Vec<u8>, b: u8) {
    match b {
        b'"' => out.extend_from_slice(b"\\\""),
        b'\\' => out.extend_from_slice(b"\\\\"),
        0x08 => out.extend_from_slice(b"\\b"),
        0x0c => out.extend_from_slice(b"\\f"),
        b'\n' => out.extend_from_slice(b"\\n"),
        b'\r' => out.extend_from_slice(b"\\r"),
        b'\t' => out.extend_from_slice(b"\\t"),
        _ => {
            let esc = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX_LOWER[usize::from(b >> 4)],
                HEX_LOWER[usize::from(b & 0x0f)],
            ];
            out.extend_from_slice(&esc);
        }
    }
}

/// Appends an already-validated UTF-8 string as a quoted JSON string literal.
pub(super) fn write_utf8_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    out.reserve(bytes.len() + 2);
    out.push(b'"');
    let mut chunk_start = 0;
    while chunk_start < bytes.len() {
        let i = find_json_escape_utf8(bytes, chunk_start);
        if i > chunk_start {
            out.extend_from_slice(&bytes[chunk_start..i]);
        }
        if i == bytes.len() {
            break;
        }
        push_escaped_ascii_byte(out, bytes[i]);
        chunk_start = i + 1;
    }
    out.push(b'"');
}

/// Returns the length of a valid RFC 3629 UTF-8 sequence starting at `bytes[0]` (where
/// `bytes[0] >= 0x80`), or `None` if `bytes` does not start with a valid sequence.
#[inline]
fn valid_utf8_multibyte_len(bytes: &[u8]) -> Option<usize> {
    let b0 = *bytes.first()?;
    match b0 {
        0xC2..=0xDF => {
            let b1 = *bytes.get(1)?;
            ((b1 & 0xC0) == 0x80).then_some(2)
        }
        0xE0..=0xEF => {
            let b1 = *bytes.get(1)?;
            let b2 = *bytes.get(2)?;
            let b1_ok = match b0 {
                0xE0 => (0xA0..=0xBF).contains(&b1),
                0xED => (0x80..=0x9F).contains(&b1),
                _ => (b1 & 0xC0) == 0x80,
            };
            (b1_ok && (b2 & 0xC0) == 0x80).then_some(3)
        }
        0xF0..=0xF4 => {
            let b1 = *bytes.get(1)?;
            let b2 = *bytes.get(2)?;
            let b3 = *bytes.get(3)?;
            let b1_ok = match b0 {
                0xF0 => (0x90..=0xBF).contains(&b1),
                0xF4 => (0x80..=0x8F).contains(&b1),
                _ => (b1 & 0xC0) == 0x80,
            };
            (b1_ok && (b2 & 0xC0) == 0x80 && (b3 & 0xC0) == 0x80).then_some(4)
        }
        _ => None,
    }
}

/// Appends arbitrary bytes as a quoted JSON string literal, matching `String::from_utf8_lossy`
/// replacement semantics for invalid UTF-8 sequences without allocating an intermediate `String`.
pub(super) fn write_bytes_lossy_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    out.reserve(bytes.len() + 2);
    out.push(b'"');
    let mut chunk_start = 0;
    while chunk_start < bytes.len() {
        let i = find_json_escape_ascii(bytes, chunk_start);
        if i > chunk_start {
            out.extend_from_slice(&bytes[chunk_start..i]);
        }
        if i == bytes.len() {
            break;
        }
        let b = bytes[i];
        if b < 0x80 {
            push_escaped_ascii_byte(out, b);
            chunk_start = i + 1;
        } else if let Some(len) = valid_utf8_multibyte_len(&bytes[i..]) {
            out.extend_from_slice(&bytes[i..i + len]);
            chunk_start = i + len;
        } else {
            // Advance past the maximal subpart of an ill-formed sequence, matching
            // `String::from_utf8_lossy` (RFC 3629 / Unicode Table 3-7).
            out.extend_from_slice(&UTF8_REPLACEMENT);
            chunk_start = i + ill_formed_subpart_len(&bytes[i..]);
        }
    }
    out.push(b'"');
}

/// Returns the byte length of the maximal subpart of an ill-formed UTF-8 sequence starting at
/// `bytes[0]` (`>= 0x80`), matching `std::str::from_utf8` / `String::from_utf8_lossy`.
#[inline]
fn ill_formed_subpart_len(bytes: &[u8]) -> usize {
    let b0 = bytes[0];
    if bytes.len() >= 2 {
        let b1 = bytes[1];
        let two_valid = match b0 {
            0xE0 => (0xA0..=0xBF).contains(&b1),
            0xE1..=0xEC | 0xEE..=0xEF => (b1 & 0xC0) == 0x80,
            0xED => (0x80..=0x9F).contains(&b1),
            0xF0 => (0x90..=0xBF).contains(&b1),
            0xF1..=0xF3 => (b1 & 0xC0) == 0x80,
            0xF4 => (0x80..=0x8F).contains(&b1),
            _ => false,
        };
        if two_valid {
            if b0 >= 0xF0 && bytes.len() >= 3 && (bytes[2] & 0xC0) == 0x80 {
                return 3;
            }
            return 2;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swar_scanners_match_scalar_across_chunk_boundaries() {
        for len in 0..=40 {
            let base = vec![b'a'; len];
            assert_eq!(find_json_escape_utf8(&base, 0), len);
            assert_eq!(find_json_escape_ascii(&base, 0), len);
            assert_eq!(find_byte_swar(&base, b'\n'), None);

            for pos in 0..len {
                for &special in &[0x00u8, 0x08, b'\n', 0x1f, b'"', b'\\'] {
                    let mut buf = base.clone();
                    buf[pos] = special;
                    assert_eq!(find_json_escape_utf8(&buf, 0), pos);
                    assert_eq!(find_json_escape_ascii(&buf, 0), pos);
                }
                let mut hi = base.clone();
                hi[pos] = 0xc3;
                assert_eq!(find_json_escape_utf8(&hi, 0), len);
                assert_eq!(find_json_escape_ascii(&hi, 0), pos);

                let mut nl = base.clone();
                nl[pos] = b'\n';
                assert_eq!(find_byte_swar(&nl, b'\n'), Some(pos));
            }
        }
    }

    #[test]
    fn decimal_formatters_cover_boundaries() {
        let mut out = Vec::new();
        for v in [0u64, 9, 10, 42, 999_999, u64::MAX] {
            out.clear();
            push_u64_decimal(&mut out, v);
            assert_eq!(std::str::from_utf8(&out).expect("utf8"), v.to_string());
        }
        for v in [i64::MIN, -100, -1, 0, 1, 100, i64::MAX] {
            out.clear();
            push_i64_decimal(&mut out, v);
            assert_eq!(std::str::from_utf8(&out).expect("utf8"), v.to_string());
        }
    }

    #[test]
    fn write_bytes_lossy_matches_from_utf8_lossy_and_escapes() {
        let cases: &[&[u8]] = &[
            b"",
            b"plain ascii run spanning multiple 8-byte swar chunks!",
            b"quote\"slash\\ctrl\x00\x08\x0c\n\r\t\x1fend",
            "héllo 中 🎉".as_bytes(),
            &[0xff, b'a', 0x80, 0xc3, b'b'],
            // Truncated 3-byte and 4-byte valid prefixes, overlong, and UTF-16 surrogates.
            &[0xe2, 0x82],
            &[0xe2, 0x82, b'x'],
            &[0xf0, 0x9f, 0x98],
            &[0xf0, 0x9f, 0x98, b'z'],
            &[0xe0, 0x80, 0xaf],
            &[0xed, 0xa0, 0x80],
            &[0xf0, 0x80, 0x80, 0x80],
            &[0xf4, 0x90, 0x80, 0x80],
            &[0xc0, 0xaf],
            &[0xc1, 0xbf],
            &[0xe2, 0x82, 0xac],       // valid €
            &[0xf0, 0x9f, 0x98, 0x80], // valid 😀
            &[0xf4, 0x8f, 0xbf, 0xbf], // valid U+10FFFF
            &[0xe0, 0xa0, 0x80],       // valid U+0800
            &[0xed, 0x9f, 0xbf],       // valid U+D7FF
            &[0xf0, 0x90, 0x80, 0x80], // valid U+10000
        ];
        for &raw in cases {
            let mut got = Vec::new();
            write_bytes_lossy_escaped(&mut got, raw);
            let mut expected = Vec::new();
            let lossy = String::from_utf8_lossy(raw);
            write_utf8_escaped(&mut expected, lossy.as_bytes());
            assert_eq!(got, expected, "mismatch for bytes {raw:?}");
        }
    }
}
