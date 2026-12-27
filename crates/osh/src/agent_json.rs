//! Minimal zero-dependency RFC 8259 JSON parser and serializer for host agent commands.

mod scan;

use std::borrow::Cow;
use std::collections::BTreeMap;

pub(crate) use scan::find_byte_swar;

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
    let mut parser = JsonParser::new(input);
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(format!("trailing characters at byte {}", parser.pos()));
    }
    Ok(value)
}

pub(crate) struct JsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    #[inline]
    pub(crate) const fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    #[inline]
    pub(crate) const fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub(crate) const fn is_eof(&self) -> bool {
        self.pos == self.bytes.len()
    }

    #[inline]
    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    pub(crate) fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    pub(crate) fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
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

    pub(crate) fn parse_value(&mut self) -> Result<JsonValue, String> {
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

    /// Validates and skips one RFC 8259 JSON value with zero heap allocation.
    pub(crate) fn skip_value(&mut self) -> Result<(), String> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err("unexpected EOF".to_owned());
        };
        match b {
            b'n' => self.expect_lit(b"null"),
            b't' => self.expect_lit(b"true"),
            b'f' => self.expect_lit(b"false"),
            b'"' => self.skip_string(),
            b'[' => self.skip_container(b'[', b']', false),
            b'{' => self.skip_container(b'{', b'}', true),
            b'-' | b'0'..=b'9' => self.scan_number().map(|_| ()),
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
        self.parse_string_cow().map(Cow::into_owned)
    }

    /// Parses a JSON string, borrowing directly from `input` when unescaped.
    pub(crate) fn parse_string_cow(&mut self) -> Result<Cow<'a, str>, String> {
        self.expect_byte(b'"')?;
        let start = self.pos;
        let bytes = self.bytes;
        let i = scan::find_json_escape_utf8(bytes, start);
        let Some(&b) = bytes.get(i) else {
            return Err("unterminated string".to_owned());
        };
        if b == b'"' {
            self.pos = i + 1;
            return Ok(Cow::Borrowed(&self.input[start..i]));
        }
        if b < 0x20 {
            return Err(format!("unescaped control character at byte {i}"));
        }
        let mut out = String::with_capacity(i - start + 16);
        out.push_str(&self.input[start..i]);
        self.pos = i + 1;
        self.parse_escape(Some(&mut out))?;
        let mut chunk_start = self.pos;
        loop {
            let j = scan::find_json_escape_utf8(bytes, chunk_start);
            let Some(&cb) = bytes.get(j) else {
                return Err("unterminated string".to_owned());
            };
            if cb == b'"' {
                out.push_str(&self.input[chunk_start..j]);
                self.pos = j + 1;
                return Ok(Cow::Owned(out));
            }
            if cb < 0x20 {
                return Err(format!("unescaped control character at byte {j}"));
            }
            out.push_str(&self.input[chunk_start..j]);
            self.pos = j + 1;
            self.parse_escape(Some(&mut out))?;
            chunk_start = self.pos;
        }
    }

    fn skip_string(&mut self) -> Result<(), String> {
        self.expect_byte(b'"')?;
        let bytes = self.bytes;
        let mut chunk_start = self.pos;
        loop {
            let j = scan::find_json_escape_utf8(bytes, chunk_start);
            let Some(&cb) = bytes.get(j) else {
                return Err("unterminated string".to_owned());
            };
            if cb == b'"' {
                self.pos = j + 1;
                return Ok(());
            }
            if cb < 0x20 {
                return Err(format!("unescaped control character at byte {j}"));
            }
            self.pos = j + 1;
            self.parse_escape(None)?;
            chunk_start = self.pos;
        }
    }

    fn parse_escape(&mut self, out: Option<&mut String>) -> Result<(), String> {
        let Some(esc) = self.peek() else {
            return Err("unterminated escape sequence".to_owned());
        };
        self.pos += 1;
        let ch = match esc {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{0008}',
            b'f' => '\u{000c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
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
                    char::from_u32(combined).ok_or_else(|| "invalid unicode scalar".to_owned())?
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    return Err(format!("unexpected low surrogate at byte {}", self.pos));
                } else {
                    char::from_u32(u32::from(code))
                        .ok_or_else(|| "invalid unicode scalar".to_owned())?
                }
            }
            _ => return Err(format!("invalid escape '\\{}'", esc as char)),
        };
        if let Some(buf) = out {
            buf.push(ch);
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
            map.insert(key, self.parse_value()?);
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

    pub(crate) fn enter_nested(&mut self) -> Result<(), String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting depth limit exceeded".to_owned());
        }
        self.depth += 1;
        Ok(())
    }

    pub(crate) fn leave_nested(&mut self) {
        self.depth -= 1;
    }

    fn skip_container(&mut self, open: u8, close: u8, is_object: bool) -> Result<(), String> {
        self.enter_nested()?;
        self.expect_byte(open)?;
        self.skip_ws();
        if self.peek() == Some(close) {
            self.pos += 1;
            self.depth -= 1;
            return Ok(());
        }
        loop {
            if is_object {
                self.skip_ws();
                self.skip_string()?;
                self.skip_ws();
                self.expect_byte(b':')?;
            }
            self.skip_value()?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b) if b == close => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(());
                }
                _ => {
                    return Err(format!(
                        "expected ',' or '{}' at byte {}",
                        close as char, self.pos
                    ));
                }
            }
        }
    }

    fn scan_number(&mut self) -> Result<(&'a str, bool), String> {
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
        Ok((&self.input[start..self.pos], is_float))
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let (text, is_float) = self.scan_number()?;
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
    pub out: Vec<u8>,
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
            out: Vec::with_capacity(cap),
        }
    }

    /// Clears the writer while retaining its heap buffer.
    pub fn clear(&mut self) {
        self.out.clear();
    }

    /// Borrows the encoded UTF-8 bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.out
    }

    /// Appends a newline terminator directly onto the buffer.
    pub fn push_newline(&mut self) {
        self.out.push(b'\n');
    }

    /// Consumes the writer and returns the encoded JSON string.
    #[must_use]
    pub fn finish(self) -> String {
        String::from_utf8(self.out).unwrap_or_default()
    }

    /// Appends raw ASCII JSON syntax bytes.
    #[inline]
    pub fn raw(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }

    /// Appends raw JSON syntax bytes directly.
    #[inline]
    pub fn raw_bytes(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
    }

    /// Writes `null`.
    #[inline]
    pub fn write_null(&mut self) {
        self.out.extend_from_slice(b"null");
    }

    /// Writes `true` or `false`.
    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.out
            .extend_from_slice(if v { b"true" } else { b"false" });
    }

    /// Writes a signed 64-bit integer.
    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        scan::push_i64_decimal(&mut self.out, v);
    }

    /// Writes an unsigned 64-bit integer.
    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        scan::push_u64_decimal(&mut self.out, v);
    }

    /// Writes an escaped JSON string using SWAR scanning for unescaped runs.
    #[inline]
    pub fn write_str(&mut self, s: &str) {
        scan::write_utf8_escaped(&mut self.out, s.as_bytes());
    }

    /// Writes already-validated UTF-8 bytes as an escaped JSON string literal.
    #[inline]
    pub fn write_utf8_bytes_str(&mut self, bytes: &[u8]) {
        scan::write_utf8_escaped(&mut self.out, bytes);
    }

    /// Writes arbitrary bytes as an escaped JSON string with lossy UTF-8 replacement.
    #[inline]
    pub fn write_bytes_lossy_str(&mut self, bytes: &[u8]) {
        scan::write_bytes_lossy_escaped(&mut self.out, bytes);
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
        self.out.push(b'[');
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            self.write_str(item);
        }
        self.out.push(b']');
    }

    /// Writes a JSON object mapping sorted string keys to string values.
    pub fn write_kv_map(&mut self, map: &BTreeMap<String, String>) {
        self.out.push(b'{');
        for (i, (k, v)) in map.iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            self.write_str(k);
            self.out.push(b':');
            self.write_str(v);
        }
        self.out.push(b'}');
    }

    /// Writes an arbitrary [`JsonValue`].
    pub fn write_value(&mut self, val: &JsonValue) {
        match val {
            JsonValue::Null => self.write_null(),
            JsonValue::Bool(b) => self.write_bool(*b),
            JsonValue::Int(n) => self.write_i64(*n),
            JsonValue::Float(f) if f.is_finite() => {
                let s = f.to_string();
                self.out.extend_from_slice(s.as_bytes());
            }
            JsonValue::Float(_) => self.write_null(),
            JsonValue::Str(s) => self.write_str(s),
            JsonValue::Array(items) => {
                self.out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push(b',');
                    }
                    self.write_value(item);
                }
                self.out.push(b']');
            }
            JsonValue::Object(map) => {
                self.out.push(b'{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        self.out.push(b',');
                    }
                    self.write_str(k);
                    self.out.push(b':');
                    self.write_value(v);
                }
                self.out.push(b'}');
            }
        }
    }
}

#[cfg(test)]
mod tests;
