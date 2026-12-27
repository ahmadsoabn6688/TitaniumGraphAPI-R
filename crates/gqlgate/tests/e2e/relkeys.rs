//! End-to-end tests for how relationship batches match child rows to parent
//! keys (character keys follow the column collation) and for nested reads in
//! the response of a multi-mutation request.

use serde_json::json;

use crate::harness::{Env, GqlResult, Setup};
use crate::helpers::*;

/// admin reads everything; scout sees players without the score column and
/// never player 3; anonymous sees only teams.
const COLLATION_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  scout:
    tables:
      teams:
        select: true
      players:
        select:
          allow: true
          columns: [id, team_code, nick]
          filter: "id <> 3"
  anonymous:
    tables:
      teams:
        select: true
"#;

/// teams.code is utf8mb4_general_ci (case insensitive, PAD SPACE), so
/// players.team_code values 'ABC', 'abc' and 'Abc' all reference team 'abc',
/// and 'def' references 'def '. The list, the aggregate and the object
/// relationship must all agree with SQL equality.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_relationship_collation_keys() {
    let setup = Setup::default().roles_yaml(COLLATION_ROLES).sql([
        "CREATE TABLE teams (code VARCHAR(10) COLLATE utf8mb4_general_ci PRIMARY KEY, name VARCHAR(20) NOT NULL)",
        "CREATE TABLE players (id BIGINT PRIMARY KEY, team_code VARCHAR(10) COLLATE utf8mb4_general_ci NOT NULL, \
         nick VARCHAR(20) COLLATE utf8mb4_bin NOT NULL, score INT NOT NULL, \
         CONSTRAINT fk_players_team FOREIGN KEY (team_code) REFERENCES teams (code))",
        "INSERT INTO teams VALUES ('abc', 'Alpha'), ('xyz', 'Xray'), ('def ', 'Delta'), ('nil', 'Empty')",
        "INSERT INTO players VALUES (1, 'ABC', 'ann', 10), (2, 'abc', 'bob', 20), (3, 'Abc', 'cy', 30), \
         (4, 'xyz', 'dee', 5), (5, 'def', 'eve', 7)",
        // utf8mb4_bin is case-sensitive but PAD SPACE: 'ann ' references
        // 'ann', 'ANN' references 'ANN ', and nothing crosses case.
        "CREATE TABLE badges (nick VARCHAR(20) COLLATE utf8mb4_bin PRIMARY KEY)",
        "CREATE TABLE awards (id BIGINT PRIMARY KEY, nick VARCHAR(20) COLLATE utf8mb4_bin NOT NULL, \
         CONSTRAINT fk_awards_badge FOREIGN KEY (nick) REFERENCES badges (nick))",
        "INSERT INTO badges VALUES ('ann'), ('ANN ')",
        "INSERT INTO awards VALUES (1, 'ann '), (2, 'ANN'), (3, 'ann')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 1);
    let q = "{ teams_connection { nodes {
        code
        players { id }
        top: players(limit: 2, order_by: [{id: desc}]) { id }
        players_aggregate { count count_distinct { team_code } }
        many: players_aggregate(where: {id: {_gt: 1}}) { count }
    } } }";

    /// Per team: code, players, top players, count, many.
    type Want = (&'static str, &'static [i64], &'static [i64], i64, i64);
    #[track_caller]
    fn check(r: &GqlResult, rows: &[Want]) {
        let n = r.list("teams_connection.nodes").len();
        assert_eq!(n, rows.len(), "teams: {}", r.raw);
        for (i, (code, ids, top, count, many)) in rows.iter().enumerate() {
            let p = format!("teams_connection.nodes.{i}.");
            want_string(r, &format!("{p}code"), code);
            want_ids(&format!("{code} players"), r.ids(&format!("{p}players")), ids);
            want_ids(&format!("{code} top players"), r.ids(&format!("{p}top")), top);
            want_int(r, &format!("{p}players_aggregate.count"), *count);
            want_int(r, &format!("{p}many.count"), *many);
            if *count > 0 {
                // one value under the collation
                want_int(r, &format!("{p}players_aggregate.count_distinct.team_code"), 1);
            }
        }
    }
    // Teams in PK order: 'abc', 'def ', 'nil', 'xyz'.
    let r = env.must_gql(&admin, q, json!(null)).await;
    check(
        &r,
        &[
            ("abc", &[1, 2, 3], &[3, 2], 3, 2),
            ("def ", &[5], &[5], 1, 1),
            ("nil", &[], &[], 0, 0),
            ("xyz", &[4], &[4], 1, 1),
        ],
    );

    // Object relationship: every player finds its team whatever the case.
    let q2 = "{ players_connection { nodes { id team_code teams { code name } } } }";
    let r = env.must_gql(&admin, q2, json!(null)).await;
    for (i, name) in ["Alpha", "Alpha", "Alpha", "Xray", "Delta"].into_iter().enumerate() {
        want_string(&r, &format!("players_connection.nodes.{i}.teams.name"), name);
    }

    // Case-sensitive PAD SPACE keys: badges in PK order 'ANN ', 'ann'.
    let q3 = "{
        badges_connection { nodes { nick awards { id } awards_aggregate { count } } }
        awards_connection { nodes { id badges { nick } } }
    }";
    let r = env.must_gql(&admin, q3, json!(null)).await;
    for (i, want) in [&[2][..], &[1, 3]].into_iter().enumerate() {
        let p = format!("badges_connection.nodes.{i}");
        want_ids(&p, r.ids(&format!("{p}.awards")), want);
        want_int(&r, &format!("{p}.awards_aggregate.count"), want.len() as i64);
    }
    for (i, nick) in ["ann", "ANN ", "ann"].into_iter().enumerate() {
        want_string(&r, &format!("awards_connection.nodes.{i}.badges.nick"), nick);
    }

    // The scout's row filter hides player 3 from the list and the aggregate
    // alike, and the hidden score column can be neither aggregated nor
    // filtered on.
    let scout = env.token("scout", 9);
    let r = env.must_gql(&scout, q, json!(null)).await;
    check(
        &r,
        &[
            ("abc", &[1, 2], &[2, 1], 2, 1),
            ("def ", &[5], &[5], 1, 1),
            ("nil", &[], &[], 0, 0),
            ("xyz", &[4], &[4], 1, 1),
        ],
    );
    let r = env.must_gql(&scout, "{ players_connection { nodes { id teams { code } } } }", json!(null)).await;
    want_ids("scout players", r.ids("players_connection.nodes"), &[1, 2, 4, 5]);
    for (q, want) in [
        ("{ teams_connection { nodes { players_aggregate { sum { score } } } } }", "sum"),
        ("{ teams_connection { nodes { players_aggregate(where: {score: {_gt: 0}}) { count } } } }", "score"),
        ("{ teams_connection { nodes { players { score } } } }", "score"),
    ] {
        env.gql(&scout, q, json!(null)).await.must_fail(want);
    }
    // anonymous cannot follow teams to players at all.
    env.gql("", "{ teams_connection { nodes { players_aggregate { count } } } }", json!(null))
        .await
        .must_fail("players_aggregate");
}

