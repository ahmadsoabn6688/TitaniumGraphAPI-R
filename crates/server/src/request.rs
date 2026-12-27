//! The JSON body of a GraphQL request, read the way Go's encoding/json fills
//! a struct: key names in any case, null for "not given", unknown keys
//! ignored, and the same error texts.

use std::sync::Arc;

use gqlgate_graphql::exec::parse_json;
use gqlgate_graphql::{Map, Value};

#[derive(Debug, Default)]
pub(crate) struct GraphqlRequest {
    pub query: Arc<str>,
    pub variables: Arc<Map>,
    pub operation_name: Arc<str>,
}

impl GraphqlRequest {
    /// Reads the first JSON value of a request body; whatever follows it is
    /// ignored. `truncated`: the body went on beyond `b`, which holds as
    /// much of it as may be read.
    pub fn from_body(b: &[u8], truncated: bool) -> Result<Self, String> {
        let result = match parse_json(b) {
            Ok(v) => Self::from_value(&v),
            Err(_) => first_value(b).and_then(|v| Self::from_value(&v)),
        };
        result.map_err(|e| match e.as_str() {
            "EOF" | "unexpected EOF" if truncated => "http: request body too large".into(),
            _ => e,
        })
    }

    pub fn from_value(v: &Value) -> Result<Self, String> {
        let m = match v {
            Value::Null => return Ok(Self::default()),
            Value::Map(m) => m,
            v => return Err(format!("json: cannot unmarshal {} into Go value of type server.graphqlRequest", kind(v))),
        };
        let mismatch = |name: &str, v: &Value, ty: &str| {
            let v = kind(v);
            format!("json: cannot unmarshal {v} into Go struct field graphqlRequest.{name} of type {ty}")
        };
        let string = |name: &str| match field(m, name) {
            Value::Null => Ok(Arc::default()),
            Value::Str(s) => Ok(s.clone()),
            v => Err(mismatch(name, v, "string")),
        };
        let query = string("query")?;
        let variables = match field(m, "variables") {
            Value::Null => Arc::default(),
            Value::Map(v) => v.clone(),
            v => return Err(mismatch("variables", v, "map[string]interface {}")),
        };
        Ok(Self { query, variables, operation_name: string("operationName")? })
    }
}

/// The value of a key: the exact name, or else one that differs in case only.
pub(crate) fn field<'a>(m: &'a Map, name: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    m.get(name).or_else(|| m.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)).unwrap_or(&NULL)
}

/// What Go calls a JSON value of this kind.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Int(_) | Value::UInt(_) | Value::Float(_) => "number",
        Value::List(_) => "array",
        Value::Map(_) => "object",
        _ => "string",
    }
}

/// The error path of a body that is not exactly one JSON value: the first
/// value when others follow it, or what is wrong with it.
fn first_value(b: &[u8]) -> Result<Value, String> {
    let start = b.iter().position(|c| !b" \t\r\n".contains(c)).ok_or("EOF")?;
    let b = &b[start..];
    if let Some(end) = value_end(b) {
        return parse_json(&b[..end]).map_err(in_variables);
    }
    // The value never ends. Is there something wrong with it before that? If
    // not, the error is about whatever comes after the last byte.
    let error_with = |next: u8| parse_json(&[b, &[next]].concat()).err();
    match (error_with(1), error_with(2)) {
        (Some(a), Some(b)) if a == b => Err(in_variables(a)),
        _ => Err("unexpected EOF".into()),
    }
}

/// Only numbers inside the variables are converted at all.
fn in_variables(e: String) -> String {
    e.replace("into Go value of type float64", "into Go struct field graphqlRequest.variables of type float64")
}

