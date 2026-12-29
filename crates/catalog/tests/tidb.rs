//! Introspection of a real database. Needs `GQLGATE_E2E_DSN`
//! (`root@tcp(host:port)/`); skipped without it.

use std::future::Future;
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicU32, Ordering};

use gqlgate_catalog::{Catalog, Column, Error, ForeignKey, Options, Table, load_with, query_columns, table_columns};
use gqlgate_db::{Db, DbOptions};
use gqlgate_graphql::Value;

/// Runs `test` with a pool on a new database holding `ddl`; the database is
/// dropped afterwards in any case.
async fn with_db<F>(ddl: &[&str], test: impl FnOnce(Db, String) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let Ok(dsn) = std::env::var("GQLGATE_E2E_DSN") else {
        eprintln!("GQLGATE_E2E_DSN not set; skipping");
        return;
    };
    let name = format!("gqlgate_ut_cat_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut options = DbOptions::from_dsn(&dsn).unwrap();
    let admin = Db::open_with(options.clone());
    admin.exec(&format!("CREATE DATABASE {name}"), &[]).await.unwrap();
    options.schema = name.clone();
    let db = Db::open_with(options);
    let mut created = Ok(());
    for sql in ddl {
        created = created.and(db.exec(sql, &[]).await.map(|_| ()).map_err(|e| format!("{sql}: {e}")));
    }
    let outcome = match created {
        Ok(()) => tokio::spawn(test(db.clone(), name.clone())).await.map_err(|e| e.into_panic()),
        Err(e) => Err(Box::new(e) as _),
    };
    db.close().await;
    admin.exec(&format!("DROP DATABASE {name}"), &[]).await.unwrap();
    admin.close().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn strs<S: AsRef<str>>(list: &[S]) -> Vec<&str> {
    list.iter().map(AsRef::as_ref).collect()
}

async fn load(db: &Db, schema: &str) -> Catalog {
    load_with(db, schema, &Options::default()).await.unwrap()
}

fn column<'a>(t: &'a Table, name: &str) -> &'a Column {
    t.column(name).unwrap_or_else(|| panic!("no column {name}"))
}

#[tokio::test]
async fn columns() {
    let ddl = "CREATE TABLE T1 (
        Id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY COMMENT 'the id',
        name VARCHAR(20) NOT NULL,
        ci CHAR(3) CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci NULL,
        flag TINYINT(1) NOT NULL DEFAULT 1,
        price DECIMAL(10,2) NULL DEFAULT NULL,
        kind ENUM('A','b') NOT NULL DEFAULT 'A',
        doc JSON DEFAULT (JSON_OBJECT()),
        at TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
        raw VARBINARY(4) NOT NULL,
        twice INT AS (flag * 2) STORED,
        thrice INT AS (flag * 3) VIRTUAL NOT NULL,
        vec VECTOR(3)
    ) COMMENT 'It''s a table'";
    with_db(&[ddl], |db, schema| async move {
        let cat = load(&db, &schema).await;
        assert_eq!(*cat.schema_name, schema);
        assert_eq!(strs(&cat.table_order), ["T1"]);
        let t = cat.table("T1").unwrap();
        assert_eq!((&*t.name, t.is_view, &*t.comment), ("T1", false, "It's a table"));
        assert_eq!(strs(&t.primary_key), ["Id"]);
        assert_eq!(t.column_map.len(), t.columns.len());

        // name, data type, column type, charset, collation
        let want = [
            ("Id", "bigint", "bigint unsigned", "", ""),
            ("name", "varchar", "varchar(20)", "utf8mb4", "utf8mb4_bin"),
            ("ci", "char", "char(3)", "utf8mb4", "utf8mb4_general_ci"),
            ("flag", "tinyint", "tinyint(1)", "", ""),
            ("price", "decimal", "decimal(10,2)", "", ""),
            // Enum values are lower-cased with the rest of the type.
            ("kind", "enum", "enum('a','b')", "utf8mb4", "utf8mb4_bin"),
            ("doc", "json", "json", "", ""),
            ("at", "timestamp", "timestamp(3)", "", ""),
            ("raw", "varbinary", "varbinary(4)", "", ""),
            ("twice", "int", "int", "", ""),
            ("thrice", "int", "int", "", ""),
            ("vec", "vector", "vector(3)", "", ""),
        ];
        let got: Vec<_> =
            t.columns.iter().map(|c| (&*c.name, &*c.data_type, &*c.column_type, &*c.charset, &*c.collation)).collect();
        assert_eq!(got, want);
        for (i, c) in t.columns.iter().enumerate() {
            assert_eq!(c.ordinal, i);
            assert_eq!(column(t, &c.name), &**c);
            assert_eq!(c.is_primary, i == 0);
            assert_eq!(c.auto_increment, i == 0);
            assert!(!c.auto_random);
            assert_eq!(c.generated, ["twice", "thrice"].contains(&&*c.name), "{}", c.name);
            assert_eq!(c.comment, if i == 0 { "the id" } else { "" });
        }
        let having =
            |f: fn(&Column) -> bool| -> Vec<&str> { t.columns.iter().filter(|c| f(c)).map(|c| &*c.name).collect() };
        assert_eq!(having(|c| c.nullable), ["ci", "price", "doc", "twice", "vec"]);
        assert_eq!(having(|c| c.has_default), ["Id", "flag", "kind", "doc", "at", "twice", "thrice"]);
    })
    .await;
}

