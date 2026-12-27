use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::atomic::{AtomicU32, Ordering};

use futures::FutureExt;
use gqlgate_config::AllowedRolesTable;
use gqlgate_db::DbOptions;

use super::*;

fn claims(json: &str) -> Map {
    parse_json(json.as_bytes()).unwrap().as_map().unwrap().clone()
}

#[test]
fn role_lists() {
    for (raw, want) in [
        ("", &[][..]),
        (" \n", &[]),
        ("editor", &["editor"]),
        (" editor , admin ,", &["editor", "admin"]),
        (r#"["editor","admin"]"#, &["editor", "admin"]),
        (" [] ", &[]),
        (r#" ["a b", null, "c,d"] "#, &["a b", "c,d"]),
        (r#"{"a":1}"#, &[r#"{"a":1}"#]),
    ] {
        assert_eq!(parse_role_list(raw).unwrap(), want, "{raw}");
    }
    for raw in [r#"["editor", 1]"#, "[", "[1]", r#"["a"] x"#, r#"["a",]"#, "[editor]", r#"[["a"]]"#] {
        assert_eq!(parse_role_list(raw).unwrap_err(), "allowed roles column is not a JSON array of role names");
    }
}

#[test]
fn user_ids() {
    let id = |json: &str| user_id(&claims(json), "sub");
    for (json, value, text) in [
        (r#"{"sub":"u-1"}"#, Value::str("u-1"), "u-1"),
        (r#"{"sub":"007"}"#, Value::str("007"), "007"),
        (r#"{"sub":7}"#, Value::Int(7), "7"),
        (r#"{"sub":-7}"#, Value::Int(-7), "-7"),
        (r#"{"sub":0}"#, Value::Int(0), "0"),
        // Numbers are not shown or bound in exponent form.
        (r#"{"sub":3000000000}"#, Value::Int(3_000_000_000), "3000000000"),
        (r#"{"sub":1e6}"#, Value::Int(1_000_000), "1000000"),
        (r#"{"sub":7.0}"#, Value::Int(7), "7"),
        // Neighbouring ids above 2^53 stay apart.
        (r#"{"sub":9007199254740993}"#, Value::Int(9_007_199_254_740_993), "9007199254740993"),
        (r#"{"sub":18446744073709551615}"#, Value::UInt(u64::MAX), "18446744073709551615"),
        (r#"{"sub":1.5}"#, Value::Float(1.5), "1.5"),
        (r#"{"sub":1e20}"#, Value::Float(1e20), "1e+20"),
        (r#"{"sub":9.223372036854775808e18}"#, Value::Float(2f64.powi(63)), "9.223372036854776e+18"),
        (r#"{"sub":-9.223372036854775808e18}"#, Value::Int(i64::MIN), "-9223372036854775808"),
    ] {
        let got = id(json).unwrap();
        assert_eq!((got.value, got.text.as_str()), (value, text), "{json}");
    }
    assert_ne!(id(r#"{"sub":"7"}"#).unwrap().cache_key, id(r#"{"sub":7}"#).unwrap().cache_key);
    assert_eq!(id(r#"{"sub":7.0}"#).unwrap().cache_key, id(r#"{"sub":7}"#).unwrap().cache_key);
    for (json, want) in [
        ("{}", "token has no \"sub\" claim to look the role up with"),
        (r#"{"sub":""}"#, "token claim \"sub\" is empty"),
        (r#"{"sub":null}"#, "token claim \"sub\" must be a string or number"),
        (r#"{"sub":true}"#, "token claim \"sub\" must be a string or number"),
        (r#"{"sub":[1]}"#, "token claim \"sub\" must be a string or number"),
    ] {
        assert_eq!(id(json).unwrap_err(), want, "{json}");
    }
    assert_eq!(user_id(&claims(r#"{"a":{"b":3}}"#), "a.b").unwrap().text, "3");
}

/// Runs `test` with a database of its own, which is dropped in any case.
async fn with_db<F: Future<Output = ()>>(test: impl FnOnce(Db, String) -> F) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let Ok(dsn) = std::env::var("GQLGATE_E2E_DSN") else {
        eprintln!("GQLGATE_E2E_DSN not set; skipping");
        return;
    };
    let db = Db::open_with(DbOptions::from_dsn(&dsn).unwrap());
    let schema = format!("gqlgate_ut_auth_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    db.exec(&format!("CREATE DATABASE {schema}"), &[]).await.unwrap();
    let outcome = AssertUnwindSafe(test(db.clone(), schema.clone())).catch_unwind().await;
    db.exec(&format!("DROP DATABASE {schema}"), &[]).await.unwrap();
    db.close().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

fn lookup(schema: &str) -> RoleLookup {
    RoleLookup {
        table: "us`ers".into(),
        schema: schema.into(),
        id_claim: "sub".into(),
        id_column: "id".into(),
        role_column: "role".into(),
        ..RoleLookup::default()
    }
}

async fn create_users(db: &Db, schema: &str) {
    for sql in [
        format!("CREATE TABLE {schema}.`us``ers` (id BIGINT PRIMARY KEY, role VARCHAR(20), roles TEXT, list JSON)"),
        format!(
            "INSERT INTO {schema}.`us``ers` VALUES (1, 'author', 'editor, admin', '[\"editor\"]'), (2, NULL, NULL, NULL), \
             (3, '', '[1]', '7'), (9007199254740993, 'big', '', '[]')"
        ),
    ] {
        db.exec(&sql, &[]).await.unwrap();
    }
}

#[tokio::test]
async fn roles_from_the_identity_table() {
    with_db(|db, schema| async move {
        create_users(&db, &schema).await;
        let resolver = DbRoleResolver::new(db.clone(), &lookup(&schema));
        for (json, want) in [
            (r#"{"sub":1}"#, Ok("author")),
            (r#"{"sub":"1"}"#, Ok("author")),
            (r#"{"sub":9007199254740993}"#, Ok("big")),
            (r#"{"sub":9007199254740992}"#, Err("no identity found for token sub \"9007199254740992\"")),
            (r#"{"sub":2}"#, Err("identity \"2\" has no role assigned")),
            (r#"{"sub":3}"#, Err("identity \"3\" has no role assigned")),
            (r#"{"sub":4}"#, Err("no identity found for token sub \"4\"")),
            (r#"{"sub":"x' OR 1=1"}"#, Err("no identity found for token sub \"x' OR 1=1\"")),
            ("{}", Err("token has no \"sub\" claim to look the role up with")),
        ] {
            let got = resolver.resolve(&claims(json)).await;
            assert_eq!(got.as_deref().map_err(String::as_str), want, "{json}");
        }
        let missing = RoleLookup { role_column: "nope".into(), ..lookup(&schema) };
        let err = DbRoleResolver::new(db, &missing).resolve(&claims(r#"{"sub":1}"#)).await.unwrap_err();
        assert_eq!(err, "role lookup failed: Error 1054 (42S22): Unknown column 'nope' in 'field list'");
    })
    .await;
}

#[tokio::test]
async fn roles_are_cached_on_request() {
    with_db(|db, schema| async move {
        create_users(&db, &schema).await;
        let direct = DbRoleResolver::new(db.clone(), &lookup(&schema));
        let cached = DbRoleResolver::new(db.clone(), &RoleLookup { cache_seconds: 600, ..lookup(&schema) });
        let (one, four) = (claims(r#"{"sub":1}"#), claims(r#"{"sub":4}"#));
        for resolver in [&direct, &cached] {
            assert_eq!(resolver.resolve(&one).await.unwrap(), "author");
            assert!(resolver.resolve(&four).await.is_err());
        }
        db.exec(&format!("UPDATE {schema}.`us``ers` SET role = 'admin' WHERE id = 1"), &[]).await.unwrap();
        db.exec(&format!("INSERT INTO {schema}.`us``ers` (id, role) VALUES (4, 'new')"), &[]).await.unwrap();
        assert_eq!(direct.resolve(&one).await.unwrap(), "admin");
        assert_eq!(cached.resolve(&one).await.unwrap(), "author");
        // Failures are not cached.
        assert_eq!(cached.resolve(&four).await.unwrap(), "new");
    })
    .await;
}

#[tokio::test]
async fn allowed_roles_from_a_column() {
    with_db(|db, schema| async move {
        create_users(&db, &schema).await;
        let with = |column: &str| {
            let cfg = RoleLookup { allowed_roles_column: column.into(), ..lookup(&schema) };
            DbAllowedRoles::new(db.clone(), &cfg)
        };
        let bad = "allowed roles column is not a JSON array of role names";
        for (column, sub, want) in [
            ("roles", 1_i64, Ok(&["editor", "admin"][..])),
            ("roles", 2, Ok(&[])),
            ("roles", 3, Err(bad)),
            ("roles", 4, Err("no identity found for token sub \"4\"")),
            ("list", 1, Ok(&["editor"])),
            ("list", 2, Ok(&[])),
            ("list", 3, Ok(&["7"])),
            ("list", 9_007_199_254_740_993, Ok(&[])),
        ] {
            let got = with(column).allowed_roles(&claims(&format!(r#"{{"sub":{sub}}}"#))).await;
            match want {
                Ok(roles) => assert_eq!(&*got.unwrap(), roles, "{column} of {sub}"),
                Err(e) => assert_eq!(got.unwrap_err(), e, "{column} of {sub}"),
            }
        }
        let err = with("nope").allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap_err();
        assert_eq!(err, "allowed roles lookup failed: Error 1054 (42S22): Unknown column 'nope' in 'field list'");
    })
    .await;
}

#[tokio::test]
async fn allowed_roles_from_a_table() {
    with_db(|db, schema| async move {
        db.exec(&format!("CREATE TABLE {schema}.user_roles (user_id BIGINT, name VARCHAR(20))"), &[]).await.unwrap();
        db.exec(&format!("INSERT INTO {schema}.user_roles VALUES (1, 'editor'), (1, NULL), (1, ''), (2, 'x')"), &[])
            .await
            .unwrap();
        let table = AllowedRolesTable {
            table: "user_roles".into(),
            schema: schema.clone(),
            id_column: "user_id".into(),
            role_column: "name".into(),
        };
        let cfg = RoleLookup { allowed_roles_table: Some(table), cache_seconds: 600, ..lookup("elsewhere") };
        let allowed = DbAllowedRoles::new(db.clone(), &cfg);
        assert_eq!(&*allowed.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap(), ["editor"]);
        // Nobody is known by this table alone: no rows, no extra roles.
        assert_eq!(allowed.allowed_roles(&claims(r#"{"sub":5}"#)).await.unwrap().len(), 0);
        db.exec(&format!("INSERT INTO {schema}.user_roles VALUES (1, 'admin')"), &[]).await.unwrap();
        assert_eq!(&*allowed.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap(), ["editor"]);
        let fresh = DbAllowedRoles::new(db.clone(), &RoleLookup { cache_seconds: 0, ..cfg });
        assert_eq!(fresh.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap().len(), 2);
    })
    .await;
}