/// Where the value at the start of `b` ends, by its brackets and quotes
/// alone. `None` when it does not.
fn value_end(b: &[u8]) -> Option<usize> {
    match b.first()? {
        b'{' | b'[' | b'"' => {}
        c if c.is_ascii_alphabetic() => {
            let word: &[u8] = if *c == b'f' { b"false" } else { b"true" }; // or null: as long
            return (b.len() >= word.len()).then_some(word.len());
        }
        _ => {
            let number = |c: &u8| c.is_ascii_digit() || b"+-.eE".contains(c);
            let end = b.iter().position(|c| !number(c)).unwrap_or(b.len()).max(1);
            // A number at the very end may still be incomplete.
            return (end < b.len() || parse_json(b).is_ok()).then_some(end);
        }
    }
    let (mut depth, mut in_string, mut i) = (0usize, false, 0);
    while let Some(c) = b.get(i) {
        match c {
            b'\\' if in_string => i += 1,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        i += 1;
        if depth == 0 && !in_string {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> String {
        show(GraphqlRequest::from_body(body.as_bytes(), false))
    }
    fn show(r: Result<GraphqlRequest, String>) -> String {
        match r {
            Ok(r) => format!("{}|{:?}|{}", r.query, r.variables, r.operation_name),
            Err(e) => e,
        }
    }

    /// The expectations were recorded from Go's `json.Decoder` reading the
    /// same bodies into the same struct.
    #[test]
    fn reads_bodies_like_a_go_decoder() {
        const FIELD: &str = "json: cannot unmarshal ? into Go struct field graphqlRequest.";
        let of = |kind: &str, field: &str| FIELD.replace('?', kind) + field;
        let into = |kind: &str| format!("json: cannot unmarshal {kind} into Go value of type server.graphqlRequest");
        for (body, want) in [
            ("", "EOF".to_string()),
            ("  ", "EOF".into()),
            ("{", "unexpected EOF".into()),
            (r#"{"query":"{a}""#, "unexpected EOF".into()),
            (r#"{"query":"{a}"}"#, "{a}|{}|".into()),
            (r#"{"query":"{a}"} trailing"#, "{a}|{}|".into()),
            (r#"{"query":"{a}"}{"x""#, "{a}|{}|".into()),
            (r#"{"query":5}"#, of("number", "query of type string")),
            (r#"{"query":1.5}"#, of("number", "query of type string")),
            (r#"{"query":null}"#, "|{}|".into()),
            (r#"{"query":["a"]}"#, of("array", "query of type string")),
            (r#"{"query":{"a":1}}"#, of("object", "query of type string")),
            (r#"{"query":true}"#, of("bool", "query of type string")),
            (r#"{"variables":5,"query":"q"}"#, of("number", "variables of type map[string]interface {}")),
            (r#"{"variables":"x"}"#, of("string", "variables of type map[string]interface {}")),
            (r#"{"variables":[1]}"#, of("array", "variables of type map[string]interface {}")),
            (r#"{"variables":null}"#, "|{}|".into()),
            (r#"{"operationName":3}"#, of("number", "operationName of type string")),
            (r#"{"operationName":null,"query":"q"}"#, "q|{}|".into()),
            ("[1]", into("array")),
            (r#""x""#, into("string")),
            ("5", into("number")),
            ("true", into("bool")),
            ("null", "|{}|".into()),
            ("nul", "unexpected EOF".into()),
            ("tru", "unexpected EOF".into()),
            ("-", "unexpected EOF".into()),
            ("1.", "unexpected EOF".into()),
            ("truex", into("bool")),
            ("123abc", into("number")),
            ("x", "invalid character 'x' looking for beginning of value".into()),
            ("<html>", "invalid character '<' looking for beginning of value".into()),
            (r#"{"query":"a",}"#, "invalid character '}' looking for beginning of object key string".into()),
            ("{'query':1}", r"invalid character '\'' looking for beginning of object key string".into()),
            (r#"{"query" "a"}"#, r#"invalid character '"' after object key"#.into()),
            (r#"{"query":"a" "b":1}"#, r#"invalid character '"' after object key:value pair"#.into()),
            (r#"{"query":"a]"#, "unexpected EOF".into()),
            (r#"{"query":"a"]"#, "invalid character ']' after object key:value pair".into()),
            (r#"{"query":"a\u00zz"}"#, r"invalid character 'z' in \u hexadecimal character escape".into()),
            ("{\"query\":\"a\nb\"}", r"invalid character '\n' in string literal".into()),
            (r#"{"variables":{"a":}}"#, "invalid character '}' looking for beginning of value".into()),
            (r#"{"Query":"up","VARIABLES":{"a":1}}"#, r#"up|{"a": 1}|"#.into()),
            (r#"{"query":"a","query":"b"}"#, "b|{}|".into()),
            (
                r#"{"variables":{"a":1e999}}"#,
                "json: cannot unmarshal number 1e999 into Go struct field graphqlRequest.variables of type float64"
                    .into(),
            ),
            (r#"{"extra":{"a":[1,2]},"query":"q","operationName":"o"}"#, "q|{}|o".into()),
            ("\u{feff}{}", "invalid character 'ï' looking for beginning of value".into()),
        ] {
            assert_eq!(read(body), want, "{body}");
        }
    }

    /// The limit only matters when the value does not end before it.
    #[test]
    fn a_truncated_body_is_too_large() {
        let read = |b: &str| show(GraphqlRequest::from_body(b.as_bytes(), true));
        assert_eq!(read(r#"{"query":"aaaa"#), "http: request body too large");
        assert_eq!(read("     "), "http: request body too large");
        assert_eq!(read(r#"{"query":"a"}     "#), "a|{}|");
        assert_eq!(read(r#"{"query":x"#), "invalid character 'x' looking for beginning of value");
    }
}
