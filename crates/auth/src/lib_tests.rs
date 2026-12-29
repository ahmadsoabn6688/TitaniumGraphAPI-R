use async_trait::async_trait;
use gqlgate_graphql::exec::parse_json;

use super::*;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const ROLES: [&str; 4] = ["anonymous", "author", "editor", "admin"];

fn config() -> Jwt {
    Jwt {
        algorithm: "HS256".into(),
        secret: SECRET.into(),
        role_claim: "role".into(),
        anonymous_role: "anonymous".into(),
        ..Jwt::default()
    }
}

fn verifier(adjust: impl FnOnce(&mut Jwt)) -> Verifier {
    let mut cfg = config();
    adjust(&mut cfg);
    Verifier::new(&cfg, ROLES, None).unwrap()
}

/// An Authorization header with a token for the claims.
fn bearer(claims: &str) -> String {
    let claims = parse_json(claims.as_bytes()).unwrap().as_map().unwrap().clone();
    format!("Bearer {}", sign_token(&config(), claims).unwrap())
}

/// The role, or the status and message.
async fn identify(v: &Verifier, authorization: &str, role: &str) -> Result<String, (u16, String)> {
    match v.identify(Some(authorization), Some(role)).await {
        Ok(id) => Ok(id.role.to_string()),
        Err(e) => {
            assert_eq!(e.to_string(), e.message);
            Err((e.status, e.message))
        }
    }
}

fn denied(message: &str) -> Result<String, (u16, String)> {
    Err((403, message.to_owned()))
}

fn role(name: &str) -> Result<String, (u16, String)> {
    Ok(name.to_owned())
}

