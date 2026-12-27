//! Native queries: the top-level `native_queries:` section turns a
//! parameterized, read-only SQL statement into a root query field.
//!
//! ```yaml
//! native_queries:
//!   posts_in_month:
//!     sql: |
//!       SELECT p.id, p.title, p.author_id, COUNT(c.id) AS comment_count
//!       FROM posts p LEFT JOIN comments c ON c.post_id = p.id
//!       WHERE YEAR(p.created_at) = :year AND MONTH(p.created_at) = :month
//!       GROUP BY p.id, p.title, p.author_id
//!     arguments:
//!       year: Int!                       # shorthand: just the type
//!       month: {type: Int!, description: "1-12"}
//!     columns:                           # optional per result column
//!       comment_count: BigInt!           # shorthand: just the type
//!       title: {name: headline, description: "Post title"}
//!     key: [id]                          # optional: adds a cursor connection
//!     relationships:
//!       author: {type: object, target: users, mapping: {author_id: id}}
//! roles:
//!   author:
//!     native_queries:
//!       posts_in_month:
//!         allow: true
//!         filter: "author_id = :jwt.sub"   # row filter over the result columns
//!         presets: {month: ":jwt.month"}   # argument presets (hidden from the client)
//! ```
//!
//! Every :name in the SQL must be a declared argument and is bound as a
//! parameter at request time (never spliced into the SQL text). Only a SELECT
//! (or WITH ... SELECT) statement is accepted; it runs wrapped as a derived
//! table, so the generated `where`, the role's row filter and the keyset
//! cursor apply on top of it.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::error::{ConfigError, bail};
use crate::filtering::{COLUMN_SCALAR_NAMES, bad_operator};
use crate::gofmt::quote;
use crate::subscriptions::SubscriptionPolling;
use crate::tables::{
    FieldConfig, RelationshipConfig, bad_key_column, is_logical_operator, valid_graphql_name, validate_relationships,
};
use crate::yaml::{yaml_shorthand, yaml_struct};

/// One entry of the top-level `native_queries:` section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeQuery {
    /// The statement: SELECT or WITH ... SELECT, with :name parameters.
    pub sql: String,
    /// Declares the :name parameters, keyed by name.
    pub arguments: BTreeMap<String, Option<NativeArgument>>,
    /// Overrides the introspected type, the GraphQL name, the description or
    /// the deprecation of result columns, keyed by column name.
    pub columns: BTreeMap<String, Option<NativeColumn>>,
    /// Result columns that identify one row; enables the cursor connection.
    /// It is not enforced.
    pub key: Vec<String>,
    /// The result object type's name (default: the query name).
    pub type_name: String,
    pub description: String,
    /// Renames / documents / deprecates the list field (default: the query
    /// name) and the connection field (default: `<name>_connection`).
    pub root_fields: NativeRootFields,
    /// Relationships from result rows to tables or views (type, target and
    /// mapping, as under `tables:`).
    pub relationships: BTreeMap<String, Option<RelationshipConfig>>,
    /// Overrides the polling interval of the query's subscription fields
    /// (kinds list and connection).
    pub subscriptions: Option<SubscriptionPolling>,
}

/// A native query's root fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeRootFields {
    pub list: Option<FieldConfig>,
    pub connection: Option<FieldConfig>,
}

/// Declares one argument. In YAML it is either the bare type ("Int!") or a
/// mapping {type, description}.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeArgument {
    pub r#type: String,
    pub description: String,
}

/// Configures one result column. In YAML it is either the bare type
/// ("BigInt!") or a mapping {type, name, description, deprecated}.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeColumn {
    /// Overrides the introspected GraphQL scalar; a trailing ! makes the
    /// field non-null (introspected columns are always nullable).
    pub r#type: String,
    pub name: String,
    pub description: String,
    pub deprecated: String,
}

yaml_struct!(NativeQuery, "config.NativeQuery" {
    "sql" => sql,
    "arguments" => arguments,
    "columns" => columns,
    "key" => key,
    "type_name" => type_name,
    "description" => description,
    "root_fields" => root_fields,
    "relationships" => relationships,
    "subscriptions" => subscriptions,
});
yaml_struct!(NativeRootFields, "config.NativeRootFields" { "list" => list, "connection" => connection });
yaml_shorthand!(NativeArgument, "config.NativeArgument", r#type {
    "type" => r#type,
    "description" => description,
});
yaml_shorthand!(NativeColumn, "config.NativeColumn", r#type {
    "type" => r#type,
    "name" => name,
    "description" => description,
    "deprecated" => deprecated,
});

/// The GraphQL scalars a native query argument may have.
pub const NATIVE_ARG_SCALARS: [&str; 8] =
    ["String", "Int", "BigInt", "Float", "Boolean", "Decimal", "Date", "DateTime"];

