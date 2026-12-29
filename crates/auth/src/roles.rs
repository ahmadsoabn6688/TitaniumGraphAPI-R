//! Where a verified caller's roles come from: token claims or the identity
//! tables of the database.

use std::sync::Arc;

use async_trait::async_trait;
use gqlgate_config::{RoleLookup, quote};
use gqlgate_db::Db;
use gqlgate_graphql::exec::parse_json;
use gqlgate_graphql::gofmt::format_value;
use gqlgate_graphql::{Map, Value};
use gqlgate_rbac::lookup_claim;

use crate::cache::LookupCache;

/// Turns verified JWT claims into a role name.
#[async_trait]
pub trait RoleResolver: Send + Sync {
    /// An error rejects the request with status 403 and this text.
    async fn resolve(&self, claims: &Map) -> Result<String, String>;

    /// Checks, before [`resolve`](Self::resolve), that the claims name a
    /// user the way the resolver needs; an error rejects the request with
    /// status 401, like an invalid token. The default accepts any claims.
    fn check_subject(&self, _claims: &Map) -> Result<(), String> {
        Ok(())
    }
}

/// Lists the roles a verified caller may select with the role header (its
/// default role is always allowed besides these).
#[async_trait]
pub trait AllowedRoles: Send + Sync {
    /// An error rejects the request with status 403 and this text.
    async fn allowed_roles(&self, claims: &Map) -> Result<Arc<[String]>, String>;
}

fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Reads `column` of the rows whose `id_column` is the bound user id and,
/// unless `active_column` is "", whose `active_column` is true: an inactive
/// user is then found nowhere, exactly like an unknown one. IS TRUE is false
/// for 0 and NULL.
fn select(column: &str, schema: &str, table: &str, id_column: &str, active_column: &str, limit: usize) -> String {
    let active = match active_column {
        "" => String::new(),
        c => format!(" AND {} IS TRUE", quote_ident(c)),
    };
    format!(
        "SELECT {} FROM {}.{} WHERE {} = ?{active} LIMIT {limit}",
        quote_ident(column),
        quote_ident(schema),
        quote_ident(table),
        quote_ident(id_column)
    )
}

/// The user id of a token, as used for identity-table lookups.
#[derive(Debug, PartialEq)]
struct UserId {
    /// Bound as a SQL parameter.
    value: Value,
    /// How messages show it.
    text: String,
    cache_key: String,
}

/// The user id of a token. `integer`: the id column is an integer column,
/// so the claim must be an integer (see [`integer_id`]).
fn user_id(claims: &Map, id_claim: &str, integer: bool) -> Result<UserId, String> {
    let Some(value) = lookup_claim(claims, id_claim) else {
        return Err(format!("token has no {} claim to look the role up with", quote(id_claim)));
    };
    if integer {
        let value = integer_id(value).ok_or_else(|| not_an_integer(id_claim))?;
        let text = format_value(&value);
        return Ok(UserId { cache_key: format!("n{text}"), value, text });
    }
    let (value, text) = match value {
        Value::Str(s) if s.is_empty() => return Err(format!("token claim {} is empty", quote(id_claim))),
        // Integral ids bind cleaner as ints, however the token spells them
        // (`1.0`, `1e3`).
        Value::Float(f) if integral(*f).is_some() => (Value::Int(*f as i64), (*f as i64).to_string()),
        Value::Str(_) | Value::Int(_) | Value::UInt(_) | Value::Float(_) => (value.clone(), format_value(value)),
        _ => return Err(format!("token claim {} must be a string or number", quote(id_claim))),
    };
    // The database may match "01" and 1 to different rows, so a string and a
    // number of the same text are different ids.
    let kind = if matches!(value, Value::Str(_)) { 's' } else { 'n' };
    Ok(UserId { cache_key: format!("{kind}{text}"), value, text })
}

