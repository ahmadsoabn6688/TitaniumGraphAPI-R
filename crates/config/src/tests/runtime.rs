use super::*;
use crate::DEFAULT_ROLE_HEADER;

#[test]
fn role_selection_defaults() {
    let cfg = parse(MINIMAL);
    assert_eq!(cfg.jwt.role_header, DEFAULT_ROLE_HEADER);
    assert!(!cfg.jwt.allowed_roles_configured());
}

#[test]
fn max_parallel_root_fields() {
    let yaml = |pool: &str, cap: &str| format!("{}server: {{port: 8080{cap}}}\n", with_db(pool));
    for (pool, cap, want) in [
        ("", "", 4), // the pool defaults to 10
        ("  max_open_conns: 3\n", "", 1),
        ("  max_open_conns: 2\n", "", 1),
        ("  max_open_conns: 10\n", ", max_parallel_root_fields: 9", 9),
        // Serial (1) holds one connection per request: any pool will do.
        ("  max_open_conns: 1\n", ", max_parallel_root_fields: 1", 1),
        ("", ", max_parallel_root_fields: 1", 1),
    ] {
        assert_eq!(parse(&yaml(pool, cap)).server.max_parallel_root_fields, want, "{pool}{cap}");
    }
    // A cap equal to the pool lets one request hold every connection.
    let want = "must be less than database.max_open_conns";
    assert_rejected(&yaml("  max_open_conns: 3\n", ", max_parallel_root_fields: 5"), want);
    assert_rejected(&yaml("  max_open_conns: 10\n", ", max_parallel_root_fields: 10"), want);
    assert_rejected(&yaml("", ", max_parallel_root_fields: -1"), "max_parallel_root_fields");
}

#[test]
fn allowed_roles() {
    let jwt = parse(&with_jwt("  allowed_roles_claim: roles\n  role_header: X-Role\n")).jwt;
    assert!(jwt.allowed_roles_configured() && !jwt.allowed_roles_from_db());
    assert_eq!(jwt.role_header, "X-Role");

    let yaml = with_jwt("  role_lookup: {table: users, allowed_roles_table: {table: user_roles}}\n");
    let jwt = parse(&yaml).jwt;
    assert!(jwt.allowed_roles_from_db());
    let at = jwt.role_lookup.allowed_roles_table.unwrap();
    assert_eq!((at.schema.as_str(), at.id_column.as_str(), at.role_column.as_str()), ("appdb", "user_id", "role"));

    for (extra, want) in [
        ("role_header: \"X Role\"", "not a valid HTTP header name"),
        ("role_header: authorization", "cannot be authorization"),
        ("role_lookup: {allowed_roles_column: roles}", "need jwt.role_lookup.table"),
        ("allowed_roles_claim: roles\n  role_lookup: {table: users, allowed_roles_column: roles}", "at most one"),
        ("role_lookup: {table: users, allowed_roles_table: {id_column: uid}}", "allowed_roles_table.table is required"),
    ] {
        assert_rejected(&with_jwt(&format!("  {extra}\n")), want);
    }
}

const JSON_TYPES: &str = r#"
json_types:
  Profile:
    description: "A profile"
    fields:
      name: String
      age: {type: Int, description: "Years"}
      zip: {type: String, key: "zip-code"}
      address: Address
      tags: "[String]"
      contacts: "[Address]"
      extra: JSON
  Address:
    fields:
      city: String
      parent: Address
tables:
  people:
    columns:
      profile: {json_type: Profile}
      history: {name: past, json_type: "[Address]"}
"#;

