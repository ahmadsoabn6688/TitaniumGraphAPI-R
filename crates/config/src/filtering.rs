//! Filter-surface configuration: which columns, operators and relationships a
//! role may use in `where`, plus developer-defined comparison operators.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::error::{ConfigError, bail};
use crate::gofmt::quote;
use crate::yaml::{Decoder, Fatal, NodeId, NodeKind, Target, yaml_struct};

/// The GraphQL scalars a column can map to. Custom operators name them in
/// `argument` and `applies_to`.
pub const COLUMN_SCALAR_NAMES: [&str; 11] =
    ["String", "Int", "Float", "Boolean", "BigInt", "Decimal", "DateTime", "Date", "JSON", "Bytes", "Vector"];

/// Whether `s` has the shape of a comparison operator name (built-in or
/// custom): a GraphQL name with a leading underscore, e.g. `_eq`, `_ilike`.
pub fn valid_operator_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next() == Some(b'_')
        && bytes.next().is_some_and(|c| c.is_ascii_alphabetic())
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// A developer-defined comparison operator, declared under
/// `schema_gen.custom_operators`:
///
/// ```yaml
/// custom_operators:
///   - name: _year_eq               # field name in <Scalar>_comparison_exp
///     argument: Int                # GraphQL scalar type of the argument
///     applies_to: [Date, DateTime] # column scalars that get it (default: [argument])
///     sql: "YEAR({column}) = {value}"
/// ```
///
/// `{column}` is replaced by the backtick-quoted (and, inside relationship
/// filters, alias-qualified) column; every `{value}` becomes a bound "?"
/// parameter carrying the client's argument. The template is otherwise trusted
/// developer SQL, but it is validated at load time (placeholders present, no
/// literal "?", no statement separators or comments, balanced quotes and
/// parentheses) and dry-run against the database at startup.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CustomOperator {
    pub name: String,
    pub argument: String,
    pub applies_to: Vec<String>,
    pub sql: String,
}

yaml_struct!(CustomOperator, "config.CustomOperator" {
    "name" => name,
    "argument" => argument,
    "applies_to" => applies_to,
    "sql" => sql,
});

/// The `select.filterable_columns` setting. In YAML it is either a list of
/// column names (each gets every operator allowed for the table) or a mapping
/// from column name to `all` or an operator list:
///
/// ```yaml
/// filterable_columns: [id, title]
/// filterable_columns:
///   id: all
///   title: [_eq, _ilike, _starts_with]
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FilterableColumns {
    /// The filterable columns in YAML order.
    pub names: Vec<String>,
    /// Per-column operator allow-lists; a missing entry means every operator.
    pub ops: BTreeMap<String, Vec<String>>,
}

/// Accepts the list and the mapping forms.
impl Target for FilterableColumns {
    fn go_type() -> String {
        "config.FilterableColumns".into()
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        *self = FilterableColumns::default();
        match d.kind(node) {
            NodeKind::Sequence => {
                d.nested(|d| d.unmarshal(node, &mut self.names))
                    .map_err(|e| Fatal(format!("filterable_columns list must contain column names: {e}")))?;
            }
            NodeKind::Mapping => {
                for (key, value) in d.entries(node) {
                    let mut col = String::new();
                    d.nested(|d| d.unmarshal(key, &mut col))
                        .map_err(|e| Fatal(format!("filterable_columns key: {e}")))?;
                    if self.names.contains(&col) {
                        return Err(Fatal(format!("filterable_columns lists column {} twice", quote(&col))));
                    }
                    self.names.push(col.clone());
                    match d.kind(value) {
                        NodeKind::Scalar => {
                            let text = d.text(value);
                            if !["all", "*", "true"].contains(&text.trim()) {
                                return Err(Fatal(format!(
                                    "filterable_columns.{col} must be `all` or a list of operators, got {}",
                                    quote(text)
                                )));
                            }
                        }
                        NodeKind::Sequence => {
                            let mut ops = Vec::new();
                            d.nested(|d| d.unmarshal(value, &mut ops))
                                .map_err(|e| Fatal(format!("filterable_columns.{col}: {e}")))?;
                            self.ops.insert(col, ops);
                        }
                        NodeKind::Mapping | NodeKind::Alias => {
                            return Err(Fatal(format!(
                                "filterable_columns.{col} must be `all` or a list of operators"
                            )));
                        }
                    }
                }
            }
            NodeKind::Scalar | NodeKind::Alias => {
                return Err(Fatal(
                    "filterable_columns must be a list of columns or a mapping of column -> operators".into(),
                ));
            }
        }
        Ok(true)
    }
}

/// The first entry that is not an operator name.
pub(crate) fn bad_operator(ops: &[String]) -> Option<&String> {
    ops.iter().find(|o| !valid_operator_name(o))
}

