//! YAML inputs: the configs shipped with the gateway and a large generated
//! one, all valid for `gqlgate_config::Config::parse`.

use std::fmt::Write;

/// The value `${GQLGATE_JWT_SECRET}` expands to: every shipped config needs
/// one of at least 32 bytes that does not look like a placeholder.
pub const JWT_SECRET: &str = "bench-0123456789abcdefghijklmnopqrstuvwxyz";

/// The configs shipped in the repository: name and text.
pub fn shipped() -> Vec<(&'static str, String)> {
    vec![
        ("gqlgate.yaml", include_str!("../../gqlgate.yaml").to_owned()),
        ("example/gqlgate.yaml", include_str!("../../example/gqlgate.yaml").to_owned()),
        ("deploy/kubernetes/gqlgate.yaml", include_str!("../../deploy/kubernetes/gqlgate.yaml").to_owned()),
    ]
}

/// A config of about `bytes` bytes for a database of many tables: table
/// shaping, relationships, roles with column lists and filters, block
/// scalars, anchors, aliases and merge keys, comments and quoted strings.
pub fn large(bytes: usize) -> String {
    // Each table adds about this much over the whole document.
    const PER_TABLE: usize = 1_150;
    let n = bytes.div_ceil(PER_TABLE).max(2);
    let mut y = String::from(
        "# Generated: a gateway over a large schema.\n\
         version: 1\n\
         database:\n  host: tidb.internal\n  port: 4000\n  user: gateway\n  password: \"\"\n  schema: bench\n\
         server:\n  host: 0.0.0.0\n  port: 8080\n  path: /graphql\n  graphiql: false\n\
         jwt:\n  algorithm: HS256\n  secret: ${GQLGATE_JWT_SECRET}\n  anonymous_role: anonymous\n  leeway_seconds: 30\n\
         schema_gen:\n  default_page_size: 25\n  max_page_size: 200\n\
         tables:\n",
    );
    let columns = |i: usize| format!("[id, name, status, owner_id, amount_{i}, created_at, updated_at]");
    for i in 0..n {
        let next = (i + 1) % n;
        let _ = write!(
            y,
            "  table_{i}:                 # entity {i}\n    \
               primary_key: [id]\n    \
               description: \"Generated table {i}: a \\\"quoted\\\" word, caf\u{e9}, \u{fc}ber.\"\n    \
               columns:\n      created_at: createdAt\n      amount_{i}: {{name: amount}}\n    \
               relationships:\n      \
                 next: {{type: object, target: table_{next}, mapping: {{next_id: id}}}}\n      \
                 children:\n        type: array\n        target: table_{next}\n        mapping:\n          id: parent_id\n"
        );
    }
    y.push_str("roles:\n  admin:\n    tables:\n");
    for i in 0..n {
        let _ = write!(
            y,
            "      table_{i}: &admin_{i}\n        select: true\n        insert: true\n        update: true\n        delete: true\n"
        );
    }
    y.push_str("  author:\n    tables:\n");
    for i in 0..n {
        let cols = columns(i);
        let _ = write!(
            y,
            "      table_{i}:\n        \
                 select:\n          allow: true\n          columns: {cols}\n          filter: \"owner_id = :jwt.sub OR status = 'public'\"\n        \
                 insert:\n          allow: true\n          columns: [name, status, amount_{i}]\n          presets:\n            owner_id: \":jwt.sub\"\n          \
                   check: |\n            status IN ('draft', 'review')\n            AND amount_{i} >= 0\n        \
                 update:\n          allow: true\n          columns: [name, status]\n          filter: 'owner_id = :jwt.sub'\n"
        );
    }
    y.push_str("  auditor:\n    tables:\n");
    for i in 0..n {
        // Every other table merges the admin rule and overrides one key.
        if i % 2 == 0 {
            let _ = writeln!(y, "      table_{i}: *admin_{i}");
        } else {
            let _ = writeln!(y, "      table_{i}:\n        <<: *admin_{i}\n        delete: false");
        }
    }
    y.push_str("  anonymous:\n    tables:\n");
    for i in 0..n {
        let _ = writeln!(
            y,
            "      table_{i}: {{select: {{allow: true, columns: [id, name], filter: \"status = 'public'\"}}}}"
        );
    }
    y
}

/// Every YAML input of the benchmarks: name and text.
pub fn inputs() -> Vec<(&'static str, String)> {
    let mut inputs = shipped();
    inputs.push(("large_200k", large(200_000)));
    inputs
}

/// Sets `GQLGATE_JWT_SECRET` for `Config::parse`. Call before any thread
/// starts.
pub fn set_env() {
    // SAFETY: called first thing in main, while the process has one thread.
    unsafe { std::env::set_var("GQLGATE_JWT_SECRET", JWT_SECRET) };
}
