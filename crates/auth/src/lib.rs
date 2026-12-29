//! Verifies incoming JWTs and resolves the caller's role.
//!
//! Issuing tokens (signup/login) is the host application's job; [`sign_token`]
//! helps it with HS* secrets.

#![forbid(unsafe_code)]

mod cache;
mod jwt;
mod key;
mod roles;

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gqlgate_config::{DEFAULT_ROLE_HEADER, Jwt, quote};
use gqlgate_graphql::exec::write_json_str;
use gqlgate_graphql::{Map, Value};
use gqlgate_rbac::{Identity, lookup_claim};

use jwt::TokenVerifier;

pub use jwt::sign_token;
pub use roles::{AllowedRoles, ClaimAllowedRoles, DbAllowedRoles, DbRoleResolver, RoleResolver, parse_role_list};

const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;

/// Why a caller was not let in.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AuthError {
    /// The HTTP status: 401 for a missing or invalid token, 403 for a role
    /// the caller may not have.
    pub status: u16,
    pub message: String,
    /// The token was fine once, but is expired.
    pub expired: bool,
}

impl AuthError {
    fn unauthorized(message: impl Into<String>) -> Self {
        Self { status: UNAUTHORIZED, message: message.into(), expired: false }
    }
    fn forbidden(message: String) -> Self {
        Self { status: FORBIDDEN, message, expired: false }
    }
}

/// Validates bearer tokens according to the `jwt:` section of the config.
pub struct Verifier {
    tokens: TokenVerifier,
    leeway: i64,
    /// Empty: unauthenticated requests are rejected.
    anonymous_role: Arc<str>,
    role_claim: String,
    role_header: String,
    roles: HashSet<Arc<str>>,
    /// None = the role comes from the role claim.
    resolver: Option<Arc<dyn RoleResolver>>,
    /// The roles a caller may select with the role header (None = only its
    /// own default role).
    allowed: Option<Arc<dyn AllowedRoles>>,
}

impl fmt::Debug for Verifier {
    /// Leaves out the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier").field("roles", &self.roles).finish_non_exhaustive()
    }
}

impl Verifier {
    /// `roles` are the roles defined in the config; a caller resolving to any
    /// other role is rejected. With a `resolver` (`jwt.role_lookup` or a
    /// custom one) the role claim is ignored.
    pub fn new(
        cfg: &Jwt,
        roles: impl IntoIterator<Item = impl AsRef<str>>,
        resolver: Option<Arc<dyn RoleResolver>>,
    ) -> Result<Self, String> {
        let role_header = if cfg.role_header.is_empty() { DEFAULT_ROLE_HEADER } else { &cfg.role_header };
        let allowed: Option<Arc<dyn AllowedRoles>> = match cfg.allowed_roles_claim.as_str() {
            "" => None,
            path => Some(Arc::new(ClaimAllowedRoles::new(path))),
        };
        Ok(Self {
            tokens: TokenVerifier::new(cfg)?,
            leeway: cfg.leeway_seconds,
            anonymous_role: cfg.anonymous_role.as_str().into(),
            role_claim: cfg.role_claim.clone(),
            role_header: role_header.to_owned(),
            roles: roles.into_iter().map(|r| r.as_ref().into()).collect(),
            resolver,
            allowed,
        })
    }

    /// Installs the source of the roles a caller may select with the role
    /// header (e.g. a database lookup) in place of the allowed-roles claim.
    pub fn set_allowed_roles(&mut self, source: Arc<dyn AllowedRoles>) {
        self.allowed = Some(source);
    }

    /// Authenticates one caller from the values of its Authorization header
    /// and its role header (see [`Verifier::role_header`]), be they those of
    /// an HTTP request or of a WebSocket's connection_init payload.
    ///
    /// The role is the caller's default role (the anonymous role, the role
    /// resolver's or the role claim's) unless the role header names another
    /// one. A requested role must be configured and in the caller's allowed
    /// roles (the default role is always allowed); anything else is rejected
    /// with 403 rather than silently served as the default role. Anonymous
    /// requests can only ever be the anonymous role.
    pub async fn identify(
        &self,
        authorization: Option<&str>,
        requested_role: Option<&str>,
    ) -> Result<Identity, AuthError> {
        self.identify_at(authorization, requested_role, jwt::unix_now()).await
    }

