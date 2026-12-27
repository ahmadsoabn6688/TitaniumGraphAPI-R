//! The graphql-transport-ws messages, close codes, and what the server reads
//! out of a connection_init.

use std::borrow::Cow;
use std::net::SocketAddr;

use gqlgate_graphql::exec::{write_errors, write_json_str};
use gqlgate_graphql::gofmt::format_value;
use gqlgate_graphql::{GqlError, Map, Value};
use gqlgate_rbac::Identity;
use hyper::header::HeaderMap;

// WebSocket close codes.
pub(crate) const GOING_AWAY: u16 = 1001;
pub(crate) const PROTOCOL_ERROR: u16 = 1002;
pub(crate) const INVALID_PAYLOAD: u16 = 1007;
pub(crate) const POLICY_VIOLATION: u16 = 1008;
pub(crate) const MESSAGE_TOO_BIG: u16 = 1009;
pub(crate) const INTERNAL_ERROR: u16 = 1011;
pub(crate) const TRY_AGAIN_LATER: u16 = 1013;
// graphql-transport-ws close codes.
pub(crate) const BAD_REQUEST: u16 = 4400;
pub(crate) const UNAUTHORIZED: u16 = 4401;
pub(crate) const FORBIDDEN: u16 = 4403;
pub(crate) const SUBPROTOCOL_NOT_ACCEPTABLE: u16 = 4406;
pub(crate) const INIT_TIMEOUT: u16 = 4408;
pub(crate) const DUPLICATE_ID: u16 = 4409;
pub(crate) const TOO_MANY_INITS: u16 = 4429;

pub(crate) const SHUTTING_DOWN: &str = "server shutting down";
pub(crate) const DISABLED: &str = "GraphQL over WebSocket is disabled (server.subscriptions.enabled)";

/// The longest reason a close frame can carry is 123 bytes.
pub(crate) fn close_reason(reason: &str) -> String {
    if reason.len() <= 123 {
        return reason.to_owned();
    }
    let mut end = 120;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &reason[..end])
}

