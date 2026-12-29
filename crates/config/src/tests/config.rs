use super::*;
use crate::{COUNT_TYPE_BIG_INT, COUNT_TYPE_INT, MUTATION_RESPONSE_PER_TABLE, MUTATION_RESPONSE_SHARED};

const SECRET: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn config_is_shareable() {
    fn check<T: Clone + std::fmt::Debug + Send + Sync + 'static>() {}
    check::<Config>();
}

#[test]
fn defaults() {
    let cfg = parse(MINIMAL);
    assert_eq!((cfg.database.port, cfg.server.port, cfg.server.path.as_str()), (4000, 8080, "/graphql"));
    assert_eq!(cfg.server.max_query_depth, 15);
    assert_eq!((cfg.server.max_response_rows, cfg.server.max_response_bytes), (Some(10_000), Some(10 << 20)));
    assert_eq!((cfg.server.response_row_limit(), cfg.server.response_byte_limit()), (Some(10_000), Some(10 << 20)));
    // Development settings are off.
    assert!(!cfg.server.debug && !cfg.server.expose_db_errors && !cfg.jwt.allow_insecure_secret);
    assert_eq!((cfg.jwt.max_token_lifetime_seconds, cfg.jwt.role_lookup.active_column.as_str()), (0, ""));
    // The shorthand grants the one operation.
    assert!(select(&cfg).allow);
    assert!(cfg.roles["admin"].as_ref().unwrap().tables["*"].as_ref().unwrap().insert.is_none());
}

#[test]
fn permission_object_form() {
    let cfg = parse(&with_perms("select: {allow: true, columns: [id, name], filter: \"tenant = :jwt.tenant\"}"));
    let sel = select(&cfg);
    assert!(sel.allow);
    assert_eq!(sel.columns, ["id", "name"]);
    assert_eq!(sel.filter, "tenant = :jwt.tenant");
}

#[test]
fn rejected_basics() {
    assert_rejected(
        &format!("{MINIMAL}\nunknown_key: 1"),
        "line 13: field unknown_key not found in type config.Config",
    );
    assert_rejected(&MINIMAL.replace(SECRET, "short"), "32");
    assert_rejected(&with_jwt("  leeway_seconds: 301\n"), "jwt.leeway_seconds must be at most 300 (got 301)");
    assert!(parse(&with_jwt("  leeway_seconds: 300\n")).jwt.leeway_seconds == 300);
    assert_rejected(&with_jwt("  max_token_lifetime_seconds: -1\n"), "jwt.max_token_lifetime_seconds must be >= 0");
    assert_eq!(parse(&with_jwt("  max_token_lifetime_seconds: 3600\n")).jwt.max_token_lifetime_seconds, 3600);
    assert_rejected(&with_jwt("  anonymous_role: ghost\n"), "ghost");
    // Unset references fail; they do not become empty strings.
    assert_rejected(&MINIMAL.replace(SECRET, "${GQLGATE_TEST_NOT_SET}"), "GQLGATE_TEST_NOT_SET");
}

