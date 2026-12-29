//! Custom auth for the sample blog schema: two mutations, signup and signin,
//! exposed to the anonymous role. Both hash/verify passwords with bcrypt (a
//! third-party crate; fine here because hooks/ files are compiled into the
//! binary) and return a signed JWT that the gateway then verifies. The
//! token's `sub` claim is the user id; the role is read from the users table
//! by jwt.role_lookup (see gqlgate.yaml), so no role is baked into the token.
//!
//! Activate: this file is already in hooks/src/, so `docker compose up
//! --build` compiles it in. Then, unauthenticated, call:
//!
//! ```graphql
//! mutation { signup(username:"alice", password:"password123") }   # -> JWT
//! mutation { signin(username:"alice", password:"password123") }   # -> JWT
//! ```
//!
//! Put the returned token in the Authorization header (Bearer <token>) for
//! subsequent requests. Delete this file if your users sign in elsewhere.
//!
//! signin answers an unknown username and a wrong password alike, in the same
//! time, so it does not tell which usernames exist, and it locks a username
//! for a while after repeated failures to slow down password guessing.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gqlgate::prelude::*;
use tokio::task::spawn_blocking;

/// Each step doubles the time a hash takes (10 = about 50 ms).
const BCRYPT_COST: u32 = 10;

/// The one answer for an unknown username and for a wrong password.
const INVALID: &str = "invalid username or password";

/// The `extensions.code` of each refusal, so clients need not match texts.
const CODE_INVALID_CREDENTIALS: &str = "invalid_credentials";
const CODE_TOO_MANY_ATTEMPTS: &str = "too_many_attempts";
const CODE_ACCOUNT_DISABLED: &str = "account_disabled";

/// What the password of an unknown username is checked against: skipping
/// bcrypt would answer faster than for an existing account. Hashed once, at
/// registration, with the cost of real hashes.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| bcrypt::hash("no account has this password", BCRYPT_COST).expect("bcrypt hash"));

/// After this many failed sign-ins within [`FAILURE_WINDOW`] a username is
/// refused until the window has passed.
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);

static THROTTLE: LazyLock<Throttle> = LazyLock::new(Throttle::default);

pub fn register(r: &mut Registry) {
    LazyLock::force(&DUMMY_HASH);
    let string = || TypeRef::named("String");
    let required = || InputValueDef::new(string().non_null());

    // signup: create an account, return a token for the new user.
    r.custom_field(CustomField {
        name: "signup".into(),
        operation: Operation::Mutation,
        allowed_roles: vec!["anonymous".into()], // only unauthenticated callers see it
        field: FieldDef::new(
            string().non_null(),
            Resolver::new(|p| Resolved::defer(signup(p.ctx.clone(), p.args.clone()))),
        )
        .describe("Create an account and return a signed JWT.")
        .arg("username", required())
        .arg("password", required())
        .arg("name", InputValueDef::new(string()))
        .arg("email", InputValueDef::new(string())),
        types: vec![],
    });

    // signin: verify credentials, return a token.
    r.custom_field(CustomField {
        name: "signin".into(),
        operation: Operation::Mutation,
        allowed_roles: vec!["anonymous".into()],
        field: FieldDef::new(
            string().non_null(),
            Resolver::new(|p| Resolved::defer(signin(p.ctx.clone(), p.args.clone()))),
        )
        .describe("Verify username/password and return a signed JWT.")
        .arg("username", required())
        .arg("password", required()),
        types: vec![],
    });
}

fn text<'a>(args: &'a Map, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// A token of the kind the gateway verifies (iat/exp filled in).
fn token(gate: &Gate, id: impl Into<Value>) -> FieldResult {
    let claims = Map::from([("sub".into(), id.into())]);
    Ok(gate.sign_token(claims).map_err(|e| e.to_string())?.into())
}

async fn signup(ctx: ExecContext, args: Arc<Map>) -> FieldResult {
    let (username, password) = (text(&args, "username"), text(&args, "password"));
    if username.len() < 3 || password.len() < 8 {
        return Err("username must be at least 3 characters and password at least 8".into());
    }
    // bcrypt ignores everything after that.
    if password.len() > 72 {
        return Err("bcrypt: password length exceeds 72 bytes".into());
    }
    let name = Some(text(&args, "name")).filter(|n| !n.is_empty()).unwrap_or(username);
    let email = match text(&args, "email") {
        "" => format!("{username}@example.com"),
        email => email.to_owned(),
    };
    let gate = Gate::from_context(&ctx).ok_or("gateway unavailable")?;

    // Hash the password with bcrypt; never store it in plain text. It is slow
    // by design, so it must not block the other requests.
    let plain = password.to_owned();
    let hash = spawn_blocking(move || bcrypt::hash(plain, BCRYPT_COST))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    // New users get the 'author' role; provision admins out of band.
    let created = gate
        .db()
        .exec(
            "INSERT INTO users (username, password, role, name, email) VALUES (?, ?, 'author', ?, ?)",
            &[username.into(), hash.into(), name.into(), email.into()],
        )
        .await
        // A UNIQUE-constraint violation lands here; don't echo the raw error.
        .map_err(|_| "could not create account (username or email may already be taken)")?;
    token(&gate, created.last_insert_id)
}

