//! Every column type through both protocols. The expected values are what
//! go-sql-driver returns for the same tables.

mod support;

use gqlgate_db::{Db, Rows};
use gqlgate_graphql::value::Value;
use support::{single, with_db};

const CREATE: &str = "CREATE TABLE types (
 id int NOT NULL PRIMARY KEY,
 ti tinyint, tiu tinyint unsigned, b1 tinyint(1), si smallint, siu smallint unsigned,
 mi mediumint, miu mediumint unsigned, i int, iu int unsigned, bi bigint, biu bigint unsigned,
 y year, bt1 bit(1), bt9 bit(9), bt64 bit(64),
 d decimal(10,3), du decimal(65,30) unsigned, d0 decimal(5,0), f float, dbl double, f2 float(7,3),
 da date, dt datetime, dt6 datetime(6), ts timestamp NULL, ts3 timestamp(3) NULL,
 tm time, tm3 time(3), tm6 time(6),
 c char(5), vc varchar(20), vcgen varchar(20) COLLATE utf8mb4_general_ci, vcbin varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,
 vlat varchar(20) CHARACTER SET latin1, vasc varchar(20) CHARACTER SET ascii, vgbk varchar(20) CHARACTER SET gbk, vbinset varchar(20) CHARACTER SET binary,
 tt tinytext, tx text, mt mediumtext, lt longtext,
 e enum('a','b','é'), s set('x','y','z'),
 bin5 binary(5), vb varbinary(20), tb tinyblob, bl blob, mb mediumblob, lb longblob,
 j json, v3 vector(3), v vector
)";

const INSERT: [&str; 4] = [
    "INSERT INTO types VALUES (1, -128, 255, 1, -32768, 65535, -8388608, 16777215, -2147483648, 4294967295, -9223372036854775808, 18446744073709551615,
     2024, b'1', b'100000001', 0xffffffffffffffff, -1234567.891, 12345678901234567890123456789012345.123456789012345678901234567890, 12345, 1.1, 1.1, 1234.5678,
     '2024-02-29', '2024-02-29 01:02:03', '2024-02-29 01:02:03.000456', '2024-02-29 01:02:03', '2024-02-29 01:02:03.456',
     '-838:59:59', '10:11:12.5', '-00:00:01.000002', 'ab', 'é漢😀', 'Ünï', 'x', 'é', 'asc', '中文', 'raw', 'tiny', 'text', 'medium', 'long',
     'é', 'x,z', 'ab', 0x00ff10, 0xff, 0x0001, 0x02, 0x03, '{\"b\": 1.50, \"a\": [true, null, \"é\"]}', '[1,2.5,-3]', '[0.1]')",
    "INSERT INTO types (id) VALUES (2)",
    "INSERT INTO types (id, ti, biu, y, bt1, bt9, bt64, d, f, dbl, da, dt, dt6, ts, tm, tm3, tm6, c, e, s, bin5, vb, j) VALUES
     (3, 0, 9223372036854775807, 0, b'0', b'0', 0, 0, 3.4e38, 1e300, '0000-00-00', '0000-00-00 00:00:00', '0000-00-00 00:00:00', '0000-00-00 00:00:00', '00:00:00', '00:00:00', '24:00:00', '', '', '', '', '', 'null')",
    "INSERT INTO types (id, y, f, dbl, da, dt, dt6) VALUES (4, 1901, 16777217, 0.1, '2024-00-10', '2024-03-00 05:06:07', '0000-01-01 00:00:00.5')",
];

const ANY: i64 = i64::MAX;

fn s(v: &str) -> Value {
    Value::str(v)
}
fn b(v: &[u8]) -> Value {
    Value::Bytes(v.into())
}
fn i(v: i64) -> Value {
    Value::Int(v)
}
fn f(v: f64) -> Value {
    Value::Float(v)
}
fn date(v: &str) -> Value {
    Value::Date(v.parse().unwrap())
}
fn at(v: &str) -> Value {
    Value::DateTime(v.parse().unwrap())
}

/// Column, driver type name, precision and scale, value in row 1.
type ColumnCase = (&'static str, &'static str, Option<(i64, i64)>, Value);

