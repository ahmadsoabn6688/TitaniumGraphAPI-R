//! Database-free tests of the harness's own safety logic; these always run.

use serde_json::json;

use crate::harness::{
    BLOG_FIXTURE, DB_PREFIX, GqlResult, forbidden_statement, harness_db_time, new_db_name, split_script, unchunk,
};

#[test]
fn test_new_db_name_is_harness_owned() {
    let long = "TestVeryLongName".repeat(10);
    for name in ["TestSimple", "TestSub/case with spaces & symbols!", &long, "", "module::test_ünïcode"] {
        let got = new_db_name(name);
        assert!(got.len() <= 64, "new_db_name({name:?}) = {got:?} exceeds 64 chars");
        assert!(
            got.starts_with(DB_PREFIX) && harness_db_time(&got).is_some(),
            "new_db_name({name:?}) = {got:?} does not match the harness pattern"
        );
    }
    assert_ne!(new_db_name("TestX"), new_db_name("TestX"), "new_db_name must be unique per call");
}

#[test]
fn test_db_name_pattern_rejects_foreign_databases() {
    for name in [
        "appdb",
        "mysql",
        "gqlgate_e2e",
        "gqlgate_e2e_appdb",
        "gqlgate_e2e_123_abcdef",
        "x_gqlgate_e2e_1700000000_abcdef",
        "gqlgate_e2e_1700000000_abcdeg",
        "gqlgate_e2e_1700000000_abcdef_App",
        "gqlgate_e2e_1700000000_abcdefa",
        "gqlgate_e2e_1700000000_abcdef_a`b",
    ] {
        assert_eq!(harness_db_time(name), None, "the pattern must not match {name:?}");
    }
    assert_eq!(harness_db_time("gqlgate_e2e_1700000000_abcdef"), Some(1_700_000_000));
    assert_eq!(harness_db_time("gqlgate_e2e_1700000000_abcdef_smoke_x"), Some(1_700_000_000));
}

#[test]
fn test_fixture_rejects_database_switching() {
    for stmt in [
        "USE appdb",
        "use appdb",
        "USE`appdb`",
        "DROP DATABASE appdb",
        "drop schema if exists appdb",
        "CREATE DATABASE other",
        "CREATE DATABASE`other`",
        "  ALTER DATABASE appdb CHARACTER SET utf8mb4",
    ] {
        assert!(forbidden_statement(stmt), "forbidden statement accepted: {stmt:?}");
        // The whole script is refused, even when the bad statement is last.
        let script = format!("CREATE TABLE t (id INT);\n{stmt};");
        assert!(split_script(&script).is_err(), "split_script accepted {stmt:?}");
    }
    for stmt in ["CREATE TABLE t (id INT)", "INSERT INTO users_database VALUES (1)", "CREATE VIEW v AS SELECT 1"] {
        assert!(!forbidden_statement(stmt), "legitimate statement rejected: {stmt:?}");
    }
    let stmts = split_script(BLOG_FIXTURE).unwrap();
    assert!(stmts.len() >= 9, "BLOG_FIXTURE split into {} statements, want >= 9", stmts.len());
}

#[test]
fn test_result_get() {
    let r = GqlResult { data: json!({"a": {"nodes": [{"id": 7}, {"id": "9"}]}}), ..GqlResult::default() };
    assert_eq!(r.int("a.nodes.0.id"), 7);
    assert_eq!(r.ids("a.nodes"), [7, 9]);
    for p in ["a.nodes.5.id", "a.missing", "a.nodes.x"] {
        assert!(r.get(p).is_null(), "get({p:?}) should be null");
    }
}

#[test]
fn test_unchunk() {
    assert_eq!(unchunk(b"4\r\nab\r\n\r\nA;x=y\r\n0123456789\r\n0\r\n\r\n").unwrap(), b"ab\r\n0123456789");
    for broken in [&b"4\r\nab"[..], b"zz\r\nab\r\n0\r\n\r\n", b"2\r\nabc\r\n0\r\n\r\n", b"2\r\nab\r\n"] {
        assert_eq!(unchunk(broken), None);
    }
}
