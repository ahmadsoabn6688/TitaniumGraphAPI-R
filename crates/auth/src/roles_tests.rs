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
    let id = |json: &str| user_id(&claims(json), "sub", false);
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
    assert_eq!(user_id(&claims(r#"{"a":{"b":3}}"#), "a.b", false).unwrap().text, "3");
}

/// Against an integer id column only integers are user ids: the database
/// would turn "1 OR 1=1" or "12-abc" into user 1 or 12.
#[test]
fn integer_user_ids() {
    let id = |json: &str| user_id(&claims(json), "sub", true);
    for (json, value) in [
        (r#"{"sub":7}"#, Value::Int(7)),
        (r#"{"sub":"7"}"#, Value::Int(7)),
        (r#"{"sub":"-7"}"#, Value::Int(-7)),
        (r#"{"sub":"007"}"#, Value::Int(7)),
        (r#"{"sub":7.0}"#, Value::Int(7)),
        (r#"{"sub":"18446744073709551615"}"#, Value::UInt(u64::MAX)),
        (r#"{"sub":18446744073709551615}"#, Value::UInt(u64::MAX)),
    ] {
        assert_eq!(id(json).unwrap().value, value, "{json}");
    }
    // A string and a number of the same value are the same user.
    assert_eq!(id(r#"{"sub":"7"}"#).unwrap().cache_key, id(r#"{"sub":7}"#).unwrap().cache_key);
    let not_an_integer = "token claim \"sub\" must be an integer user id";
    for json in [
        r#"{"sub":"1 OR 1=1"}"#,
        r#"{"sub":"12-abc"}"#,
        r#"{"sub":" 7"}"#,
        r#"{"sub":"+7"}"#,
        r#"{"sub":"7.0"}"#,
        r#"{"sub":"0x1f"}"#,
        r#"{"sub":""}"#,
        r#"{"sub":"-"}"#,
        r#"{"sub":"99999999999999999999"}"#,
        r#"{"sub":1.5}"#,
        r#"{"sub":1e20}"#,
        r#"{"sub":null}"#,
        r#"{"sub":true}"#,
        r#"{"sub":[1]}"#,
    ] {
        assert_eq!(id(json).unwrap_err(), not_an_integer, "{json}");
    }
    assert_eq!(id("{}").unwrap_err(), "token has no \"sub\" claim to look the role up with");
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
        // The id column is a BIGINT.
        let resolver = DbRoleResolver::new(db.clone(), &lookup(&schema), true);
        let not_an_integer = "token claim \"sub\" must be an integer user id";
        for (json, want) in [
            (r#"{"sub":1}"#, Ok("author")),
            (r#"{"sub":"1"}"#, Ok("author")),
            (r#"{"sub":9007199254740993}"#, Ok("big")),
            (r#"{"sub":9007199254740992}"#, Err("no identity found for token sub \"9007199254740992\"")),
            (r#"{"sub":2}"#, Err("identity \"2\" has no role assigned")),
            (r#"{"sub":3}"#, Err("identity \"3\" has no role assigned")),
            (r#"{"sub":4}"#, Err("no identity found for token sub \"4\"")),
            (r#"{"sub":"x' OR 1=1"}"#, Err(not_an_integer)),
            (r#"{"sub":"1 OR 1=1"}"#, Err(not_an_integer)),
            (r#"{"sub":"1abc"}"#, Err(not_an_integer)),
            ("{}", Err("token has no \"sub\" claim to look the role up with")),
        ] {
            let c = claims(json);
            let got = resolver.resolve(&c).await;
            assert_eq!(got.as_deref().map_err(String::as_str), want, "{json}");
            // The verifier asks first, to answer such a token with 401.
            let checked = resolver.check_subject(&c).map_err(|e| e == not_an_integer);
            assert_eq!(checked, if want == Err(not_an_integer) { Err(true) } else { Ok(()) }, "{json}");
        }
        // A text id column takes any string as it is.
        let text = DbRoleResolver::new(db.clone(), &lookup(&schema), false);
        let quoted = claims(r#"{"sub":"x' OR 1=1"}"#);
        assert_eq!(text.check_subject(&quoted), Ok(()));
        assert_eq!(text.resolve(&quoted).await.unwrap_err(), "no identity found for token sub \"x' OR 1=1\"");
        // The database's message is logged, not returned.
        let missing = RoleLookup { role_column: "nope".into(), ..lookup(&schema) };
        let err = DbRoleResolver::new(db, &missing, true).resolve(&claims(r#"{"sub":1}"#)).await.unwrap_err();
        assert_eq!(err, "role lookup failed");
    })
    .await;
}

/// With role_lookup.active_column a deactivated user is refused like one
/// that does not exist, for its role and its allowed roles alike.
#[tokio::test]
async fn inactive_users_are_unknown() {
    with_db(|db, schema| async move {
        create_users(&db, &schema).await;
        let table = format!("{schema}.`us``ers`");
        for sql in [
            format!("ALTER TABLE {table} ADD COLUMN `act``ive` TINYINT(1) NULL"),
            format!("UPDATE {table} SET `act``ive` = 1 WHERE id = 1"),
            format!("UPDATE {table} SET `act``ive` = 0 WHERE id = 9007199254740993"),
        ] {
            db.exec(&sql, &[]).await.unwrap();
        }
        let cfg = RoleLookup {
            active_column: "act`ive".into(),
            allowed_roles_column: "roles".into(),
            cache_seconds: 600,
            ..lookup(&schema)
        };
        let resolver = DbRoleResolver::new(db.clone(), &cfg, true);
        let allowed = DbAllowedRoles::new(db.clone(), &cfg, true);
        let (one, big, three) = (claims(r#"{"sub":1}"#), claims(r#"{"sub":9007199254740993}"#), claims(r#"{"sub":3}"#));
        assert_eq!(resolver.resolve(&one).await.unwrap(), "author");
        assert_eq!(&*allowed.allowed_roles(&one).await.unwrap(), ["editor", "admin"]);
        // false and NULL both mean inactive.
        assert_eq!(resolver.resolve(&big).await.unwrap_err(), "no identity found for token sub \"9007199254740993\"");
        assert_eq!(resolver.resolve(&three).await.unwrap_err(), "no identity found for token sub \"3\"");
        assert_eq!(allowed.allowed_roles(&three).await.unwrap_err(), "no identity found for token sub \"3\"");
        // A deactivation shows once the cached lookup expires.
        db.exec(&format!("UPDATE {table} SET `act``ive` = 0 WHERE id = 1"), &[]).await.unwrap();
        assert_eq!(resolver.resolve(&one).await.unwrap(), "author");
        let fresh = DbRoleResolver::new(db.clone(), &RoleLookup { cache_seconds: 0, ..cfg }, true);
        assert_eq!(fresh.resolve(&one).await.unwrap_err(), "no identity found for token sub \"1\"");
    })
    .await;
}

#[tokio::test]
async fn roles_are_cached_on_request() {
    with_db(|db, schema| async move {
        create_users(&db, &schema).await;
        let direct = DbRoleResolver::new(db.clone(), &lookup(&schema), true);
        let cached = DbRoleResolver::new(db.clone(), &RoleLookup { cache_seconds: 600, ..lookup(&schema) }, true);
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
            DbAllowedRoles::new(db.clone(), &cfg, true)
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
        assert_eq!(err, "allowed roles lookup failed");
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
        let allowed = DbAllowedRoles::new(db.clone(), &cfg, true);
        assert_eq!(&*allowed.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap(), ["editor"]);
        // Nobody is known by this table alone: no rows, no extra roles.
        assert_eq!(allowed.allowed_roles(&claims(r#"{"sub":5}"#)).await.unwrap().len(), 0);
        db.exec(&format!("INSERT INTO {schema}.user_roles VALUES (1, 'admin')"), &[]).await.unwrap();
        assert_eq!(&*allowed.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap(), ["editor"]);
        let fresh = DbAllowedRoles::new(db.clone(), &RoleLookup { cache_seconds: 0, ..cfg }, true);
        assert_eq!(fresh.allowed_roles(&claims(r#"{"sub":1}"#)).await.unwrap().len(), 2);
    })
    .await;
}
