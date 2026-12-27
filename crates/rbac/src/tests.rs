//! Resolving role rules over a catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gqlgate_catalog::{Catalog, Column, Table};
use gqlgate_config::{FilterableColumns, OpPerm, Role, TablePerm};
use gqlgate_graphql::{Map, Value};

use crate::access::resolve_op;
use crate::{Access, OpAccess, TableAccess, resolve, resolve_native};

pub(crate) fn claims(entries: &[(&str, Value)]) -> Map {
    entries.iter().map(|(k, v)| (Arc::from(*k), v.clone())).collect()
}

fn table(name: &str, is_view: bool, columns: &[&str]) -> Table {
    let column = |name: &&str| Column { name: (*name).into(), is_primary: *name == "id", ..Default::default() };
    Table::new(name, is_view, columns.iter().map(column).collect())
}

fn catalog() -> Catalog {
    Catalog::new(
        "appdb",
        vec![table("projects", false, &["id", "org_id"]), table("tags", false, &["id"]), table("v", true, &["id"])],
    )
}

fn allow() -> OpPerm {
    OpPerm { allow: true, ..Default::default() }
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn presets(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn resolve_role(rules: &[(&str, Option<TablePerm>)]) -> Result<Access, String> {
    let tables = rules.iter().map(|(name, perm)| (name.to_string(), perm.clone())).collect();
    resolve("r", &Role { tables, ..Default::default() }, &catalog())
}

/// The access a rule on `projects` gives.
fn resolve_one(perm: TablePerm) -> Result<TableAccess, String> {
    resolve_role(&[("projects", Some(perm))]).map(|a| a.table("projects").cloned().unwrap_or_default())
}

fn select(perm: OpPerm) -> TablePerm {
    TablePerm { select: Some(perm), ..Default::default() }
}

fn insert(perm: OpPerm) -> TablePerm {
    TablePerm { insert: Some(perm), ..Default::default() }
}

fn column_names(oa: &OpAccess) -> Vec<&str> {
    oa.columns.iter().map(|c| &*c.name).collect()
}

#[test]
fn test_write_checks_compiled() {
    let check = || "org_id IN (:jwt.orgs)".to_owned();
    let ta = resolve_one(TablePerm {
        insert: Some(OpPerm { check: check(), ..allow() }),
        update: Some(OpPerm { filter: check(), check: check(), ..allow() }),
        ..Default::default()
    })
    .unwrap();
    let (insert, update) = (ta.insert.unwrap(), ta.update.unwrap());
    let claims = claims(&[("orgs", Value::list(vec![1.into(), 2.into()]))]);
    for oa in [&insert, &update] {
        let (sql, args) = oa.check.as_ref().unwrap().sql(&claims).unwrap();
        assert_eq!((&*sql, args), ("org_id IN (?, ?)", vec![1.0.into(), 2.0.into()]));
    }
    assert!(!insert.check_from_filter && insert.filter.is_none());
    assert!(update.filter.is_some(), "the update filter must stay the update's row filter");
}

/// An insert filter used to be accepted and silently ignored; it is enforced
/// as the insert check now, never left as an unused row filter.
#[test]
fn test_insert_filter_becomes_check() {
    let oa = resolve_one(insert(OpPerm { filter: "org_id = :jwt.org".into(), ..allow() })).unwrap().insert.unwrap();
    assert!(oa.check.is_some() && oa.check_from_filter && oa.filter.is_none(), "{oa:?}");
}

#[test]
fn test_rejected_rules() {
    let bad = |adjust: fn(&mut OpPerm)| {
        let mut perm = allow();
        adjust(&mut perm);
        perm
    };
    let delete = |perm| TablePerm { delete: Some(perm), ..Default::default() };
    let update = |perm| TablePerm { update: Some(perm), ..Default::default() };
    for (perm, want) in [
        (
            select(bad(|p| p.check = "1 = 1".into())),
            r#"role "r", table "projects": check applies to insert and update only, not select"#,
        ),
        (
            delete(bad(|p| p.check = "1 = 1".into())),
            r#"role "r", table "projects": check applies to insert and update only, not delete"#,
        ),
        (
            insert(bad(|p| (p.filter, p.check) = ("1 = 1".into(), "2 = 2".into()))),
            r#"role "r", table "projects": insert has both filter and check; keep only check"#,
        ),
        (
            update(bad(|p| p.subscribe = true)),
            r#"role "r", table "projects": subscribe applies to select only, not update"#,
        ),
        (select(bad(|p| p.filter = " ".into())), r#"role "r", table "projects", select filter: filter is empty"#),
        (update(bad(|p| p.check = "\t".into())), r#"role "r", table "projects", update check: filter is empty"#),
        (
            select(bad(|p| p.columns = strings(&["id", "nope"]))),
            r#"role "r", table "projects", select: column "nope" does not exist"#,
        ),
        (
            insert(bad(|p| p.presets = presets(&[("nope", "1")]))),
            r#"role "r", table "projects", insert: preset column "nope" does not exist"#,
        ),
        (
            insert(bad(|p| p.presets = presets(&[("org_id", ":jwt.a b")]))),
            r#"role "r", table "projects", insert: preset ":jwt.a b" has an invalid claim path"#,
        ),
        (
            select(bad(|p| {
                p.filterable_columns = Some(FilterableColumns { names: strings(&["nope"]), ops: BTreeMap::new() });
            })),
            r#"role "r", table "projects", select.filterable_columns: column "nope" does not exist"#,
        ),
        (
            select(bad(|p| {
                p.columns = strings(&["id"]);
                p.filterable_columns = Some(FilterableColumns { names: strings(&["org_id"]), ops: BTreeMap::new() });
            })),
            r#"role "r", table "projects", select.filterable_columns: column "org_id" is not readable by the role (add it to select.columns)"#,
        ),
    ] {
        assert_eq!(resolve_one(perm).unwrap_err(), want);
    }
    // A denied rule is not looked at.
    let denied = OpPerm { columns: strings(&["nope"]), check: "x".into(), ..Default::default() };
    assert!(resolve_one(select(denied)).unwrap().select.is_none());
}

#[test]
fn test_unknown_table() {
    assert_eq!(
        resolve_role(&[("*", None), ("postz", None)]).unwrap_err(),
        r#"role "r" grants permissions on table "postz", which is not among the exposed tables of schema "appdb""#
    );
}

/// "*" covers every base table without an entry of its own and skips what a
/// table lacks.
#[test]
fn test_wildcard() {
    let wild = TablePerm {
        select: Some(OpPerm { columns: strings(&["org_id"]), ..allow() }),
        update: Some(OpPerm { presets: presets(&[("org_id", ":jwt.org"), ("id", "7")]), ..allow() }),
        ..Default::default()
    };
    let acc = resolve_role(&[("*", Some(wild.clone()))]).unwrap();
    assert_eq!(&*acc.role, "r");
    let projects = acc.table("projects").unwrap();
    let read = projects.select.as_ref().unwrap();
    assert_eq!(column_names(read), ["org_id"]);
    assert!(!read.explicit && read.column_set.contains("org_id"));
    let names = |oa: &OpAccess| oa.presets.iter().map(|p| p.column.name.to_string()).collect::<Vec<_>>();
    assert_eq!(names(projects.update.as_ref().unwrap()), ["id", "org_id"], "sorted by name");
    let tags = acc.table("tags").unwrap();
    assert!(tags.select.is_none(), "no column of the list exists there");
    assert_eq!(names(tags.update.as_ref().unwrap()), ["id"]);
    assert!(tags.insert.is_none() && tags.delete.is_none());

    // A named entry replaces the wildcard as a whole; one without a value does not.
    let acc = resolve_role(&[("*", Some(wild)), ("projects", Some(select(allow()))), ("tags", None)]).unwrap();
    let projects = acc.table("projects").unwrap();
    assert!(projects.select.as_ref().unwrap().explicit && projects.update.is_none());
    assert!(acc.table("tags").unwrap().update.is_some());

    let acc = resolve_role(&[("projects", Some(TablePerm::default()))]).unwrap();
    assert!(acc.table("projects").is_none() && acc.table("tags").is_none());
}

#[test]
fn test_columns_and_presets() {
    let oa = resolve_one(insert(OpPerm {
        columns: strings(&["org_id", "id", "org_id"]),
        presets: presets(&[("org_id", ":jwt.org.id"), ("id", "x:jwt.y")]),
        ..allow()
    }))
    .unwrap()
    .insert
    .unwrap();
    assert_eq!(column_names(&oa), ["id", "org_id"], "in table order, once each");
    let [id, org] = &oa.presets[..] else { panic!("{:?}", oa.presets) };
    assert_eq!((&*id.literal, &*id.claim_path), ("x:jwt.y", ""));
    assert_eq!((&*org.literal, &*org.claim_path), ("", "org.id"));
    assert_eq!(id.value(&Map::new()), Ok("x:jwt.y".into()));
    let org_claim = |v: Value| claims(&[("org", claims(&[("id", v)]).into())]);
    let large = Value::Int(9_007_199_254_740_993);
    for (claim, want) in [
        (3.into(), 3.0.into()),
        (large.clone(), large),
        ("a".into(), "a".into()),
        (true.into(), true.into()),
        (Value::Null, Value::Null),
    ] {
        assert_eq!(org.value(&org_claim(claim)), Ok(want));
    }
    assert_eq!(
        org.value(&Map::new()).unwrap_err(),
        r#"permission preset for column "org_id" needs JWT claim "org.id", which is missing from the token"#
    );
    assert_eq!(
        org.value(&org_claim(Value::list(vec![]))).unwrap_err(),
        r#"JWT claim "org.id" is not a scalar and cannot be used as a preset value"#
    );
}

#[test]
fn test_resolve_filter_surface() {
    let t = table("posts", false, &["id", "title", "secret"]);
    let resolve_select = |perm: &OpPerm, explicit| resolve_op("r", &t, "select", perm, explicit).map(Option::unwrap);
    let perm = OpPerm {
        columns: strings(&["id", "title"]),
        filterable_columns: Some(FilterableColumns {
            names: strings(&["title"]),
            ops: [("title".to_owned(), strings(&["_eq"]))].into(),
        }),
        filter_operators: Some(strings(&["_eq", "_in"])),
        filter_relationships: Some(strings(&["author"])),
        subscribe: true,
        ..allow()
    };
    let oa = resolve_select(&perm, true).unwrap();
    assert!(oa.explicit && oa.subscribe);
    assert_eq!(["id", "title", "secret"].map(|c| oa.filterable(c)), [false, true, false]);
    assert_eq!(oa.filter_columns, Some([("title".into(), Some(strings(&["_eq"])))].into()));
    assert_eq!(oa.filter_operators, Some(strings(&["_eq", "_in"])));
    assert_eq!(oa.filter_relationships, Some(strings(&["author"])));

    // Default: every readable column is filterable, with every operator.
    let oa = resolve_select(&OpPerm { columns: strings(&["id"]), ..allow() }, true).unwrap();
    assert!(oa.filter_columns.is_none() && oa.filterable("id") && !oa.filterable("title"));
    assert!(oa.filter_operators.is_none() && oa.filter_relationships.is_none());

    // [] means none, not all of them.
    let none = OpPerm {
        filterable_columns: Some(FilterableColumns::default()),
        filter_operators: Some(vec![]),
        filter_relationships: Some(vec![]),
        ..allow()
    };
    let oa = resolve_select(&none, true).unwrap();
    assert!(!oa.filterable("id"));
    assert_eq!((oa.filter_operators, oa.filter_relationships), (Some(vec![]), Some(vec![])));

    // A filterable column must be readable; wildcard rules skip it.
    let unreadable = OpPerm {
        columns: strings(&["id"]),
        filterable_columns: Some(FilterableColumns { names: strings(&["id", "secret"]), ops: BTreeMap::new() }),
        ..allow()
    };
    assert!(resolve_select(&unreadable, true).is_err());
    let oa = resolve_select(&unreadable, false).unwrap();
    assert_eq!(oa.filter_columns, Some([("id".into(), None)].into()));
    assert!(oa.filterable("id") && !oa.filterable("secret"));
}

/// The "*" wildcard never covers a view, and a view takes select only.
#[test]
fn test_views_need_explicit_grant() {
    let all = || Some(allow());
    let wild = ("*", Some(TablePerm { select: all(), insert: all(), ..Default::default() }));
    let acc = resolve_role(std::slice::from_ref(&wild)).unwrap();
    assert!(acc.table("projects").is_some() && acc.table("v").is_none());
    let acc = resolve_role(&[wild.clone(), ("v", None)]).unwrap();
    assert!(acc.table("v").is_none(), "an entry without a value is no grant");
    let acc = resolve_role(&[wild, ("v", Some(select(allow())))]).unwrap();
    assert!(acc.table("v").is_some_and(|v| v.select.is_some() && v.insert.is_none()));

    for (op, perm) in [
        ("insert", TablePerm { select: all(), insert: all(), ..Default::default() }),
        ("update", TablePerm { update: all(), ..Default::default() }),
        ("delete", TablePerm { delete: all(), ..Default::default() }),
    ] {
        assert_eq!(
            resolve_role(&[("v", Some(perm))]).unwrap_err(),
            format!(r#"role "r" grants {op} on "v", which is a view (views are read-only; grant select only)"#)
        );
    }
    // A denied write (false) on a view is fine.
    let denied = TablePerm { select: all(), insert: Some(OpPerm::default()), ..Default::default() };
    assert!(resolve_role(&[("v", Some(denied))]).unwrap().table("v").is_some());
}

#[test]
fn test_resolve_native() {
    let t = table("stats", true, &["post_id", "author_id", "views"]);
    let args: BTreeSet<Arc<str>> = ["author".into(), "min".into()].into();
    let native = |perm: Option<OpPerm>| resolve_native("r", perm.as_ref(), &t, &args);

    assert!(native(None).unwrap().is_none());
    assert!(native(Some(OpPerm::default())).unwrap().is_none());
    let na = native(Some(OpPerm {
        columns: strings(&["views", "post_id"]),
        filter: "author_id = :jwt.sub".into(),
        presets: presets(&[("author", ":jwt.sub"), ("min", "10")]),
        ..allow()
    }))
    .unwrap()
    .unwrap();
    assert_eq!(column_names(&na.select), ["post_id", "views"]);
    assert!(na.select.filter.is_some() && na.select.explicit && na.select.presets.is_empty());
    let author = &na.presets["author"];
    assert_eq!(author.value(&claims(&[("sub", 3.into())])), Ok(3.0.into()));
    assert_eq!(author.value(&claims(&[("sub", Value::Null)])), Ok(Value::Null));
    assert_eq!(na.presets["min"].value(&Map::new()), Ok("10".into()));
    assert_eq!(
        author.value(&Map::new()).unwrap_err(),
        r#"argument preset "author" needs JWT claim "sub", which is missing from the token"#
    );
    assert_eq!(
        author.value(&claims(&[("sub", Value::list(vec![1.into()]))])).unwrap_err(),
        r#"JWT claim "sub" is not a scalar and cannot be used as an argument preset"#
    );

    for (perm, want) in [
        (
            OpPerm { columns: strings(&["nope"]), ..allow() },
            r#"role "r", table "stats", select: column "nope" does not exist"#,
        ),
        (
            OpPerm { presets: presets(&[("x", "1")]), ..allow() },
            r#"role "r", native query "stats": preset "x" is not a declared argument"#,
        ),
        (
            OpPerm { presets: presets(&[("author", ":jwt.a b")]), ..allow() },
            r#"role "r", native query "stats": preset ":jwt.a b" has an invalid claim path"#,
        ),
        (
            OpPerm { check: "x = 1".into(), ..allow() },
            r#"role "r", native query "stats": check applies to table writes only"#,
        ),
    ] {
        assert_eq!(native(Some(perm)).unwrap_err(), want);
    }
}
