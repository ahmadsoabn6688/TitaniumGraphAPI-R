use super::*;
use crate::{compile_native_sql, parse_scalar_type};

#[test]
fn compiles_sql() {
    let cases: [(&str, &[&str], &str); 13] = [
        ("SELECT id FROM posts WHERE author_id = :author", &["author"], "SELECT id FROM posts WHERE author_id = ?"),
        ("  select a from t where a = :x or b = :x;  \n", &["x", "x"], "  select a from t where a = ? or b = ?"),
        (
            "WITH c AS (SELECT 1 AS n) SELECT n FROM c WHERE n > :min",
            &["min"],
            "WITH c AS (SELECT 1 AS n) SELECT n FROM c WHERE n > ?",
        ),
        ("(SELECT 1 AS a)", &[], "(SELECT 1 AS a)"),
        // Quoted text, quoted identifiers and comments are never parameters.
        ("SELECT ':no', \"?\", `a:b` FROM t WHERE x = :yes", &["yes"], "SELECT ':no', \"?\", `a:b` FROM t WHERE x = ?"),
        ("SELECT 'it''s :no' AS s, 'a\\':no' AS e FROM t", &[], "SELECT 'it''s :no' AS s, 'a\\':no' AS e FROM t"),
        (
            "SELECT a -- comment :no ?\nFROM t # other :no\nWHERE b = :p /* :no ? */",
            &["p"],
            "SELECT a  \nFROM t  \nWHERE b = ?  ",
        ),
        // A trailing line comment never swallows what follows the statement.
        ("SELECT a FROM t -- trailing", &[], "SELECT a FROM t  "),
        // Qualified names and function forms of denied words are fine.
        (
            "SELECT t.update, INSERT('abc', 1, 1, 'x'), REPLACE (a, 'b', 'c') FROM t",
            &[],
            "SELECT t.update, INSERT('abc', 1, 1, 'x'), REPLACE (a, 'b', 'c') FROM t",
        ),
        ("SELECT a-1--1 AS x FROM t", &[], "SELECT a-1--1 AS x FROM t"),
        // Optimizer hints reach TiDB verbatim; a ':' inside one is not a
        // parameter. TiDB's /*T! … */ executable comments are removed.
        (
            "SELECT /*+ USE_INDEX(posts, ia) MAX_EXECUTION_TIME(10) */ id FROM posts WHERE a = :p",
            &["p"],
            "SELECT /*+ USE_INDEX(posts, ia) MAX_EXECUTION_TIME(10) */ id FROM posts WHERE a = ?",
        ),
        (
            "SELECT /*+ READ_FROM_STORAGE(TIFLASH[t]) X(a:b) */ id FROM t",
            &[],
            "SELECT /*+ READ_FROM_STORAGE(TIFLASH[t]) X(a:b) */ id FROM t",
        ),
        ("SELECT /*T! , SLEEP(1) */ id FROM t", &[], "SELECT   id FROM t"),
    ];
    for (sql, params, want) in cases {
        let compiled = compile_native_sql(sql).unwrap();
        assert_eq!(compiled.params, params, "{sql}");
        let (rendered, args) = compiled.render(|name| format!("{name}-value"));
        assert_eq!(rendered, want);
        assert_eq!(args, params.iter().map(|p| format!("{p}-value")).collect::<Vec<_>>(), "{sql}");
    }
}

#[test]
fn rejects_sql() {
    for (sql, want) in [
        ("", "empty"),
        ("DELETE FROM posts", "only SELECT"),
        ("UPDATE posts SET a = 1", "only SELECT"),
        ("SHOW TABLES", "only SELECT"),
        ("'x' SELECT 1", "only SELECT"),
        ("WITH x AS (SELECT 1) DELETE FROM posts", "DELETE is not allowed"),
        ("WITH x AS (SELECT 1) UPDATE posts SET a = 1", "UPDATE is not allowed"),
        ("SELECT 1; DROP TABLE posts", "only one statement"),
        ("SELECT 1;;", "only one statement"),
        ("SELECT * FROM posts FOR UPDATE", "UPDATE is not allowed"),
        ("SELECT * FROM posts FOR SHARE", "SHARE is not allowed"),
        ("SELECT * FROM posts LOCK IN SHARE MODE", "LOCK is not allowed"),
        ("SELECT id INTO @x FROM posts", "INTO is not allowed"),
        ("SELECT id FROM posts INTO OUTFILE '/tmp/x'", "INTO is not allowed"),
        ("SELECT @x := 1", ":= assignments"),
        ("SELECT id FROM posts WHERE id = ?", "literal ?"),
        ("SELECT id FROM posts WHERE a = :jwt.sub", "claims are not referenced"),
        ("SELECT id FROM posts WHERE a = :1", "parameter name"),
        ("SELECT 'unterminated FROM t", "unterminated"),
        ("SELECT 1 /* open", "unterminated /*"),
        ("SELECT 1 /*!50000 , SLEEP(1) */", "executable comments"),
        ("SELECT /*+ X(?) */ 1", "optimizer hints"),
        ("SELECT /*+ X(); */ 1", "optimizer hints"),
        ("SELECT /*+ USE_INDEX(t, a) 1", "unterminated /*"),
    ] {
        let err = compile_native_sql(sql).unwrap_err();
        assert!(err.message().contains(want), "{sql}: {err}");
    }
}

