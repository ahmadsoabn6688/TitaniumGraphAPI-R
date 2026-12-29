//! Compact JSON Web Tokens: parsing, verification and HS* signing. The rules
//! and the error texts are those of golang-jwt v5 (MIT, see NOTICE).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gqlgate_config::Jwt;
use gqlgate_graphql::exec::{parse_json, write_json};
use gqlgate_graphql::gofmt::format_float;
use gqlgate_graphql::{Map, Value};

use crate::escape_html;
use crate::key::{Key, hmac_algorithm};

/// Why a token was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TokenError {
    pub message: String,
    pub expired: bool,
}

impl TokenError {
    fn new(message: String) -> Self {
        Self { message, expired: false }
    }
    fn malformed(what: &str, reason: &str) -> Self {
        Self::new(format!("token is malformed: could not {what}: {reason}"))
    }
}

/// Verifies tokens against the `jwt:` section of the config.
pub(crate) struct TokenVerifier {
    /// The only accepted `alg`. Pinning it to exactly the configured one is
    /// what prevents alg-confusion attacks (e.g. an HS256 token signed with
    /// the RSA public key as the HMAC secret).
    algorithm: String,
    key: Key,
    leeway: i64,
    /// The longest a token may still be valid for; 0 = no cap.
    max_lifetime: i64,
    issuer: String,
    audience: String,
}

impl TokenVerifier {
    pub(crate) fn new(cfg: &Jwt) -> Result<Self, String> {
        Ok(Self {
            algorithm: cfg.algorithm.clone(),
            key: Key::load(cfg)?,
            leeway: cfg.leeway_seconds.max(0),
            max_lifetime: cfg.max_token_lifetime_seconds.max(0),
            issuer: cfg.issuer.clone(),
            audience: cfg.audience.clone(),
        })
    }

    /// Checks the token's signature and claims; `now` is in Unix seconds.
    pub(crate) fn verify(&self, token: &str, now: i64) -> Result<Arc<Map>, TokenError> {
        let mut parts = token.split('.');
        let (Some(header), Some(claims), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(TokenError::new("token is malformed: token contains an invalid number of segments".to_owned()));
        };

        let raw = decode_segment(header).map_err(|e| TokenError::malformed("base64 decode header", &e))?;
        let header = parse_object(&raw, "map[string]interface {}")
            .map_err(|e| TokenError::malformed("JSON decode header", &e))?;
        let raw = decode_segment(claims).map_err(|e| TokenError::malformed("base64 decode claim", &e))?;
        let claims = parse_object(&raw, "jwt.MapClaims").map_err(|e| TokenError::malformed("JSON decode claim", &e))?;

        let Some(algorithm) = header.get("alg").and_then(Value::as_str) else {
            return Err(TokenError::new("token is unverifiable: signing method (alg) is unspecified".to_owned()));
        };
        if !known_algorithm(algorithm) {
            return Err(TokenError::new("token is unverifiable: signing method (alg) is unavailable".to_owned()));
        }
        if algorithm != self.algorithm {
            return Err(TokenError::new(format!("token signature is invalid: signing method {algorithm} is invalid")));
        }

        let message = &token.as_bytes()[..token.len() - signature.len() - 1];
        let signature = decode_segment(signature).map_err(|e| TokenError::malformed("base64 decode signature", &e))?;
        self.key
            .verify(message, &signature)
            .map_err(|e| TokenError::new(format!("token signature is invalid: {e}")))?;
        self.validate(&claims, now)?;
        Ok(claims)
    }