/// In `mutation { a: ... b: ... }` the rows nested under a's response
/// (relationships and <rel>_aggregate) show the database after a, not after b.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_mutation_nested_reads_per_mutation() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);

    // Ada's posts: 1 (views 420) and 2 (views 3).
    let q = r#"mutation {
        a: update_posts_by_pk(id: 1, _set: {views: 1}) { id author { posts_aggregate { sum { views } } posts(order_by: [{id: asc}]) { views } } }
        b: update_posts_by_pk(id: 1, _set: {views: 1000}) { id author { posts_aggregate { sum { views } } posts(order_by: [{id: asc}]) { views } } }
        c: insert_comments_one(object: {id: 9, post_id: 1, user_id: 4, body: "x"}) { post { comments_aggregate { count } } }
    }"#;
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "a.author.posts_aggregate.sum.views", 4);
    want_int(&r, "a.author.posts.0.views", 1);
    want_int(&r, "b.author.posts_aggregate.sum.views", 1003);
    want_int(&r, "b.author.posts.0.views", 1000);
    want_int(&r, "c.post.comments_aggregate.count", 3);

    // A single mutation still reads its own result.
    let q = "mutation { update_posts_by_pk(id: 2, _set: {views: 6}) { author { posts_aggregate { sum { views } } } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "update_posts_by_pk.author.posts_aggregate.sum.views", 1006);

    // The author role: ada (sub 1) retitles her post twice; each response
    // shows its own title. She cannot touch grace's post or set views.
    let ada = env.token("author", 1);
    let q = r#"mutation {
        a: update_posts_by_pk(id: 1, _set: {title: "A"}) { author { posts(where: {id: {_eq: 1}}) { title } } }
        b: update_posts_by_pk(id: 1, _set: {title: "B"}) { author { posts(where: {id: {_eq: 1}}) { title } } }
        g: update_posts_by_pk(id: 3, _set: {title: "hijack"}) { id }
    }"#;
    let r = env.must_gql(&ada, q, json!(null)).await;
    want_string(&r, "a.author.posts.0.title", "A");
    want_string(&r, "b.author.posts.0.title", "B");
    want_null(&r, "g"); // someone else's post
    assert_eq!(env.query_string("SELECT title FROM posts WHERE id = 3", &[]).await, "Compilers for humans");
    let q = r#"mutation { a: update_posts_by_pk(id: 1, _set: {views: 5}) { id } b: update_posts_by_pk(id: 1, _set: {title: "C"}) { id } }"#;
    env.gql(&ada, q, json!(null)).await.must_fail("views");
}