#[test]
fn native_queries() {
    let cfg = parse(&format!(
        "{MINIMAL}    native_queries:
      stats:
        allow: true
        columns: [post_id, views]
        filter: \"author_id = :jwt.sub\"
        presets: {{author: \":jwt.sub\"}}
native_queries:
  stats:
    sql: \"SELECT id AS post_id, author_id, views FROM posts WHERE author_id = :author AND views > :min\"
    arguments:
      author: BigInt!
      min: {{type: Int, description: \"View floor\"}}
    columns:
      views: Int!
      post_id: {{name: postId, description: \"The post\"}}
    key: [post_id]
    type_name: PostStat
    root_fields:
      list: {{name: postStats, description: \"Stats\"}}
      connection: postStatsPage
    relationships:
      author: {{type: object, target: users, mapping: {{author_id: id}}}}
"
    ));
    let nq = cfg.native_queries["stats"].as_ref().unwrap();
    assert_eq!(nq.arguments["author"].as_ref().unwrap().r#type, "BigInt!");
    assert_eq!(nq.arguments["min"].as_ref().unwrap().description, "View floor");
    assert_eq!(nq.columns["views"].as_ref().unwrap().r#type, "Int!");
    assert_eq!(nq.columns["post_id"].as_ref().unwrap().name, "postId");
    assert_eq!(nq.root_fields.list.as_ref().unwrap().name, "postStats");
    assert_eq!(nq.root_fields.connection.as_ref().unwrap().name, "postStatsPage");
    let perm = cfg.roles["admin"].as_ref().unwrap().native_queries["stats"].as_ref().unwrap();
    assert!(perm.allow);
    assert_eq!(perm.presets["author"], ":jwt.sub");
    // The relationship target has to be introspected.
    assert!(cfg.named_tables().contains(&"users".to_string()));
    assert_eq!(parse_scalar_type(" BigInt! "), ("BigInt", true));
}

#[test]
fn native_query_options_rejected() {
    for (extra, want) in [
        ("columns: {id: Nope}", "not a known scalar"),
        ("columns: {id: {name: _and}}", "logical operator"),
        ("columns: {id: {name: \"bad name\"}}", "not a valid GraphQL name"),
        ("key: [id, id]", "listed twice"),
        ("type_name: \"1x\"", "type_name"),
        ("root_fields: {connection: page}", "a connection needs key"),
        ("root_fields: {list: {name: \"a-b\"}}", "not a valid GraphQL name"),
        ("relationships: {r: {foreign_key: fk_x}}", "foreign_key does not apply"),
        ("relationships: {r: {type: object, target: users}}", "needs target and mapping"),
        (
            "relationships: {_or: {type: object, target: users, mapping: {id: id}}}",
            "not a usable relationship field name",
        ),
    ] {
        let sql = "SELECT id FROM posts WHERE author_id = :a";
        let yaml =
            format!("{MINIMAL}native_queries:\n  q:\n    sql: \"{sql}\"\n    arguments: {{a: BigInt!}}\n    {extra}\n");
        assert_rejected(&yaml, want);
    }
}

#[test]
fn native_queries_rejected() {
    for (query, want) in [
        ("q: {sql: \"DELETE FROM posts\"}", "native_queries.q.sql: only SELECT"),
        ("q: {sql: \"SELECT :a AS x\"}", "parameter :a is not declared"),
        ("q: {sql: \"SELECT 1 AS x\", arguments: {a: Int}}", "not used in the sql"),
        ("q: {sql: \"SELECT :a AS x\", arguments: {a: JSON}}", "is not supported"),
        ("q: {sql: \"SELECT :a AS x\", arguments: {a: \"[Int]\"}}", "is not supported"),
        ("q: {sql: \"SELECT :jwt AS x\", arguments: {jwt: Int}}", "reserved"),
        ("q: {sql: \"SELECT 1 AS x\", arguments: {a: {description: x}}}", "type is required"),
        ("\"bad-name\": {sql: \"SELECT 1 AS x\"}", "not a valid GraphQL name"),
        ("q: {sql: \"SELECT 1 AS x\", bogus: 1}", "bogus"),
    ] {
        assert_rejected(&format!("{MINIMAL}native_queries:\n  {query}\n"), want);
    }
    assert_rejected(&format!("{MINIMAL}    native_queries: {{missing: true}}\n"), "no such entry under native_queries");
    let queries = "native_queries:\n  q: {sql: \"SELECT :a AS x\", arguments: {a: Int}}\n";
    for (grant, want) in [
        ("{allow: true, check: \"x = 1\"}", "check applies to table writes only"),
        ("{allow: true, presets: {x: \"1\"}}", "not a declared argument"),
        ("{allow: true, presets: {a: \":jwt.bad path\"}}", "invalid claim path"),
        ("{allow: true, filter_operators: [eq]}", "not an operator name"),
    ] {
        assert_rejected(&format!("{MINIMAL}    native_queries: {{q: {grant}}}\n{queries}"), want);
    }
}