/// Splits a "Scalar" or "Scalar!" type into its name and whether it is
/// non-null.
pub fn parse_scalar_type(t: &str) -> (&str, bool) {
    let t = t.trim();
    match t.strip_suffix('!') {
        Some(name) => (name.trim(), true),
        None => (t, false),
    }
}

/// A compiled native query statement: the SQL text cut at every :name
/// parameter. [`NativeSql::render`] joins the pieces with "?" placeholders.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeSql {
    /// One more than `params`.
    segments: Vec<String>,
    /// The parameter names in order of appearance (a name used twice appears
    /// twice: each use is its own placeholder).
    pub params: Vec<String>,
}

impl NativeSql {
    /// The SQL with a "?" per parameter and the bound values in placeholder
    /// order, taken from `value` by name.
    pub fn render<V>(&self, mut value: impl FnMut(&str) -> V) -> (String, Vec<V>) {
        (self.segments.join("?"), self.params.iter().map(|p| value(p)).collect())
    }

    /// The distinct parameter names.
    pub fn param_set(&self) -> BTreeSet<&str> {
        self.params.iter().map(String::as_str).collect()
    }
}

/// Keywords that never belong in a read-only query used as a derived table:
/// data changes, locking reads, SELECT ... INTO and DDL. A word right after
/// "." is a qualified identifier, and INSERT( / REPLACE( are string functions,
/// so those are not matched.
const NATIVE_DENIED: [&str; 14] = [
    "INSERT", "UPDATE", "DELETE", "REPLACE", "INTO", "LOCK", "CREATE", "DROP", "ALTER", "GRANT", "REVOKE", "CALL",
    "LOAD", "RENAME",
];

/// Denied words that are also SQL functions when followed by "("
/// (`INSERT(str, pos, len, new)`, `REPLACE(str, from, to)`).
const NATIVE_FUNCS: [&str; 2] = ["INSERT", "REPLACE"];

