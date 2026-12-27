//! Filters bound and run on a real database (`GQLGATE_E2E_DSN`, skipped
//! without it). They need no tables.

use std::sync::Arc;

use gqlgate_db::{Db, DbOptions};
use gqlgate_graphql::{Map, Value};
use gqlgate_rbac::Filter;

fn claims() -> Map {
    let entries: [(&str, Value); 11] = [
        ("one", 1.into()),
        ("big", 3_000_000_000i64.into()),
        ("half", 0.5.into()),
        ("name", "Ada".into()),
        ("yes", true.into()),
        ("ids", Value::list(vec![1.into(), 2.into()])),
        ("none", Value::list(vec![])),
        // Neighbours that are the same double.
        ("id", 9_007_199_254_740_993i64.into()),
        ("before", 9_007_199_254_740_992i64.into()),
        ("before_or_one", Value::list(vec![9_007_199_254_740_992i64.into(), 1.into()])),
        ("max", u64::MAX.into()),
    ];
    entries.into_iter().map(|(k, v)| (Arc::from(k), v)).collect()
}

/// The filter as the condition of a one-row table: None = NULL.
async fn holds(db: &Db, expr: &str) -> Option<bool> {
    let (sql, args) = Filter::compile(expr).unwrap().sql(&claims()).unwrap();
    let from = "(SELECT CAST(1 AS UNSIGNED) AS n, CAST(3000000000 AS SIGNED) AS b, 'Ada' AS s, '1' AS d, \
                CAST(9007199254740993 AS SIGNED) AS id, CAST(9007199254740993 AS UNSIGNED) AS uid, \
                CAST(18446744073709551615 AS UNSIGNED) AS max) t";
    let rows = db.query(&format!("SELECT ({sql}) FROM {from}"), &args).await.unwrap_or_else(|e| panic!("{expr}: {e}"));
    match &rows.rows[0][0] {
        Value::Null => None,
        v => Some(v.as_i64() == Some(1)),
    }
}

#[tokio::test]
async fn filters_compare_claims_like_json_numbers() {
    let Ok(dsn) = std::env::var("GQLGATE_E2E_DSN") else {
        eprintln!("GQLGATE_E2E_DSN not set; skipping");
        return;
    };
    let db = Db::open_with(DbOptions::from_dsn(&dsn).unwrap());
    for (expr, want) in [
        ("n = :jwt.one", Some(true)),
        ("b = :jwt.big", Some(true)),
        ("n = :jwt.big", Some(false)),
        ("d = :jwt.one", Some(true)),
        ("s = :jwt.name", Some(true)),
        ("n = :jwt.yes", Some(true)),
        ("n > :jwt.half", Some(true)),
        ("n IN (:jwt.ids)", Some(true)),
        ("b IN (:jwt.ids)", Some(false)),
        // An empty array never matches, negated or not: it denies.
        ("n IN (:jwt.none)", None),
        ("n NOT IN (:jwt.none)", None),
        // Below zero with an unsigned column: an integer parameter would make
        // this "BIGINT UNSIGNED value is out of range".
        ("n - :jwt.big < 0", Some(true)),
        ("CONCAT('u', :jwt.one) = 'u1'", Some(true)),
        // The id of another caller never matches, however close.
        ("id = :jwt.id", Some(true)),
        ("id = :jwt.before", Some(false)),
        ("id IN (:jwt.before_or_one)", Some(false)),
        ("uid = :jwt.id", Some(true)),
        ("uid = :jwt.before", Some(false)),
        ("max = :jwt.max", Some(true)),
        ("max - 1 = :jwt.max", Some(false)),
    ] {
        assert_eq!(holds(&db, expr).await, want, "{expr}");
    }
    db.close().await;
}