#[tokio::test]
async fn auto_random_keys() {
    with_db(
        &[
            "CREATE TABLE ar (x INT, id BIGINT AUTO_RANDOM(4) PRIMARY KEY)",
            "CREATE TABLE plain (id BIGINT PRIMARY KEY, x INT)",
            "CREATE TABLE sharded (id VARCHAR(9) PRIMARY KEY NONCLUSTERED) SHARD_ROW_ID_BITS = 4",
        ],
        |db, schema| async move {
            let cat = load(&db, &schema).await;
            let flags = |t: &str, c: &str| {
                let c = column(&cat.tables[t], c);
                (c.auto_random, c.has_default, c.auto_increment)
            };
            assert_eq!(flags("ar", "id"), (true, true, false));
            assert_eq!(flags("ar", "x"), (false, false, false));
            assert_eq!(flags("plain", "id"), (false, false, false));
            assert_eq!(flags("sharded", "id"), (false, false, false));
        },
    )
    .await;
}

#[tokio::test]
async fn unique_keys() {
    let ddl = "CREATE TABLE u (
        a INT NOT NULL, b INT NOT NULL, c VARCHAR(30) NOT NULL, d INT NULL, e INT NOT NULL,
        PRIMARY KEY (b, a),
        UNIQUE KEY z_email (c),
        UNIQUE KEY same_as_z (c),
        UNIQUE KEY pk_again (a, b),
        UNIQUE KEY pair (e, c),
        UNIQUE KEY pair_reversed (c, e),
        UNIQUE KEY nullable (d, e),
        UNIQUE KEY prefixed (c(5)),
        UNIQUE KEY expression ((LOWER(c))),
        KEY plain (e)
    )";
    with_db(&[ddl, "CREATE TABLE no_key (x INT NOT NULL UNIQUE)"], |db, schema| async move {
        let cat = load(&db, &schema).await;
        let keys = |t: &str| -> Vec<String> {
            let keys = &cat.tables[t].unique_keys;
            keys.iter().map(|k| format!("{}({})", k.name, strs(&k.columns).join(","))).collect()
        };
        assert_eq!(keys("u"), ["pair(e,c)", "same_as_z(c)"]);
        assert_eq!(keys("no_key"), ["x(x)"]);
        // In table order, whatever the key's order.
        assert_eq!(strs(&cat.tables["u"].primary_key), ["a", "b"]);
        assert!(cat.tables["no_key"].primary_key.is_empty());
    })
    .await;
}

