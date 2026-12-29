use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, ECDSA_P384_SHA384_FIXED, ECDSA_P384_SHA384_FIXED_SIGNING,
    ECDSA_P521_SHA512_FIXED, ECDSA_P521_SHA512_FIXED_SIGNING, EcdsaKeyPair, KeyPair, ParsedPublicKey,
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, RSA_PKCS1_SHA256,
    RSA_PKCS1_SHA384, RSA_PKCS1_SHA512, RsaKeyPair,
};
use base64::engine::general_purpose::STANDARD;
use gqlgate_graphql::exec::to_json_string;
use serde_json::Value as Json;

use super::*;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const NOW: i64 = 1_700_000_000;
const HEADER: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

fn b64(data: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn verifier(issuer: &str, audience: &str, leeway: i64) -> TokenVerifier {
    let cfg = Jwt {
        algorithm: "HS256".into(),
        secret: SECRET.into(),
        issuer: issuer.into(),
        audience: audience.into(),
        leeway_seconds: leeway,
        ..Jwt::default()
    };
    TokenVerifier::new(&cfg).unwrap()
}

/// Signs any bytes as the header and claims of an HS256 token.
fn raw(header: impl AsRef<[u8]>, claims: impl AsRef<[u8]>) -> String {
    let message = format!("{}.{}", b64(header), b64(claims));
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes()), message.as_bytes());
    format!("{message}.{}", b64(tag))
}

/// The error of a token, "" when it is accepted.
fn outcome(v: &TokenVerifier, token: &str) -> String {
    v.verify(token, NOW).err().map(|e| e.message).unwrap_or_default()
}

/// The verifier of the golang-jwt test keys.
fn with_key(algorithm: &str, key: Key) -> TokenVerifier {
    TokenVerifier {
        algorithm: algorithm.into(),
        key,
        leeway: 0,
        max_lifetime: 0,
        issuer: String::new(),
        audience: String::new(),
    }
}

/// golang-jwt's own test tokens, made by it with every algorithm.
#[test]
fn golang_jwt_vectors() {
    let data: Json = serde_json::from_str(include_str!("../testdata/golang-jwt.json")).unwrap();
    let mut accepted = 0;
    for t in data["tokens"].as_array().unwrap() {
        let field = |name: &str| t[name].as_str();
        let (alg, token) = (field("alg").unwrap(), field("token").unwrap());
        let key = if let Some(hmac) = hmac_algorithm(alg) {
            let secret = STANDARD.decode(data["hmac_key"].as_str().unwrap()).unwrap();
            Key::Hmac(hmac::Key::new(hmac, &secret))
        } else {
            let name = field("key").unwrap_or(if alg.starts_with("RS") { "rsa" } else { alg });
            let path = std::env::temp_dir().join(format!("gqlgate_vectors_{}", std::process::id()));
            std::fs::write(&path, data["public_keys"][name].as_str().unwrap()).unwrap();
            let cfg =
                Jwt { algorithm: alg.into(), public_key_file: path.to_str().unwrap().to_owned(), ..Jwt::default() };
            let key = Key::load(&cfg);
            std::fs::remove_file(&path).unwrap();
            key.unwrap()
        };
        let got = with_key(alg, key).verify(token, 0).map(|_| ()).map_err(|e| e.message);
        // Most have no exp, which their tests do not ask for: reaching the
        // claims means that the signature is right.
        let no_exp = "token has invalid claims: token is missing required claim: exp claim is required";
        let valid = got.is_ok() || got.as_ref().is_err_and(|e| e == no_exp);
        let name = field("name").unwrap();
        assert_eq!(valid, t["valid"].as_bool().unwrap(), "{name}: {got:?}");
        accepted += usize::from(valid);
        if name.contains("tweaked signature") && !valid {
            assert_eq!(
                got.unwrap_err(),
                "token is malformed: could not base64 decode signature: illegal base64 data at input byte 340"
            );
        }
    }
    assert_eq!(accepted, 10);
}