    /// Checks the registered claims and reports everything wrong with them.
    /// `iat` is optional; one in the future (beyond the leeway) was not
    /// issued by a sane clock.
    fn validate(&self, claims: &Map, now: i64) -> Result<(), TokenError> {
        let mut problems: Vec<String> = Vec::new();
        let mut expired = false;
        match numeric_date(claims, "exp") {
            Ok(Some(exp)) if representable(exp) && now < exp.saturating_add(self.leeway) => {
                // The issuer's clock may run ahead by the leeway.
                if self.max_lifetime > 0 && exp.saturating_sub(now) > self.max_lifetime.saturating_add(self.leeway) {
                    problems.push(format!(
                        "token expires too late (more than jwt.max_token_lifetime_seconds = {} from now)",
                        self.max_lifetime
                    ));
                }
            }
            Ok(Some(_)) => {
                expired = true;
                problems.push("token is expired".to_owned());
            }
            // Tokens without an expiry never age out; refuse them.
            Ok(None) => problems.push(required("exp")),
            Err(e) => problems.push(e),
        }
        match numeric_date(claims, "iat") {
            Ok(Some(iat)) if !representable(iat) || now < iat.saturating_sub(self.leeway) => {
                problems.push("token used before issued".to_owned());
            }
            Ok(_) => {}
            Err(e) => problems.push(e),
        }
        match numeric_date(claims, "nbf") {
            Ok(Some(nbf)) if !representable(nbf) || now < nbf.saturating_sub(self.leeway) => {
                problems.push("token is not valid yet".to_owned());
            }
            Ok(_) => {}
            Err(e) => problems.push(e),
        }
        if !self.audience.is_empty() {
            problems.extend(self.check_audience(claims).err());
        }
        if !self.issuer.is_empty() {
            problems.extend(self.check_issuer(claims).err());
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(TokenError { message: format!("token has invalid claims: {}", problems.join(", ")), expired })
    }

    /// `aud` is one audience or a list of them, one of which must be ours.
    fn check_audience(&self, claims: &Map) -> Result<(), String> {
        let audiences = match claims.get("aud") {
            Some(v @ Value::Str(_)) => std::slice::from_ref(v),
            Some(Value::List(l)) => l.as_slice(),
            _ => &[],
        };
        let audiences: Vec<&str> =
            audiences.iter().map(Value::as_str).collect::<Option<_>>().ok_or_else(|| invalid_type("aud"))?;
        if matches!(audiences[..], [] | [""]) {
            return Err(required("aud"));
        }
        if !audiences.contains(&self.audience.as_str()) {
            return Err("token has invalid audience".to_owned());
        }
        Ok(())
    }

    fn check_issuer(&self, claims: &Map) -> Result<(), String> {
        match claims.get("iss") {
            None => Err(required("iss")),
            Some(Value::Str(iss)) if iss.is_empty() => Err(required("iss")),
            Some(Value::Str(iss)) if **iss == *self.issuer => Ok(()),
            Some(Value::Str(_)) => Err("token has invalid issuer".to_owned()),
            Some(_) => Err(invalid_type("iss")),
        }
    }
}

fn required(claim: &str) -> String {
    format!("token is missing required claim: {claim} claim is required")
}

fn invalid_type(claim: &str) -> String {
    format!("invalid type for claim: {claim} is invalid")
}

/// The algorithms golang-jwt knows. A token naming another of them than the
/// configured one gets a different error than one naming nonsense.
fn known_algorithm(name: &str) -> bool {
    matches!(
        name,
        "HS256"
            | "HS384"
            | "HS512"
            | "RS256"
            | "RS384"
            | "RS512"
            | "ES256"
            | "ES384"
            | "ES512"
            | "PS256"
            | "PS384"
            | "PS512"
            | "EdDSA"
            | "none"
    )
}

/// A time claim in whole Unix seconds (a fraction is cut off), saturated to
/// what an i64 holds. Zero counts as absent.
pub(crate) fn numeric_date(claims: &Map, claim: &str) -> Result<Option<i64>, String> {
    Ok(Some(match claims.get(claim) {
        None | Some(Value::Int(0)) => return Ok(None),
        Some(Value::Float(f)) if *f == 0.0 => return Ok(None),
        Some(Value::Int(n)) => *n,
        Some(Value::UInt(_)) => i64::MAX,
        Some(Value::Float(f)) => f.floor() as i64,
        Some(_) => return Err(invalid_type(claim)),
    }))
}

/// Whether a point in time is one that a token can sensibly name. Beyond this
/// (some 292 billion years) an `exp` is garbage and must not mean "valid for
/// ever"; the bound is the one of Go's time.Time.
fn representable(seconds: i64) -> bool {
    const YEAR_1_TO_1970: i64 = 62_135_596_800;
    seconds <= i64::MAX - YEAR_1_TO_1970
}

pub(crate) fn unix_now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

/// Decodes a JSON object; `null` is an empty one.
fn parse_object(raw: &[u8], go_type: &str) -> Result<Arc<Map>, String> {
    let kind = match parse_json(raw)? {
        Value::Map(m) => return Ok(m),
        Value::Null => return Ok(Arc::default()),
        Value::List(_) => "array",
        Value::Str(_) => "string",
        Value::Bool(_) => "bool",
        _ => "number",
    };
    Err(format!("json: cannot unmarshal {kind} into Go value of type {go_type}"))
}

/// Strict, unpadded base64url: the bits left over in the last character must
/// be zero, so that a token has a single spelling (line breaks aside, which
/// are skipped).
fn decode_segment(segment: &str) -> Result<Vec<u8>, String> {
    let corrupt = |at: usize| Err(format!("illegal base64 data at input byte {at}"));
    let mut out = Vec::with_capacity(segment.len() / 4 * 3 + 2);
    let (mut bits, mut chars) = (0u32, 0);
    for (i, c) in segment.bytes().enumerate() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'\r' | b'\n' => continue,
            _ => return corrupt(i),
        };
        bits = bits << 6 | u32::from(value);
        chars += 1;
        if chars == 4 {
            out.extend_from_slice(&bits.to_be_bytes()[1..]);
            (bits, chars) = (0, 0);
        }
    }
    match chars {
        0 => {}
        2 if bits & 0xf == 0 => out.push((bits >> 4) as u8),
        3 if bits & 0x3 == 0 => out.extend_from_slice(&((bits >> 2) as u16).to_be_bytes()),
        2 => return corrupt(segment.len() - 2),
        _ => return corrupt(segment.len() - 1),
    }
    Ok(out)
}

