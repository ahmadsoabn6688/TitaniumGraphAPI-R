//! Typed JSON columns: the top-level `json_types:` section declares named
//! object shapes, and a JSON column opts in to one under `tables:`.
//!
//! ```yaml
//! json_types:
//!   UserMetadata:
//!     description: "Profile data kept as JSON."
//!     fields:
//!       tier: String                     # shorthand: just the type
//!       tags: "[String]"                 # a list
//!       address: Address                 # another declared type
//!       zip: {type: String, key: "zip-code", description: "Postal code"}
//!   Address:
//!     fields:
//!       city: String
//!       lines: "[String]"
//! tables:
//!   users:
//!     columns:
//!       metadata: {json_type: UserMetadata}  # or "[Address]" for an array of objects
//! ```
//!
//! A field type is one of the scalars String, Int, Float, Boolean or JSON (an
//! opaque sub-document), the name of another declared type, or a list of
//! either in brackets (`[Address]`, `[[Int]]`). Every declared field is
//! nullable: the database does not enforce the shape, so a missing key reads
//! as null and a value of the wrong type reads as null with an error.

use std::collections::BTreeMap;

use crate::config::Config;
use crate::error::{ConfigError, bail};
use crate::gofmt::quote;
use crate::tables::valid_graphql_name;
use crate::yaml::{yaml_shorthand, yaml_struct};

/// One entry of `json_types`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JsonType {
    pub description: String,
    /// Maps GraphQL field names to their declaration.
    pub fields: BTreeMap<String, Option<JsonField>>,
}

/// One field of a declared JSON type. In YAML it is either the bare type or a
/// mapping {type, key, description, deprecated}.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JsonField {
    /// A scalar, a declared json_types name, or a [list] of either.
    pub r#type: String,
    /// The JSON object key the field reads (default: the field name); use it
    /// for keys that are not valid GraphQL names.
    pub key: String,
    pub description: String,
    pub deprecated: String,
}

yaml_struct!(JsonType, "config.JSONType" { "description" => description, "fields" => fields });
yaml_shorthand!(JsonField, "config.JSONField", r#type {
    "type" => r#type,
    "key" => key,
    "description" => description,
    "deprecated" => deprecated,
});

impl JsonField {
    /// The JSON object key the field named `name` reads.
    pub fn json_key<'a>(&'a self, name: &'a str) -> &'a str {
        if self.key.is_empty() { name } else { &self.key }
    }
}

/// The scalar types a JSON field may declare.
pub const JSON_SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "JSON"];

/// Whether `name` is one of [`JSON_SCALARS`].
pub fn is_json_scalar(name: &str) -> bool {
    JSON_SCALARS.contains(&name)
}

/// A parsed json type expression: `lists` levels of [ ] around a scalar or
/// declared type name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonTypeRef {
    pub name: String,
    pub lists: usize,
}

/// Bounds nested list brackets in a type expression.
const MAX_JSON_LIST_DEPTH: usize = 4;

/// Parses `Name`, `[Name]`, `[[Name]]`, ... Spaces are not allowed and
/// non-null markers (!) are rejected: every JSON field is nullable.
pub fn parse_json_type_ref(expr: &str) -> Result<JsonTypeRef, ConfigError> {
    let mut name = expr;
    let mut lists = 0;
    while let Some(inner) = name.strip_prefix('[') {
        let Some(inner) = inner.strip_suffix(']') else { bail!("type {}: unbalanced brackets", quote(expr)) };
        name = inner;
        lists += 1;
    }
    if name.contains('!') {
        bail!(
            "type {}: non-null (!) is not supported; JSON fields are always nullable (the database does not enforce the shape)",
            quote(expr)
        );
    }
    if lists > MAX_JSON_LIST_DEPTH {
        bail!("type {}: lists nest at most {MAX_JSON_LIST_DEPTH} levels", quote(expr));
    }
    if !valid_graphql_name(name) {
        bail!("type {} is not a type name or [list] of one", quote(expr));
    }
    Ok(JsonTypeRef { name: name.to_owned(), lists })
}

impl Config {
    /// Checks the json_types section and every json_type a column refers to
    /// (whether the column exists and is JSON is checked against the database
    /// when the API is built).
    pub(crate) fn validate_json_types(&self) -> Result<(), ConfigError> {
        for (n, jt) in &self.json_types {
            let at = format!("json_types.{n}");
            if !valid_graphql_name(n) {
                bail!("{at}: {} is not a valid GraphQL type name", quote(n));
            }
            if is_json_scalar(n) {
                bail!("{at}: {} is a built-in scalar name", quote(n));
            }
            let Some(jt) = jt.as_ref().filter(|jt| !jt.fields.is_empty()) else {
                bail!("{at}: a JSON type needs at least one field");
            };
            let mut keys: BTreeMap<&str, &str> = BTreeMap::new();
            for (name, field) in &jt.fields {
                let fw = format!("{at}.fields.{name}");
                if !valid_graphql_name(name) {
                    bail!("{fw}: {} is not a valid GraphQL field name", quote(name));
                }
                let Some(field) = field.as_ref().filter(|f| !f.r#type.is_empty()) else {
                    bail!("{fw}: type is required");
                };
                if let Err(err) = self.check_json_type_ref(&field.r#type) {
                    bail!("{fw}: {err}");
                }
                let key = field.json_key(name);
                if let Some(other) = keys.insert(key, name) {
                    bail!("{at}: fields {} and {} both read the JSON key {}", quote(other), quote(name), quote(key));
                }
            }
        }
        for (table, tc) in &self.tables {
            for (col, fc) in tc.iter().flat_map(|tc| &tc.columns) {
                let Some(fc) = fc.as_ref().filter(|fc| !fc.json_type.is_empty()) else { continue };
                let at = format!("tables.{table}.columns.{col}.json_type");
                match self.check_json_type_ref(&fc.json_type) {
                    Err(err) => bail!("{at}: {err}"),
                    Ok(r) if is_json_scalar(&r.name) => {
                        bail!("{at}: {} must be (a list of) a type declared under json_types", quote(&fc.json_type))
                    }
                    Ok(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Parses `expr` and checks that it names a scalar or a declared JSON
    /// type.
    fn check_json_type_ref(&self, expr: &str) -> Result<JsonTypeRef, ConfigError> {
        let r = parse_json_type_ref(expr)?;
        if !is_json_scalar(&r.name) && !self.json_types.contains_key(&r.name) {
            bail!(
                "type {} is neither a JSON scalar (String, Int, Float, Boolean, JSON) nor declared under json_types",
                quote(&r.name)
            );
        }
        Ok(r)
    }
}
