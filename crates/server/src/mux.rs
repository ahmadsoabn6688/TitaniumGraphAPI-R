//! Routing with the semantics of Go's `http.ServeMux`, which clients of the
//! gateway may rely on: a path ending in `/` serves its whole subtree, and a
//! path that is not in canonical form is redirected to the one that is.

use std::borrow::Cow;

const HEALTH: &str = "healthz";

pub(crate) struct Mux {
    /// The GraphQL path as configured.
    path: String,
    /// Its segments; the last one is empty when it serves a subtree.
    segments: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Route {
    GraphQl,
    Health,
    /// 307 to this path (escaped, without the query).
    Redirect(String),
    NotFound,
}

impl Mux {
    pub fn new(path: &str) -> Self {
        let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
        let segments = segments(&path).map(|s| decode(s).into_owned()).collect();
        Self { path, segments }
    }

    pub fn route(&self, path: &str) -> Route {
        if path == self.path {
            return Route::GraphQl;
        }
        let clean = clean(path);
        let found = self.find(&clean);
        // `/graphql` when only `/graphql/` is served.
        if found.is_none() && !clean.ends_with('/') {
            let slashed = format!("{clean}/");
            if self.is_exactly(&slashed) {
                return Route::Redirect(escape(&decode(&slashed)));
            }
        }
        if clean != path {
            return Route::Redirect(escape(&clean));
        }
        found.unwrap_or(Route::NotFound)
    }

    fn find(&self, path: &str) -> Option<Route> {
        if segments(path).map(decode).eq([HEALTH]) {
            return Some(Route::Health);
        }
        let below = || {
            let own = &self.segments[..self.segments.len() - 1];
            let mut path = segments(path);
            own.iter().all(|s| path.next().is_some_and(|p| decode(p) == s.as_str())) && path.next().is_some()
        };
        (self.is_exactly(path) || self.is_subtree() && below()).then_some(Route::GraphQl)
    }

    fn is_subtree(&self) -> bool {
        self.path.ends_with('/')
    }

    fn is_exactly(&self, path: &str) -> bool {
        segments(path).map(decode).eq(self.segments.iter().map(|s| Cow::Borrowed(s.as_str())))
    }
}

fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.strip_prefix('/').unwrap_or(path).split('/')
}

/// Resolves `.`, `..` and empty segments, keeping a trailing slash.
fn clean(path: &str) -> Cow<'_, str> {
    let tidy = |s: &str| !matches!(s, "" | "." | "..");
    let body = path.strip_prefix('/').map(|p| p.strip_suffix('/').unwrap_or(p));
    if path == "/" || body.is_some_and(|b| b.split('/').all(tidy)) {
        return Cow::Borrowed(path);
    }
    let mut out: Vec<&str> = Vec::new();
    for s in path.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut p = format!("/{}", out.join("/"));
    if path.ends_with('/') && p != "/" {
        p.push('/');
    }
    Cow::Owned(p)
}

/// Undoes percent-encoding; text that is not valid encoding stays as it is.
fn decode(s: &str) -> Cow<'_, str> {
    if !s.contains('%') {
        return Cow::Borrowed(s);
    }
    let hex = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16));
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        if c == b'%' {
            let (Some(hi), Some(lo)) = (hex(b.get(i + 1)), hex(b.get(i + 2))) else {
                return Cow::Borrowed(s);
            };
            out.push((hi << 4 | lo) as u8);
            i += 3;
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8(out).map_or(Cow::Borrowed(s), Cow::Owned)
}

/// Percent-encodes a path. (A `%` in it is encoded again, like the mux this
/// follows does.)
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.bytes() {
        if c.is_ascii_alphanumeric() || b"-_.~$&+,/:;=@".contains(&c) {
            out.push(char::from(c));
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expectations were recorded from Go's `http.ServeMux`.
    #[test]
    fn routes_like_serve_mux() {
        let to = |p: &str| Route::Redirect(p.into());
        for (path, request, want) in [
            ("/graphql", "/graphql", Route::GraphQl),
            ("/graphql", "/graphql/", Route::NotFound),
            ("/graphql", "/", Route::NotFound),
            ("/graphql", "/nope", Route::NotFound),
            ("/graphql", "//graphql", to("/graphql")),
            ("/graphql", "/x/../graphql", to("/graphql")),
            ("/graphql", "/graphql/.", to("/graphql")),
            ("/graphql", "/%67raphql", Route::GraphQl),
            ("/graphql", "/healthz", Route::Health),
            ("/graphql", "/healthz/", Route::NotFound),
            ("/graphql", "/graphql/sub", Route::NotFound),
            ("/graphql", "/api/graphql", Route::NotFound),
            ("/graphql", "/graphql%2F", Route::NotFound),
            ("/graphql", "/a//%3Cb&c", to("/a/%253Cb&c")),
            ("/graphql", "/..", to("/")),
            ("/graphql/", "/graphql", to("/graphql/")),
            ("/graphql/", "/%67raphql", to("/graphql/")),
            ("/graphql/", "/graphql/", Route::GraphQl),
            ("/graphql/", "/graphql/sub", Route::GraphQl),
            ("/graphql/", "/graphql/.", to("/graphql/")),
            ("/graphql/", "/x/../graphql", to("/graphql/")),
            ("/graphql/", "/healthz", Route::Health),
            ("/graphql/", "/graphql%2F", Route::NotFound),
            ("/graphql/", "/", Route::NotFound),
            ("/", "/", Route::GraphQl),
            ("/", "/nope", Route::GraphQl),
            ("/", "/graphql/", Route::GraphQl),
            ("/", "/healthz", Route::Health),
            ("/", "/healthz/", Route::GraphQl),
            ("/", "/x/../graphql", to("/graphql")),
            ("/", "//graphql", to("/graphql")),
            ("/api/v1/graphql", "/api/v1/graphql", Route::GraphQl),
            ("/api/v1/graphql", "/api/graphql", Route::NotFound),
        ] {
            assert_eq!(Mux::new(path).route(request), want, "{path}: {request}");
        }
    }
}