#[tokio::test]
async fn role_header_with_claim() {
    let v = verifier(|c| c.allowed_roles_claim = "https://app/claims.roles".into());
    let tok = bearer(r#"{"role":"author","sub":1,"https://app/claims":{"roles":["editor","ghost"]}}"#);
    for (name, auth, header, want) in [
        ("no header: default role", &*tok, "", role("author")),
        ("header names the default role", &tok, "author", role("author")),
        ("header picks an allowed role", &tok, "editor", role("editor")),
        ("blanks around it", &tok, " editor\t", role("editor")),
        (
            "role not in the allowed list",
            &tok,
            "admin",
            denied("role \"admin\" is not among the caller's allowed roles"),
        ),
        ("allowed but not configured", &tok, "ghost", denied("role \"ghost\" is not configured")),
        (
            "anonymous cannot pick a role",
            "",
            "editor",
            denied("role \"editor\" is not allowed for unauthenticated requests"),
        ),
        ("anonymous may name its own role", "", "anonymous", role("anonymous")),
        ("anonymous without header", "", "", role("anonymous")),
    ] {
        assert_eq!(identify(&v, auth, header).await, want, "{name}");
    }
    let id = v.identify(None, None).await.unwrap();
    assert_eq!((&*id.role, id.claims.len()), ("anonymous", 0));
}

#[tokio::test]
async fn role_header_without_allowed_roles() {
    let v = verifier(|_| {});
    let tok = bearer(r#"{"role":"author","roles":["admin"]}"#);
    assert_eq!(identify(&v, &tok, "").await, role("author"));
    assert_eq!(identify(&v, &tok, "author").await, role("author"));
    // Without an allowed-roles source a claim named like one is ignored and
    // no other role can be requested.
    assert_eq!(
        identify(&v, &tok, "admin").await,
        denied(
            "role \"admin\" is not allowed: no allowed roles are configured, so X-Gqlgate-Role may only name the caller's own role"
        )
    );
}

#[tokio::test]
async fn role_header_name_and_comma_separated_claim() {
    let v = verifier(|c| {
        c.allowed_roles_claim = "roles".into();
        c.role_header = "X-Role".into();
    });
    assert_eq!(v.role_header(), "X-Role");
    assert_eq!(verifier(|_| {}).role_header(), "X-Gqlgate-Role");
    let tok = bearer(r#"{"role":"author","roles":"editor, admin"}"#);
    assert_eq!(identify(&v, &tok, "admin").await, role("admin"));
}

#[tokio::test]
async fn role_header_bad_claims() {
    let v = verifier(|c| c.allowed_roles_claim = "roles".into());
    for (claims, want) in [
        (r#"{"role":"author","roles":["editor",5]}"#, "token claim \"roles\" must list role names as strings"),
        (
            r#"{"role":"author","roles":7}"#,
            "token claim \"roles\" must be an array of role names or a comma-separated string",
        ),
        // No list: nothing extra is allowed.
        (r#"{"role":"author"}"#, "role \"editor\" is not among the caller's allowed roles"),
        (r#"{"role":"author","roles":null}"#, "role \"editor\" is not among the caller's allowed roles"),
        // The default role must be valid also when another one is requested.
        (r#"{"role":"nobody","roles":["editor"]}"#, "role \"nobody\" is not configured"),
    ] {
        assert_eq!(identify(&v, &bearer(claims), "editor").await, denied(want), "{claims}");
    }
}

#[tokio::test]
async fn role_claims() {
    for (path, claims, want) in [
        ("role", r#"{"sub":1}"#, denied("token has no \"role\" claim")),
        ("role", r#"{"role":5}"#, denied("token claim \"role\" is not a string")),
        ("role", r#"{"role":null}"#, denied("token claim \"role\" is not a string")),
        ("role", r#"{"role":["author"]}"#, denied("token claim \"role\" is not a string")),
        ("role", r#"{"role":""}"#, denied("role \"\" is not configured")),
        ("role", r#"{"role":"Author"}"#, denied("role \"Author\" is not configured")),
        ("role", r#"{"role":"a\"b"}"#, denied(r#"role "a\"b" is not configured"#)),
        ("app.meta.role", r#"{"app":{"meta":{"role":"editor"}}}"#, role("editor")),
        ("app.meta.role", r#"{"app.meta":{"role":"editor"}}"#, role("editor")),
        ("app.meta.role", r#"{"role":"editor"}"#, denied("token has no \"app.meta.role\" claim")),
    ] {
        let v = verifier(|c| c.role_claim = path.into());
        assert_eq!(identify(&v, &bearer(claims), "").await, want, "{claims}");
    }
}

struct Fixed;

#[async_trait]
impl RoleResolver for Fixed {
    async fn resolve(&self, claims: &Map) -> Result<String, String> {
        match claims.get("sub").and_then(Value::as_str) {
            Some("gone") => Err("no identity".to_owned()),
            Some("odd") => Ok("stranger".to_owned()),
            _ => Ok("author".to_owned()),
        }
    }

    fn check_subject(&self, claims: &Map) -> Result<(), String> {
        match claims.get("sub").and_then(Value::as_str) {
            Some("1 OR 1=1") => Err("token claim \"sub\" must be an integer user id".to_owned()),
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl AllowedRoles for Fixed {
    async fn allowed_roles(&self, claims: &Map) -> Result<Arc<[String]>, String> {
        if claims.contains_key("broken") {
            return Err("allowed roles lookup failed: boom".to_owned());
        }
        Ok(Arc::new(["editor".to_owned()]))
    }
}

#[tokio::test]
async fn role_header_with_resolver() {
    let mut v = Verifier::new(&config(), ROLES, Some(Arc::new(Fixed))).unwrap();
    v.set_allowed_roles(Arc::new(Fixed));
    // The role claim is ignored.
    let tok = bearer(r#"{"sub":"u1","role":"admin"}"#);
    assert_eq!(identify(&v, &tok, "").await, role("author"));
    assert_eq!(identify(&v, &tok, "editor").await, role("editor"));
    assert_eq!(identify(&v, &tok, "admin").await, denied("role \"admin\" is not among the caller's allowed roles"));
    // A caller whose identity is gone is rejected even with a role header.
    assert_eq!(identify(&v, &bearer(r#"{"sub":"gone"}"#), "editor").await, denied("no identity"));
    assert_eq!(
        identify(&v, &bearer(r#"{"sub":"odd"}"#), "").await,
        denied("role \"stranger\" (from the identity table) is not configured")
    );
    let broken = bearer(r#"{"broken":1}"#);
    assert_eq!(identify(&v, &broken, "author").await, role("author"));
    assert_eq!(identify(&v, &broken, "editor").await, denied("allowed roles lookup failed: boom"));
    // A subject the resolver cannot take is a bad token, whatever role is asked for.
    let bad_subject = Err((401, "invalid token: token claim \"sub\" must be an integer user id".to_owned()));
    for header in ["", "editor"] {
        assert_eq!(identify(&v, &bearer(r#"{"sub":"1 OR 1=1"}"#), header).await, bad_subject, "{header}");
    }
}

#[tokio::test]
async fn authorization_header() {
    let v = verifier(|_| {});
    let tok = bearer(r#"{"role":"author"}"#);
    let token = tok.strip_prefix("Bearer ").unwrap();
    for good in [format!("bearer {token}"), format!("BEARER   {token} ")] {
        assert_eq!(identify(&v, &good, "").await, role("author"), "{good}");
    }
    let not_bearer = Err((401, "Authorization header is not a Bearer token".to_owned()));
    for bad in [
        "Bearer".to_owned(),
        "Token x".to_owned(),
        "Bear\u{e9}r x".to_owned(),
        "Bearer\u{e9}".to_owned(),
        format!("Basic {token}"),
        format!("Bearer{token}"),
        format!("Bearer\t{token}"),
        format!(" {tok}"),
    ] {
        assert_eq!(identify(&v, &bad, "").await, not_bearer, "{bad}");
    }
    assert_eq!(
        identify(&v, "Bearer ", "").await,
        Err((401, "invalid token: token is malformed: token contains an invalid number of segments".to_owned()))
    );
    // Without an anonymous role a token is required.
    let v = verifier(|c| c.anonymous_role = String::new());
    let missing = AuthError { status: 401, message: "missing Authorization header".into(), expired: false };
    for authorization in [None, Some("")] {
        assert_eq!(v.identify(authorization, Some("editor")).await.unwrap_err(), missing);
    }
}

#[tokio::test]
async fn deadline_and_expiry() {
    let v = verifier(|c| {
        c.allowed_roles_claim = "roles".into();
        c.leeway_seconds = 30;
    });
    let tok = bearer(r#"{"role":"author","roles":["editor"],"exp":4102444800.7}"#);
    let id = v.identify(Some(&tok), Some("editor")).await.unwrap();
    assert_eq!(&*id.role, "editor");
    assert_eq!(v.deadline(&id), Some(UNIX_EPOCH + Duration::from_secs(4_102_444_830)));
    // The anonymous role has no deadline.
    assert_eq!(v.deadline(&v.identify(None, None).await.unwrap()), None);

    let err = v.identify(Some(&bearer(r#"{"role":"author","exp":1700000000}"#)), None).await.unwrap_err();
    assert_eq!(
        err,
        AuthError {
            status: 401,
            message: "invalid token: token has invalid claims: token is expired".into(),
            expired: true
        }
    );
    let err = v.identify(Some("Bearer x"), None).await.unwrap_err();
    assert!(!err.expired);
    // The leeway counts from the second the token expires.
    let expiring = bearer(r#"{"role":"author","exp":1700000000,"iat":1699999000}"#);
    assert!(v.identify_at(Some(&expiring), None, 1_700_000_029).await.is_ok());
    assert!(v.identify_at(Some(&expiring), None, 1_700_000_030).await.is_err());
}

#[test]
fn error_bodies() {
    for (message, want) in [
        ("plain", r#"{"errors":[{"message":"plain"}]}"#),
        ("no schema for role <b>&", r#"{"errors":[{"message":"no schema for role \u003cb\u003e\u0026"}]}"#),
        ("q\"\\\n\u{1}\u{2028}é", r#"{"errors":[{"message":"q\"\\\n\u0001\u2028é"}]}"#),
        ("", r#"{"errors":[{"message":""}]}"#),
    ] {
        assert_eq!(String::from_utf8(error_body(message)).unwrap(), format!("{want}\n"));
    }
}

#[test]
fn debug_hides_the_key() {
    assert!(!format!("{:?}", verifier(|_| {})).contains(SECRET));
}
