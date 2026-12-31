//! Strict JSON-RPC response-line byte capping for `osh mcp`.

use std::collections::BTreeMap;

use super::reactor::wrap_tool_result;
use super::request::OwnedId;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};

/// Serializes a tool result into `out` while guaranteeing that the emitted JSON-RPC line
/// (including the trailing `\n` appended on flush) never exceeds `max_response_bytes` when non-zero.
/// Returns `true` when the response had to be truncated or replaced due to the byte cap.
pub(super) fn wrap_tool_result_capped(
    out: &mut JsonWriter,
    id: &OwnedId,
    payload: &[u8],
    is_error: bool,
    max_response_bytes: usize,
) -> bool {
    wrap_tool_result(out, id, payload, is_error);
    if max_response_bytes == 0 || out.as_bytes().len() < max_response_bytes {
        return false;
    }

    if let Ok(text) = std::str::from_utf8(payload)
        && let Ok(JsonValue::Object(mut map)) = parse_json(text)
    {
        let mut shrunk = JsonWriter::with_capacity(max_response_bytes.min(4096));
        if try_shrink_streams(&mut map, out, id, is_error, max_response_bytes, &mut shrunk) {
            return true;
        }
    }

    let fallback = format!(
        "{{\"ok\":false,\"error\":\"response exceeded --max-response-bytes\",\"response_truncated\":true,\"original_bytes\":{}}}",
        payload.len()
    );
    wrap_tool_result(out, id, fallback.as_bytes(), true);
    if out.as_bytes().len() < max_response_bytes {
        return true;
    }

    out.clear();
    out.raw("{\"jsonrpc\":\"2.0\",\"id\":");
    id.write_to(out);
    out.raw(",\"error\":{\"code\":-32000,\"message\":\"response exceeded cap\"}}");
    true
}

fn try_shrink_streams(
    map: &mut BTreeMap<String, JsonValue>,
    out: &mut JsonWriter,
    id: &OwnedId,
    is_error: bool,
    max_response_bytes: usize,
    payload_buf: &mut JsonWriter,
) -> bool {
    let has_stdout = matches!(map.get("stdout"), Some(JsonValue::Str(_)));
    let has_stderr = matches!(map.get("stderr"), Some(JsonValue::Str(_)));
    if !has_stdout && !has_stderr {
        return false;
    }
    map.insert("response_truncated".to_owned(), JsonValue::Bool(true));

    // Iteratively halve the longest stream string until the wrapped JSON-RPC line fits.
    for _ in 0..32 {
        write_json_object(payload_buf, map);
        wrap_tool_result(out, id, payload_buf.as_bytes(), is_error);
        if out.as_bytes().len() < max_response_bytes {
            return true;
        }
        let out_len = match map.get("stdout") {
            Some(JsonValue::Str(s)) => s.len(),
            _ => 0,
        };
        let err_len = match map.get("stderr") {
            Some(JsonValue::Str(s)) => s.len(),
            _ => 0,
        };
        if out_len == 0 && err_len == 0 {
            return false;
        }
        let excess = (out.as_bytes().len() + 1).saturating_sub(max_response_bytes);
        // Each removed byte shrinks both `text` and `structuredContent` (at least 2x).
        let cut_hint = (excess / 2).max(1);
        let (target_key, trunc_key) = if out_len >= err_len {
            ("stdout", "stdout_truncated")
        } else {
            ("stderr", "stderr_truncated")
        };
        if let Some(JsonValue::Str(s)) = map.get_mut(target_key) {
            let new_len = if s.len() > cut_hint {
                floor_char_boundary(s, s.len() - cut_hint)
            } else {
                0
            };
            let shrunk_to = if new_len == s.len() && !s.is_empty() {
                floor_char_boundary(s, s.len() / 2)
            } else {
                new_len
            };
            s.truncate(shrunk_to);
        }
        map.insert(trunc_key.to_owned(), JsonValue::Bool(true));
    }
    false
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn write_json_object(w: &mut JsonWriter, map: &BTreeMap<String, JsonValue>) {
    w.clear();
    w.raw("{");
    let mut first = true;
    for (k, v) in map {
        if !first {
            w.raw(",");
        }
        first = false;
        w.write_str(k);
        w.raw(":");
        write_json_value(w, v);
    }
    w.raw("}");
}

fn write_json_value(w: &mut JsonWriter, v: &JsonValue) {
    match v {
        JsonValue::Null => w.raw("null"),
        JsonValue::Bool(b) => w.write_bool(*b),
        JsonValue::Int(n) => w.write_i64(*n),
        JsonValue::Float(f) => {
            if f.is_finite() {
                w.raw(&f.to_string());
            } else {
                w.raw("null");
            }
        }
        JsonValue::Str(s) => w.write_str(s),
        JsonValue::Array(items) => {
            w.raw("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    w.raw(",");
                }
                write_json_value(w, item);
            }
            w.raw("]");
        }
        JsonValue::Object(map) => {
            w.raw("{");
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    w.raw(",");
                }
                w.write_str(k);
                w.raw(":");
                write_json_value(w, val);
            }
            w.raw("}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_json::parse_json;

    #[test]
    fn capped_result_shrinks_large_stdout_and_preserves_valid_json() {
        let mut payload = JsonWriter::new();
        let big = "a".repeat(50_000);
        payload.raw("{\"ok\":true,\"exit_code\":0,\"stdout\":");
        payload.write_str(&big);
        payload.raw(",\"stderr\":\"\",\"stdout_truncated\":false,\"stderr_truncated\":false}");
        let mut out = JsonWriter::new();
        let id = OwnedId::Int(7);
        wrap_tool_result_capped(&mut out, &id, payload.as_bytes(), false, 2000);
        let line_len = out.as_bytes().len() + 1;
        assert!(line_len <= 2000, "line_len={line_len}");
        let parsed = parse_json(std::str::from_utf8(out.as_bytes()).expect("utf8")).expect("json");
        let sc = parsed
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .expect("structuredContent");
        assert_eq!(
            sc.get("response_truncated").and_then(JsonValue::as_bool),
            Some(true)
        );
        assert_eq!(
            sc.get("stdout_truncated").and_then(JsonValue::as_bool),
            Some(true)
        );
    }

    #[test]
    fn capped_result_handles_multibyte_utf8() {
        let mut payload = JsonWriter::new();
        let big = "中".repeat(2000);
        payload.raw("{\"ok\":true,\"stdout\":");
        payload.write_str(&big);
        payload.raw("}");
        let mut out = JsonWriter::new();
        let id = OwnedId::Str("req-utf8".to_owned());
        wrap_tool_result_capped(&mut out, &id, payload.as_bytes(), false, 1024);
        assert!(out.as_bytes().len() < 1024);
        let parsed = parse_json(std::str::from_utf8(out.as_bytes()).expect("utf8")).expect("json");
        assert!(parsed.get("result").is_some() || parsed.get("error").is_some());
    }
}