/// The integer a user id claim stands for, matched against an integer id
/// column: a JSON integer (also spelled `7.0` or `7e0`) or a string of
/// decimal digits. Anything else is refused rather than bound as a string,
/// because the database would cast it: "1 OR 1=1" and "1abc" both find user
/// 1, "" and "x" user 0.
fn integer_id(v: &Value) -> Option<Value> {
    match v {
        Value::Int(_) | Value::UInt(_) => Some(v.clone()),
        Value::Float(f) => integral(*f).map(Value::Int),
        Value::Str(s) => {
            let digits = s.strip_prefix('-').unwrap_or(s);
            if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            s.parse().map(Value::Int).ok().or_else(|| s.parse().map(Value::UInt).ok())
        }
        _ => None,
    }
}

/// A float without a fraction that fits an i64. -2^63 and 2^63 are exact, the
/// latter being the first value that does not fit.
fn integral(f: f64) -> Option<i64> {
    (f.trunc() == f && (-(2f64.powi(63))..2f64.powi(63)).contains(&f)).then_some(f as i64)
}

fn not_an_integer(id_claim: &str) -> String {
    format!("token claim {} must be an integer user id", quote(id_claim))
}

/// The message of a failed identity lookup. The database error itself can
/// name the schema and its columns, so it goes to the log only.
fn lookup_failed(what: &str, err: &gqlgate_db::DbError) -> String {
    tracing::error!(err = %err, "{what} failed");
    format!("{what} failed")
}

/// The text of a role column; `None` for NULL.
fn column_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        v => Some(format_value(v)),
    }
}

/// Reads the role from the configured identity table: the token's id claim is
/// matched against the id column and the role column's value becomes the
/// caller's role, unless the active column says the user is deactivated.
/// `role_lookup.cache_seconds` caches the result.
pub struct DbRoleResolver {
    db: Db,
    query: String,
    id_claim: String,
    integer_id: bool,
    cache: LookupCache<String>,
}

impl DbRoleResolver {
    /// `integer_id`: the id column is an integer column (the catalog says
    /// so), which makes the id claim an integer or a string of digits.
    pub fn new(db: Db, cfg: &RoleLookup, integer_id: bool) -> Self {
        Self {
            db,
            query: select(&cfg.role_column, &cfg.schema, &cfg.table, &cfg.id_column, &cfg.active_column, 1),
            id_claim: cfg.id_claim.clone(),
            integer_id,
            cache: LookupCache::new(cfg.cache_seconds),
        }
    }

    async fn lookup(&self, id: &UserId) -> Result<String, String> {
        let rows = self
            .db
            .query(&self.query, std::slice::from_ref(&id.value))
            .await
            .map_err(|e| lookup_failed("role lookup", &e))?;
        let Some(role) = rows.rows.first().and_then(|r| r.first()) else {
            return Err(no_identity(&self.id_claim, id));
        };
        column_text(role)
            .filter(|role| !role.is_empty())
            .ok_or_else(|| format!("identity {} has no role assigned", quote(&id.text)))
    }
}

fn no_identity(id_claim: &str, id: &UserId) -> String {
    format!("no identity found for token {id_claim} {}", quote(&id.text))
}

#[async_trait]
impl RoleResolver for DbRoleResolver {
    async fn resolve(&self, claims: &Map) -> Result<String, String> {
        let id = user_id(claims, &self.id_claim, self.integer_id)?;
        self.cache.get_or(&id.cache_key, self.lookup(&id)).await
    }

    /// A malformed integer id is a bad token, not a forbidden role. A missing
    /// claim is left to `resolve`.
    fn check_subject(&self, claims: &Map) -> Result<(), String> {
        match lookup_claim(claims, &self.id_claim) {
            Some(v) if self.integer_id && integer_id(v).is_none() => Err(not_an_integer(&self.id_claim)),
            _ => Ok(()),
        }
    }
}

/// Reads the allowed roles from a claim (a dot path): a JSON array of role
/// names, or one string of comma-separated names. A missing claim allows no
/// extra role.
pub struct ClaimAllowedRoles {
    path: String,
}