#[test]
fn json_types() {
    let base = format!("{MINIMAL}{JSON_TYPES}");
    let cfg = parse(&base);
    let profile = cfg.json_types["Profile"].as_ref().unwrap();
    let field = |name: &str| profile.fields[name].as_ref().unwrap();
    assert_eq!(profile.description, "A profile");
    assert_eq!(field("name").r#type, "String");
    assert_eq!(field("age").description, "Years");
    assert_eq!((field("zip").json_key("zip"), field("name").json_key("name")), ("zip-code", "name"));
    let history = cfg.tables["people"].as_ref().unwrap().columns["history"].as_ref().unwrap();
    assert_eq!((history.name.as_str(), history.json_type.as_str()), ("past", "[Address]"));

    let name = "      name: String\n";
    for (from, to, want) in [
        (name, "      name: Strin\n", "\"Strin\" is neither"),
        (name, "      name: \"String!\"\n", "non-null (!) is not supported"),
        (name, "      name: \"[String\"\n", "unbalanced"),
        (name, "      name: \"[[[[[String]]]]]\"\n", "nest at most"),
        (name, "      name: {key: n}\n", "type is required"),
        (name, "      name: String\n      other: {type: String, key: name}\n", "both read the JSON key"),
        ("{json_type: Profile}", "{json_type: Nope}", "\"Nope\" is neither"),
        ("{json_type: Profile}", "{json_type: String}", "must be (a list of) a type declared"),
        ("  Address:\n", "  String:\n    fields: {a: Int}\n  Address:\n", "built-in scalar"),
    ] {
        assert_rejected(&base.replacen(from, to, 1), want);
    }
    assert_rejected(&format!("{base}    root_fields:\n      by_pk: {{json_type: Profile}}\n"), "columns only");
}

#[test]
fn request_limits() {
    let server = |lines: &str| format!("{}server:\n{lines}", with_db("  max_open_conns: 6\n"));
    let s = parse(&server("  port: 8080\n")).server;
    assert_eq!(
        (s.max_operations, s.max_aliases, s.max_query_cost, s.max_concurrent_requests),
        (50, 100, 50_000, 24),
        "defaults; concurrent requests follow the pool"
    );
    assert_eq!((s.max_connections, s.read_timeout_seconds, s.hsts_max_age_seconds), (10_000, 10, 0));
    let s = parse(&server(
        "  max_operations: -1\n  max_aliases: 7\n  max_query_cost: -1\n  max_concurrent_requests: 3\n  \
         max_connections: -1\n  read_timeout_seconds: 2\n  hsts_max_age_seconds: 600\n",
    ))
    .server;
    assert_eq!((s.max_operations, s.max_aliases, s.max_query_cost, s.max_concurrent_requests), (-1, 7, -1, 3));
    assert_eq!((s.max_connections, s.read_timeout_seconds, s.hsts_max_age_seconds), (-1, 2, 600));
    for key in [
        "max_operations",
        "max_aliases",
        "max_query_cost",
        "max_concurrent_requests",
        "max_connections",
        "read_timeout_seconds",
    ] {
        let want = format!("server.{key} must be positive, or -1 for no limit (got -2)");
        assert_rejected(&server(&format!("  {key}: -2\n")), &want);
    }
    assert_rejected(&server("  hsts_max_age_seconds: -1\n"), "server.hsts_max_age_seconds must be >= 0");
}

#[test]
fn introspection_per_role() {
    let roles = "roles:\n  admin:\n    tables: {\"*\": {select: true}}\n  anonymous:\n    introspection: false\n  \
                 bare:\n  open:\n    introspection: true\n";
    let yaml = |server: &str| {
        let base = MINIMAL.split("roles:").next().unwrap();
        format!("{base}server:\n  port: 8080\n{server}{roles}")
    };
    let cfg = parse(&yaml(""));
    let allowed = |cfg: &Config| ["admin", "anonymous", "bare", "open", "missing"].map(|r| cfg.introspection(r));
    assert_eq!(allowed(&cfg), [true, false, true, true, true], "on unless a role turns it off");
    let cfg = parse(&yaml("  introspection: false\n"));
    assert_eq!(allowed(&cfg), [false, false, false, true, false], "off unless a role turns it on");
    assert_rejected(&yaml("  introspection: maybe\n"), "line 9: cannot unmarshal !!str `maybe` into bool");
}