    async fn identify_at(
        &self,
        authorization: Option<&str>,
        requested_role: Option<&str>,
        now: i64,
    ) -> Result<Identity, AuthError> {
        let requested = requested_role.map(str::trim).filter(|r| !r.is_empty());
        let Some(header) = authorization.filter(|h| !h.is_empty()) else {
            if self.anonymous_role.is_empty() {
                return Err(AuthError::unauthorized("missing Authorization header"));
            }
            if let Some(role) = requested.filter(|r| **r != *self.anonymous_role) {
                return Err(AuthError::forbidden(format!(
                    "role {} is not allowed for unauthenticated requests",
                    quote(role)
                )));
            }
            return Ok(Identity { role: self.anonymous_role.clone(), claims: Arc::default() });
        };

        const PREFIX: &str = "bearer ";
        let token = match header.split_at_checked(PREFIX.len()) {
            Some((prefix, token)) if prefix.eq_ignore_ascii_case(PREFIX) => token.trim(),
            _ => return Err(AuthError::unauthorized("Authorization header is not a Bearer token")),
        };
        let claims = self.tokens.verify(token, now).map_err(|e| AuthError {
            status: UNAUTHORIZED,
            message: format!("invalid token: {}", e.message),
            expired: e.expired,
        })?;
        if let Some(resolver) = &self.resolver {
            resolver.check_subject(&claims).map_err(|e| AuthError::unauthorized(format!("invalid token: {e}")))?;
        }

        let mut role = self.default_role(&claims).await.map_err(AuthError::forbidden)?;
        if let Some(requested) = requested.filter(|r| **r != *role) {
            role = self.check_requested(&claims, requested).await.map_err(AuthError::forbidden)?;
        }
        Ok(Identity { role, claims })
    }

    /// The request header that selects one of the caller's allowed roles.
    pub fn role_header(&self) -> &str {
        &self.role_header
    }

    /// When an identity's token stops being accepted: its exp claim plus the
    /// configured leeway. None for an identity without a token expiry (the
    /// anonymous role).
    pub fn deadline(&self, id: &Identity) -> Option<SystemTime> {
        let exp = jwt::numeric_date(&id.claims, "exp").ok()??.saturating_add(self.leeway);
        let distance = Duration::from_secs(exp.unsigned_abs());
        if exp >= 0 { UNIX_EPOCH.checked_add(distance) } else { UNIX_EPOCH.checked_sub(distance) }
    }

    /// The role a verified caller gets without the role header: from the role
    /// resolver when one is set, else from the role claim.
    async fn default_role(&self, claims: &Map) -> Result<Arc<str>, String> {
        if let Some(resolver) = &self.resolver {
            let role = resolver.resolve(claims).await?;
            return self
                .configured(&role)
                .ok_or_else(|| format!("role {} (from the identity table) is not configured", quote(&role)));
        }
        match lookup_claim(claims, &self.role_claim) {
            None => Err(format!("token has no {} claim", quote(&self.role_claim))),
            Some(Value::Str(role)) => {
                self.configured(role).ok_or_else(|| format!("role {} is not configured", quote(role)))
            }
            Some(_) => Err(format!("token claim {} is not a string", quote(&self.role_claim))),
        }
    }

    /// Verifies that a caller may act as the role it requested with the role
    /// header.
    async fn check_requested(&self, claims: &Map, requested: &str) -> Result<Arc<str>, String> {
        let name = quote(requested);
        let Some(allowed) = &self.allowed else {
            return Err(format!(
                "role {name} is not allowed: no allowed roles are configured, so {} may only name the caller's own role",
                self.role_header
            ));
        };
        if !allowed.allowed_roles(claims).await?.iter().any(|r| r == requested) {
            return Err(format!("role {name} is not among the caller's allowed roles"));
        }
        self.configured(requested).ok_or_else(|| format!("role {name} is not configured"))
    }

    fn configured(&self, role: &str) -> Option<Arc<str>> {
        self.roles.get(role).cloned()
    }
}

/// A GraphQL-shaped error body, so that clients can handle auth failures with
/// the same code path as query errors. Its content type is application/json.
pub fn error_body(message: &str) -> Vec<u8> {
    let mut out = br#"{"errors":[{"message":"#.to_vec();
    write_json_str(message, &mut out);
    out.extend_from_slice(b"}]}\n");
    escape_html(out)
}

/// Escapes `<`, `>` and `&` in a JSON document, where they only occur inside
/// strings, so that it is safe to embed in HTML.
fn escape_html(json: Vec<u8>) -> Vec<u8> {
    if !json.iter().any(|c| matches!(c, b'<' | b'>' | b'&')) {
        return json;
    }
    let mut out = Vec::with_capacity(json.len() + 16);
    for c in json {
        match c {
            b'<' => out.extend_from_slice(b"\\u003c"),
            b'>' => out.extend_from_slice(b"\\u003e"),
            b'&' => out.extend_from_slice(b"\\u0026"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
