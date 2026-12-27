//! Checks the identity-table contract of `jwt.role_lookup` at startup, so a
//! mismatch with the signup service shows up early.

use gqlgate_catalog::table_columns;
use gqlgate_config::{RoleLookup, quote};
use gqlgate_db::Db;

use crate::error::{GateError, bail};

/// The table your signup service maintains must exist and carry the
/// configured id, role and (unless opted out with "") username/password
/// columns.
pub(crate) async fn validate_role_lookup(db: &Db, rl: &RoleLookup) -> Result<(), GateError> {
    let (schema, table) = (&rl.schema, &rl.table);
    let cols = table_columns(db, schema, table).await.map_err(GateError::new)?;
    if cols.is_empty() {
        bail!("jwt.role_lookup: identity table {schema}.{table} does not exist");
    }
    let required = [
        ("id_column", Some(&rl.id_column)),
        ("role_column", Some(&rl.role_column)),
        ("username_column", rl.username_column.as_ref()),
        ("password_column", rl.password_column.as_ref()),
    ];
    for (key, col) in required {
        let Some(col) = col.filter(|c| !c.is_empty()) else { continue };
        if !cols.contains(col.as_str()) {
            bail!(
                "jwt.role_lookup: table {schema}.{table} has no column {} (configured as {key}; set it to \"\" to skip this check if it does not apply)",
                quote(col)
            );
        }
    }
    Ok(())
}

/// The configured allowed-roles column, or the allowed-roles table and its
/// columns, must exist. The messages say "does not exist" so that startup
/// retries while a seeder is still creating them.
pub(crate) async fn validate_allowed_roles(db: &Db, rl: &RoleLookup) -> Result<(), GateError> {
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
        if !cols.contains(col.as_str()) {
            bail!("{at}: column {schema}.{table}.{col} (configured as {key}) does not exist");
        }
    }
    Ok(())
}
