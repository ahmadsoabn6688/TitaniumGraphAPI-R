//! Development tokens for `-print-token`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gqlgate::auth::sign_token;
use gqlgate::config::{Config, quote};
use gqlgate::graphql::exec::parse_json;
use gqlgate::graphql::{Map, Value};

/// Signs (and adds the configured iss/aud to) a development token equivalent to what the (user-provided) signup
/// service would issue. `subject` is the role name in role_claim mode, or the
/// user id when jwt.role_lookup is configured. `ttl` is in nanoseconds; a
/// longer one than jwt.max_token_lifetime_seconds is cut to it, since the
/// gateway would refuse the token.
pub fn mint(cfg: &Config, subject: &str, claims_json: &str, ttl: i64) -> Result<String, String> {
    if !cfg.jwt.algorithm.starts_with("HS") {
        return Err(format!(
            "-print-token requires an HS* algorithm (the config uses {}, whose private key gqlgate does not have)",
            cfg.jwt.algorithm
        ));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    sign_token(&cfg.jwt, claims(cfg, subject, claims_json, now as i128, ttl)?).map_err(|e| e.to_string())
}

fn claims(cfg: &Config, subject: &str, claims_json: &str, now: i128, ttl: i64) -> Result<Map, String> {
    let mut claims = match parse_json(claims_json.as_bytes()) {
        Ok(Value::Map(m)) => Arc::unwrap_or_clone(m),
        Ok(_) => return Err("-claims must be a JSON object".into()),
        Err(e) => return Err(format!("-claims must be a JSON object: {e}")),
    };
    if cfg.jwt.role_lookup.enabled() {
        // The token carries only the user id; the role is read from the
        // identity table when the request arrives.
        let id = subject.parse::<i64>().map_or_else(|_| subject.into(), Value::Int);
        set_claim_path(&mut claims, &cfg.jwt.role_lookup.id_claim, id);
    } else {
        if !cfg.roles.contains_key(subject) {
            return Err(format!("role {} is not defined in the config", quote(subject)));
        }
        set_claim_path(&mut claims, &cfg.jwt.role_claim, subject.into());
    }
    let max = cfg.jwt.max_token_lifetime_seconds;
    let ttl = if max > 0 { i128::from(ttl).min(i128::from(max) * 1_000_000_000) } else { i128::from(ttl) };
    let seconds = |nanos: i128| Value::Int(nanos.div_euclid(1_000_000_000) as i64);
    claims.insert("iat".into(), seconds(now));
    claims.insert("exp".into(), seconds(now + ttl));
    Ok(claims)
}

/// Writes a value at a dot path, creating nested maps as needed (mirrors how
/// the role claim is looked up).
fn set_claim_path(claims: &mut Map, path: &str, value: Value) {
    let Some((first, rest)) = path.split_once('.') else {
        claims.insert(path.into(), value);
        return;
    };
    let mut nested = claims.get(first).and_then(Value::as_map).cloned().unwrap_or_default();
    set_claim_path(&mut nested, rest, value);
    claims.insert(first.into(), Value::map(nested));
}

#[cfg(test)]
mod tests {
    use gqlgate::graphql::exec::to_json_string;

    use super::*;

    fn config(jwt: &str) -> Config {
        let yaml = format!(
            "database: {{schema: appdb}}\njwt: {{algorithm: HS256, secret: 0123456789abcdef0123456789abcdef, {jwt}}}\nroles: {{author: {{}}}}\n"
        );
        Config::parse(yaml).unwrap()
    }

    fn mint_json(jwt: &str, subject: &str, extra: &str) -> Result<String, String> {
        let hour = 3600 * 1_000_000_000;
        claims(&config(jwt), subject, extra, 1_000_500_000_000, hour).map(|c| to_json_string(&Value::map(c)))
    }

    #[test]
    fn claims_of_a_dev_token() {
        for (jwt, subject, extra, want) in [
            ("role_claim: role", "author", r#"{"sub": 1}"#, r#"{"exp":4600,"iat":1000,"role":"author","sub":1}"#),
            (
                "role_claim: app.meta.role",
                "author",
                r#"{"app": {"x": 1, "meta": "replaced"}}"#,
                r#"{"app":{"meta":{"role":"author"},"x":1},"exp":4600,"iat":1000}"#,
            ),
            ("role_lookup: {table: users}", "7", "{}", r#"{"exp":4600,"iat":1000,"sub":7}"#),
            ("role_lookup: {table: users}", "ada", "{}", r#"{"exp":4600,"iat":1000,"sub":"ada"}"#),
            ("", "author", r#"{"exp": 1}"#, r#"{"exp":4600,"iat":1000,"role":"author"}"#),
            // The gateway would refuse a token valid for longer.
            ("max_token_lifetime_seconds: 600", "author", "{}", r#"{"exp":1600,"iat":1000,"role":"author"}"#),
            ("max_token_lifetime_seconds: 7200", "author", "{}", r#"{"exp":4600,"iat":1000,"role":"author"}"#),
        ] {
            assert_eq!(mint_json(jwt, subject, extra).as_deref(), Ok(want));
        }
    }

    #[test]
    fn bad_requests() {
        assert_eq!(mint_json("", "ghost", "{}").unwrap_err(), "role \"ghost\" is not defined in the config");
        for extra in ["[1]", "null", "{", ""] {
            assert!(mint_json("", "author", extra).unwrap_err().starts_with("-claims must be a JSON object"));
        }
        let mut cfg = config("");
        cfg.jwt.algorithm = "RS256".into();
        assert_eq!(
            mint(&cfg, "author", "{}", 0).unwrap_err(),
            "-print-token requires an HS* algorithm (the config uses RS256, whose private key gqlgate does not have)"
        );
    }
}
