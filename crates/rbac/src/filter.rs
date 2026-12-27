use gqlgate_graphql::{Map, Value};

use crate::claims::{bindable, lookup_claim, split_reference};

/// A compiled row-level condition: a SQL fragment in which every
/// `:jwt.<path>` reference has been cut out, leaving static text plus the
/// claim paths to bind between it at request time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    /// Each claim reference with the text before it.
    refs: Vec<(String, String)>,
    /// The text after the last reference.
    tail: String,
}

impl Filter {
    /// Parses a filter expression such as
    ///
    /// ```text
    /// author_id = :jwt.sub AND tenant_id IN (:jwt.tenants)
    /// ```
    ///
    /// The SQL around the claim references is passed through verbatim (the
    /// YAML config is trusted developer input); the claim values themselves
    /// are always bound as parameters, never spliced into the SQL text.
    pub fn compile(expr: &str) -> Result<Self, String> {
        if expr.trim().is_empty() {
            return Err("filter is empty".to_owned());
        }
        let mut refs = Vec::new();
        let mut rest = expr;
        while let Some((before, path, after)) = split_reference(rest) {
            refs.push((before.to_owned(), path.to_owned()));
            rest = after;
        }
        Ok(Self { refs, tail: rest.to_owned() })
    }

    /// Renders the filter for one request, binding claim values as
    /// parameters. A scalar claim becomes a single "?"; an array claim expands
    /// to "?, ?, ..." so it can be used inside an IN (...) list. An empty
    /// array renders as NULL, which never matches: it denies.
    pub fn sql(&self, claims: &Map) -> Result<(String, Vec<Value>), String> {
        let mut args = Vec::new();
        let sql = self.render(|path, sql| {
            let claim = lookup_claim(claims, path).ok_or_else(|| {
                format!("this operation requires JWT claim \"{path}\", which is missing from the token")
            })?;
            match claim {
                Value::List(items) if items.is_empty() => sql.push_str("NULL"),
                Value::List(items) => {
                    for (i, item) in items.iter().enumerate() {
                        args.push(bindable(item).ok_or_else(|| {
                            format!("JWT claim \"{path}\" contains non-scalar elements and cannot be bound in a filter")
                        })?);
                        sql.push_str(if i > 0 { ", ?" } else { "?" });
                    }
                }
                scalar => {
                    args.push(bindable(scalar).ok_or_else(|| {
                        format!("JWT claim \"{path}\" is not a scalar or array and cannot be bound in a filter")
                    })?);
                    sql.push('?');
                }
            }
            Ok(())
        })?;
        Ok((sql, args))
    }

    /// Renders the filter with every claim reference replaced by NULL, for a
    /// startup dry run that checks the SQL parses and that each identifier
    /// resolves against the filter's own table.
    pub fn validation_sql(&self) -> String {
        self.refs.iter().flat_map(|(before, _)| [before.as_str(), "NULL"]).chain([self.tail.as_str()]).collect()
    }

    fn render(&self, mut bind: impl FnMut(&str, &mut String) -> Result<(), String>) -> Result<String, String> {
        let mut sql = String::new();
        for (before, path) in &self.refs {
            sql.push_str(before);
            bind(path, &mut sql)?;
        }
        sql.push_str(&self.tail);
        Ok(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::claims;

    #[test]
    fn test_filter_sql() {
        let f = Filter::compile("author_id = :jwt.sub AND tenant_id IN (:jwt.app.tenants)").unwrap();
        let app = claims(&[("tenants", Value::list(vec!["a".into(), "b".into(), true.into(), Value::Null]))]);
        let (sql, args) = f.sql(&claims(&[("sub", 1.into()), ("app", app.into())])).unwrap();
        assert_eq!(sql, "author_id = ? AND tenant_id IN (?, ?, ?, ?)");
        assert_eq!(args, [Value::Float(1.0), "a".into(), "b".into(), true.into(), Value::Null]);
    }

    /// Numbers are bound as doubles whatever form they were parsed into, but
    /// never rounded.
    #[test]
    fn test_filter_binds_numbers_as_exact_doubles() {
        let f = Filter::compile(":jwt.n").unwrap();
        let exact = 1i64 << 53;
        for (claim, want) in [
            (Value::Int(-3), Value::Float(-3.0)),
            (Value::Int(3_000_000_000), Value::Float(3e9)),
            (Value::Int(exact - 1), Value::Float(9_007_199_254_740_991.0)),
            (Value::Int(1 - exact), Value::Float(-9_007_199_254_740_991.0)),
            // 2^53 is a double, but 2^53 + 1 would become the same one.
            (Value::Int(exact), Value::Int(exact)),
            (Value::Int(exact + 1), Value::Int(exact + 1)),
            (Value::Int(-exact - 1), Value::Int(-exact - 1)),
            (Value::Int(i64::MIN), Value::Int(i64::MIN)),
            (Value::UInt(u64::MAX), Value::UInt(u64::MAX)),
            (Value::Float(1.5), Value::Float(1.5)),
        ] {
            assert_eq!(f.sql(&claims(&[("n", claim.clone())])).unwrap().1, std::slice::from_ref(&want));
            let (sql, args) = f.sql(&claims(&[("n", Value::list(vec![claim, 2.into()]))])).unwrap();
            assert_eq!((&*sql, args), ("?, ?", vec![want, Value::Float(2.0)]));
        }
    }

    #[test]
    fn test_filter_sql_empty_array() {
        let f = Filter::compile("tenant_id IN (:jwt.tenants)").unwrap();
        let got = f.sql(&claims(&[("tenants", Value::list(vec![]))])).unwrap();
        assert_eq!(got, ("tenant_id IN (NULL)".to_owned(), vec![]));
    }

    #[test]
    fn test_filter_sql_errors() {
        let f = Filter::compile("a = :jwt.a.b").unwrap();
        for (claim, want) in [
            (None, "this operation requires JWT claim \"a.b\", which is missing from the token"),
            (
                Some(claims(&[("x", 1.into())]).into()),
                "JWT claim \"a.b\" is not a scalar or array and cannot be bound in a filter",
            ),
            (
                Some(Value::list(vec![1.into(), Value::list(vec![])])),
                "JWT claim \"a.b\" contains non-scalar elements and cannot be bound in a filter",
            ),
        ] {
            let claims = claim.map(|c| claims(&[("a.b", c)])).unwrap_or_default();
            assert_eq!(f.sql(&claims).unwrap_err(), want);
        }
    }

    #[test]
    fn test_compile_filter_no_claims() {
        let f = Filter::compile("published = 1").unwrap();
        assert_eq!(f.sql(&Map::new()).unwrap(), ("published = 1".to_owned(), vec![]));
        assert_eq!(f.validation_sql(), "published = 1");
        assert_eq!(Filter::compile(" \n").unwrap_err(), "filter is empty");
    }

    #[test]
    fn test_filter_validation_sql() {
        let f = Filter::compile("author_id = :jwt.sub AND tenant_id IN (:jwt.tenants)").unwrap();
        assert_eq!(f.validation_sql(), "author_id = NULL AND tenant_id IN (NULL)");
    }
}
