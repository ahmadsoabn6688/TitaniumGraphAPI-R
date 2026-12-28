//! Command gqlgate-seed loads a .sql file into the database of a gqlgate
//! config. It is for the demo: `docker compose up` runs it once before the
//! gateway starts.
//!
//! ```text
//! gqlgate-seed -config example/gqlgate.yaml -file example/seed.sql
//! ```
//!
//! It connects without selecting a schema, so that the file may create it.
//! The demo file drops and recreates its schema, so the seeder refuses hosts
//! other than local and demo ones (`GQLGATE_SEED_ALLOW_ANY_HOST=1` overrides),
//! and leaves a schema that already has tables alone, so that a restart keeps
//! what you changed (`GQLGATE_SEED_FORCE=1` reloads it).

#![forbid(unsafe_code)]

use std::iter::Peekable;
use std::process::ExitCode;
use std::str::Chars;
use std::time::{Duration, Instant};

use gqlgate::config::Config;
use gqlgate::db::{Db, DbOptions};

const USAGE: &str = "Usage of gqlgate-seed:
  -config string
    \tgqlgate YAML config, for its database settings (default \"gqlgate.yaml\")
  -file string
    \tSQL file to execute (default \"example/seed.sql\")
";

/// Hosts the destructive demo seed may run against without an override.
const LOCAL_HOSTS: &[&str] = &["tidb", "127.0.0.1", "localhost", "::1", "host.docker.internal"];

/// How long to wait for the database by default (`GQLGATE_WAIT_DB` overrides).
const DEFAULT_WAIT: Duration = Duration::from_secs(90);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let (config, file) = match parse_flags(std::env::args().skip(1)) {
        Ok(Some(paths)) => paths,
        Ok(None) => {
            eprint!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(problem) => {
            eprint!("{problem}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&config, &file).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("seed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `-config` and `-file`, with one or two dashes, as `-name value` or
/// `-name=value`. None asks for the usage.
fn parse_flags(args: impl IntoIterator<Item = String>) -> Result<Option<(String, String)>, String> {
    let (mut config, mut file) = ("gqlgate.yaml".to_owned(), "example/seed.sql".to_owned());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let flag = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .ok_or_else(|| format!("unexpected argument {arg:?}"))?;
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag, None),
        };
        let target = match name {
            "h" | "help" => return Ok(None),
            "config" => &mut config,
            "file" => &mut file,
            _ => return Err(format!("flag provided but not defined: -{name}")),
        };
        *target = match inline {
            Some(value) => value,
            None => args.next().ok_or_else(|| format!("flag needs an argument: -{name}"))?,
        };
    }
    Ok(Some((config, file)))
}

async fn run(config_path: &str, file: &str) -> Result<(), String> {
    let cfg = Config::load(config_path).map_err(|e| e.to_string())?;
    let sql = std::fs::read_to_string(file).map_err(|e| format!("read {file}: {e}"))?;
    let statements = split_statements(&sql);

    let d = &cfg.database;
    let host = d.host.trim_start_matches('[').trim_end_matches(']');
    if !LOCAL_HOSTS.contains(&host) && !env_flag("GQLGATE_SEED_ALLOW_ANY_HOST") {
        return Err(format!(
            "refusing to seed non-local host {host:?} (this drops and recreates the schema); \
             set GQLGATE_SEED_ALLOW_ANY_HOST=1 to override"
        ));
    }

    let mut options = DbOptions::try_from(d).map_err(|e| e.to_string())?;
    // No default schema: the file creates it. One connection, so that `USE`
    // keeps its effect for the statements after it.
    options.schema = String::new();
    options.max_open_conns = 1;
    options.max_idle_conns = 1;
    let db = Db::open_with(options);
    let result = seed(&db, d.host.as_str(), d.port, &d.schema, &statements).await;
    db.close().await;
    match result? {
        Seeded::Kept => {
            println!("seed: schema {:?} already has tables; left as is (GQLGATE_SEED_FORCE=1 reloads it)", d.schema);
        }
        Seeded::Loaded => println!("executed {} statements from {file}", statements.len()),
    }
    Ok(())
}

enum Seeded {
    Kept,
    Loaded,
}

async fn seed(db: &Db, host: &str, port: i64, schema: &str, statements: &[String]) -> Result<Seeded, String> {
    wait_for(db, host, port).await?;
    if !env_flag("GQLGATE_SEED_FORCE") {
        let found = db
            .query("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = ?", &[schema.into()])
            .await
            .map_err(|e| e.to_string())?;
        let tables = found.rows.first().and_then(|r| r.first()).and_then(|v| v.as_i64());
        if tables.is_some_and(|n| n > 0) {
            return Ok(Seeded::Kept);
        }
    }
    for (n, stmt) in statements.iter().enumerate() {
        db.exec(stmt, &[]).await.map_err(|e| format!("statement {} failed: {e}\n{stmt}", n + 1))?;
    }
    Ok(Seeded::Loaded)
}

/// Retries until the database answers (compose starts the seeder alongside it).
async fn wait_for(db: &Db, host: &str, port: i64) -> Result<(), String> {
    let wait = std::env::var("GQLGATE_WAIT_DB")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map_or(DEFAULT_WAIT, Duration::from_secs);
    let until = Instant::now() + wait;
    loop {
        match db.ping().await {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= until => return Err(format!("database at {host}:{port} not reachable: {e}")),
            Err(_) => {
                println!("seed: waiting for database...");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1")
}

/// Splits a SQL script on the semicolons that end statements: not those in
/// quoted strings, quoted names or comments. Comments are left out. (The Go
/// seeder split on every semicolon outside `--` lines.)
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' => copy_quoted(c, &mut chars, &mut cur),
            // "--" starts a comment only when white space or the end follows.
            '-' if chars.peek() == Some(&'-') && {
                let mut ahead = chars.clone();
                ahead.next();
                ahead.peek().is_none_or(|n| n.is_whitespace())
            } =>
            {
                skip_line(&mut chars);
            }
            '#' => skip_line(&mut chars),
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for d in chars.by_ref() {
                    if prev == '*' && d == '/' {
                        break;
                    }
                    prev = d;
                }
                cur.push(' ');
            }
            ';' => push_statement(&mut out, &mut cur),
            _ => cur.push(c),
        }
    }
    push_statement(&mut out, &mut cur);
    out
}

/// Copies a quoted string or name, its closing quote included. A doubled
/// quote stays inside, and so does a backslash escape in a string.
fn copy_quoted(quote: char, chars: &mut Peekable<Chars<'_>>, cur: &mut String) {
    cur.push(quote);
    while let Some(d) = chars.next() {
        cur.push(d);
        if d == '\\' && quote != '`' {
            if let Some(e) = chars.next() {
                cur.push(e);
            }
        } else if d == quote {
            if chars.peek() != Some(&quote) {
                return;
            }
            cur.extend(chars.next());
        }
    }
}

fn skip_line(chars: &mut Peekable<Chars<'_>>) {
    for d in chars.by_ref() {
        if d == '\n' {
            break;
        }
    }
}

fn push_statement(out: &mut Vec<String>, cur: &mut String) {
    let stmt = cur.trim();
    if !stmt.is_empty() {
        out.push(stmt.to_owned());
    }
    cur.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_split_outside_strings_and_comments() {
        let sql = "-- a comment; with a semicolon\nCREATE TABLE t (a INT); # another;\n\
                   INSERT INTO t VALUES ('x;y', \"it\"\"s;\", 'a\\'b;'); /* block; */ SELECT `we;ird`;\n\
                   SELECT 5--3;  \n";
        assert_eq!(
            split_statements(sql),
            [
                "CREATE TABLE t (a INT)",
                "INSERT INTO t VALUES ('x;y', \"it\"\"s;\", 'a\\'b;')",
                "SELECT `we;ird`",
                "SELECT 5--3",
            ]
        );
    }

    #[test]
    fn the_demo_seed_splits() {
        let statements = split_statements(include_str!("../../../../example/seed.sql"));
        assert!(statements[0].starts_with("DROP DATABASE IF EXISTS appdb"), "{:?}", statements[0]);
        assert!(statements.iter().all(|s| !s.contains("-- ")), "comments are left out");
        assert!(statements.iter().any(|s| s.starts_with("CREATE VIEW post_stats")));
    }

    #[test]
    fn flags() {
        let parse = |args: &[&str]| parse_flags(args.iter().map(|a| (*a).to_owned()));
        assert_eq!(parse(&[]), Ok(Some(("gqlgate.yaml".into(), "example/seed.sql".into()))));
        assert_eq!(parse(&["-config", "a.yaml", "--file=b.sql"]), Ok(Some(("a.yaml".into(), "b.sql".into()))));
        assert_eq!(parse(&["-h"]), Ok(None));
        assert!(parse(&["-nope"]).is_err());
        assert!(parse(&["-file"]).is_err());
    }
}
