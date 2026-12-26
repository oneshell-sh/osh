//! Minimal zero-dependency RFC 8259 JSON parser and serializer for host agent commands.

use std::collections::BTreeMap;

const MAX_JSON_DEPTH: usize = 128;

/// Owned JSON value for NDJSON request/response handling in `osh agent`.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    /// Returns the string slice when this value is [`JsonValue::Str`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the boolean when this value is [`JsonValue::Bool`].
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the signed integer when this value is [`JsonValue::Int`].
    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    /// Returns the non-negative integer when this value is [`JsonValue::Int`] and `>= 0`.
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        self.as_i64().and_then(|n| u64::try_from(n).ok())
    }

    /// Looks up a field when this value is [`JsonValue::Object`].
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    /// Returns the object map when this value is [`JsonValue::Object`].
    #[must_use]
    pub const fn as_object(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }
}

/// Parses a single RFC 8259 JSON document from `input`.
///
/// # Errors
///
/// Returns a descriptive error string on malformed syntax, invalid escapes, control
/// characters in strings, excessive nesting, or trailing non-whitespace bytes.
pub fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing characters at byte {}", parser.pos));
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(b) => Err(format!(
                "expected '{}', found '{}' at byte {}",
                expected as char, b as char, self.pos
            )),
            None => Err(format!("unexpected EOF waiting for '{}'", expected as char)),
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err("unexpected EOF".to_owned());
        };
        match b {
            b'n' => {
                self.expect_lit(b"null")?;
                Ok(JsonValue::Null)
            }
            b't' => {
                self.expect_lit(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_lit(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            b'"' => self.parse_string().map(JsonValue::Str),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("unexpected byte '{}' at {}", b as char, self.pos)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let start = self.pos;
        let bytes = self.bytes;
        let mut i = start;
        while let Some(&b) = bytes.get(i) {
            if b == b'"' {
                self.pos = i + 1;
                return std::str::from_utf8(&bytes[start..i])
                    .map(str::to_owned)
                    .map_err(|_| format!("invalid UTF-8 at byte {start}"));
            }
            if b == b'\\' {
                let mut out = String::with_capacity(i - start + 16);
                let prefix = std::str::from_utf8(&bytes[start..i])
                    .map_err(|_| format!("invalid UTF-8 at byte {start}"))?;
                out.push_str(prefix);
                self.pos = i + 1;
                self.parse_escape(&mut out)?;
                let mut chunk_start = self.pos;
                while let Some(&cb) = bytes.get(self.pos) {
                    if cb == b'"' {
                        let tail = std::str::from_utf8(&bytes[chunk_start..self.pos])
                            .map_err(|_| format!("invalid UTF-8 at byte {chunk_start}"))?;
                        out.push_str(tail);
                        self.pos += 1;
                        return Ok(out);
                    }
                    if cb == b'\\' {
                        let run = std::str::from_utf8(&bytes[chunk_start..self.pos])
                            .map_err(|_| format!("invalid UTF-8 at byte {chunk_start}"))?;
                        out.push_str(run);
                        self.pos += 1;
                        self.parse_escape(&mut out)?;
                        chunk_start = self.pos;
                    } else if cb < 0x20 {
                        return Err(format!("unescaped control character at byte {}", self.pos));
                    } else {
                        self.pos += 1;
                    }
                }
                return Err("unterminated string".to_owned());
            }
            if b < 0x20 {
                return Err(format!("unescaped control character at byte {i}"));
            }
            i += 1;
        }
        Err("unterminated string".to_owned())
    }

    fn parse_escape(&mut self, out: &mut String) -> Result<(), String> {
        let Some(esc) = self.peek() else {
            return Err("unterminated escape sequence".to_owned());
        };
        self.pos += 1;
        match esc {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let code = self.parse_hex4()?;
                if (0xD800..=0xDBFF).contains(&code) {
                    if !self.bytes[self.pos..].starts_with(b"\\u") {
                        return Err(format!("unpaired high surrogate at byte {}", self.pos));
                    }
                    self.pos += 2;
                    let low = self.parse_hex4()?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return Err(format!("invalid low surrogate at byte {}", self.pos));
                    }
                    let combined =
                        0x10000 + ((u32::from(code) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
                    let ch = char::from_u32(combined)
                        .ok_or_else(|| "invalid unicode scalar".to_owned())?;
                    out.push(ch);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return Err(format!("unexpected low surrogate at byte {}", self.pos));
                } else {
                    let ch = char::from_u32(u32::from(code))
                        .ok_or_else(|| "invalid unicode scalar".to_owned())?;
                    out.push(ch);
                }
            }
            _ => return Err(format!("invalid escape '\\{}'", esc as char)),
        }
        Ok(())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let Some(slice) = self.bytes.get(self.pos..self.pos + 4) else {
            return Err("incomplete \\uXXXX escape".to_owned());
        };
        let text = std::str::from_utf8(slice).map_err(|_| "invalid hex escape".to_owned())?;
        let val =
            u16::from_str_radix(text, 16).map_err(|_| format!("invalid hex escape '{text}'"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.enter_nested()?;
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.enter_nested()?;
        self.expect_byte(b'{')?;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn enter_nested(&mut self) -> Result<(), String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting depth limit exceeded".to_owned());
        }
        self.depth += 1;
        Ok(())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(format!("missing fraction digits at byte {start}"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(format!("missing exponent digits at byte {start}"));
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number UTF-8".to_owned())?;
        if !is_float && let Ok(n) = text.parse::<i64>() {
            return Ok(JsonValue::Int(n));
        }
        let f = text
            .parse::<f64>()
            .map_err(|_| format!("invalid float '{text}'"))?;
        if !f.is_finite() {
            return Err(format!("non-finite number '{text}'"));
        }
        Ok(JsonValue::Float(f))
    }
}

/// Compact single-line JSON encoder without external dependencies.
#[derive(Default, Debug)]
pub struct JsonWriter {
    pub out: String,
}

impl JsonWriter {
    /// Creates an empty writer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty writer with preallocated byte capacity.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            out: String::with_capacity(cap),
        }
    }

    /// Clears the writer while retaining its heap buffer.
    pub fn clear(&mut self) {
        self.out.clear();
    }

    /// Borrows the encoded UTF-8 bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.out.as_bytes()
    }

    /// Appends a newline terminator directly onto the buffer.
    pub fn push_newline(&mut self) {
        self.out.push('\n');
    }

    /// Consumes the writer and returns the encoded JSON string.
    #[must_use]
    pub fn finish(self) -> String {
        self.out
    }

    /// Appends raw ASCII JSON syntax bytes.
    pub fn raw(&mut self, s: &str) {
        self.out.push_str(s);
    }

    /// Writes `null`.
    pub fn write_null(&mut self) {
        self.out.push_str("null");
    }

    /// Writes `true` or `false`.
    pub fn write_bool(&mut self, v: bool) {
        self.out.push_str(if v { "true" } else { "false" });
    }

    /// Writes a signed 64-bit integer.
    pub fn write_i64(&mut self, v: i64) {
        use std::fmt::Write;
        let _ = write!(self.out, "{v}");
    }

    /// Writes an unsigned 64-bit integer.
    pub fn write_u64(&mut self, v: u64) {
        use std::fmt::Write;
        let _ = write!(self.out, "{v}");
    }

    /// Writes an escaped JSON string using bulk slices for unescaped runs.
    pub fn write_str(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.out.reserve(bytes.len() + 2);
        self.out.push('"');
        let mut chunk_start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            let esc = match b {
                b'"' => Some("\\\""),
                b'\\' => Some("\\\\"),
                0x08 => Some("\\b"),
                0x0c => Some("\\f"),
                b'\n' => Some("\\n"),
                b'\r' => Some("\\r"),
                b'\t' => Some("\\t"),
                0x00..=0x1f => None,
                _ => continue,
            };
            if i > chunk_start {
                self.out.push_str(&s[chunk_start..i]);
            }
            if let Some(seq) = esc {
                self.out.push_str(seq);
            } else {
                use std::fmt::Write;
                let _ = write!(self.out, "\\u{:04x}", u32::from(b));
            }
            chunk_start = i + 1;
        }
        if chunk_start < bytes.len() {
            self.out.push_str(&s[chunk_start..]);
        }
        self.out.push('"');
    }

    /// Writes a JSON string or `null`.
    pub fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => self.write_str(v),
            None => self.write_null(),
        }
    }

    /// Writes a JSON array of strings.
    pub fn write_str_array(&mut self, items: &[String]) {
        self.out.push('[');
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.out.push(',');
            }
            self.write_str(item);
        }
        self.out.push(']');
    }

    /// Writes a JSON object mapping sorted string keys to string values.
    pub fn write_kv_map(&mut self, map: &BTreeMap<String, String>) {
        self.out.push('{');
        for (i, (k, v)) in map.iter().enumerate() {
            if i > 0 {
                self.out.push(',');
            }
            self.write_str(k);
            self.out.push(':');
            self.write_str(v);
        }
        self.out.push('}');
    }

    /// Writes an arbitrary [`JsonValue`].
    pub fn write_value(&mut self, val: &JsonValue) {
        match val {
            JsonValue::Null => self.write_null(),
            JsonValue::Bool(b) => self.write_bool(*b),
            JsonValue::Int(n) => self.write_i64(*n),
            JsonValue::Float(f) if f.is_finite() => {
                use std::fmt::Write;
                let _ = write!(self.out, "{f}");
            }
            JsonValue::Float(_) => self.write_null(),
            JsonValue::Str(s) => self.write_str(s),
            JsonValue::Array(items) => {
                self.out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push(',');
                    }
                    self.write_value(item);
                }
                self.out.push(']');
            }
            JsonValue::Object(map) => {
                self.out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        self.out.push(',');
                    }
                    self.write_str(k);
                    self.out.push(':');
                    self.write_value(v);
                }
                self.out.push('}');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_escapes() {
        let input = r#"{"id":42,"ok":true,"empty":null,"arr":[1,-2.5,"a\nb\t\"\\\u0001\uD83D\uDE00"],"nested":{"k":"v"}}"#;
        let val = parse_json(input).expect("valid json");
        assert_eq!(val.get("id").and_then(JsonValue::as_i64), Some(42));
        assert_eq!(val.get("ok").and_then(JsonValue::as_bool), Some(true));
        let s = val
            .get("arr")
            .and_then(|v| match v {
                JsonValue::Array(a) => a.get(2).and_then(JsonValue::as_str),
                _ => None,
            })
            .expect("string element");
        assert_eq!(s, "a\nb\t\"\\\u{0001}\u{1F600}");

        let mut w = JsonWriter::new();
        w.write_value(&val);
        let reparsed = parse_json(&w.finish()).expect("roundtrip json");
        assert_eq!(val, reparsed);
    }

    #[test]
    fn rejects_invalid_inputs() {
        for bad in [
            "",
            "{",
            "{\"a\":1,}",
            "01",
            "1.",
            "1e",
            "\"raw\nnewline\"",
            "true false",
            "\"\\uD800\"",
        ] {
            assert!(parse_json(bad).is_err(), "expected error for {bad:?}");
        }
        let deep = "[".repeat(MAX_JSON_DEPTH + 1) + &"]".repeat(MAX_JSON_DEPTH + 1);
        assert!(parse_json(&deep).is_err());
    }

    #[test]
    fn handles_non_finite_float_and_control_escapes() {
        let mut w = JsonWriter::new();
        w.write_value(&JsonValue::Float(f64::NAN));
        assert_eq!(w.finish(), "null");
        let mut w2 = JsonWriter::new();
        w2.write_value(&JsonValue::Float(f64::INFINITY));
        assert_eq!(w2.finish(), "null");
        let mut w3 = JsonWriter::new();
        w3.write_str("\u{0008}\u{000c}\n\r\t\"\\/\u{001f}");
        assert_eq!(w3.finish(), r#""\b\f\n\r\t\"\\/\u001f""#);
        let parsed = parse_json(r#""\b\f\/""#).expect("valid escapes");
        assert_eq!(parsed.as_str(), Some("\u{0008}\u{000c}/"));
    }

    #[test]
    fn rejects_more_malformed_tokens() {
        for bad in [
            "{\"a\":1 \"b\":2}",
            "{1:2}",
            "[1 2]",
            "[1,]",
            "tru",
            "fals",
            "nul",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\uD800x\"",
            "\"\\uD800\\u0041\"",
            "\"unterminated",
            "-",
            "1e+",
        ] {
            assert!(parse_json(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn writer_reuse_and_chunked_escape_roundtrip() {
        let mut w = JsonWriter::with_capacity(64);
        let raw = format!(
            "{}line1\n{}line2\t\"quoted\"\\end",
            "a".repeat(40),
            "b".repeat(40)
        );
        w.write_str(&raw);
        w.push_newline();
        assert!(w.as_bytes().ends_with(b"\n"));
        let line = std::str::from_utf8(w.as_bytes()).expect("utf8").trim_end();
        let parsed = parse_json(line).expect("roundtrip escaped string");
        assert_eq!(parsed.as_str(), Some(raw.as_str()));

        w.clear();
        assert!(w.as_bytes().is_empty());
        w.write_str("plain_ascii_chunk");
        assert_eq!(w.as_bytes(), b"\"plain_ascii_chunk\"");
    }
}
