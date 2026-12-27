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
    w.write_utf8_bytes_str(b"plain_ascii_\"chunk\"");
    assert_eq!(w.as_bytes(), br#""plain_ascii_\"chunk\"""#);
}

#[test]
fn parse_string_cow_borrows_unescaped_and_owns_escaped() {
    let mut p1 = JsonParser::new(r#""plain_borrowed_value""#);
    let c1 = p1.parse_string_cow().expect("borrowed");
    assert!(matches!(c1, Cow::Borrowed("plain_borrowed_value")));

    let mut p2 = JsonParser::new(r#""has\nescape\"end""#);
    let c2 = p2.parse_string_cow().expect("owned");
    assert!(matches!(c2, Cow::Owned(_)));
    assert_eq!(c2.as_ref(), "has\nescape\"end");
}

#[test]
fn skip_value_validates_syntax_and_depth_without_alloc() {
    for good in [
        "null",
        "true",
        "false",
        "0",
        "-42.5e+2",
        r#""ok\n\uD83D\uDE00""#,
        "[]",
        "{}",
        r#"[{"a":[1,true,null,"s"]},{"b":{}}]"#,
    ] {
        let mut p = JsonParser::new(good);
        p.skip_value().expect("valid skip_value");
        assert!(p.is_eof(), "unconsumed input for {good}");
    }
    for bad in [
        "",
        "tru",
        "\"raw\nctrl\"",
        "\"unterminated",
        "\"\\uD800\"",
        "[1,]",
        "{\"a\":1,}",
        "{\"a\":}",
        "1.",
        "x",
    ] {
        let mut p = JsonParser::new(bad);
        assert!(p.skip_value().is_err(), "expected error for {bad:?}");
    }
    let deep = "[".repeat(MAX_JSON_DEPTH + 1) + &"]".repeat(MAX_JSON_DEPTH + 1);
    let mut p = JsonParser::new(&deep);
    assert!(p.skip_value().is_err());
}
