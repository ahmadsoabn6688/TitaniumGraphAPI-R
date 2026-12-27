//! Assertions and lookups shared by the test files.

// Not every helper is used by the tests at any one time.
#![allow(dead_code)]

use std::panic::Location;

use serde_json::{Value as Json, json};

use crate::harness::{Env, GqlResult};

/// The number at `path`, failing the test if it is not one.
#[track_caller]
pub fn float(r: &GqlResult, path: &str) -> f64 {
    let n = match r.get(path) {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.parse().ok(),
        _ => None,
    };
    n.unwrap_or_else(|| panic!("{path}: not a number in {}", r.raw))
}

#[track_caller]
pub fn want_int(r: &GqlResult, path: &str, want: i64) {
    let got = r.int(path);
    assert_eq!(got, want, "{path} = {got}, want {want}: {}", r.raw);
}

#[track_caller]
pub fn want_null(r: &GqlResult, path: &str) {
    let v = r.get(path);
    assert!(v.is_null(), "{path} = {v}, want null: {}", r.raw);
}

#[track_caller]
pub fn want_string(r: &GqlResult, path: &str, want: &str) {
    let got = r.string(path);
    assert_eq!(got, want, "{path} = {got:?}, want {want:?}: {}", r.raw);
}

/// Asserts that the response has an error with this extensions.code.
#[track_caller]
pub fn want_code(r: &GqlResult, code: &str) {
    let found = r.errors.iter().any(|e| e.code() == code);
    assert!(found, "want an error with code {code:?}, got HTTP {}: {}", r.status, r.raw);
}

#[track_caller]
pub fn want_ids(label: &str, got: impl AsRef<[i64]>, want: &[i64]) {
    let got = got.as_ref();
    assert_eq!(got, want, "{label}: got ids {got:?}, want {want:?}");
}

/// Runs a query that must succeed and returns the ids at `path`.
#[track_caller]
pub fn ids(
    env: &Env,
    token: &str,
    query: &str,
    path: &str,
    vars: Json,
) -> impl Future<Output = Vec<i64>> + Send + use<> {
    let result = env.must_gql(token, query, vars);
    let path = path.to_owned();
    async move { result.await.ids(&path) }
}

/// The fields of an input type, sorted.
#[track_caller]
pub fn input_field_names(env: &Env, token: &str, type_name: &str) -> impl Future<Output = Vec<String>> + Send + use<> {
    let query = "query($n: String!) { __type(name: $n) { inputFields { name } } }";
    let result = env.must_gql(token, query, json!({"n": type_name}));
    async move {
        let r = result.await;
        let fields = r.list("__type.inputFields").iter();
        let mut names: Vec<_> = fields.map(|f| f["name"].as_str().unwrap_or_default().to_owned()).collect();
        names.sort();
        names
    }
}

/// The printed type of `type_name.field` via introspection (e.g. "BigInt!").
#[track_caller]
pub fn type_of_field(
    env: &Env,
    token: &str,
    type_name: &str,
    field: &str,
) -> impl Future<Output = String> + Send + use<> {
    let at = Location::caller();
    let query = "query($n: String!) { __type(name: $n) { fields { name type { kind name ofType { name } } } } }";
    let result = env.must_gql(token, query, json!({"n": type_name}));
    let (type_name, field) = (type_name.to_owned(), field.to_owned());
    async move {
        let r = result.await;
        let found = r.get("__type.fields").as_array().and_then(|l| l.iter().find(|f| f["name"] == field.as_str()));
        let ty = match found {
            Some(f) => &f["type"],
            None => panic!("{type_name}.{field} not found: {} (called at {at})", r.raw),
        };
        let (name, suffix) = if ty["kind"] == "NON_NULL" { (&ty["ofType"]["name"], "!") } else { (&ty["name"], "") };
        match name.as_str() {
            Some(name) => format!("{name}{suffix}"),
            None => panic!("{type_name}.{field} is not a named type: {ty} (called at {at})"),
        }
    }
}

/// The introspection kind of a type (e.g. "OBJECT").
#[track_caller]
pub fn type_kind(env: &Env, token: &str, name: &str) -> impl Future<Output = String> + Send + use<> {
    let result = env.must_gql(token, "query($n: String!) { __type(name: $n) { kind } }", json!({"n": name}));
    async move { result.await.string("__type.kind").to_owned() }
}
