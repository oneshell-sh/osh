//! Zero-allocation borrowed NDJSON request parser for `osh agent`.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::agent_json::{JsonParser, JsonValue, JsonWriter};

/// Borrowed request `id` preserving exact JSON serialization without allocating for common types.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum IdValue<'a> {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Str(Cow<'a, str>),
    Other(JsonValue),
}

impl IdValue<'_> {
    #[inline]
    pub(super) fn write_to(&self, w: &mut JsonWriter) {
        match self {
            Self::Null => w.write_null(),
            Self::Bool(b) => w.write_bool(*b),
            Self::Int(n) => w.write_i64(*n),
            Self::Str(s) => w.write_str(s),
            Self::Other(v) => w.write_value(v),
        }
    }
}

/// Parsed NDJSON request line borrowing unescaped string fields directly from the input buffer.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentRequest<'a> {
    pub(super) id: IdValue<'a>,
    pub(super) op: Option<Cow<'a, str>>,
    pub(super) command: Option<Cow<'a, str>>,
    pub(super) stdin: Option<Cow<'a, str>>,
    pub(super) cwd: Option<Cow<'a, str>>,
    pub(super) dialect: Option<Cow<'a, str>>,
    pub(super) name: Option<Cow<'a, str>>,
    pub(super) truncate: Option<Cow<'a, str>>,
    pub(super) truncate_invalid: bool,
    pub(super) max_output: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) include_env: Option<bool>,
    pub(super) env: Option<BTreeMap<String, JsonValue>>,
    pub(super) env_invalid: bool,
}

fn parse_opt_str<'a>(parser: &mut JsonParser<'a>) -> Result<Option<Cow<'a, str>>, String> {
    parser.skip_ws();
    if parser.peek() == Some(b'"') {
        parser.parse_string_cow().map(Some)
    } else {
        let _ = parser.parse_value()?;
        Ok(None)
    }
}

fn parse_opt_u64(parser: &mut JsonParser<'_>) -> Result<Option<u64>, String> {
    let val = parser.parse_value()?;
    Ok(val.as_u64())
}

fn parse_opt_bool(parser: &mut JsonParser<'_>) -> Result<Option<bool>, String> {
    let val = parser.parse_value()?;
    Ok(val.as_bool())
}

fn parse_id<'a>(parser: &mut JsonParser<'a>) -> Result<IdValue<'a>, String> {
    parser.skip_ws();
    if parser.peek() == Some(b'"') {
        return parser.parse_string_cow().map(IdValue::Str);
    }
    match parser.parse_value()? {
        JsonValue::Null => Ok(IdValue::Null),
        JsonValue::Bool(b) => Ok(IdValue::Bool(b)),
        JsonValue::Int(n) => Ok(IdValue::Int(n)),
        other => Ok(IdValue::Other(other)),
    }
}

