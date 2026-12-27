use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use base64::engine::general_purpose::STANDARD;
use serde_json::Value as Json;

use super::*;

const ALGORITHMS: [&str; 6] = ["RS256", "RS384", "RS512", "ES256", "ES384", "ES512"];

/// Key files (and tokens signed with them) made by OpenSSL.
fn openssl() -> Json {
    serde_json::from_str(include_str!("../testdata/openssl.json")).unwrap()
}

/// A file that is removed again.
struct TempFile(PathBuf);

impl TempFile {
    fn new(contents: &[u8]) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let name = format!("gqlgate_auth_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, contents).unwrap();
        Self(path)
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Loads a key file for an algorithm; "" stands for success, and `$PATH` for
/// the file in messages.
fn load(algorithm: &str, contents: &[u8]) -> String {
    let file = TempFile::new(contents);
    let cfg = Jwt { algorithm: algorithm.into(), public_key_file: file.path().into(), ..Jwt::default() };
    match Key::load(&cfg) {
        Ok(_) => String::new(),
        Err(e) => e.replace(file.path(), "$PATH"),
    }
}

fn pem(kind: &str, der: &[u8]) -> String {
    format!("-----BEGIN {kind}-----\n{}\n-----END {kind}-----\n", STANDARD.encode(der))
}

#[test]
fn key_files_of_every_kind() {
    let holds = |what: &str, alg: &str| format!("jwt.public_key_file holds an {what} key but jwt.algorithm is {alg}");
    let curve = |has: &str, alg: &str, want: &str| {
        format!("jwt.public_key_file holds a {has} key but jwt.algorithm {alg} needs a {want} key")
    };
    for (name, text) in openssl()["keys"].as_object().unwrap() {
        let text = text.as_str().unwrap();
        for alg in ALGORITHMS {
            let rsa = alg.starts_with("RS");
            let want_curve = match alg {
                "ES256" => "P-256",
                "ES384" => "P-384",
                _ => "P-521",
            };
            let ec = |has: &str| match () {
                () if rsa => holds("EC", alg),
                () if has == want_curve => String::new(),
                () => curve(has, alg, want_curve),
            };
            let want = match name.as_str() {
                "rsa1024" if alg == "RS384" => {
                    "jwt.public_key_file holds a 1024-bit RSA key but RS384 needs one of 2048 to 8192 bits".to_owned()
                }
                "rsa512" if rsa => {
                    let min = if alg == "RS384" { 2048 } else { 1024 };
                    format!("jwt.public_key_file holds a 512-bit RSA key but {alg} needs one of {min} to 8192 bits")
                }
                n if n.starts_with("rsa") => {
                    if rsa {
                        String::new()
                    } else {
                        holds("RSA", alg)
                    }
                }
                "p256" | "p256_cert" => ec("P-256"),
                "p384" | "p384_cert" => ec("P-384"),
                "p521" | "p521_cert" => ec("P-521"),
                "p224" => ec("P-224"),
                "p256_compressed" if alg == "ES256" => {
                    "jwt.public_key_file: ecdsa: invalid uncompressed public key".to_owned()
                }
                "p256_compressed" => ec("P-256"),
                "p256_explicit" => "jwt.public_key_file: x509: invalid ECDSA parameters".to_owned(),
                "secp256k1" => "jwt.public_key_file: x509: unsupported elliptic curve".to_owned(),
                "ed25519" => "jwt.public_key_file holds an unsupported key type ed25519.PublicKey".to_owned(),
                "x25519" => "jwt.public_key_file holds an unsupported key type *ecdh.PublicKey".to_owned(),
                "dsa" => "jwt.public_key_file holds an unsupported key type *dsa.PublicKey".to_owned(),
                "pss" => "jwt.public_key_file: x509: unknown public key algorithm".to_owned(),
                other => panic!("no expectation for {other}"),
            };
            assert_eq!(load(alg, text.as_bytes()), want, "{name} with {alg}");
        }
    }
}

/// Which file contents are found to hold a key is what Go's encoding/pem does.
#[test]
fn pem_forms() {
    let keys = openssl();
    let key = |name: &str| keys["keys"][name].as_str().unwrap().to_owned();
    let good = key("p256");
    let other_end = good.replace("END PUBLIC", "END OTHER");
    for (name, text) in [
        ("crlf", good.replace('\n', "\r\n")),
        ("trailing blanks", good.replace('\n', " \t\n")),
        ("no final newline", good.trim_end().to_owned()),
        ("text before", format!("some: text\n\n{good}")),
        ("the first of two counts", format!("{good}{}", key("rsa2048"))),
        ("a bad block before", format!("{other_end}{good}")),
        ("BEGIN twice", format!("-----BEGIN PUBLIC KEY-----\n{good}")),
        ("headers", good.replacen("KEY-----\n", "KEY-----\nProc-Type: 4,X\nFoo: bar\n\n", 1)),
    ] {
        assert_eq!(load("ES256", text.as_bytes()), "", "{name}");
    }
    let none = "jwt.public_key_file: no PEM block found in $PATH";
    for (name, text) in [
        ("empty", String::new()),
        ("not PEM", "ssh-rsa AAAAB3NzaC1yc2E= me@here\n".to_owned()),
        ("only a BEGIN line", "-----BEGIN PUBLIC KEY-----\n".to_owned()),
        ("another END", other_end),
        ("indented", format!("  {good}")),
        ("byte order mark", format!("\u{feff}{good}")),
        ("bad base64", good.replacen("\nM", "\n*M", 1)),
        ("short base64", good.replacen("\nM", "\n", 1)),
        ("text after END", good.replace("END PUBLIC KEY-----", "END PUBLIC KEY----- x")),
    ] {
        assert_eq!(load("ES256", text.as_bytes()), none, "{name}");
    }
    assert_eq!(load("ES256", b"\xff\xfe\x00-----"), none);
}

#[test]
fn malformed_keys() {
    let keys = openssl();
    let der = |name: &str| pem_block(keys["keys"][name].as_str().unwrap().as_bytes()).unwrap().1;
    let (ec, rsa, pkcs1, cert) = (der("p256"), der("rsa2048"), der("rsa2048_pkcs1"), der("p256_cert"));
    let malformed = "asn1: the PEM block does not hold a valid key";
    let with = |der: &[u8], extra: &[u8]| [der, extra].concat();
    let mut off_curve = ec.clone();
    *off_curve.last_mut().unwrap() ^= 1;
    for (kind, der, want) in [
        (
            "PUBLIC KEY",
            pkcs1.clone(),
            "x509: failed to parse public key (use ParsePKCS1PublicKey instead for this key format)",
        ),
        (
            "RSA PUBLIC KEY",
            rsa,
            "x509: failed to parse public key (use ParsePKIXPublicKey instead for this key format)",
        ),
        ("PUBLIC KEY", with(&ec, &[0]), "x509: trailing data after ASN.1 of public-key"),
        ("RSA PUBLIC KEY", with(&pkcs1, &[0]), "asn1: syntax error: trailing data"),
        ("PUBLIC KEY", vec![], malformed),
        ("PUBLIC KEY", ec[..50].to_vec(), malformed),
        ("RSA PUBLIC KEY", b"\x30\x80\x00\x00".to_vec(), malformed),
        ("EC PRIVATE KEY", b"\x30\x07\x02\x01\x01\x04\x02\x01\x02".to_vec(), malformed),
        ("RSA PUBLIC KEY", b"\x30\x06\x02\x01\x00\x02\x01\x03".to_vec(), "x509: RSA modulus is not a positive number"),
        ("RSA PUBLIC KEY", b"\x30\x06\x02\x01\x85\x02\x01\x03".to_vec(), "x509: RSA modulus is not a positive number"),
        ("CERTIFICATE", ec, "x509: malformed certificate"),
        ("CERTIFICATE", cert[..100].to_vec(), "x509: malformed certificate"),
        ("PUBLIC KEY", off_curve, "ecdsa: invalid uncompressed public key"),
    ] {
        assert_eq!(load("ES256", pem(kind, &der).as_bytes()), format!("jwt.public_key_file: {want}"), "{kind}");
    }
    // No input makes the reader panic.
    for source in [der("p256_cert"), pkcs1, der("rsa2048")] {
        for i in 0..source.len() {
            for byte in [0, 0x30, 0x7f, 0x80, 0x84, 0xff] {
                let mut bad = source.clone();
                bad[i] = byte;
                let _ = (parse_certificate(&bad), parse_spki(&bad), parse_pkcs1(&bad));
            }
            let _ = (parse_certificate(&source[..i]), parse_spki(&source[..i]), parse_pkcs1(&source[..i]));
        }
    }
}

#[test]
fn unreadable_files_and_unknown_algorithms() {
    let load = |algorithm: &str, path: &str| {
        Key::load(&Jwt { algorithm: algorithm.into(), public_key_file: path.into(), ..Jwt::default() })
            .err()
            .unwrap_or_default()
    };
    assert_eq!(
        load("RS256", "/no/such/key.pem"),
        "jwt.public_key_file: open /no/such/key.pem: no such file or directory"
    );
    let dir = std::env::temp_dir();
    let dir = dir.to_str().unwrap();
    assert_eq!(load("RS256", dir), format!("jwt.public_key_file: read {dir}: is a directory"));
    assert_eq!(
        load("PS256", ""),
        "jwt.algorithm \"PS256\" is not supported (use HS256/384/512, RS256/384/512 or ES256/384/512)"
    );
}

/// OpenSSL's signatures, each checked with every key file.
#[test]
fn signatures_made_by_openssl() {
    let data = openssl();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for t in data["tokens"].as_array().unwrap() {
        let field = |name: &str| t[name].as_str().unwrap();
        let (message, signature) = field("token").rsplit_once('.').unwrap();
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature).unwrap();
        for (name, text) in data["keys"].as_object().unwrap() {
            let file = TempFile::new(text.as_str().unwrap().as_bytes());
            let cfg = Jwt { algorithm: field("alg").into(), public_key_file: file.path().into(), ..Jwt::default() };
            let Ok(key) = Key::load(&cfg) else { continue };
            // v1 is the same key again; rsa2048_cert_text too.
            let same = name.starts_with(field("key"));
            assert_eq!(key.verify(message.as_bytes(), &signature).is_ok(), same, "{} with {name}", field("alg"));
            assert!(key.verify(b"other", &signature).is_err());
            if same {
                *counts.entry(field("alg")).or_default() += 1;
            }
        }
    }
    assert_eq!(counts.keys().copied().collect::<Vec<_>>(), ["ES256", "ES384", "ES512", "RS256", "RS384", "RS512"]);
}
