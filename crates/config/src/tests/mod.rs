use std::ffi::OsString;

use crate::{Config, OpPerm};

mod config;
mod filtering;
mod native;
mod runtime;
mod subscriptions;
mod tables;

const MINIMAL: &str = r#"
database:
  schema: appdb
jwt:
  algorithm: HS256
  secret: "0123456789abcdef0123456789abcdef"
roles:
  admin:
    tables:
      "*":
        select: true
"#;

/// Parses with exactly these environment variables.
fn parse_env(yaml: &str, env: &[(&str, &str)]) -> Result<Config, String> {
    let lookup = |name: &str| env.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v));
    Config::parse_with_env(yaml.as_bytes(), &lookup).map_err(|err| err.to_string())
}

#[track_caller]
fn parse(yaml: &str) -> Config {
    match parse_env(yaml, &[]) {
        Ok(cfg) => cfg,
        Err(err) => panic!("{err}\n{yaml}"),
    }
}

#[track_caller]
fn assert_rejected(yaml: &str, want: &str) {
    match parse_env(yaml, &[]) {
        Ok(_) => panic!("accepted, want an error containing {want:?}\n{yaml}"),
        Err(err) => assert!(err.contains(want), "got {err:?}, want {want:?}\n{yaml}"),
    }
}

/// The minimal config with other permissions on the admin's "*" table.
fn with_perms(block: &str) -> String {
    MINIMAL.replacen("select: true", block, 1)
}

/// The minimal config with extra lines in the jwt section.
fn with_jwt(extra: &str) -> String {
    MINIMAL.replacen("  algorithm: HS256\n", &format!("  algorithm: HS256\n{extra}"), 1)
}

/// The minimal config with extra lines in the database section.
fn with_db(extra: &str) -> String {
    MINIMAL.replacen("  schema: appdb\n", &format!("  schema: appdb\n{extra}"), 1)
}

/// The admin's select permission on "*".
fn select(cfg: &Config) -> &OpPerm {
    let role = cfg.roles["admin"].as_ref().unwrap();
    role.tables["*"].as_ref().unwrap().select.as_ref().unwrap()
}