/// Secrets shipped in sample files, and repeated patterns, are refused unless
/// the config says it is a demo.
#[test]
fn insecure_secrets() {
    let how = "Generate a secret with `openssl rand -base64 48`";
    for (secret, why) in [
        ("dev-secret-change-me-0123456789abcdef", r#"looks like a placeholder (it contains "change-me")"#),
        ("replace-me-with-at-least-32-random-bytes", r#"(it contains "replace-me")"#),
        ("CHANGEME-0123456789abcdef0123456789abcdef", r#"(it contains "changeme")"#),
        ("my-example-secret-0123456789abcdefghij", r#"(it contains "example")"#),
        ("bench-secret-bench-secret-bench-secret", "has only 9 distinct characters"),
        (&"ab".repeat(20), "has only 2 distinct characters"),
    ] {
        let yaml = MINIMAL.replace(SECRET, secret);
        assert_rejected(&yaml, why);
        assert_rejected(&yaml, how);
        let demo = with_jwt("  allow_insecure_secret: true\n").replace(SECRET, secret);
        assert!(parse(&demo).jwt.allow_insecure_secret, "{secret}");
    }
    // Hex output has 16 symbols; base64 output many more.
    for secret in [
        SECRET,
        "4f3c2a1b0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3b",
        "q8Zr0x/Kc1u+TnW3bE7y2aVd9Lp4HsJm6oGfXiUeYtQ=",
    ] {
        assert_eq!(parse(&MINIMAL.replace(SECRET, secret)).jwt.secret, secret);
    }
    // A public key algorithm has no secret to check.
    let rs = MINIMAL.replace(&format!("secret: \"{SECRET}\""), "public_key_file: key.pem").replace("HS256", "RS256");
    assert_eq!(parse(&rs).jwt.algorithm, "RS256");
}

#[test]
fn env_expansion() {
    let yaml = MINIMAL.replace(SECRET, "${GQLGATE_TEST_SECRET}");
    let cfg = parse_env(&yaml, &[("GQLGATE_TEST_SECRET", SECRET)]).unwrap();
    assert_eq!(cfg.jwt.secret, SECRET);
}

#[test]
fn role_lookup() {
    assert!(!parse(MINIMAL).jwt.role_lookup.enabled());

    let rl = parse(&with_jwt("  role_lookup: {table: accounts}\n")).jwt.role_lookup;
    assert!(rl.enabled());
    let columns = (rl.schema.as_str(), rl.id_claim.as_str(), rl.id_column.as_str(), rl.role_column.as_str());
    assert_eq!(columns, ("appdb", "sub", "id", "role"));
    assert_eq!(rl.username_column.as_deref(), Some("username"));
    assert_eq!(rl.password_column.as_deref(), Some("password"));

    // Explicitly empty columns stay empty: the claims are opted out of.
    let yaml = with_jwt("  role_lookup: {table: accounts, username_column: \"\", password_column: \"\"}\n");
    let rl = parse(&yaml).jwt.role_lookup;
    assert_eq!((rl.username_column.as_deref(), rl.password_column.as_deref()), (Some(""), Some("")));

    let rl = parse(&with_jwt("  role_lookup: {table: accounts, active_column: is_active}\n")).jwt.role_lookup;
    assert_eq!(rl.active_column, "is_active");
    assert_rejected(
        &with_jwt("  role_lookup: {active_column: is_active}\n"),
        "jwt.role_lookup.active_column needs jwt.role_lookup.table",
    );
}

#[test]
fn database_env_overrides() {
    let env = [
        ("GQLGATE_DB_HOST", "tidb-prod"),
        ("GQLGATE_DB_PORT", "4001"),
        ("GQLGATE_DB_USER", "svc_gql"),
        ("GQLGATE_DB_PASSWORD", "s3cret"),
        ("GQLGATE_DB_SCHEMA", "proddb"),
    ];
    let db = parse_env(MINIMAL, &env).unwrap().database;
    let got = (db.host.as_str(), db.port, db.user.as_str(), db.password.as_str(), db.schema.as_str());
    assert_eq!(got, ("tidb-prod", 4001, "svc_gql", "s3cret", "proddb"));

    // An explicitly empty password overrides one in the YAML.
    let cfg = parse_env(&with_db("  password: fromyaml\n"), &[("GQLGATE_DB_PASSWORD", "")]).unwrap();
    assert_eq!(cfg.database.password, "");
}

#[test]
fn dsn_forced_params() {
    let dsn = parse(MINIMAL).database.dsn();
    for want in ["parseTime=true", "clientFoundRows=true"] {
        assert!(dsn.contains(want), "{dsn}");
    }
}

#[test]
fn schema_gen_choices() {
    // The default keeps the schema of configs older than count_type: Int!.
    let gen_ = parse(MINIMAL).schema_gen;
    assert_eq!(gen_.count_type, COUNT_TYPE_INT);
    assert_eq!(gen_.mutation_response, MUTATION_RESPONSE_PER_TABLE);

    let gen_ = parse(&format!("{MINIMAL}schema_gen: {{count_type: BigInt, mutation_response: shared}}\n")).schema_gen;
    assert_eq!(gen_.count_type, COUNT_TYPE_BIG_INT);
    assert_eq!(gen_.mutation_response, MUTATION_RESPONSE_SHARED);

    assert_rejected(&format!("{MINIMAL}schema_gen: {{count_type: Long}}\n"), "count_type");
    assert_rejected(&format!("{MINIMAL}schema_gen: {{mutation_response: object}}\n"), "mutation_response");
}

#[test]
fn write_checks() {
    let cfg = parse(&with_perms(
        "insert: {allow: true, check: \"org_id IN (:jwt.orgs)\"}
        update: {allow: true, filter: \"owner = :jwt.sub\", check: \"status <> 'archived'\"}",
    ));
    let perm = cfg.roles["admin"].as_ref().unwrap().tables["*"].as_ref().unwrap();
    assert_eq!(perm.insert.as_ref().unwrap().check, "org_id IN (:jwt.orgs)");
    assert_eq!(perm.update.as_ref().unwrap().check, "status <> 'archived'");

    for block in [
        "select: {allow: true, check: \"1 = 1\"}",
        "delete: {allow: true, check: \"1 = 1\"}",
        "insert: {allow: true, filter: \"a = 1\", check: \"b = 1\"}",
    ] {
        assert_rejected(&with_perms(block), "check");
    }
}

#[test]
fn response_limits() {
    let limits = |rows: &str, bytes: &str| {
        let server =
            parse(&format!("{MINIMAL}server: {{max_response_rows: {rows}, max_response_bytes: {bytes}}}\n")).server;
        (server.response_row_limit(), server.response_byte_limit())
    };
    assert_eq!(limits("5000", "1048576"), (Some(5000), Some(1048576)));
    // -1 says unlimited; 0 keeps the meaning it had when unlimited was the
    // default; null is the same as leaving the key out.
    assert_eq!(limits("-1", "0"), (None, None));
    assert_eq!(limits("~", "~"), (Some(10_000), Some(10 << 20)));
    for key in ["max_response_rows", "max_response_bytes"] {
        assert_rejected(&format!("{MINIMAL}server: {{{key}: -2}}\n"), &format!("server.{key} must be >= -1"));
    }
}

#[test]
fn expose_db_errors_is_its_own_switch() {
    let server = parse(&format!("{MINIMAL}server: {{debug: true}}\n")).server;
    assert!(server.debug && !server.expose_db_errors);
    let server = parse(&format!("{MINIMAL}server: {{expose_db_errors: true}}\n")).server;
    assert!(!server.debug && server.expose_db_errors);
}

#[test]
fn load_reads_a_file() {
    let err = Config::load("no/such/gqlgate.yaml").unwrap_err();
    assert_eq!(err.message(), "read config: open no/such/gqlgate.yaml: no such file or directory");
}

/// Unknown keys are errors in the plain sections. In the types with a short
/// form they always were ignored, which hides typos, so they are reported.
#[test]
fn ignored_keys_are_reported() {
    let yaml = r#"
database: {schema: appdb}
jwt: {algorithm: HS256, secret: "0123456789abcdef0123456789abcdef"}
roles:
  admin:
    tables:
      posts: &posts
        select: {allow: true, colums: [id]}
        insert:
          allow: true
          "chëck\n": "1 = 1"
      "*":
        <<: *posts
        update: {allow: true, <<: {fliter: "id = 1", presets: {x: "1"}}}
    native_queries:
      top: {allow: true, colums: [id]}
tables:
  posts:
    columns:
      title: {name: headline, descripton: x}
      body: text
    root_fields: {list: {nmae: allPosts}}
json_types:
  Profile:
    fields: {name: {type: String, kye: n}}
native_queries:
  top:
    sql: SELECT id FROM posts LIMIT :n
    arguments: {n: {type: Int, default: 3}}
    columns: {id: {type: BigInt, naem: key}}
"#;
    let cfg = parse(yaml);
    assert_eq!(
        cfg.warnings,
        [
            r#"line 8: unknown key "colums" in roles.admin.tables.posts.select is ignored"#,
            r#"line 11: unknown key "chëck\n" in roles.admin.tables.posts.insert is ignored"#,
            r#"line 14: unknown key "fliter" in roles.admin.tables.*.update is ignored"#,
            r#"line 8: unknown key "colums" in roles.admin.tables.*.select is ignored"#,
            r#"line 11: unknown key "chëck\n" in roles.admin.tables.*.insert is ignored"#,
            r#"line 16: unknown key "colums" in roles.admin.native_queries.top is ignored"#,
            r#"line 20: unknown key "descripton" in tables.posts.columns.title is ignored"#,
            r#"line 22: unknown key "nmae" in tables.posts.root_fields.list is ignored"#,
            r#"line 25: unknown key "kye" in json_types.Profile.fields.name is ignored"#,
            r#"line 29: unknown key "default" in native_queries.top.arguments.n is ignored"#,
            r#"line 30: unknown key "naem" in native_queries.top.columns.id is ignored"#,
        ]
    );
    // They change nothing else.
    let clean = parse(&yaml.replace(", colums: [id]", ""));
    assert!(clean.warnings.len() < cfg.warnings.len());
    assert_eq!(clean, cfg);
    assert_ne!(clean, parse(MINIMAL));
    assert!(parse(MINIMAL).warnings.is_empty());
}
