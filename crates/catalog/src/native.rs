//! The result columns of native queries.

use std::collections::HashSet;

use gqlgate_config::quote;
use gqlgate_db::Db;
use gqlgate_graphql::Value;

use crate::model::Column;
use crate::{Error, load::text};

/// The alias a native query runs under as a derived table.
pub const NATIVE_ALIAS: &str = "__gqlgate_nq";

/// Marks a character column whose charset is still to be read.
const UNREAD: &str = "?";

/// Describes the result columns of a read-only query (a native query's SQL
/// with "?" placeholders) by running it as a derived table with LIMIT 0 and
/// the given placeholder values, then reading the column metadata. A second
/// LIMIT 0 query reads the collation and charset of character columns
/// (COLLATION() of a column is a property of its type, so a NULL-extended
/// outer-join row is enough).
///
/// The database reports a derived table's columns without reliable
/// nullability, so every column is nullable; the wire protocol carries no
/// display width either, so TINYINT(1) is reported as a plain TINYINT.
pub async fn query_columns(db: &Db, query: &str, args: &[Value]) -> Result<Vec<Column>, Error> {
    let rows = db.query(&format!("SELECT * FROM ({query}\n) AS `{NATIVE_ALIAS}` LIMIT 0"), args).await?;
    let mut cols = Vec::with_capacity(rows.columns.len());
    let mut seen = HashSet::new();
    for (i, meta) in rows.columns.iter().enumerate() {
        if meta.name.is_empty() {
            return Err(Error::Invalid(format!("result column {} has no name (give it an alias)", i + 1)));
        }
        if !seen.insert(meta.name.to_lowercase()) {
            return Err(Error::Invalid(format!(
                "result column {} appears twice (give each column a distinct alias)",
                quote(&meta.name)
            )));
        }
        cols.push(Column { ordinal: i, ..column_from_driver_type(&meta.name, meta.type_name, meta.decimal) });
    }
    read_collations(db, query, args, cols.iter_mut().filter(|c| c.charset == UNREAD).collect()).await?;
    Ok(cols)
}

async fn read_collations(db: &Db, query: &str, args: &[Value], cols: Vec<&mut Column>) -> Result<(), Error> {
    if cols.is_empty() {
        return Ok(());
    }
    let parts: Vec<String> = cols
        .iter()
        .map(|c| {
            let col = format!("`{NATIVE_ALIAS}`.`{}`", c.name.replace('`', "``"));
            format!("COLLATION({col}), CHARSET({col})")
        })
        .collect();
    // LIMIT 0 inside keeps the statement from being evaluated; the outer join
    // still yields one (NULL-extended) row to read from.
    let sql = format!(
        "SELECT {} FROM (SELECT 1) AS `__gqlgate_one` LEFT JOIN (SELECT * FROM ({query}\n) AS `__gqlgate_inner` LIMIT 0) AS `{NATIVE_ALIAS}` ON 1 = 0",
        parts.join(", ")
    );
    let context = "reading result column collations";
    let rows = db.query(&sql, args).await.map_err(Error::query(context))?;
    let row = rows.rows.first().ok_or_else(|| Error::Invalid(format!("{context}: no rows in result set")))?;
    for (c, pair) in cols.into_iter().zip(row.chunks(2)) {
        let read = |i: usize| match pair.get(i) {
            None | Some(Value::Null) => Ok(String::new()),
            _ => text(pair, i).map(|s| s.to_lowercase()),
        };
        (c.collation, c.charset) = (read(0)?, read(1)?);
        if c.collation == "binary" {
            c.collation.clear();
            c.charset.clear();
        }
    }
    Ok(())
}

/// Maps the type name of a result column ("BIGINT", "UNSIGNED INT",
/// "VARCHAR", "DECIMAL", ...; see [`gqlgate_db::ColumnMeta`]) to a column as
/// `information_schema` would describe it. Character columns get the charset
/// "?" (to be read separately); an unknown type keeps an empty `data_type`.
pub fn column_from_driver_type(name: &str, type_name: &str, decimal: Option<(i64, i64)>) -> Column {
    let lower = type_name.trim().to_lowercase();
    let (base, unsigned) = match lower.strip_prefix("unsigned ") {
        Some(rest) => (rest, true),
        None => (lower.as_str(), false),
    };
    let mut c = Column {
        name: name.into(),
        nullable: true,
        data_type: base.to_owned(),
        column_type: base.to_owned(),
        ..Default::default()
    };
    match (base, decimal) {
        ("decimal", Some((precision, scale))) if precision > 0 => {
            c.column_type = format!("decimal({precision},{scale})")
        }
        ("char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set", _) => {
            c.charset = UNREAD.to_owned();
        }
        // SELECT NULL AS x: no type at all; a nullable string is the most
        // honest reading (declare a type under columns: to change it).
        ("null", _) => (c.data_type, c.column_type) = ("varchar".to_owned(), "varchar".to_owned()),
        _ => {}
    }
    if unsigned {
        c.column_type.push_str(" unsigned");
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_column_from_driver_type() {
        for (db, decimal, data_type, column_type, charset) in [
            ("BIGINT", None, "bigint", "bigint", ""),
            ("UNSIGNED INT", None, "int", "int unsigned", ""),
            ("DECIMAL", Some((10, 2)), "decimal", "decimal(10,2)", ""),
            ("DECIMAL", Some((0, 0)), "decimal", "decimal", ""),
            ("DECIMAL", None, "decimal", "decimal", ""),
            ("DOUBLE", Some((i64::MAX, i64::MAX)), "double", "double", ""),
            ("VARCHAR", None, "varchar", "varchar", "?"),
            ("TEXT", None, "text", "text", "?"),
            ("JSON", None, "json", "json", ""),
            ("NULL", None, "varchar", "varchar", ""),
            ("", None, "", "", ""),
        ] {
            let c = column_from_driver_type("x", db, decimal);
            assert_eq!(
                (&*c.name, &*c.data_type, &*c.column_type, &*c.charset, c.nullable),
                ("x", data_type, column_type, charset, true),
                "{db}"
            );
        }
    }
}