/// Whether `s` is a usable :name parameter.
fn is_param_name(s: &str) -> bool {
    s.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Checks a native query statement and cuts it at its :name parameters. The
/// statement must start with SELECT or WITH (after comments, whitespace and
/// opening parentheses) and may not contain statement separators (one trailing
/// ; is dropped), "?" placeholders, := assignments, claim references (:jwt.x;
/// declare an argument and preset it per role instead) or the keywords of
/// writes, locking reads, SELECT ... INTO and DDL. Quoted strings, quoted
/// identifiers and comments are skipped, so a ':' or '?' inside them is just
/// text. Comments are removed from the statement (TiDB's `/*T! ... */`
/// executable comments with them), except optimizer hints (`/*+ ... */`),
/// which are kept verbatim; executable `/*! ... */` comments are rejected.
pub fn compile_native_sql(src: &str) -> Result<NativeSql, ConfigError> {
    let s = src.trim_end_matches(|c: char| c.is_ascii() && is_sql_space(c as u8));
    let s = s.strip_suffix(';').unwrap_or(s);
    if s.trim().is_empty() {
        bail!("sql is empty");
    }
    // Every cut below is next to an ASCII byte, so the slices are valid.
    let cut = |from: usize, to: usize| s.get(from..to).unwrap_or_default();
    let at = |i: usize| s.as_bytes().get(i).copied();
    let find = |from: usize, pat: &str| s.as_bytes().get(from..).and_then(|b| find_bytes(b, pat.as_bytes()));
    let ident_end = |mut j: usize| {
        while at(j).is_some_and(is_ident_byte) {
            j += 1;
        }
        j
    };

    let mut out = NativeSql::default();
    let mut seg = String::new();
    let mut first = false; // the first keyword was seen
    let mut prev_word = String::new(); // the previous keyword (FOR SHARE)
    let mut prev_dot = false; // the previous significant character was "."
    let mut i = 0;
    while let Some(c) = at(i) {
        if !first && matches!(c, b'\'' | b'"' | b'`' | b':') {
            bail!("only SELECT (or WITH … SELECT) statements are allowed");
        }
        match c {
            b'\'' | b'"' | b'`' => {
                let end = skip_quoted(s.as_bytes(), i)?;
                seg.push_str(cut(i, end));
                (i, prev_dot) = (end, false);
                continue;
            }
            b'#' | b'-' if c == b'#' || (at(i + 1) == Some(b'-') && at(i + 2).is_none_or(is_sql_space)) => {
                // A comment becomes a single space: the statement is wrapped
                // in parentheses, which a trailing line comment would swallow.
                seg.push(' ');
                i = find(i, "\n").map_or(s.len(), |n| i + n);
                continue;
            }
            b'/' if at(i + 1) == Some(b'*') => {
                let Some(len) = find(i + 2, "*/") else { bail!("unterminated /* comment") };
                let end = i + 2 + len + 2;
                match at(i + 2) {
                    Some(b'!') => bail!("executable comments (/*! … */) are not allowed"),
                    Some(b'+') => {
                        // An optimizer hint (/*+ USE_INDEX(...) */) is kept
                        // verbatim so it reaches TiDB; it holds no parameters
                        // or placeholders.
                        if cut(i + 3, end - 2).contains([';', '?']) {
                            bail!("optimizer hints (/*+ … */) may not contain ; or ?");
                        }
                        seg.push_str(cut(i, end));
                        prev_dot = false;
                    }
                    _ => seg.push(' '),
                }
                i = end;
                continue;
            }
            b';' => bail!("only one statement is allowed (found ;)"),
            b'?' => bail!("literal ? placeholders are not allowed; declare an argument and write :name"),
            b':' => {
                if at(i + 1) == Some(b'=') {
                    bail!(":= assignments are not allowed");
                }
                let end = ident_end(i + 1);
                let name = cut(i + 1, end);
                if !is_param_name(name) {
                    bail!("':' at offset {i} is not followed by a parameter name (write :name)");
                }
                if at(end) == Some(b'.') {
                    bail!(
                        ":{name}.… is not allowed: claims are not referenced in the SQL; declare an argument and preset it per role (roles.<role>.native_queries.<query>.presets)"
                    );
                }
                out.segments.push(std::mem::take(&mut seg));
                out.params.push(name.to_owned());
                (i, prev_dot) = (end, false);
                continue;
            }
            _ if is_ident_byte(c) && !c.is_ascii_digit() => {
                let end = ident_end(i);
                let word = upper(cut(i, end));
                if !first {
                    first = true;
                    if word != "SELECT" && word != "WITH" {
                        bail!("only SELECT (or WITH … SELECT) statements are allowed, not {word}");
                    }
                }
                if !prev_dot && (NATIVE_DENIED.contains(&word.as_str()) || (word == "SHARE" && prev_word == "FOR")) {
                    let mut k = end;
                    while at(k).is_some_and(is_sql_space) {
                        k += 1;
                    }
                    if !(NATIVE_FUNCS.contains(&word.as_str()) && at(k) == Some(b'(')) {
                        bail!("{word} is not allowed in a native query (read-only SELECT statements only)");
                    }
                }
                seg.push_str(cut(i, end));
                (i, prev_dot, prev_word) = (end, false, word);
                continue;
            }
            // leading parentheses: "(SELECT ...)" is a SELECT
            b'(' => {}
            _ if !first && !is_sql_space(c) => {
                bail!("only SELECT (or WITH … SELECT) statements are allowed");
            }
            _ => {}
        }
        if !is_sql_space(c) {
            prev_dot = c == b'.';
        }
        seg.push(char::from(c));
        i += 1;
    }
    if !first {
        bail!("only SELECT (or WITH … SELECT) statements are allowed");
    }
    out.segments.push(seg);
    Ok(out)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Uppercases character by character, so the length in characters stays the
/// same ("ß" stays "ß").
fn upper(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

/// The index just past the quoted section starting at `s[i]` (a string
/// literal or quoted identifier). Doubled quotes and, outside backticks,
/// backslash escapes stay inside.
fn skip_quoted(s: &[u8], i: usize) -> Result<usize, ConfigError> {
    let quote = s.get(i).copied();
    let mut j = i + 1;
    while let Some(c) = s.get(j).copied() {
        if c == b'\\' && quote != Some(b'`') {
            j += 1;
        } else if Some(c) == quote {
            if s.get(j + 1).copied() != quote {
                return Ok(j + 1);
            }
            j += 1;
        }
        j += 1;
    }
    bail!("unterminated string literal or quoted identifier")
}

fn is_ident_byte(c: u8) -> bool {
    c == b'_' || c == b'$' || c.is_ascii_alphanumeric() || c >= 0x80
}

fn is_sql_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b)
}

/// Whether `s` is a claim path: dot-separated words.
fn is_claim_path(s: &str) -> bool {
    s.split('.').all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
}

impl Config {
    /// Checks the native_queries section and every role's native_queries
    /// grants without the database. Whether the SQL runs, which columns it
    /// returns and whether key, columns and relationships fit them is checked
    /// against the database when the API is built.
    pub(crate) fn validate_native_queries(&self) -> Result<(), ConfigError> {
        for (name, nq) in &self.native_queries {
            let at = format!("native_queries.{name}");
            if !valid_graphql_name(name) {
                bail!("{at}: {} is not a valid GraphQL name", quote(name));
            }
            match nq {
                Some(nq) => nq.validate(&at)?,
                None => bail!("{at}: empty native query (sql is required)"),
            }
        }
        for (role_name, role) in &self.roles {
            for (query, perm) in role.iter().flat_map(|role| &role.native_queries) {
                let at = format!("role {}, native query {}", quote(role_name), quote(query));
                let Some(Some(nq)) = self.native_queries.get(query) else {
                    bail!("{at}: no such entry under native_queries");
                };
                let Some(perm) = perm else { continue };
                if !perm.check.is_empty() {
                    bail!("{at}: check applies to table writes only (use filter to restrict the rows)");
                }
                for (arg, value) in &perm.presets {
                    if !matches!(nq.arguments.get(arg), Some(Some(_))) {
                        bail!("{at}: preset {} is not a declared argument", quote(arg));
                    }
                    if value.strip_prefix(":jwt.").is_some_and(|path| !is_claim_path(path)) {
                        bail!("{at}: preset {} has an invalid claim path {}", quote(arg), quote(value));
                    }
                }
                let check = |ops: &[String], key: &str| -> Result<(), ConfigError> {
                    match bad_operator(ops) {
                        Some(o) => {
                            bail!("{at}, {key}: {} is not an operator name (operators look like _eq, _ilike)", quote(o))
                        }
                        None => Ok(()),
                    }
                };
                if let Some(ops) = &perm.filter_operators {
                    check(ops, "filter_operators")?;
                }
                for (col, ops) in perm.filterable_columns.iter().flat_map(|fc| &fc.ops) {
                    check(ops, &format!("filterable_columns.{col}"))?;
                }
            }
        }
        Ok(())
    }
}

impl NativeQuery {
    fn validate(&self, at: &str) -> Result<(), ConfigError> {
        let compiled = match compile_native_sql(&self.sql) {
            Ok(compiled) => compiled,
            Err(err) => bail!("{at}.sql: {err}"),
        };
        let used = compiled.param_set();
        for p in &used {
            if !matches!(self.arguments.get(*p), Some(Some(_))) {
                bail!("{at}.sql: parameter :{p} is not declared under arguments");
            }
        }
        for (name, arg) in &self.arguments {
            let aw = format!("{at}.arguments.{name}");
            if !valid_graphql_name(name) || !is_param_name(name) {
                bail!("{aw}: {} is not a valid argument name", quote(name));
            }
            if name == "jwt" {
                bail!("{aw}: the name jwt is reserved");
            }
            let Some(arg) = arg.as_ref().filter(|a| !a.r#type.is_empty()) else { bail!("{aw}: type is required") };
            if !NATIVE_ARG_SCALARS.contains(&parse_scalar_type(&arg.r#type).0) {
                bail!(
                    "{aw}: type {} is not supported (one of {}, with ! for required)",
                    quote(&arg.r#type),
                    NATIVE_ARG_SCALARS.join(", ")
                );
            }
            if !used.contains(name.as_str()) {
                bail!("{aw}: the argument is not used in the sql (reference it as :{name})");
            }
        }
        for (col, nc) in &self.columns {
            let Some(nc) = nc else { continue };
            let cw = format!("{at}.columns.{col}");
            if !nc.r#type.is_empty() && !COLUMN_SCALAR_NAMES.contains(&parse_scalar_type(&nc.r#type).0) {
                bail!(
                    "{cw}: type {} is not a known scalar (one of {}, with ! for non-null)",
                    quote(&nc.r#type),
                    COLUMN_SCALAR_NAMES.join(", ")
                );
            }
            if !nc.name.is_empty() && !valid_graphql_name(&nc.name) {
                bail!("{cw}: {} is not a valid GraphQL name", quote(&nc.name));
            }
            if is_logical_operator(&nc.name) {
                bail!(
                    "{cw}: {} is not a usable column field name (it is a logical operator of the where filter)",
                    quote(&nc.name)
                );
            }
        }
        if let Some(k) = bad_key_column(&self.key) {
            bail!("{at}.key: column {} is empty or listed twice", quote(k));
        }
        if !self.type_name.is_empty() && !valid_graphql_name(&self.type_name) {
            bail!("{at}.type_name {} is not a valid GraphQL name", quote(&self.type_name));
        }
        for (kind, fc) in [("list", &self.root_fields.list), ("connection", &self.root_fields.connection)] {
            let Some(fc) = fc else { continue };
            if !fc.name.is_empty() && !valid_graphql_name(&fc.name) {
                bail!("{at}.root_fields.{kind}: {} is not a valid GraphQL name", quote(&fc.name));
            }
            if !fc.json_type.is_empty() {
                bail!("{at}.root_fields.{kind}: json_type applies to table columns only");
            }
        }
        if self.root_fields.connection.is_some() && self.key.is_empty() {
            bail!("{at}.root_fields.connection: a connection needs key");
        }
        validate_relationships(at, &self.relationships, false)
    }
}
