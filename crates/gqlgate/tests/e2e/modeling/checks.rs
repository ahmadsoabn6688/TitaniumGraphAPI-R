//! Assertions of the modeling, mutation, native query, runtime and
//! subscription tests, on top of `helpers.rs`.

use gqlgate_config::Config;

use crate::harness::GqlResult;

/// Like `want_ids`, for rows without a guaranteed order.
#[track_caller]
pub fn want_id_set(label: &str, mut got: Vec<i64>, want: &[i64]) {
    got.sort_unstable();
    assert_eq!(got, want, "{label}: ids (sorted)");
}

/// The integer `field` of every object in the list at `path`.
#[track_caller]
pub fn ints(r: &GqlResult, path: &str, field: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for i in 0..r.list(path).len() {
        out.push(r.int(&format!("{path}.{i}.{field}")));
    }
    out
}

/// The list at `path` has `want` entries.
#[track_caller]
pub fn want_len(r: &GqlResult, path: &str, want: usize) {
    let got = r.list(path).len();
    assert_eq!(got, want, "{path} has {got} entries, want {want}: {}", r.raw);
}

/// The response carries no data at all (`data` absent or null).
#[track_caller]
pub fn want_no_data(r: &GqlResult) {
    assert!(r.data.is_null(), "expected no data, got HTTP {}: {}", r.status, r.raw);
}

/// `res` failed with a text containing every one of `want`.
#[track_caller]
pub fn want_err<T>(label: &str, res: Result<T, String>, want: &[&str]) {
    let Err(err) = res else { panic!("{label}: succeeded, want an error containing {want:?}") };
    for w in want {
        assert!(err.contains(w), "{label}: error = {err:?}, want {w:?}");
    }
}

#[track_caller]
pub fn want_ok<T>(label: &str, res: Result<T, String>) -> T {
    res.unwrap_or_else(|e| panic!("{label}: {e}"))
}

/// `s` with the first `from` replaced; panics when it does not occur, so an
/// edited config can never silently test the unedited one.
#[track_caller]
pub fn replace_once(s: &str, from: &str, to: &str) -> String {
    assert!(s.contains(from), "{from:?} does not occur in:\n{s}");
    s.replacen(from, to, 1)
}

/// Copies the schema-shaping sections of the demo config into `c`.
pub fn use_demo_schema(c: &mut Config, demo: &Config) {
    c.roles = demo.roles.clone();
    c.schema_gen = demo.schema_gen.clone();
    c.tables = demo.tables.clone();
    c.json_types = demo.json_types.clone();
    c.native_queries = demo.native_queries.clone();
}