async fn signin(ctx: ExecContext, args: Arc<Map>) -> FieldResult {
    let username = text(&args, "username");
    if THROTTLE.locked(username, Instant::now()) {
        return Err(FieldError::coded(CODE_TOO_MANY_ATTEMPTS, "too many attempts, try again later"));
    }
    let gate = Gate::from_context(&ctx).ok_or("gateway unavailable")?;
    let found = gate
        .db()
        .query("SELECT id, password, is_active FROM users WHERE username = ?", &[username.into()])
        .await
        // The database's message is not for anonymous callers.
        .map_err(|_| "could not sign in, try again later")?;
    let account = match found.rows.first().map(Vec::as_slice) {
        Some([id, hash, active]) => Some((id.clone(), hash.as_str().unwrap_or_default().to_owned(), active.as_i64())),
        _ => None,
    };
    // The password is checked first, against the dummy hash for an unknown
    // username, so that every failure looks and takes the same.
    let hash = account.as_ref().map_or_else(|| DUMMY_HASH.clone(), |(_, hash, _)| hash.clone());
    let password = text(&args, "password").to_owned();
    let matches = spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false));
    let matches = matches.await.map_err(|e| e.to_string())?;
    let Some((id, _, active)) = account.filter(|_| matches) else {
        THROTTLE.failed(username, Instant::now());
        return Err(FieldError::coded(CODE_INVALID_CREDENTIALS, INVALID));
    };
    THROTTLE.succeeded(username);
    // Only who knows the password learns that the account is disabled.
    if active.unwrap_or(0) == 0 {
        return Err(FieldError::coded(CODE_ACCOUNT_DISABLED, "account is disabled"));
    }
    token(&gate, id)
}

/// Failed sign-ins per username, in this process's memory. It slows down
/// guessing the password of one account; spreading guesses over many
/// accounts or many gateways needs a rate limit per client address in front
/// of the gateway.
#[derive(Default)]
struct Throttle {
    /// Lower-cased username => failures and when the first of them was.
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

/// Bounds the memory guessing at many usernames can take: past it, expired
/// entries are dropped.
const MAX_TRACKED: usize = 10_000;

impl Throttle {
    /// Usernames compare without case, like the default collation of the
    /// users table, so "Alice" and "alice" share their failures.
    fn key(username: &str) -> String {
        username.to_lowercase()
    }

    fn locked(&self, username: &str, now: Instant) -> bool {
        let failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        failures
            .get(&Self::key(username))
            .is_some_and(|(n, since)| *n >= MAX_FAILURES && now.duration_since(*since) < FAILURE_WINDOW)
    }

    fn failed(&self, username: &str, now: Instant) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if failures.len() >= MAX_TRACKED {
            failures.retain(|_, (_, since)| now.duration_since(*since) < FAILURE_WINDOW);
        }
        let entry = failures.entry(Self::key(username)).or_insert((0, now));
        if now.duration_since(entry.1) >= FAILURE_WINDOW {
            *entry = (0, now);
        }
        entry.0 += 1;
    }

    fn succeeded(&self, username: &str) {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner).remove(&Self::key(username));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_lock_a_username_for_a_while() {
        let (throttle, start) = (Throttle::default(), Instant::now());
        for _ in 0..MAX_FAILURES - 1 {
            throttle.failed("alice", start);
        }
        assert!(!throttle.locked("alice", start));
        throttle.failed("Alice", start);
        assert!(throttle.locked("alice", start + FAILURE_WINDOW - Duration::from_secs(1)));
        assert!(!throttle.locked("bob", start), "other usernames are not affected");
        // The lock ends with the window, and a new window starts afresh.
        let later = start + FAILURE_WINDOW;
        assert!(!throttle.locked("alice", later));
        throttle.failed("alice", later);
        assert!(!throttle.locked("alice", later));
        // A correct password clears the count.
        for _ in 0..MAX_FAILURES - 2 {
            throttle.failed("alice", later);
        }
        throttle.succeeded("ALICE");
        throttle.failed("alice", later);
        assert!(!throttle.locked("alice", later));
    }

    #[test]
    fn the_dummy_hash_never_matches() {
        assert!(!bcrypt::verify("", &DUMMY_HASH).unwrap());
        assert!(!bcrypt::verify("password123", &DUMMY_HASH).unwrap());
    }
}
