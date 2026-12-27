use std::sync::Arc;

use gqlgate_graphql::{Map, Value};

/// The authenticated caller, as established by the auth layer. The server
/// puts it into the request context.
#[derive(Clone, Debug)]
pub struct Identity {
    pub role: Arc<str>,
    /// The verified claims of the token; empty for the anonymous role.
    pub claims: Arc<Map>,
}

impl Identity {
    pub fn new(role: impl Into<Arc<str>>, claims: impl Into<Arc<Map>>) -> Self {
        Self { role: role.into(), claims: claims.into() }
    }

    /// See [`lookup_claim`].
    pub fn claim(&self, path: &str) -> Option<&Value> {
        lookup_claim(&self.claims, path)
    }
}

/// Resolves a dot path inside the claims. Because claim names themselves may
/// contain dots (e.g. Auth0-style "https://myapp.com/claims"), resolution is
/// greedy: at each level the longest key that literally exists wins before
/// the path is split further.
pub fn lookup_claim<'a>(claims: &'a Map, path: &str) -> Option<&'a Value> {
    claims.get(path).or_else(|| {
        path.rmatch_indices('.')
            .filter(|(at, _)| *at > 0)
            .find_map(|(at, _)| lookup_claim(claims.get(&path[..at])?.as_map()?, &path[at + 1..]))
    })
}

/// From here on (2^53) several integers share one double.
const FIRST_INEXACT: u64 = 1 << 53;

/// A scalar claim in the form it is bound with, or None for an array, an
/// object or anything else. JSON knows one kind of number, a double, and
/// that is how a number is bound: an integer parameter would change the
/// arithmetic of a filter (`:jwt.n / 3`, or a subtraction from an unsigned
/// column, which fails below zero for integers).
///
/// An integer that is not the only one with its double stays an integer. As
/// a double, the id 9007199254740993 of a caller (AUTO_RANDOM ids are that
/// large) would also match the rows of 9007199254740992.
pub(crate) fn bindable(claim: &Value) -> Option<Value> {
    match claim {
        Value::Int(n) if n.unsigned_abs() < FIRST_INEXACT => Some(Value::Float(*n as f64)),
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::UInt(_) | Value::Float(_) | Value::Str(_) => {
            Some(claim.clone())
        }
        _ => None,
    }
}

const PREFIX: &str = ":jwt.";

/// Cuts a string at its first `:jwt.<path>` reference: what is before it, the
/// path, and the rest.
pub(crate) fn split_reference(s: &str) -> Option<(&str, &str, &str)> {
    s.match_indices(PREFIX).find_map(|(at, _)| {
        let rest = &s[at + PREFIX.len()..];
        match path_len(rest) {
            0 => None,
            len => Some((&s[..at], &rest[..len], &rest[len..])),
        }
    })
}

/// Reads a preset value: `Ok(Some(path))` for `:jwt.<path>`, `Ok(None)` for a
/// literal, `Err` for a malformed path.
pub(crate) fn preset_path(value: &str) -> Result<Option<&str>, ()> {
    match value.strip_prefix(PREFIX) {
        None => Ok(None),
        Some(path) if !path.is_empty() && path_len(path) == path.len() => Ok(Some(path)),
        Some(_) => Err(()),
    }
}

/// The length of the longest claim path (`[A-Za-z0-9_]+` joined by dots) at
/// the start of `s`; 0 = none.
fn path_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut end = 0;
    let mut at = 0;
    loop {
        let word = b[at..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
        if word == 0 {
            return end;
        }
        end = at + word;
        if b.get(end) != Some(&b'.') {
            return end;
        }
        at = end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::claims;

    #[test]
    fn test_lookup_claim() {
        let claims = claims(&[
            ("sub", "42".into()),
            ("role", "author".into()),
            (
                "app_metadata",
                claims(&[("role", "admin".into()), ("tenant", claims(&[("id", 7.into())]).into())]).into(),
            ),
            ("https://myapp.com/claims", claims(&[("role", "editor".into())]).into()),
            // Greedy: the longest existing key wins, and a dead end backs off.
            ("a", claims(&[("b.c", 1.into()), ("b", claims(&[("d", 2.into())]).into())]).into()),
            ("a.b", claims(&[("c", 3.into())]).into()),
            ("gone", Value::Null),
        ]);
        for (path, want) in [
            ("sub", Some("42".into())),
            ("role", Some("author".into())),
            ("app_metadata.role", Some("admin".into())),
            ("app_metadata.tenant.id", Some(7.into())),
            ("https://myapp.com/claims.role", Some("editor".into())),
            ("a.b.c", Some(3.into())),
            ("a.b.d", Some(2.into())),
            ("gone", Some(Value::Null)),
            ("missing", None),
            ("app_metadata.missing", None),
            ("sub.deeper", None),
            (".sub", None),
            ("sub.", None),
            ("", None),
        ] {
            assert_eq!(lookup_claim(&claims, path), want.as_ref(), "{path}");
        }
        assert_eq!(Identity::new("r", claims).claim("app_metadata.tenant.id"), Some(&Value::Int(7)));
    }

    #[test]
    fn references() {
        for (s, want) in [
            ("a = :jwt.sub", Some(("a = ", "sub", ""))),
            ("a = :jwt.x.y_1 AND b", Some(("a = ", "x.y_1", " AND b"))),
            (":jwt.x..y", Some(("", "x", "..y"))),
            (":jwt.x.", Some(("", "x", "."))),
            (":jwt.é :jwt.é :jwt.b", Some((":jwt.é :jwt.é ", "b", ""))),
            ("é:jwt.a-é", Some(("é", "a", "-é"))),
            (":jwt.:jwt.a", Some((":jwt.", "a", ""))),
            (":jwt. x", None),
            (":jwt", None),
            ("published = 1", None),
        ] {
            assert_eq!(split_reference(s), want, "{s}");
        }
        for (s, want) in [
            (":jwt.sub", Ok(Some("sub"))),
            (":jwt.a.b", Ok(Some("a.b"))),
            ("x:jwt.sub", Ok(None)),
            ("", Ok(None)),
            (":jwt.", Err(())),
            (":jwt.a b", Err(())),
            (":jwt.a.", Err(())),
            (":jwt.a\n", Err(())),
        ] {
            assert_eq!(preset_path(s), want, "{s}");
        }
    }
}
