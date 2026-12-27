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

use gqlgate::prelude::*;
use tokio::task::spawn_blocking;

/// Each step doubles the time a hash takes (10 = about 50 ms).
const BCRYPT_COST: u32 = 10;

pub fn register(r: &mut Registry) {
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
    let gate = Gate::from_context(&ctx).ok_or("gateway unavailable")?;
    let found = gate
        .db()
        .query("SELECT id, password, is_active FROM users WHERE username = ?", &[text(&args, "username").into()])
        .await
        .map_err(|e| e.to_string())?;
    // Same message whether the user is missing or the password is wrong, so
    // we don't reveal which usernames exist.
    let Some([id, hash, active]) = found.rows.first().map(Vec::as_slice) else {
        return Err("invalid username or password".into());
    };
    if active.as_i64() == Some(0) {
        return Err("account is disabled".into());
    }
    let (password, hash) = (text(&args, "password").to_owned(), hash.as_str().unwrap_or_default().to_owned());
    let valid = spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false));
    if !valid.await.map_err(|e| e.to_string())? {
        return Err("invalid username or password".into());
    }
    token(&gate, id.clone())
}