/// `{"id":..,"type":..,"payload":`, to be followed by the payload and
/// [`END`].
pub(crate) fn begin(id: &str, message_type: &str) -> Vec<u8> {
    let mut out = br#"{"id":"#.to_vec();
    write_json_str(id, &mut out);
    out.extend_from_slice(br#","type":""#);
    out.extend_from_slice(message_type.as_bytes());
    out.extend_from_slice(br#"","payload":"#);
    out
}
pub(crate) const END: &[u8] = b"}";

/// The message that ends an operation that failed.
pub(crate) fn error_message(id: &str, errors: &[GqlError]) -> Vec<u8> {
    let mut out = begin(id, "error");
    write_errors(errors, &mut out);
    out.extend_from_slice(END);
    out
}

/// The message that ends an operation that is done.
pub(crate) fn complete_message(id: &str) -> Vec<u8> {
    let mut out = br#"{"id":"#.to_vec();
    write_json_str(id, &mut out);
    out.extend_from_slice(br#","type":"complete"}"#);
    out
}

/// The headers a connection authenticates with, now and at every re-check.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AuthHeaders(Vec<(String, String)>);

impl AuthHeaders {
    pub fn get(&self, name: &str) -> Option<Cow<'_, str>> {
        self.0.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str().into())
    }
}

/// Reads the Authorization and role headers from a connection_init payload:
/// top-level keys or a nested "headers" object, matched case-insensitively.
/// A header the payload does not carry falls back to the upgrade request's.
/// Nothing else of the payload is used.
pub(crate) fn init_headers(payload: &Value, upgrade: &HeaderMap, role_header: &str) -> Result<AuthHeaders, String> {
    static EMPTY: Map = Map::new();
    let fields = match payload {
        Value::Null => &EMPTY,
        Value::Map(m) => m,
        _ => return Err("connection_init payload must be an object".into()),
    };
    let nested = fields.get("headers").and_then(Value::as_map).unwrap_or(&EMPTY);
    let mut out = AuthHeaders::default();
    for name in ["Authorization", role_header] {
        let given = [fields, nested].into_iter().flatten().find(|(k, _)| k.eq_ignore_ascii_case(name));
        let value = match given {
            Some((_, Value::Str(s))) => s.to_string(),
            Some(_) => return Err(format!("connection_init payload {name} must be a string")),
            None => upgrade.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default(),
        };
        if !value.is_empty() {
            out.0.push((name.to_owned(), value));
        }
    }
    Ok(out)
}

/// The caller a connection counts against for the per-identity limits: the
/// token's sub claim, or, for a caller without one, such as the anonymous
/// role, the role plus the client address (behind a reverse proxy that is
/// the proxy's address).
pub(crate) fn identity_key(id: &Identity, peer: Option<SocketAddr>) -> String {
    match id.claims.get("sub") {
        None | Some(Value::Null) => {}
        Some(sub) => {
            let sub = format_value(sub);
            if !sub.is_empty() {
                return format!("sub:{sub}");
            }
        }
    }
    let host = peer.map(|p| p.ip().to_canonical().to_string()).unwrap_or_default();
    format!("addr:{}@{host}", id.role)
}

/// The host (with its port) of an Origin header.
pub(crate) fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gqlgate_config::DEFAULT_ROLE_HEADER;
    use gqlgate_graphql::exec::parse_json;

    use super::*;

    fn json(s: &str) -> Value {
        parse_json(s.as_bytes()).unwrap()
    }

    #[test]
    fn test_init_headers() {
        let mut upgrade = HeaderMap::new();
        upgrade.insert("authorization", "Bearer from-upgrade".parse().unwrap());
        upgrade.insert("x-gqlgate-role", "up".parse().unwrap());
        for (payload, auth, role) in [
            (r#"{"Authorization": "Bearer a"}"#, "Bearer a", "up"),
            (r#"{"authorization": "Bearer a", "x-gqlgate-role": "editor"}"#, "Bearer a", "editor"),
            (r#"{"headers": {"Authorization": "Bearer n", "X-Gqlgate-Role": "r"}}"#, "Bearer n", "r"),
            (r#"{"Authorization": "Bearer a", "headers": {"Authorization": "Bearer n"}}"#, "Bearer a", "up"),
            ("null", "Bearer from-upgrade", "up"),
        ] {
            let h = init_headers(&json(payload), &upgrade, DEFAULT_ROLE_HEADER).unwrap();
            assert_eq!(h.get("Authorization").as_deref(), Some(auth), "{payload}");
            assert_eq!(h.get("x-gqlgate-role").as_deref(), Some(role), "{payload}");
        }
        for (payload, want) in [
            (r#"{"Authorization": 5}"#, "connection_init payload Authorization must be a string"),
            (r#"{"headers": {"x-gqlgate-role": null}}"#, "connection_init payload X-Gqlgate-Role must be a string"),
            ("[1]", "connection_init payload must be an object"),
        ] {
            assert_eq!(init_headers(&json(payload), &upgrade, DEFAULT_ROLE_HEADER), Err(want.to_string()));
        }
        // Nothing else from the payload is used, and an empty value is none.
        let payload = json(r#"{"Cookie": "x", "Authorization": "Bearer a", "X-Gqlgate-Role": ""}"#);
        let h = init_headers(&payload, &upgrade, DEFAULT_ROLE_HEADER).unwrap();
        assert_eq!(h.0, [("Authorization".to_string(), "Bearer a".to_string())]);
    }

    #[test]
    fn test_identity_key() {
        for (role, claims, addr, want) in [
            ("viewer", r#"{"sub": "42"}"#, "10.0.0.1:5555", "sub:42"),
            ("editor", r#"{"sub": 42}"#, "10.0.0.2:1", "sub:42"),
            ("anonymous", "{}", "10.0.0.1:5555", "addr:anonymous@10.0.0.1"),
            ("anonymous", "{}", "10.0.0.1:6666", "addr:anonymous@10.0.0.1"),
            ("anonymous", "{}", "[::ffff:10.0.0.1]:6666", "addr:anonymous@10.0.0.1"),
            ("svc", r#"{"sub": ""}"#, "[::1]:80", "addr:svc@::1"),
            ("svc", r#"{"sub": null}"#, "[::1]:80", "addr:svc@::1"),
        ] {
            let claims = Arc::new(json(claims).as_map().unwrap().clone());
            let id = Identity { role: role.into(), claims };
            assert_eq!(identity_key(&id, Some(addr.parse().unwrap())), want);
        }
    }

    #[test]
    fn close_reasons_fit_their_frame() {
        assert_eq!(close_reason("short"), "short");
        assert_eq!(close_reason(&"x".repeat(123)).len(), 123);
        assert_eq!(close_reason(&"x".repeat(124)), format!("{}...", "x".repeat(120)));
        assert_eq!(close_reason(&format!("x{}", "é".repeat(100))), format!("x{}...", "é".repeat(59)));
    }

    #[test]
    fn messages_are_valid_json() {
        let e = error_message("a\"b", &[GqlError::new("no")]);
        assert_eq!(
            String::from_utf8(e).unwrap(),
            r#"{"id":"a\"b","type":"error","payload":[{"message":"no","locations":[]}]}"#
        );
        assert_eq!(String::from_utf8(complete_message("q")).unwrap(), r#"{"id":"q","type":"complete"}"#);
    }

    #[test]
    fn origin_hosts() {
        for (origin, want) in [
            ("http://a.example:8080", Some("a.example:8080")),
            ("https://a.example/x", Some("a.example")),
            ("null", None),
            ("https://", None),
            ("a.example", None),
        ] {
            assert_eq!(origin_host(origin), want, "{origin}");
        }
    }
}