/// How long a token signed without an `exp` is valid, unless
/// `jwt.max_token_lifetime_seconds` is shorter.
const SIGNED_LIFETIME: i64 = 24 * 60 * 60;

/// Signs a JWT with the config's HS* secret. Fills in `iat` and `exp` (24
/// hours, or jwt.max_token_lifetime_seconds if that is shorter) when the
/// claims lack them, and sets `iss` and `aud` when they are configured.
pub fn sign_token(cfg: &Jwt, mut claims: Map) -> Result<String, String> {
    let Some(algorithm) = hmac_algorithm(&cfg.algorithm) else {
        return Err(format!(
            "sign requires an HS* jwt.algorithm (config uses {}, whose private key is not held here)",
            cfg.algorithm
        ));
    };
    let now = unix_now();
    claims.entry("iat".into()).or_insert(Value::Int(now));
    let lifetime = match cfg.max_token_lifetime_seconds {
        max if max > 0 => max.min(SIGNED_LIFETIME),
        _ => SIGNED_LIFETIME,
    };
    claims.entry("exp".into()).or_insert(Value::Int(now.saturating_add(lifetime)));
    if !cfg.issuer.is_empty() {
        claims.insert("iss".into(), cfg.issuer.as_str().into());
    }
    if !cfg.audience.is_empty() {
        claims.insert("aud".into(), cfg.audience.as_str().into());
    }
    let claims = Value::map(claims);
    check_encodable(&claims)?;

    let header = format!(r#"{{"alg":"{}","typ":"JWT"}}"#, cfg.algorithm);
    let mut body = Vec::new();
    write_json(&claims, &mut body);
    let mut token = URL_SAFE_NO_PAD.encode(header);
    token.push('.');
    URL_SAFE_NO_PAD.encode_string(escape_html(body), &mut token);
    let tag = hmac::sign(&hmac::Key::new(algorithm, cfg.secret.as_bytes()), token.as_bytes());
    token.push('.');
    URL_SAFE_NO_PAD.encode_string(tag, &mut token);
    Ok(token)
}

/// JSON output writes values without a JSON form as null, which must not end
/// up in a signed token unnoticed.
fn check_encodable(v: &Value) -> Result<(), String> {
    match v {
        Value::Float(f) if !f.is_finite() => Err(format!("json: unsupported value: {}", format_float(*f))),
        Value::Any(_) | Value::Error(_) => Err("json: unsupported type in the token claims".to_owned()),
        Value::List(l) => l.iter().try_for_each(check_encodable),
        Value::Map(m) => m.values().try_for_each(check_encodable),
        Value::Row(r) => r.values().iter().try_for_each(check_encodable),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "jwt_tests.rs"]
mod tests;
