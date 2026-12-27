use super::*;
use crate::ROOT_BY_PK;

#[test]
fn tables_section() {
    let cfg = parse(&format!(
        "{MINIMAL}
tables:
  post_stats:
    primary_key: [post_id]
    type_name: PostStats
    root_fields:
      connection: postStatsPage
      by_pk: {{name: postStats, description: \"One\", deprecated: \"old\"}}
    columns:
      comment_count: commentCount
      author_id: {{description: \"Author\", deprecated: \"use post\"}}
    relationships:
      post: {{type: object, target: posts, mapping: {{post_id: id}}}}
  posts:
    relationships:
      writer: {{foreign_key: fk_posts_author}}
schema_gen:
  descriptions_from_comments: true
"
    ));
    let ps = cfg.tables["post_stats"].as_ref().unwrap();
    assert_eq!(ps.type_name, "PostStats");
    assert_eq!(ps.primary_key, ["post_id"]);
    assert_eq!(ps.root_fields.connection.as_ref().unwrap().name, "postStatsPage");
    let by_pk = ps.root_fields.by_kind(ROOT_BY_PK).unwrap();
    assert_eq!((by_pk.description.as_str(), by_pk.deprecated.as_str()), ("One", "old"));
    assert_eq!(ps.columns["comment_count"].as_ref().unwrap().name, "commentCount");
    assert_eq!(ps.columns["author_id"].as_ref().unwrap().deprecated, "use post");
    let (local, remote) = ps.relationships["post"].as_ref().unwrap().mapping_columns();
    assert_eq!((local, remote), (vec!["post_id".to_string()], vec!["id".to_string()]));
    assert!(cfg.schema_gen.descriptions_from_comments);
    let named = cfg.named_tables();
    assert!(["post_stats", "posts"].iter().all(|t| named.iter().any(|n| n == t)), "{named:?}");
}

#[test]
fn tables_section_rejected() {
    for (options, want) in [
        ("type_name: \"1x\"", "type_name"),
        ("type_name: __X", "type_name"),
        ("root_fields: {by_pk: \"a-b\"}", "root_fields.by_pk"),
        ("columns: {c: \"x y\"}", "columns.c"),
        ("columns: {c: _and}", "logical operator"),
        ("columns: {c: {name: _or}}", "logical operator"),
        ("columns: {c: _not}", "logical operator"),
        ("primary_key: [a, a]", "primary_key"),
        ("relationships: {_and: {foreign_key: f}}", "relationship field name"),
        ("relationships: {r: {type: many, target: u, mapping: {a: b}}}", "object or array"),
        ("relationships: {r: {target: u, mapping: {a: b}}}", "type is required"),
        ("relationships: {r: {type: array, target: u}}", "target and mapping"),
        ("relationships: {r: {foreign_key: f, target: u}}", "cannot also have"),
        ("relationships: {r: {type: array, target: u, mapping: {a: x, b: x}}}", "mapped twice"),
        ("nope: 1", "nope"),
    ] {
        assert_rejected(&format!("{MINIMAL}tables:\n  t: {{{options}}}\n"), want);
    }
}