#[tokio::test]
async fn foreign_keys() {
    let ddl = [
        "CREATE TABLE parent (x INT, y INT, up_x INT, up_y INT, PRIMARY KEY (x, y),
            CONSTRAINT self FOREIGN KEY (up_x, up_y) REFERENCES parent (x, y))",
        "CREATE TABLE child (id INT PRIMARY KEY, py INT, px INT, hidden_id INT, qx INT, qy INT,
            CONSTRAINT to_parent FOREIGN KEY (px, py) REFERENCES parent (x, y),
            CONSTRAINT another FOREIGN KEY (qx, qy) REFERENCES parent (x, y))",
        "CREATE TABLE hidden (id INT PRIMARY KEY)",
        "ALTER TABLE child ADD CONSTRAINT to_hidden FOREIGN KEY (hidden_id) REFERENCES hidden (id)",
    ];
    with_db(&ddl, |db, schema| async move {
        let opt = Options { exclude: names(&["hidden"]), ..Default::default() };
        let cat = load_with(&db, &schema, &opt).await.unwrap();
        let fk = |name: &str, table: &str, columns: [&str; 2]| ForeignKey {
            constraint_name: name.into(),
            table: table.into(),
            columns: columns.map(Into::into).into(),
            ref_table: "parent".into(),
            ref_columns: vec!["x".into(), "y".into()],
        };
        let another = fk("another", "child", ["qx", "qy"]);
        let to_parent = fk("to_parent", "child", ["px", "py"]);
        let own = fk("self", "parent", ["up_x", "up_y"]);
        let list = |fks: &[std::sync::Arc<ForeignKey>]| fks.iter().map(|f| (**f).clone()).collect::<Vec<_>>();
        let (parent, child) = (&cat.tables["parent"], &cat.tables["child"]);
        assert_eq!(list(&child.foreign_keys), [another.clone(), to_parent.clone()], "both ends must be exposed");
        assert!(child.incoming_fks.is_empty());
        assert_eq!(list(&parent.foreign_keys), std::slice::from_ref(&own));
        assert_eq!(list(&parent.incoming_fks), [another, to_parent, own]);
        assert_eq!(load(&db, &schema).await.tables["child"].foreign_keys.len(), 3);
    })
    .await;
}

/// A foreign key into another schema is no relationship, even if this one has
/// a table of the same name.
#[tokio::test]
async fn cross_schema_foreign_keys_are_ignored() {
    with_db(&["CREATE TABLE users (id INT PRIMARY KEY)"], |other_db, other| async move {
        with_db(&["CREATE TABLE users (id INT PRIMARY KEY)"], |db, schema| async move {
            let sql = format!(
                "CREATE TABLE posts (id INT PRIMARY KEY, u INT, CONSTRAINT f FOREIGN KEY (u) REFERENCES {other}.users (id))"
            );
            db.exec(&sql, &[]).await.unwrap();
            let cat = load(&db, &schema).await;
            assert!(cat.tables["posts"].foreign_keys.is_empty());
            assert!(cat.tables["users"].incoming_fks.is_empty());
        })
        .await;
        drop(other_db);
    })
    .await;
}

#[tokio::test]
async fn table_and_view_selection() {
    let ddl = [
        "CREATE TABLE b (id INT PRIMARY KEY, s VARCHAR(5))",
        "CREATE TABLE a (id INT PRIMARY KEY)",
        "CREATE VIEW v AS SELECT id, s FROM b",
        "CREATE VIEW w AS SELECT id FROM a",
        "CREATE SEQUENCE seq",
    ];
    with_db(&ddl, |db, schema| async move {
        for (include, exclude, views, want) in [
            // Views only when named; never sequences.
            (&[][..], &[][..], &[][..], &["a", "b"][..]),
            (&[], &[], &["v", "nope", "seq"], &["a", "b", "v"]),
            (&["b", "v"], &[], &["v", "w"], &["b", "v"]),
            (&["b", "v"], &[], &[], &["b"]),
            (&["a", "b"], &["b"], &[], &["a"]),
            (&[], &["v", "b"], &["v"], &["a"]),
        ] {
            let opt = Options { include: names(include), exclude: names(exclude), views: names(views) };
            let cat = load_with(&db, &schema, &opt).await.unwrap();
            assert_eq!(strs(&cat.table_order), want, "{opt:?}");
            assert_eq!(cat.tables.len(), want.len());
        }
        let opt = Options { views: names(&["v"]), ..Default::default() };
        let cat = load_with(&db, &schema, &opt).await.unwrap();
        let v = &cat.tables["v"];
        assert!(v.is_view && v.comment.is_empty() && v.primary_key.is_empty() && v.unique_keys.is_empty());
        assert_eq!(v.columns.iter().map(|c| (&*c.name, &*c.column_type)).collect::<Vec<_>>(), [
            ("id", "int"),
            ("s", "varchar(5)")
        ]);

        let no_tables = format!(
            "schema \"{schema}\" contains no exposable base tables (check database.schema and schema_gen.tables filters)"
        );
        for opt in [
            Options { include: names(&["zzz"]), ..Default::default() },
            // A view alone does not make a schema.
            Options { include: names(&["v"]), views: names(&["v"]), ..Default::default() },
        ] {
            assert_eq!(load_with(&db, &schema, &opt).await.unwrap_err().to_string(), no_tables);
        }
        let err = load_with(&db, "gqlgate_ut_missing", &Options::default()).await.unwrap_err();
        assert!(err.to_string().starts_with("schema \"gqlgate_ut_missing\" contains no exposable base tables"));

        // A view whose table is gone.
        db.exec("DROP TABLE b", &[]).await.unwrap();
        let err = load_with(&db, &schema, &opt).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)) && err.db_error().is_none());
        assert!(err.to_string().starts_with("view \"v\" has no columns (is it invalid?"), "{err}");
        load(&db, &schema).await;
    })
    .await;
}

