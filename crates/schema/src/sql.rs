//! Small SQL building blocks. Identifiers are quoted; values are only ever
//! bound as parameters.

use std::fmt::Write;

use gqlgate_graphql::Value;

/// A SQL fragment plus its bound arguments. An empty `sql` means "no
/// condition".
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Condition {
    pub sql: String,
    pub args: Vec<Value>,
}

impl Condition {
    pub fn new(sql: impl Into<String>, args: Vec<Value>) -> Self {
        Self { sql: sql.into(), args }
    }
}

/// Backtick-quotes a SQL identifier.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// `a`, `b`, ...
pub(crate) fn quoted_list<S: AsRef<str>>(cols: &[S]) -> String {
    let mut out = String::new();
    for (i, c) in cols.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&quote_ident(c.as_ref()));
    }
    out
}

/// `?, ?, ?`
pub(crate) fn placeholders(n: usize) -> String {
    let mut out = String::with_capacity(n * 3);
    for i in 0..n {
        out.push_str(if i == 0 { "?" } else { ", ?" });
    }
    out
}

/// ANDs the non-empty conditions; `1=1` when there is none.
pub(crate) fn combine(conds: impl IntoIterator<Item = Option<Condition>>) -> Condition {
    let mut out = Condition::default();
    for c in conds.into_iter().flatten().filter(|c| !c.sql.is_empty()) {
        if !out.sql.is_empty() {
            out.sql.push_str(" AND ");
        }
        let _ = write!(out.sql, "({})", c.sql);
        out.args.extend(c.args);
    }
    if out.sql.is_empty() {
        out.sql.push_str("1=1");
    }
    out
}

/// "col IN (?, ?)" or "(c1, c2) IN ((?, ?), ...)"; no keys match nothing.
pub(crate) fn in_condition<S: AsRef<str>>(cols: &[S], keys: &[Vec<Value>]) -> Condition {
    if keys.is_empty() {
        return Condition::new("1=0", Vec::new());
    }
    let args = keys.iter().flatten().cloned().collect();
    if let [col] = cols {
        return Condition::new(format!("{} IN ({})", quote_ident(col.as_ref()), placeholders(keys.len())), args);
    }
    let tuple = format!("({})", placeholders(cols.len()));
    let tuples = vec![tuple; keys.len()].join(", ");
    Condition::new(format!("({}) IN ({tuples})", quoted_list(cols)), args)
}

/// "`a` = ? AND `b` = ?"
pub(crate) fn key_equals<S: AsRef<str>>(cols: &[S], key: Vec<Value>) -> Condition {
    let parts: Vec<String> = cols.iter().map(|c| format!("{} = ?", quote_ident(c.as_ref()))).collect();
    Condition::new(parts.join(" AND "), key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn building_blocks() {
        assert_eq!(quote_ident("a`b"), "`a``b`");
        assert_eq!(combine([None, Some(Condition::default())]).sql, "1=1");
        let c = combine([Some(Condition::new("a = ?", vec![1.into()])), None, Some(Condition::new("b", vec![]))]);
        assert_eq!((c.sql.as_str(), c.args.len()), ("(a = ?) AND (b)", 1));
        assert_eq!(in_condition::<&str>(&["a"], &[]).sql, "1=0");
        assert_eq!(in_condition(&["a"], &[vec![1.into()], vec![2.into()]]).sql, "`a` IN (?, ?)");
        assert_eq!(in_condition(&["a", "b"], &[vec![1.into(), 2.into()]]).sql, "(`a`, `b`) IN ((?, ?))");
    }
}