/// Signs with one algorithm, over any message.
type Sign = Box<dyn Fn(&[u8]) -> Vec<u8>>;

/// A signer and the matching verification key for every algorithm.
fn signers() -> Vec<(&'static str, Sign, Key)> {
    let mut all: Vec<(&'static str, Sign, Key)> = Vec::new();
    for alg in ["HS256", "HS384", "HS512"] {
        let key = || hmac::Key::new(hmac_algorithm(alg).unwrap(), SECRET.as_bytes());
        let signer = key();
        all.push((alg, Box::new(move |m| hmac::sign(&signer, m).as_ref().to_vec()), Key::Hmac(key())));
    }
    let rsa = Arc::new(RsaKeyPair::generate(KeySize::Rsa2048).unwrap());
    let parse = |alg, bytes: &[u8]| ParsedPublicKey::new(alg, bytes).unwrap();
    let public = rsa.public_key().as_ref();
    for (alg, padding, key) in [
        ("RS256", &RSA_PKCS1_SHA256, parse(&RSA_PKCS1_2048_8192_SHA256, public)),
        ("RS384", &RSA_PKCS1_SHA384, parse(&RSA_PKCS1_2048_8192_SHA384, public)),
        ("RS512", &RSA_PKCS1_SHA512, parse(&RSA_PKCS1_2048_8192_SHA512, public)),
    ] {
        let rsa = rsa.clone();
        let sign = move |m: &[u8]| {
            let mut signature = vec![0; rsa.public_modulus_len()];
            rsa.sign(padding, &SystemRandom::new(), m, &mut signature).unwrap();
            signature
        };
        all.push((alg, Box::new(sign), Key::Rsa(key)));
    }
    let ec = |alg, signing, verifying| -> (&'static str, Sign, Key) {
        let pair = EcdsaKeyPair::generate(signing).unwrap();
        let key = Key::Ecdsa(ParsedPublicKey::new(verifying, pair.public_key()).unwrap());
        (alg, Box::new(move |m| pair.sign(&SystemRandom::new(), m).unwrap().as_ref().to_vec()), key)
    };
    all.push(ec("ES256", &ECDSA_P256_SHA256_FIXED_SIGNING, &ECDSA_P256_SHA256_FIXED));
    all.push(ec("ES384", &ECDSA_P384_SHA384_FIXED_SIGNING, &ECDSA_P384_SHA384_FIXED));
    all.push(ec("ES512", &ECDSA_P521_SHA512_FIXED_SIGNING, &ECDSA_P521_SHA512_FIXED));
    all
}

/// Every algorithm's token against every verifier: only the configured one
/// passes, whatever the token claims to be.
#[test]
fn algorithms_do_not_mix() {
    let claims = b64(r#"{"exp":4102444800}"#);
    let signers = signers();
    let tokens: Vec<(&str, String)> = signers
        .iter()
        .map(|(alg, sign, _)| {
            let message = format!("{}.{claims}", b64(format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#)));
            let signature = sign(message.as_bytes());
            (*alg, format!("{message}.{}", b64(signature)))
        })
        .collect();
    let signature_lengths: Vec<usize> =
        tokens.iter().map(|(_, t)| URL_SAFE_NO_PAD.decode(t.rsplit('.').next().unwrap()).unwrap().len()).collect();
    assert_eq!(signature_lengths, [32, 48, 64, 256, 256, 256, 64, 96, 132]);

    for (alg, sign, key) in signers {
        let v = with_key(alg, key);
        let reason = match &alg[..2] {
            "HS" => "signature is invalid",
            "RS" => "crypto/rsa: verification error",
            _ => "crypto/ecdsa: verification error",
        };
        let invalid = format!("token signature is invalid: {reason}");
        for (other, token) in &tokens {
            let want = if *other == alg {
                String::new()
            } else {
                format!("token signature is invalid: signing method {other} is invalid")
            };
            assert_eq!(outcome(&v, token), want, "{other} token, {alg} verifier");
            if *other == alg {
                let (message, signature) = token.rsplit_once('.').unwrap();
                let good = URL_SAFE_NO_PAD.decode(signature).unwrap();
                let mut flipped = good.clone();
                flipped[3] ^= 0x10;
                let zero_first = [&[0][..], &good].concat();
                let zero_last = [&good[..], &[0]].concat();
                let zeros = vec![0; good.len()];
                for bad in [&flipped, &good[..good.len() - 1], &zero_first, &zero_last, &zeros, &[]] {
                    assert_eq!(outcome(&v, &format!("{message}.{}", b64(bad))), invalid, "{alg}: {} bytes", bad.len());
                }
                // Other claims under the same signature.
                let header = message.split('.').next().unwrap();
                let forged = format!("{header}.{}.{signature}", b64(r#"{"exp":4102444801}"#));
                assert_eq!(outcome(&v, &forged), invalid);
                // The signature of another algorithm under this one's name.
                for (_, stolen) in tokens.iter().filter(|(a, _)| a != other) {
                    let stolen = stolen.rsplit('.').next().unwrap();
                    assert_eq!(outcome(&v, &format!("{message}.{stolen}")), invalid);
                }
            }
        }
        for name in ["none", "PS256", "EdDSA"] {
            for signature in [Vec::new(), sign(b"x")] {
                let token = format!("{}.{claims}.{}", b64(format!(r#"{{"alg":"{name}"}}"#)), b64(signature));
                assert_eq!(
                    outcome(&v, &token),
                    format!("token signature is invalid: signing method {name} is invalid")
                );
            }
        }
        for name in ["None", "hs256", "", "HS256 ", "ES256K"] {
            let token = format!("{}.{claims}.", b64(format!(r#"{{"alg":"{name}"}}"#)));
            assert_eq!(outcome(&v, &token), "token is unverifiable: signing method (alg) is unavailable");
        }
    }
}

/// The classic confusion: the text of the public key file as an HMAC secret.
#[test]
fn public_key_as_hmac_secret() {
    let data: Json = serde_json::from_str(include_str!("../testdata/golang-jwt.json")).unwrap();
    let public = data["public_keys"]["rsa"].as_str().unwrap();
    let message = format!("{}.{}", b64(HEADER), b64(r#"{"exp":4102444800}"#));
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, public.as_bytes()), message.as_bytes());
    let (_, _, key) = signers().into_iter().find(|(alg, _, _)| *alg == "RS256").unwrap();
    assert_eq!(
        outcome(&with_key("RS256", key), &format!("{message}.{}", b64(tag))),
        "token signature is invalid: signing method HS256 is invalid"
    );
}

#[test]
fn claims() {
    let plain = verifier("", "", 0);
    let full = verifier("me", "you", 0);
    let expired = "token is expired";
    let early = "token is not valid yet";
    let unissued = "token used before issued";
    let no = |claim: &str| format!("token is missing required claim: {claim} claim is required");
    let bad = |claim: &str| format!("invalid type for claim: {claim} is invalid");
    let (no_iss, no_aud) = (no("iss"), no("aud"));
    let (bad_iss, bad_aud) = (bad("iss"), bad("aud"));
    let ok = "";
    // The claims, their problems without and with an issuer and audience.
    let cases: &[(&str, &str, &str)] = &[
        // exp
        ("{}", &no("exp"), &format!("{}, {no_aud}, {no_iss}", no("exp"))),
        ("null", &no("exp"), &format!("{}, {no_aud}, {no_iss}", no("exp"))),
        (r#"{"exp":0,"iss":"me","aud":"you"}"#, &no("exp"), &no("exp")),
        (r#"{"exp":-0.0,"iss":"me","aud":"you"}"#, &no("exp"), &no("exp")),
        (r#"{"exp":null,"iss":"me","aud":"you"}"#, &bad("exp"), &bad("exp")),
        (r#"{"exp":"4102444800","iss":"me","aud":"you"}"#, &bad("exp"), &bad("exp")),
        (r#"{"exp":true,"iss":"me","aud":"you"}"#, &bad("exp"), &bad("exp")),
        (r#"{"exp":0.5,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":-1.5,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":1700000000,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":1700000000.9,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":1700000001,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":1.700000001e9,"iss":"me","aud":"you"}"#, ok, ok),
        // Beyond any date: not "valid for ever".
        (r#"{"exp":1e300,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":-1e300,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":9223372036854775807,"iss":"me","aud":"you"}"#, expired, expired),
        (r#"{"exp":18446744073709551615,"iss":"me","aud":"you"}"#, expired, expired),
        // The last of duplicate names counts.
        (r#"{"exp":4102444800,"exp":1,"iss":"me","aud":"you"}"#, expired, expired),
        // nbf
        (r#"{"exp":4102444800,"nbf":1700000000,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"nbf":1700000000.9,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"nbf":0,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"nbf":1700000001,"iss":"me","aud":"you"}"#, early, early),
        (r#"{"exp":4102444800,"nbf":1e300,"iss":"me","aud":"you"}"#, early, early),
        (r#"{"exp":4102444800,"nbf":-1e300,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"nbf":null,"iss":"me","aud":"you"}"#, &bad("nbf"), &bad("nbf")),
        // iat is optional, but may not lie in the future.
        (r#"{"exp":4102444800,"iat":1700000000,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"iat":0,"iss":"me","aud":"you"}"#, ok, ok),
        (r#"{"exp":4102444800,"iat":1700000001,"iss":"me","aud":"you"}"#, unissued, unissued),
        (r#"{"exp":4102444800,"iat":1e300,"iss":"me","aud":"you"}"#, unissued, unissued),
        (r#"{"exp":4102444800,"iat":"x","iss":"me","aud":"you"}"#, &bad("iat"), &bad("iat")),
        // aud
        (r#"{"exp":4102444800,"iss":"me","aud":["x","you"]}"#, ok, ok),
        (r#"{"exp":4102444800,"iss":"me","aud":["x"]}"#, ok, "token has invalid audience"),
        (r#"{"exp":4102444800,"iss":"me","aud":"YOU"}"#, ok, "token has invalid audience"),
        (r#"{"exp":4102444800,"iss":"me","aud":["",""]}"#, ok, "token has invalid audience"),
        (r#"{"exp":4102444800,"iss":"me","aud":["you",1]}"#, ok, &bad_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":""}"#, ok, &no_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":[""]}"#, ok, &no_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":[]}"#, ok, &no_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":null}"#, ok, &no_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":1}"#, ok, &no_aud),
        (r#"{"exp":4102444800,"iss":"me","aud":{"you":1}}"#, ok, &no_aud),
        // iss
        (r#"{"exp":4102444800,"aud":"you"}"#, ok, &no_iss),
        (r#"{"exp":4102444800,"aud":"you","iss":""}"#, ok, &no_iss),
        (r#"{"exp":4102444800,"aud":"you","iss":null}"#, ok, &bad_iss),
        (r#"{"exp":4102444800,"aud":"you","iss":["me"]}"#, ok, &bad_iss),
        (r#"{"exp":4102444800,"aud":"you","iss":"ME"}"#, ok, "token has invalid issuer"),
        // Everything at once.
        (
            r#"{"exp":1,"nbf":4102444800,"iss":"a","aud":"b"}"#,
            &format!("{expired}, {early}"),
            &format!("{expired}, {early}, token has invalid audience, token has invalid issuer"),
        ),
        (
            r#"{"exp":[],"iat":4102444800,"nbf":{},"iss":[],"aud":[1]}"#,
            &format!("{}, {unissued}, {}", bad("exp"), bad("nbf")),
            &format!("{}, {unissued}, {}, {bad_aud}, {bad_iss}", bad("exp"), bad("nbf")),
        ),
    ];
    for (claims, want, want_full) in cases {
        let token = raw(HEADER, claims);
        for (v, want) in [(&plain, want), (&full, want_full)] {
            let want = if want.is_empty() { String::new() } else { format!("token has invalid claims: {want}") };
            assert_eq!(outcome(v, &token), want, "{claims}");
            let is_expired = v.verify(&token, NOW).is_err_and(|e| e.expired);
            assert_eq!(is_expired, want.contains(expired), "{claims}");
        }
    }
}

#[test]
fn leeway() {
    let (none, some) = (verifier("", "", 0), verifier("", "", 30));
    // A negative leeway counts as none.
    let negative = verifier("", "", -30);
    for (distance, valid_none, valid_some) in
        [(-31, false, false), (-30, false, false), (-29, false, true), (0, false, true), (1, true, true)]
    {
        let token = raw(HEADER, format!(r#"{{"exp":{}}}"#, NOW + distance));
        assert_eq!(outcome(&none, &token).is_empty(), valid_none, "exp {distance}");
        assert_eq!(outcome(&negative, &token).is_empty(), valid_none, "exp {distance}");
        assert_eq!(outcome(&some, &token).is_empty(), valid_some, "exp {distance}");
    }
    for (distance, valid_none, valid_some) in [(0, true, true), (1, false, true), (30, false, true), (31, false, false)]
    {
        let token = raw(HEADER, format!(r#"{{"exp":4102444800,"nbf":{}}}"#, NOW + distance));
        assert_eq!(outcome(&none, &token).is_empty(), valid_none, "nbf {distance}");
        assert_eq!(outcome(&some, &token).is_empty(), valid_some, "nbf {distance}");
    }
    for (distance, valid_none, valid_some) in [(0, true, true), (1, false, true), (30, false, true), (31, false, false)]
    {
        let token = raw(HEADER, format!(r#"{{"exp":4102444800,"iat":{}}}"#, NOW + distance));
        assert_eq!(outcome(&none, &token).is_empty(), valid_none, "iat {distance}");
        assert_eq!(outcome(&some, &token).is_empty(), valid_some, "iat {distance}");
    }
    let huge = verifier("", "", i64::MAX);
    assert_eq!(outcome(&huge, &raw(HEADER, r#"{"exp":1,"nbf":4102444800,"iat":4102444800}"#)), "");
}

/// jwt.max_token_lifetime_seconds caps how long from now a token may still be
/// valid, whatever its iat says; the leeway allows for the issuer's clock.
#[test]
fn max_token_lifetime() {
    let capped = |leeway: i64| {
        let cfg = Jwt {
            algorithm: "HS256".into(),
            secret: SECRET.into(),
            leeway_seconds: leeway,
            max_token_lifetime_seconds: 3600,
            ..Jwt::default()
        };
        TokenVerifier::new(&cfg).unwrap()
    };
    let too_late =
        "token has invalid claims: token expires too late (more than jwt.max_token_lifetime_seconds = 3600 from now)";
    for (leeway, exp, iat, want) in [
        (0, NOW + 3600, None, ""),
        (0, NOW + 3601, None, too_late),
        (0, NOW + 3601, Some(NOW - 10), too_late),
        (0, NOW + 3600, Some(NOW - 7 * 24 * 3600), ""),
        (30, NOW + 3630, None, ""),
        (30, NOW + 3631, None, too_late),
        (0, 4102444800, Some(NOW), too_late),
    ] {
        let claims = match iat {
            Some(iat) => format!(r#"{{"exp":{exp},"iat":{iat}}}"#),
            None => format!(r#"{{"exp":{exp}}}"#),
        };
        assert_eq!(outcome(&capped(leeway), &raw(HEADER, &claims)), want, "{claims} leeway {leeway}");
    }
    // Without a cap any expiry goes.
    assert_eq!(outcome(&verifier("", "", 0), &raw(HEADER, r#"{"exp":4102444800}"#)), "");
}

#[test]
fn malformed_tokens() {
    let v = verifier("", "", 0);
    let good = raw(HEADER, r#"{"exp":4102444800}"#);
    assert_eq!(outcome(&v, &good), "");
    let p: Vec<&str> = good.split('.').collect();
    let (h, c, s) = (p[0], p[1], p[2]);
    let segments = "token contains an invalid number of segments";
    let empty = "unexpected end of JSON input";
    let base64 =
        |what: &str, at: usize| format!("could not base64 decode {what}: illegal base64 data at input byte {at}");
    for (token, want) in [
        (String::new(), segments.to_owned()),
        ("a".to_owned(), segments.to_owned()),
        (format!("{h}.{c}"), segments.to_owned()),
        (format!("{good}."), segments.to_owned()),
        (format!("{good}.x"), segments.to_owned()),
        ("...".to_owned(), segments.to_owned()),
        ("..".to_owned(), format!("could not JSON decode header: {empty}")),
        (format!(".{c}.{s}"), format!("could not JSON decode header: {empty}")),
        (format!("{h}..{s}"), format!("could not JSON decode claim: {empty}")),
        ("a.b.c".to_owned(), base64("header", 0)),
        (format!("*{good}"), base64("header", 0)),
        (format!("\u{e9}{good}"), base64("header", 0)),
        (format!("{h}=.{c}.{s}"), base64("header", h.len())),
        (format!("{h}.{c}=.{s}"), base64("claim", c.len())),
        (format!("{h}.{} {}.{s}", &c[..5], &c[5..]), base64("claim", 5)),
        (format!("{good}="), base64("signature", 43)),
        (format!("{h}.{c}.{}+{}", &s[..20], &s[21..]), base64("signature", 20)),
        (format!("{h}.{c}.{}/{}", &s[..20], &s[21..]), base64("signature", 20)),
        (format!("{h}.{c}.{}", &s[..41]), base64("signature", 40)),
        (format!("{good} {good}"), segments.to_owned()),
    ] {
        assert_eq!(outcome(&v, &token), format!("token is malformed: {want}"), "{token:?}");
    }
    let invalid = "token signature is invalid: signature is invalid";
    assert_eq!(outcome(&v, &format!("{h}.{c}.")), invalid);
    assert_eq!(outcome(&v, &format!("{h}.{c}.{}", &s[..40])), invalid);
    // The signature covers the token as it is spelled, but line breaks in the
    // signature itself do not matter.
    assert_eq!(outcome(&v, &format!("{}\n{}.{c}.{s}", &h[..5], &h[5..])), invalid);
    assert_eq!(outcome(&v, &format!("{h}.{c}.{}\r\n{}\n", &s[..40], &s[40..])), "");
}

#[test]
fn malformed_json() {
    let v = verifier("", "", 0);
    let claims = r#"{"exp":4102444800}"#;
    let header = |h: &str| outcome(&v, &raw(h, claims));
    let decode = |e: &str| format!("token is malformed: could not JSON decode header: {e}");
    let into = |k: &str| decode(&format!("json: cannot unmarshal {k} into Go value of type map[string]interface {{}}"));
    for (h, want) in [
        ("", decode("unexpected end of JSON input")),
        ("{", decode("unexpected end of JSON input")),
        ("x", decode("invalid character 'x' looking for beginning of value")),
        (r#"{"alg":"HS256"}x"#, decode("invalid character 'x' after top-level value")),
        (r#"{"alg":"HS256",}"#, decode("invalid character '}' looking for beginning of object key string")),
        ("{'alg':1}", decode(r"invalid character '\'' looking for beginning of object key string")),
        ("[]", into("array")),
        (r#""HS256""#, into("string")),
        ("1", into("number")),
        ("-1.5", into("number")),
        ("true", into("bool")),
    ] {
        assert_eq!(header(h), want, "{h}");
    }
    let unspecified = "token is unverifiable: signing method (alg) is unspecified";
    for h in ["{}", "null", r#"{"alg":null}"#, r#"{"alg":256}"#, r#"{"alg":["HS256"]}"#, r#"{"ALG":"HS256"}"#] {
        assert_eq!(header(h), unspecified, "{h}");
    }
    for h in [
        r#"{"alg":"HS256"}"#,
        r#" {"alg":"\u0048S256","typ":"at+jwt","kid":"1"} "#,
        r#"{"alg":"none","alg":"HS256"}"#,
        // Unknown header parameters are ignored, critical or not.
        r#"{"alg":"HS256","crit":["b64"],"b64":false}"#,
    ] {
        assert_eq!(header(h), "", "{h}");
    }
    assert_eq!(header(r#"{"alg":"HS256","alg":"none"}"#), "token signature is invalid: signing method none is invalid");

    let claims = |c: &str| outcome(&v, &raw(HEADER, c));
    let decode = |e: &str| format!("token is malformed: could not JSON decode claim: {e}");
    for (c, want) in [
        ("", "unexpected end of JSON input"),
        ("[]", "json: cannot unmarshal array into Go value of type jwt.MapClaims"),
        ("12", "json: cannot unmarshal number into Go value of type jwt.MapClaims"),
        (r#"{"exp":1 "x":2}"#, "invalid character '\"' after object key:value pair"),
        (r#"{"exp":1e999}"#, "json: cannot unmarshal number 1e999 into Go value of type float64"),
    ] {
        assert_eq!(claims(c), decode(want), "{c}");
    }
    // The claims are read before the algorithm is looked at.
    assert_eq!(outcome(&v, &raw("{}", "x")), decode("invalid character 'x' looking for beginning of value"));
}

/// The decoder against another implementation: strict but for line breaks.
#[test]
fn segments_decode_strictly() {
    const ALPHABET: &[u8] = b"ABab01-_";
    for len in 0..=5u32 {
        for n in 0..8usize.pow(len) {
            let text: String = (0..len).map(|i| char::from(ALPHABET[n / 8usize.pow(i) % 8])).collect();
            assert_eq!(decode_segment(&text).ok(), URL_SAFE_NO_PAD.decode(&text).ok(), "{text:?}");
        }
    }
    let all: Vec<u8> = (0..=255).collect();
    for len in [253, 254, 255, 256] {
        assert_eq!(decode_segment(&b64(&all[..len])).unwrap(), &all[..len]);
    }
    assert_eq!(decode_segment("\nQ\r\nU\nI\n").unwrap(), b"AB");
    for (text, at) in [("QUJ", 2), ("QR", 0), ("A", 0), ("QUJDQ", 4), ("QQ==", 2), ("Q Q", 1), ("QUI\n=", 4)] {
        assert_eq!(decode_segment(text).unwrap_err(), format!("illegal base64 data at input byte {at}"), "{text:?}");
    }
}

fn signing_config(algorithm: &str) -> Jwt {
    Jwt { algorithm: algorithm.into(), secret: SECRET.into(), ..Jwt::default() }
}

fn object(json: &str) -> Map {
    parse_json(json.as_bytes()).unwrap().as_map().unwrap().clone()
}

#[test]
fn signed_tokens_verify() {
    for (alg, name) in [("HS256", "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9."), ("HS384", ""), ("HS512", "")] {
        let mut cfg = signing_config(alg);
        let token = sign_token(&cfg, object(r#"{"sub":7,"role":"author"}"#)).unwrap();
        assert!(token.starts_with(name));
        let now = unix_now();
        let claims = TokenVerifier::new(&cfg).unwrap().verify(&token, now).unwrap();
        let iat = claims["iat"].as_i64().unwrap();
        assert!((now - 5..=now).contains(&iat));
        assert_eq!(claims["exp"], Value::Int(iat + 24 * 60 * 60));
        assert_eq!(claims.len(), 4);

        // What the caller sets stays, except for what the config dictates.
        (cfg.issuer, cfg.audience) = ("me".into(), "you".into());
        let given = r#"{"aud":"x","exp":4102444800,"iat":1,"iss":"y"}"#;
        let token = sign_token(&cfg, object(given)).unwrap();
        let claims = TokenVerifier::new(&cfg).unwrap().verify(&token, now).unwrap();
        assert_eq!(to_json_string(&Value::Map(claims)), r#"{"aud":"you","exp":4102444800,"iat":1,"iss":"me"}"#);
    }
}

/// Signed tokens fit jwt.max_token_lifetime_seconds when it is below a day.
#[test]
fn signed_tokens_respect_the_max_lifetime() {
    for (max, want) in [(600, 600), (24 * 60 * 60, 24 * 60 * 60), (7 * 24 * 60 * 60, 24 * 60 * 60)] {
        let cfg = Jwt { max_token_lifetime_seconds: max, ..signing_config("HS256") };
        let token = sign_token(&cfg, object(r#"{"sub":7}"#)).unwrap();
        let claims = TokenVerifier::new(&cfg).unwrap().verify(&token, unix_now()).unwrap();
        assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), want, "{max}");
    }
}

/// Tokens computed by another implementation (Python's hmac) from the bytes
/// that Go produces for these claims.
#[test]
fn signed_tokens_are_byte_identical() {
    for (alg, want) in [
        (
            "HS256",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJleHAiOjQxMDI0NDQ4MDAsImlhdCI6MSwicm9sZSI6ImF1dGhvciJ9.Fs-D9MktxNVqpwXoAySmzF0PVHwMUmQ2KOQaHvRPbGc",
        ),
        (
            "HS384",
            "eyJhbGciOiJIUzM4NCIsInR5cCI6IkpXVCJ9.eyJleHAiOjQxMDI0NDQ4MDAsImlhdCI6MSwicm9sZSI6ImF1dGhvciJ9.CAuKKFzJNS42_KrcpTVFv78EIBJMEl0ePA7Jzk6SxA1AK56TGW6BWjV6JaU_MLos",
        ),
        (
            "HS512",
            "eyJhbGciOiJIUzUxMiIsInR5cCI6IkpXVCJ9.eyJleHAiOjQxMDI0NDQ4MDAsImlhdCI6MSwicm9sZSI6ImF1dGhvciJ9._zJAXUSjIEDoAidELLMldZCi4b4wHmuOkxGpLMrzACrboJDrvDfE_jQxjYgwqmYZELFka1soHUYATHc4n0R5oQ",
        ),
    ] {
        let claims = object(r#"{"role":"author","iat":1,"exp":4102444800}"#);
        assert_eq!(sign_token(&signing_config(alg), claims).unwrap(), want);
    }
}

#[test]
fn signing_details() {
    let cfg = signing_config("HS256");
    let body = |claims| {
        let token = sign_token(&cfg, claims).unwrap();
        String::from_utf8(decode_segment(token.split('.').nth(1).unwrap()).unwrap()).unwrap()
    };
    // Encoded like Go's json.Marshal, HTML escapes included.
    let claims = r#"{"exp":4102444800,"iat":1,"a":[1.5,1e21,"<b>&\u2028é"],"Z":{"y":null,"x":true}}"#;
    assert_eq!(
        body(object(claims)),
        r#"{"Z":{"x":true,"y":null},"a":[1.5,1e+21,"\u003cb\u003e\u0026\u2028é"],"exp":4102444800,"iat":1}"#
    );
    let sign = |v: Value| sign_token(&cfg, Map::from_iter([("x".into(), Value::list(vec![v]))]));
    assert_eq!(sign(f64::NAN.into()).unwrap_err(), "json: unsupported value: NaN");
    assert_eq!(sign(f64::NEG_INFINITY.into()).unwrap_err(), "json: unsupported value: -Inf");
    assert!(sign(Value::any(1)).is_err());
    assert_eq!(
        sign_token(&signing_config("RS256"), Map::new()).unwrap_err(),
        "sign requires an HS* jwt.algorithm (config uses RS256, whose private key is not held here)"
    );
}