/// Parses one NDJSON request line without allocating a `BTreeMap` or `String`s for standard ops.
pub(super) fn parse_agent_request(input: &str) -> Result<AgentRequest<'_>, String> {
    let mut parser = JsonParser::new(input);
    parser.skip_ws();
    if parser.peek() != Some(b'{') {
        let _ = parser.parse_value()?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(format!("trailing characters at byte {}", parser.pos()));
        }
        return Ok(AgentRequest::default());
    }

    parser.enter_nested()?;
    parser.expect_byte(b'{')?;
    let mut req = AgentRequest::default();
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        parser.expect_byte(b'}')?;
        parser.leave_nested();
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(format!("trailing characters at byte {}", parser.pos()));
        }
        return Ok(req);
    }

    loop {
        parser.skip_ws();
        let key = parser.parse_string_cow()?;
        parser.skip_ws();
        parser.expect_byte(b':')?;
        match key.as_ref() {
            "id" => req.id = parse_id(&mut parser)?,
            "op" => req.op = parse_opt_str(&mut parser)?,
            "command" => req.command = parse_opt_str(&mut parser)?,
            "stdin" => req.stdin = parse_opt_str(&mut parser)?,
            "cwd" => req.cwd = parse_opt_str(&mut parser)?,
            "dialect" => req.dialect = parse_opt_str(&mut parser)?,
            "name" => req.name = parse_opt_str(&mut parser)?,
            "truncate" => {
                parser.skip_ws();
                if parser.peek() == Some(b'"') {
                    req.truncate = Some(parser.parse_string_cow()?);
                    req.truncate_invalid = false;
                } else {
                    let _ = parser.parse_value()?;
                    req.truncate = None;
                    req.truncate_invalid = true;
                }
            }
            "max_output" => req.max_output = parse_opt_u64(&mut parser)?,
            "timeout_ms" => req.timeout_ms = parse_opt_u64(&mut parser)?,
            "include_env" => req.include_env = parse_opt_bool(&mut parser)?,
            "env" => match parser.parse_value()? {
                JsonValue::Object(map) => {
                    req.env = Some(map);
                    req.env_invalid = false;
                }
                _ => {
                    req.env = None;
                    req.env_invalid = true;
                }
            },
            _ => {
                // Validate syntax and nesting depth of unknown fields.
                let _ = parser.parse_value()?;
            }
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.expect_byte(b',')?,
            Some(b'}') => {
                parser.expect_byte(b'}')?;
                parser.leave_nested();
                break;
            }
            _ => return Err(format!("expected ',' or '}}' at byte {}", parser.pos())),
        }
    }

    parser.skip_ws();
    if !parser.is_eof() {
        return Err(format!("trailing characters at byte {}", parser.pos()));
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrows_standard_fields_and_validates_unknowns() {
        let line = r#"{"id":"req-1","op":"exec","command":"echo hi","max_output":4096,"timeout_ms":500,"truncate":"tail","unknown":[1,{"k":true}]}"#;
        let req = parse_agent_request(line).expect("valid request");
        assert!(matches!(req.id, IdValue::Str(Cow::Borrowed("req-1"))));
        assert!(matches!(req.op, Some(Cow::Borrowed("exec"))));
        assert!(matches!(req.command, Some(Cow::Borrowed("echo hi"))));
        assert_eq!(req.max_output, Some(4096));
        assert_eq!(req.timeout_ms, Some(500));
        assert!(matches!(req.truncate, Some(Cow::Borrowed("tail"))));
        assert!(!req.truncate_invalid);
        assert!(req.env.is_none());
        assert!(!req.env_invalid);

        let mut w = JsonWriter::new();
        req.id.write_to(&mut w);
        assert_eq!(w.finish(), "\"req-1\"");
    }

    #[test]
    fn rejects_malformed_and_preserves_type_mismatch_semantics() {
        assert!(parse_agent_request(r#"{"op":"ping"} trailing"#).is_err());
        assert!(parse_agent_request(r#"{"op":"ping","bad":{}}"#).is_ok());
        assert!(parse_agent_request(r#"{"op":"ping","bad":[1,]}"#).is_err());

        let non_obj = parse_agent_request("[1,2,3]").expect("syntactically valid json");
        assert!(non_obj.op.is_none());
        assert_eq!(non_obj.id, IdValue::Null);

        let wrong_types = parse_agent_request(
            r#"{"id":7,"op":123,"truncate":42,"env":"bad","include_env":true}"#,
        )
        .expect("valid json with mismatched field types");
        assert_eq!(wrong_types.id, IdValue::Int(7));
        assert!(wrong_types.op.is_none());
        assert!(wrong_types.truncate_invalid);
        assert!(wrong_types.env_invalid);
        assert_eq!(wrong_types.include_env, Some(true));

        let with_env = parse_agent_request(r#"{"id":true,"op":"exec","env":{"A":"1"}}"#)
            .expect("valid env object");
        assert_eq!(with_env.id, IdValue::Bool(true));
        assert_eq!(
            with_env
                .env
                .as_ref()
                .and_then(|m| m.get("A"))
                .and_then(JsonValue::as_str),
            Some("1")
        );
    }
}