impl Config {
    /// Checks the filter-surface keys of every role and the custom operator
    /// declarations.
    pub(crate) fn validate_filter_surface(&self) -> Result<(), ConfigError> {
        let mut seen = BTreeSet::new();
        for (i, op) in self.schema_gen.custom_operators.iter().enumerate() {
            let at = format!("schema_gen.custom_operators[{i}]");
            let name = &op.name;
            if !valid_operator_name(name) {
                bail!("{at}: name {} must start with _ followed by a letter (letters, digits, _)", quote(name));
            }
            if !seen.insert(name) {
                bail!("{at}: operator {} is declared twice", quote(name));
            }
            let known = |s: &String| COLUMN_SCALAR_NAMES.contains(&s.as_str());
            if !known(&op.argument) {
                bail!(
                    "{at} ({name}): argument {} is not a known scalar (one of {})",
                    quote(&op.argument),
                    COLUMN_SCALAR_NAMES.join(", ")
                );
            }
            if let Some(s) = op.applies_to.iter().find(|s| !known(s)) {
                bail!(
                    "{at} ({name}): applies_to {} is not a known scalar (one of {})",
                    quote(s),
                    COLUMN_SCALAR_NAMES.join(", ")
                );
            }
            if let Err(err) = validate_operator_template(&op.sql) {
                bail!("{at} ({name}): sql: {err}");
            }
        }

        for (role, table, tp) in self.table_perms() {
            for (op, perm) in [("insert", &tp.insert), ("update", &tp.update), ("delete", &tp.delete)] {
                if perm.as_ref().is_some_and(|p| p.has_filter_surface()) {
                    bail!(
                        "role {}, table {}: filterable_columns/filter_operators/filter_relationships belong under select, not {op}",
                        quote(role),
                        quote(table)
                    );
                }
            }
            let Some(sel) = &tp.select else { continue };
            let check = |ops: &[String], key: &str| -> Result<(), ConfigError> {
                match bad_operator(ops) {
                    Some(o) => bail!(
                        "role {}, table {}, select.{key}: {} is not an operator name (operators look like _eq, _ilike)",
                        quote(role),
                        quote(table),
                        quote(o)
                    ),
                    None => Ok(()),
                }
            };
            if let Some(ops) = &sel.filter_operators {
                check(ops, "filter_operators")?;
            }
            for (col, ops) in sel.filterable_columns.iter().flat_map(|fc| &fc.ops) {
                check(ops, &format!("filterable_columns.{col}"))?;
            }
        }
        Ok(())
    }
}

/// Statically checks a custom operator SQL template: it must reference
/// `{column}` and `{value}`, use no other `{placeholders}`, contain no literal
/// "?" (all values are bound through `{value}`), no statement separators or
/// comments, and have balanced quotes and parentheses with every placeholder
/// outside string literals and quoted identifiers.
pub fn validate_operator_template(tmpl: &str) -> Result<(), ConfigError> {
    if tmpl.trim().is_empty() {
        bail!("template is empty");
    }
    // Byte-wise scan: every character of interest is ASCII, and UTF-8
    // continuation bytes never collide with them.
    let bytes = tmpl.as_bytes();
    let at = |i: usize| bytes.get(i).copied();
    let mut quote: Option<u8> = None;
    let (mut depth, mut cols, mut vals) = (0i64, 0, 0);
    let mut i = 0;
    while let Some(c) = at(i) {
        if let Some(q) = quote {
            // The renderer substitutes placeholders wherever they appear, so
            // one inside a literal would silently become a bound "?" there.
            placeholder_in_quote(bytes, i)?;
            if c == b'\\' && q != b'`' {
                i += 1; // skip the escaped character (still no placeholder there)
                placeholder_in_quote(bytes, i)?;
            } else if c == q {
                if at(i + 1) == Some(q) {
                    i += 1; // doubled-quote escape
                } else {
                    quote = None;
                }
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' | b'`' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < 0 {
                    bail!("unbalanced parentheses");
                }
            }
            b'?' => bail!("literal ? is not allowed; use {{value}} for the bound argument"),
            b';' => bail!("statement separators (;) are not allowed"),
            b'#' => bail!("comments are not allowed"),
            b'-' if at(i + 1) == Some(b'-') => bail!("comments are not allowed"),
            b'/' if at(i + 1) == Some(b'*') => bail!("comments are not allowed"),
            b'{' => {
                let rest = bytes.get(i + 1..).unwrap_or_default();
                let Some(len) = rest.iter().position(|b| *b == b'}') else { bail!("unterminated placeholder") };
                match rest.get(..len).unwrap_or_default() {
                    b"column" => cols += 1,
                    b"value" => vals += 1,
                    name => bail!(
                        "unknown placeholder {{{}}} (only {{column}} and {{value}} exist)",
                        String::from_utf8_lossy(name)
                    ),
                }
                i += len + 1;
            }
            b'}' => bail!("unbalanced }}"),
            _ => {}
        }
        i += 1;
    }
    if quote.is_some() {
        bail!("unterminated string literal or quoted identifier");
    }
    if depth != 0 {
        bail!("unbalanced parentheses");
    }
    if cols == 0 {
        bail!("template must reference {{column}}");
    }
    if vals == 0 {
        bail!("template must reference {{value}}");
    }
    Ok(())
}

/// Rejects a `{column}`/`{value}` at byte `i`, which lies inside a quoted
/// section: the renderer substitutes placeholders wherever they appear, so one
/// inside a literal would silently become a bound "?".
fn placeholder_in_quote(bytes: &[u8], i: usize) -> Result<(), ConfigError> {
    let rest = bytes.get(i..).unwrap_or_default();
    for p in ["{column}", "{value}"] {
        if rest.starts_with(p.as_bytes()) {
            bail!("placeholder {p} inside a quoted string or identifier is not allowed");
        }
    }
    Ok(())
}
