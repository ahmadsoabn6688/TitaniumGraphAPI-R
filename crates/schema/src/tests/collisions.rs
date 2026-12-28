//! Generated names must be unique across tables.

use gqlgate_catalog::{Catalog, Table};

use super::assert_err;
use crate::model::build_model;
use crate::names::{NameReservation, graphql_name, reserve_names};
use crate::testutil::catalog;

fn empty_tables(names: &[&str]) -> Catalog {
    catalog(names.iter().map(|n| Table::new(*n, false, vec![])).collect())
}

fn reserve(tables: &[&str]) -> Result<NameReservation, String> {
    let cat = empty_tables(tables);
    reserve_names(&cat, &build_model(&cat, None)?)
}

#[test]
fn name_collisions() {
    for (name, tables, want) in [
        ("clean", &["users", "posts", "comments"][..], ""),
        ("base name dup", &["user-events", "user_events"], "both map to GraphQL name"),
        ("connection type clash", &["users", "users_connection"], "collides"),
        ("aggregate result clash", &["users", "users_aggregate_result"], "collides"),
        ("insert_one clash", &["x", "x_one"], "collides"),
        ("reserved type page_info", &["page_info"], "collides"),
        ("reserved type order_by", &["order_by"], "collides"),
        ("reserved mutation_response", &["mutation_response"], "collides"),
        ("bool_exp clash", &["users", "users_bool_exp"], "collides"),
        // A table named <t>_approx must not collide with <t>'s aggregate types.
        ("approx suffix table", &["events", "events_approx"], ""),
        ("stats suffix tables", &["events", "events_stddev", "events_var", "events_count"], ""),
    ] {
        let got = reserve(tables);
        if want.is_empty() {
            assert!(got.is_ok(), "{name}: {:?}", got.err());
        } else {
            assert_err(name, got, want);
        }
    }
}

/// A table named `<t>_mutation_response` does not fail the build: `<t>`'s
/// response type takes the next free numbered name.
#[test]
fn mutation_response_name_collision() {
    let r = reserve(&["x", "x_mutation_response"])
        .unwrap_or_else(|e| panic!("a table named <t>_mutation_response must not fail the build: {e}"));
    let name = |t: &str| r.mut_resp.get(t).map(|n| n.to_string());
    assert_eq!(name("x").as_deref(), Some("x_mutation_response_1"));
    assert_eq!(name("x_mutation_response").as_deref(), Some("x_mutation_response_mutation_response"));
}

/// No per-table type suffix may be a proper suffix of another, or tables
/// `<t>` and `<t>_<x>` would generate the same type name (the collision check
/// would then reject a valid schema).
#[test]
fn type_suffixes_are_unambiguous() {
    let names = reserve(&["t"]).expect("names");
    let suffixes: Vec<&str> = names
        .types
        .iter()
        .filter(|(name, owner)| *owner == "table t" && &***name != "t")
        .map(|(name, _)| &name[1..])
        .collect();
    assert!(suffixes.len() >= crate::aggregate::agg_type_suffixes().count(), "{suffixes:?}");
    for a in &suffixes {
        for b in &suffixes {
            assert!(a == b || !a.ends_with(b), "type suffix {a:?} ends with {b:?}");
        }
    }
}

#[test]
fn graphql_names() {
    for (name, want) in [
        ("users", "users"),
        ("user-events", "user_events"),
        ("2fa_codes", "_2fa_codes"),
        ("weird name!", "weird_name_"),
        ("__meta", "_meta"),
        ("", "_"),
    ] {
        assert_eq!(graphql_name(name), want, "{name:?}");
    }
}
