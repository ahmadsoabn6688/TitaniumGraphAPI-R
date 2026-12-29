//! Checks the identity-table contract of `jwt.role_lookup` at startup, so a
//! mismatch with the signup service shows up early.

use std::collections::BTreeMap;

use gqlgate_catalog::table_columns;
use gqlgate_config::{RoleLookup, quote};
use gqlgate_db::Db;

use crate::error::{GateError, bail};

/// The SQL types of integer columns (`information_schema.columns.data_type`).
const INTEGER_TYPES: [&str; 6] = ["tinyint", "smallint", "mediumint", "int", "integer", "bigint"];

fn is_integer(cols: &BTreeMap<String, String>, col: &str) -> bool {
    cols.get(col).is_some_and(|ty| INTEGER_TYPES.contains(&ty.as_str()))
}

/// The table your signup service maintains must exist and carry the
/// configured id, role, active and (unless opted out with "")
/// username/password columns. Returns whether the id column is an integer
/// column, which only integer user ids can match.
pub(crate) async fn validate_role_lookup(db: &Db, rl: &RoleLookup) -> Result<bool, GateError> {
    let (schema, table) = (&rl.schema, &rl.table);
    let cols = table_columns(db, schema, table).await.map_err(GateError::new)?;
    if cols.is_empty() {
        bail!("jwt.role_lookup: identity table {schema}.{table} does not exist");
    }
    let required = [
        ("id_column", Some(&rl.id_column)),
        ("role_column", Some(&rl.role_column)),
        ("active_column", Some(&rl.active_column)),
        ("username_column", rl.username_column.as_ref()),
        ("password_column", rl.password_column.as_ref()),
    ];
    for (key, col) in required {
        let Some(col) = col.filter(|c| !c.is_empty()) else { continue };
        if !cols.contains_key(col.as_str()) {
            bail!(
                "jwt.role_lookup: table {schema}.{table} has no column {} (configured as {key}; set it to \"\" to skip this check if it does not apply)",
                quote(col)
            );
        }
    }
    Ok(is_integer(&cols, &rl.id_column))
}

/// The configured allowed-roles column, or the allowed-roles table and its
/// columns, must exist. The messages say "does not exist" so that startup
/// retries while a seeder is still creating them. Returns whether the id
/// column the user id is matched against is an integer column.
pub(crate) async fn validate_allowed_roles(db: &Db, rl: &RoleLookup) -> Result<bool, GateError> {
    let (at, what, schema, table, required) = match &rl.allowed_roles_table {
        Some(t) if rl.allowed_roles_column.is_empty() => (
            "jwt.role_lookup.allowed_roles_table",
            "table",
            &t.schema,
            &t.table,
            [("id_column", &t.id_column), ("role_column", &t.role_column)],
        ),
        _ => (
            "jwt.role_lookup",
            "identity table",
            &rl.schema,
            &rl.table,
            [("id_column", &rl.id_column), ("allowed_roles_column", &rl.allowed_roles_column)],
        ),
    };
    let cols = table_columns(db, schema, table).await.map_err(GateError::new)?;
    if cols.is_empty() {
        bail!("{at}: {what} {schema}.{table} does not exist");
    }
    for (key, col) in required {
        if !cols.contains_key(col.as_str()) {
            bail!("{at}: column {schema}.{table}.{col} (configured as {key}) does not exist");
        }
    }
    let (_, id_column) = required[0];
    Ok(is_integer(&cols, id_column))
}
