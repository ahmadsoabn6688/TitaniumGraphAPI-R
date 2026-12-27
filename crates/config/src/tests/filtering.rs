use super::*;
use crate::validate_operator_template;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn filter_surface() {
    let cfg = parse(&with_perms(
        "select:
          allow: true
          filterable_columns:
            id: all
            title: [_eq, _ilike]
            body: \"*\"
          filter_operators: [_eq, _ilike, _in]
          filter_relationships: []",
    ));
    let sel = select(&cfg);
    let fc = sel.filterable_columns.as_ref().unwrap();
    assert_eq!(fc.names, ["id", "title", "body"]);
    assert_eq!(fc.ops.keys().collect::<Vec<_>>(), ["title"]);
    assert_eq!(fc.ops["title"], ["_eq", "_ilike"]);
    assert_eq!(sel.filter_operators, Some(strings(&["_eq", "_ilike", "_in"])));
    // An explicit empty list means "none", never "all".
    assert_eq!(sel.filter_relationships, Some(Vec::new()));
}

#[test]
fn filter_surface_short_forms() {
    let cfg = parse(&with_perms("select: {allow: true, filter_operators: [], filterable_columns: [id, name]}"));
    let sel = select(&cfg);
    assert_eq!(sel.filter_operators, Some(Vec::new()));
    let fc = sel.filterable_columns.as_ref().unwrap();
    assert_eq!(fc.names, ["id", "name"]);
    assert!(fc.ops.is_empty());

    // Omitted keys mean the default surface.
    let cfg = parse(MINIMAL);
    let sel = select(&cfg);
    assert!(sel.filterable_columns.is_none());
    assert!(sel.filter_operators.is_none() && sel.filter_relationships.is_none());
}

#[test]
fn filter_surface_rejected() {
    for (block, want) in [
        ("select: {allow: true, filterable_columns: {id: some}}", "some"),
        ("select: {allow: true, filter_operators: [eq]}", "eq"),
        ("select: {allow: true, filterable_columns: {id: [\"_eq;drop\"]}}", "_eq;drop"),
        ("select: {allow: true, filterable_columns: {id: all, id: [_eq]}}", "id"),
        ("insert: {allow: true, filter_operators: [_eq]}", "insert"),
    ] {
        assert_rejected(&with_perms(block), want);
    }
}

#[test]
fn custom_operators() {
    let with_operator = |op: &str| format!("{MINIMAL}schema_gen:\n  custom_operators:\n    - {op}\n");
    let yaml = with_operator(
        "{name: _year_eq, argument: Int, applies_to: [Date, DateTime], sql: \"YEAR({column}) = {value}\"}",
    );
    let ops = parse(&yaml).schema_gen.custom_operators;
    assert_eq!(ops.len(), 1);
    assert_eq!((ops[0].name.as_str(), ops[0].argument.as_str()), ("_year_eq", "Int"));
    assert_eq!(ops[0].applies_to, ["Date", "DateTime"]);

    for (op, want) in [
        ("{name: year_eq, argument: Int, sql: \"{column} = {value}\"}", "year_eq"),
        ("{name: _y, argument: Integer, sql: \"{column} = {value}\"}", "Integer"),
        ("{name: _y, argument: Int, applies_to: [Text], sql: \"{column} = {value}\"}", "Text"),
        ("{name: _y, argument: Int, sql: \"YEAR({column}) = ?\"}", "literal ?"),
        ("{name: _y, argument: Int, sql: \"\"}", "empty"),
        ("{name: _y, argument: Int, sql: \"{column} IS NULL\"}", "{value}"),
        ("&o {name: _y, argument: Int, sql: \"{column} = {value}\"}\n    - *o", "_y"),
    ] {
        assert_rejected(&with_operator(op), want);
    }
}

#[test]
fn operator_templates() {
    for good in [
        "YEAR({column}) = {value}",
        "CHAR_LENGTH({column}) BETWEEN {value} AND {value} * 2",
        "JSON_EXTRACT({column}, '$.a') = {value}",
        "{column} LIKE CONCAT('it''s {x}?', {value})", // braces/? inside a literal are inert
        "REGEXP_LIKE({column}, {value}, 'i')",
    ] {
        assert_eq!(validate_operator_template(good), Ok(()), "{good}");
    }
    for (bad, want) in [
        ("{column} = ?", "literal ?"),
        ("{column} = {value}; DROP TABLE users", "separators"),
        ("{column} = {value} -- x", "comments"),
        ("{column} = {value} /* x */", "comments"),
        ("{column} = {value} # x", "comments"),
        ("{column} = {val}", "unknown placeholder"),
        ("{value} = 1", "{column}"),
        ("{column} = 1", "{value}"),
        ("({column} = {value}", "parentheses"),
        ("{column} = {value})", "parentheses"),
        ("{column} = {value} AND 'x", "unterminated"),
        ("{column} = {value", "unterminated placeholder"),
        ("{column} } {value}", "unbalanced }"),
        // The renderer would substitute placeholders inside quotes.
        ("CONCAT({column}, '{value}') = {value}", "inside a quoted"),
        (r#"{column} = "{column}" AND {value}"#, "inside a quoted"),
        ("`{column}` = {value}", "inside a quoted"),
        (r"{column} = 'a\{value}' AND {value}", "inside a quoted"),
        ("{column} = 'it''{value}' AND {value}", "inside a quoted"),
        ("   ", "empty"),
    ] {
        let err = validate_operator_template(bad).unwrap_err();
        assert!(err.message().contains(want), "{bad}: {err}");
    }
}