#[tokio::test]
async fn columns_of_any_table() {
    with_db(&["CREATE TABLE people (Id INT, role TEXT)"], |db, schema| async move {
        let got = table_columns(&db, &schema, "people").await.unwrap();
        let got: Vec<(&str, &str)> = got.iter().map(|(name, ty)| (name.as_str(), ty.as_str())).collect();
        assert_eq!(got, [("Id", "int"), ("role", "text")]);
        assert!(table_columns(&db, &schema, "nope").await.unwrap().is_empty());
        assert!(table_columns(&db, "gqlgate_ut_missing", "people").await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn unreachable_database() {
    let db = Db::open_with(DbOptions::from_dsn("root@tcp(127.0.0.1:1)/").unwrap());
    let err = load_with(&db, "s", &Options::default()).await.unwrap_err();
    assert!(err.db_error().is_some());
    assert_eq!(err.to_string(), "list tables of schema \"s\": dial tcp 127.0.0.1:1: connect: connection refused");
    let err = table_columns(&db, "s", "t").await.unwrap_err().to_string();
    assert!(err.starts_with("introspect columns of s.t: dial tcp"), "{err}");
}

#[tokio::test]
async fn native_query_columns() {
    let ddl = [
        "CREATE TABLE t (
            id BIGINT UNSIGNED PRIMARY KEY, flag TINYINT(1) NOT NULL, price DECIMAL(10,2), whole DECIMAL(8,0),
            s VARCHAR(20), ci VARCHAR(20) COLLATE utf8mb4_general_ci, raw VARBINARY(4), body TEXT, doc JSON,
            at DATETIME(3), day DATE, kind ENUM('A','b'), f DOUBLE, `od``d` CHAR(2))",
        "INSERT INTO t (id, flag) VALUES (1, 1)",
    ];
    with_db(&ddl, |db, _| async move {
        let describe = async |sql: &str, args: &[Value]| {
            let cols = query_columns(&db, sql, args).await.map_err(|e| e.to_string())?;
            for (i, c) in cols.iter().enumerate() {
                assert_eq!(c.ordinal, i);
                assert!(c.nullable && !c.is_primary && !c.has_default);
            }
            let text = |c: &Column| format!("{} {} {} {}", c.name, c.data_type, c.column_type, c.collation);
            assert!(cols.iter().all(|c| c.charset.is_empty() == c.collation.is_empty()));
            Ok::<_, String>(cols.iter().map(|c| text(c).trim_end().to_owned()).collect::<Vec<_>>())
        };
        // A trailing line comment must not swallow the closing parenthesis.
        assert_eq!(
            describe("SELECT * FROM t WHERE id > ? -- all", &[1.into()]).await.unwrap(),
            [
                "id bigint bigint unsigned",
                "flag tinyint tinyint",
                "price decimal decimal(10,2)",
                "whole decimal decimal(8,0)",
                "s varchar varchar utf8mb4_bin",
                "ci varchar varchar utf8mb4_general_ci",
                "raw varbinary varbinary",
                "body text text utf8mb4_bin",
                "doc json json",
                "at datetime datetime",
                "day date date",
                "kind enum enum utf8mb4_bin",
                "f double double",
                "od`d char char utf8mb4_bin",
            ]
        );
        // Arguments are bound in both statements.
        assert_eq!(
            describe("SELECT COUNT(*) AS n, CONCAT(MAX(ci), ?) AS c FROM t WHERE s = ?", &["x".into(), "y".into()])
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(describe("SELECT NULL AS nothing", &[]).await.unwrap(), ["nothing varchar varchar"]);

        assert_eq!(
            describe("SELECT id, '' FROM t", &[]).await.unwrap_err(),
            "result column 2 has no name (give it an alias)"
        );
        let err = query_columns(&db, "SELECT nope FROM t", &[]).await.unwrap_err();
        assert_eq!(err.db_error().and_then(|e| e.code()), Some(1054));
        assert!(err.to_string().starts_with("Error 1054 (42S22): Unknown column 'nope'"), "{err}");
    })
    .await;
}