impl ClaimAllowedRoles {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    fn read(&self, claims: &Map) -> Result<Vec<String>, String> {
        match lookup_claim(claims, &self.path) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Str(s)) => Ok(split_role_list(s)),
            Some(Value::List(l)) => l
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<_>>()
                .ok_or_else(|| format!("token claim {} must list role names as strings", quote(&self.path))),
            Some(_) => Err(format!(
                "token claim {} must be an array of role names or a comma-separated string",
                quote(&self.path)
            )),
        }
    }
}

#[async_trait]
impl AllowedRoles for ClaimAllowedRoles {
    async fn allowed_roles(&self, claims: &Map) -> Result<Arc<[String]>, String> {
        self.read(claims).map(Into::into)
    }
}

/// Splits "a, b,c" into its non-empty, trimmed names.
fn split_role_list(s: &str) -> Vec<String> {
    s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

/// Decodes the value of an allowed-roles column: a JSON array of role names,
/// or a comma-separated string. Empty means no extra role.
pub fn parse_role_list(raw: &str) -> Result<Vec<String>, String> {
    let raw = raw.trim();
    if !raw.starts_with('[') {
        return Ok(split_role_list(raw));
    }
    let names: Option<Vec<String>> = match parse_json(raw.as_bytes()) {
        Ok(Value::List(l)) => l.iter().filter(|v| !v.is_null()).map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => None,
    };
    names.ok_or_else(|| "allowed roles column is not a JSON array of role names".to_owned())
}

/// Bounds the rows an allowed-roles table lookup reads.
const MAX_ALLOWED_ROLES: usize = 1000;

/// Reads the allowed roles from the identity database: either
/// `role_lookup.allowed_roles_column` of the identity table, or one row per
/// role in `role_lookup.allowed_roles_table`. `role_lookup.cache_seconds`
/// caches the result.
pub struct DbAllowedRoles {
    db: Db,
    query: String,
    /// One row whose column lists the roles, as opposed to one row per role.
    single_row: bool,
    id_claim: String,
    integer_id: bool,
    cache: LookupCache<Arc<[String]>>,
}

impl DbAllowedRoles {
    /// `integer_id`: the id column matched (of the identity table, or of the
    /// allowed-roles table) is an integer column.
    pub fn new(db: Db, cfg: &RoleLookup, integer_id: bool) -> Self {
        let (single_row, query) = match &cfg.allowed_roles_table {
            Some(t) if cfg.allowed_roles_column.is_empty() => {
                (false, select(&t.role_column, &t.schema, &t.table, &t.id_column, "", MAX_ALLOWED_ROLES))
            }
            _ => (
                true,
                select(&cfg.allowed_roles_column, &cfg.schema, &cfg.table, &cfg.id_column, &cfg.active_column, 1),
            ),
        };
        let (id_claim, cache) = (cfg.id_claim.clone(), LookupCache::new(cfg.cache_seconds));
        Self { db, query, single_row, id_claim, integer_id, cache }
    }

    async fn lookup(&self, id: &UserId) -> Result<Arc<[String]>, String> {
        let rows = self
            .db
            .query(&self.query, std::slice::from_ref(&id.value))
            .await
            .map_err(|e| lookup_failed("allowed roles lookup", &e))?;
        let mut names = rows.rows.iter().filter_map(|r| r.first()).map(column_text);
        if self.single_row {
            let list = names.next().ok_or_else(|| no_identity(&self.id_claim, id))?;
            return parse_role_list(&list.unwrap_or_default()).map(Into::into);
        }
        Ok(names.flatten().filter(|name| !name.is_empty()).collect())
    }
}

#[async_trait]
impl AllowedRoles for DbAllowedRoles {
    async fn allowed_roles(&self, claims: &Map) -> Result<Arc<[String]>, String> {
        let id = user_id(claims, &self.id_claim, self.integer_id)?;
        self.cache.get_or(&id.cache_key, self.lookup(&id)).await
    }
}

#[cfg(test)]
#[path = "roles_tests.rs"]
mod tests;