fn columns() -> Vec<ColumnCase> {
    vec![
        ("id", "INT", None, i(1)),
        ("ti", "TINYINT", None, i(-128)),
        ("tiu", "UNSIGNED TINYINT", None, i(255)),
        ("b1", "TINYINT", None, i(1)),
        ("si", "SMALLINT", None, i(-32768)),
        ("siu", "UNSIGNED SMALLINT", None, i(65535)),
        ("mi", "MEDIUMINT", None, i(-8388608)),
        ("miu", "UNSIGNED MEDIUMINT", None, i(16777215)),
        ("i", "INT", None, i(-2147483648)),
        ("iu", "UNSIGNED INT", None, i(4294967295)),
        ("bi", "BIGINT", None, i(i64::MIN)),
        ("biu", "UNSIGNED BIGINT", None, Value::UInt(u64::MAX)),
        ("y", "YEAR", None, i(2024)),
        ("bt1", "BIT", None, b(&[1])),
        ("bt9", "BIT", None, b(&[1, 1])),
        ("bt64", "BIT", None, b(&[0xff; 8])),
        ("d", "DECIMAL", Some((10, 3)), s("-1234567.891")),
        ("du", "DECIMAL", Some((65, 30)), s("12345678901234567890123456789012345.123456789012345678901234567890")),
        ("d0", "DECIMAL", Some((5, 0)), s("12345")),
        ("f", "FLOAT", Some((ANY, ANY)), f(1.1f32.into())),
        ("dbl", "DOUBLE", Some((ANY, ANY)), f(1.1)),
        ("f2", "FLOAT", Some((ANY, 3)), f(1234.568f32.into())),
        ("da", "DATE", None, date("2024-02-29")),
        ("dt", "DATETIME", Some((0, 0)), at("2024-02-29T01:02:03")),
        ("dt6", "DATETIME", Some((6, 6)), at("2024-02-29T01:02:03.000456")),
        ("ts", "TIMESTAMP", Some((0, 0)), at("2024-02-29T01:02:03")),
        ("ts3", "TIMESTAMP", Some((3, 3)), at("2024-02-29T01:02:03.456")),
        ("tm", "TIME", Some((0, 0)), s("-838:59:59")),
        ("tm3", "TIME", Some((3, 3)), s("10:11:12.500")),
        ("tm6", "TIME", Some((6, 6)), s("-00:00:01.000002")),
        ("c", "CHAR", None, s("ab")),
        ("vc", "VARCHAR", None, s("é漢😀")),
        ("vcgen", "VARCHAR", None, s("Ünï")),
        ("vcbin", "VARCHAR", None, s("x")),
        ("vlat", "VARCHAR", None, s("é")),
        ("vasc", "VARCHAR", None, s("asc")),
        ("vgbk", "VARCHAR", None, s("中文")),
        ("vbinset", "VARBINARY", None, b(b"raw")),
        ("tt", "TEXT", None, s("tiny")),
        ("tx", "TEXT", None, s("text")),
        ("mt", "TEXT", None, s("medium")),
        ("lt", "TEXT", None, s("long")),
        ("e", "ENUM", None, s("é")),
        ("s", "SET", None, s("x,z")),
        ("bin5", "BINARY", None, b(b"ab\0\0\0")),
        ("vb", "VARBINARY", None, b(&[0, 0xff, 0x10])),
        ("tb", "BLOB", None, b(&[0xff])),
        ("bl", "BLOB", None, b(&[0, 1])),
        ("mb", "BLOB", None, b(&[2])),
        ("lb", "BLOB", None, b(&[3])),
        ("j", "JSON", None, s(r#"{"a": [true, null, "é"], "b": 1.5}"#)),
        // TiDB announces vectors as LONGTEXT.
        ("v3", "LONGTEXT", None, s("[1,2.5,-3]")),
        ("v", "LONGTEXT", None, s("[0.1]")),
    ]
}

/// The columns that are not null in a row, with their values.
fn check_row(rows: &Rows, row: usize, want: &[(&str, Value)]) {
    for (meta, value) in rows.columns.iter().zip(&rows.rows[row]) {
        let want = want.iter().find(|(n, _)| *n == &*meta.name).map_or(Value::Null, |(_, v)| v.clone());
        assert_eq!(*value, want, "row {row}, column {}", meta.name);
    }
}

async fn both_protocols(db: &Db, sql: &str) -> [Rows; 2] {
    let text = db.query(sql, &[]).await.unwrap();
    let binary = db.query(&format!("SELECT * FROM ({sql}) AS q WHERE 1 = ?"), &[i(1)]).await.unwrap();
    [text, binary]
}

#[tokio::test]
async fn column_types() {
    with_db("sql_mode=''", |t| async move {
        let db = t.open(|_| {});
        db.exec(CREATE, &[]).await.unwrap();
        for sql in INSERT {
            assert_eq!(db.exec(sql, &[]).await.unwrap().affected, 1);
        }
        let columns = columns();
        for rows in [
            db.query("SELECT * FROM types ORDER BY id", &[]).await.unwrap(),
            db.query("SELECT * FROM types WHERE id > ? ORDER BY id", &[i(0)]).await.unwrap(),
        ] {
            assert_eq!(rows.columns.len(), columns.len());
            for (meta, (name, type_name, decimal, _)) in rows.columns.iter().zip(&columns) {
                assert_eq!((&*meta.name, meta.type_name, meta.decimal), (*name, *type_name, *decimal));
                assert_eq!(meta.nullable, Some(*name != "id"), "{name}");
            }
            assert_eq!(rows.rows.len(), 4);
            check_row(&rows, 0, &columns.iter().map(|(n, _, _, v)| (*n, v.clone())).collect::<Vec<_>>());
            check_row(&rows, 1, &[("id", i(2))]);
            let zero = at("0001-01-01T00:00:00");
            check_row(
                &rows,
                2,
                &[
                    ("id", i(3)),
                    ("ti", i(0)),
                    ("biu", i(i64::MAX)),
                    ("y", i(0)),
                    ("bt1", b(&[0])),
                    ("bt9", b(&[0, 0])),
                    ("bt64", b(&[0; 8])),
                    ("d", s("0.000")),
                    ("f", f(3.4e38f32.into())),
                    ("dbl", f(1e300)),
                    ("da", date("0001-01-01")),
                    ("dt", zero.clone()),
                    ("dt6", zero.clone()),
                    ("ts", zero),
                    ("tm", s("00:00:00")),
                    ("tm3", s("00:00:00.000")),
                    ("tm6", s("24:00:00.000000")),
                    ("c", s("")),
                    ("e", s("")),
                    ("s", s("")),
                    ("bin5", b(&[0; 5])),
                    ("vb", b(&[])),
                    ("j", s("null")),
                ],
            );
            check_row(
                &rows,
                3,
                &[
                    ("id", i(4)),
                    ("y", i(1901)),
                    ("f", f(16777216.0)),
                    ("dbl", f(0.1)),
                    ("da", date("2023-12-10")),
                    ("dt", at("2024-02-29T05:06:07")),
                    ("dt6", at("0000-01-01T00:00:00.5")),
                ],
            );
        }
        // A result without rows still describes its columns.
        let empty = db.query("SELECT id, vc FROM types LIMIT 0", &[]).await.unwrap();
        assert_eq!((empty.columns.len(), empty.rows.len()), (2, 0));
        let empty = db.query("SELECT id, vc FROM types WHERE id < ?", &[i(0)]).await.unwrap();
        assert_eq!((empty.columns.len(), empty.rows.len()), (2, 0));
    })
    .await;
}

#[tokio::test]
async fn expressions() {
    with_db("sql_mode=''", |t| async move {
        let db = t.open(|_| {});
        db.exec(CREATE, &[]).await.unwrap();
        db.exec(INSERT[0], &[]).await.unwrap();
        let json = r#"{"a": [true, null, "é"], "b": 1.5}"#;
        let cases: Vec<(&str, &str, Value)> = vec![
            ("SUM(i)", "DECIMAL", s("-2147483648")),
            ("SUM(f)", "DOUBLE", f(1.100000023841858)),
            ("SUM(biu)", "DECIMAL", s("18446744073709551615")),
            ("MAX(biu)", "UNSIGNED BIGINT", Value::UInt(u64::MAX)),
            ("COUNT(*)", "BIGINT", i(1)),
            ("AVG(i)", "DECIMAL", s("-2147483648.0000")),
            ("AVG(d)", "DECIMAL", s("-1234567.8910000")),
            ("MAX(da)", "DATE", date("2024-02-29")),
            ("MAX(dt6)", "DATETIME", at("2024-02-29T01:02:03.000456")),
            ("MIN(tm3)", "TIME", s("10:11:12.500")),
            ("MAX(vc)", "VARCHAR", s("é漢😀")),
            ("MAX(j)", "JSON", s(json)),
            ("GROUP_CONCAT(vc)", "VARCHAR", s("é漢😀")),
            ("JSON_ARRAYAGG(id)", "JSON", s("[1]")),
            ("WEIGHT_STRING(MAX(vc))", "VARBINARY", b("é漢😀".as_bytes())),
            ("NULL", "NULL", Value::Null),
            ("1 + 1", "BIGINT", i(2)),
            ("1.5", "DECIMAL", s("1.5")),
            ("'lit'", "VARCHAR", s("lit")),
            ("1 = 1", "BIGINT", i(1)),
            ("CAST('a' AS BINARY)", "VARBINARY", b(b"a")),
            ("CAST(1 AS UNSIGNED)", "UNSIGNED BIGINT", i(1)),
            ("CAST(1.5 AS FLOAT)", "FLOAT", f(1.5)),
            ("JSON_EXTRACT(MAX(j), '$.a')", "JSON", s(r#"[true, null, "é"]"#)),
            ("TIMEDIFF('10:00:00.5', '09:00:00')", "TIME", s("01:00:00.5")),
            ("CONCAT(MAX(vb), 'z')", "VARBINARY", b(b"\x00\xff\x10z")),
            ("UNHEX('6162')", "VARBINARY", b(b"ab")),
            ("VEC_L2_DISTANCE('[1,2]', '[2,3]')", "DOUBLE", f(std::f64::consts::SQRT_2)),
        ];
        let list: Vec<String> = cases.iter().enumerate().map(|(n, (e, ..))| format!("{e} AS c{n}")).collect();
        for rows in both_protocols(&db, &format!("SELECT {} FROM types", list.join(", "))).await {
            for ((expr, type_name, want), (meta, got)) in cases.iter().zip(rows.columns.iter().zip(&rows.rows[0])) {
                assert_eq!((got, meta.type_name), (want, *type_name), "{expr}");
            }
        }
        // NOT NULL is reported where the server knows it.
        let rows = db.query("SELECT COUNT(*), MAX(id) FROM types", &[]).await.unwrap();
        assert_eq!((rows.columns[0].nullable, rows.columns[1].nullable), (Some(false), Some(true)));
    })
    .await;
}

#[tokio::test]
async fn arguments() {
    with_db("", |t| async move {
        let db = t.open(|_| {});
        let args = [
            i(-1),
            Value::UInt(1 << 63),
            f(1.5),
            Value::Bool(true),
            s("é"),
            b(&[0xff]),
            at("2024-01-02T03:04:05.000006"),
            date("2024-01-02"),
            s(""),
            Value::Null,
        ];
        let rows = db.query("SELECT ?, ?, ?, ?, ?, HEX(?), ?, ?, ?, ?", &args).await.unwrap();
        let want = [
            i(-1),
            Value::UInt(1 << 63),
            f(1.5),
            i(1),
            s("é"),
            s("FF"),
            s("2024-01-02 03:04:05.000006"),
            s("2024-01-02"),
            s(""),
            Value::Null,
        ];
        assert_eq!(rows.rows[0], want);

        // Written and read back through columns.
        db.exec(
            "CREATE TABLE a (biu bigint unsigned, bi bigint, dbl double, f float, b tinyint(1), vc varchar(9), vb varbinary(9),
             dt datetime(6), da date, tm time(1), d decimal(20,5), j json, e enum('p','q'), v vector(2))",
            &[],
        )
        .await
        .unwrap();
        let sql = format!("INSERT INTO a VALUES ({})", vec!["?"; 14].join(", "));
        let args = [
            Value::UInt(u64::MAX),
            i(i64::MIN),
            f(0.1),
            f(0.1),
            Value::Bool(false),
            s("a'\\\"\0"),
            b(&[0, 0xff, 0x27]),
            at("2024-01-02T03:04:05.123456"),
            date("1999-12-31"),
            s("-01:02:03.4"),
            s("123456789012345.12345"),
            s("{\"k\": [1]}"),
            s("q"),
            s("[1,2]"),
        ];
        assert_eq!(db.exec(&sql, &args).await.unwrap().affected, 1);
        let mut want = args.to_vec();
        want[3] = f(0.1f32.into());
        want[4] = i(0);
        for rows in both_protocols(&db, "SELECT * FROM a").await {
            assert_eq!(rows.rows, [want.clone()]);
        }
        let nulls = vec![Value::Null; 14];
        db.exec(&sql, &nulls).await.unwrap();
        assert_eq!(single(db.query("SELECT COUNT(*) FROM a WHERE biu IS NULL AND v IS NULL", &[]).await), i(1));

        // Time arguments compare as times.
        let hit = "SELECT COUNT(*) FROM a WHERE dt = ? AND da = ? AND dt > ?";
        let args = [at("2024-01-02T03:04:05.123456"), date("1999-12-31"), date("2024-01-02")];
        assert_eq!(single(db.query(hit, &args).await), i(1));
    })
    .await;
}

#[tokio::test]
async fn large_values() {
    with_db("", |t| async move {
        let db = t.open(|_| {});
        // Above 16 MiB an argument no longer fits one packet.
        let big = "x".repeat(20 << 20);
        let rows = db.query("SELECT LENGTH(?), ?", &[s(&big), s("é")]).await.unwrap();
        assert_eq!(rows.rows[0], [i(20 << 20), s("é")]);
        // The same for a row.
        let rows = db.query("SELECT REPEAT('ab', ?), REPEAT('c', ?)", &[i(5 << 20), i(10 << 20)]).await.unwrap();
        let lengths: Vec<_> = rows.rows[0].iter().map(|v| v.as_str().map(str::len)).collect();
        assert_eq!(lengths, [Some(10 << 20), Some(10 << 20)]);

        let small = t.open(|o| o.max_allowed_packet = 1024);
        let err = small.query(&format!("SELECT '{}'", "x".repeat(1024)), &[]).await.unwrap_err();
        assert_eq!(err.to_string(), "packet for query is too large. Try adjusting the `Config.MaxAllowedPacket`");
        assert_eq!(single(small.query("SELECT LENGTH(?)", &[s(&"x".repeat(9000))]).await), i(9000));
    })
    .await;
}

#[tokio::test]
async fn time_zone() {
    with_db("loc=Asia%2FTokyo&time_zone=%27%2B09:00%27", |t| async move {
        let db = t.open(|_| {});
        db.exec("CREATE TABLE z (dt datetime(3), ts timestamp(3), da date)", &[]).await.unwrap();
        let utc = at("2024-01-01T20:00:00.5");
        db.exec("INSERT INTO z VALUES (?, ?, ?)", &[utc.clone(), utc.clone(), date("2024-01-02")]).await.unwrap();
        assert_eq!(single(db.query("SELECT CAST(dt AS CHAR) FROM z", &[]).await), s("2024-01-02 05:00:00.500"));
        for rows in both_protocols(&db, "SELECT * FROM z").await {
            assert_eq!(rows.rows, [[utc.clone(), utc.clone(), date("2024-01-02")]]);
        }
        // The server agrees on the instant.
        assert_eq!(single(db.query("SELECT CAST(UNIX_TIMESTAMP(ts) AS SIGNED) FROM z", &[]).await), i(1_704_139_201));
    })
    .await;
}
