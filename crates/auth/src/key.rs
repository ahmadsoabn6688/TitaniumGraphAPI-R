//! The key that verifies tokens: the shared secret, or the public key read
//! from `jwt.public_key_file`.

use std::io::ErrorKind;

use aws_lc_rs::hmac;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, ECDSA_P521_SHA512_FIXED, ParsedPublicKey,
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, VerificationAlgorithm,
};
use base64::Engine;
use base64::alphabet;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use gqlgate_config::{Jwt, quote};

/// A verification key, tied to the one algorithm it is used with.
pub(crate) enum Key {
    Hmac(hmac::Key),
    Rsa(ParsedPublicKey),
    Ecdsa(ParsedPublicKey),
}

/// The HMAC of an HS* algorithm name.
pub(crate) fn hmac_algorithm(name: &str) -> Option<hmac::Algorithm> {
    match name {
        "HS256" => Some(hmac::HMAC_SHA256),
        "HS384" => Some(hmac::HMAC_SHA384),
        "HS512" => Some(hmac::HMAC_SHA512),
        _ => None,
    }
}

impl Key {
    pub(crate) fn load(cfg: &Jwt) -> Result<Self, String> {
        let name = cfg.algorithm.as_str();
        if let Some(alg) = hmac_algorithm(name) {
            return Ok(Key::Hmac(hmac::Key::new(alg, cfg.secret.as_bytes())));
        }
        if !matches!(name, "RS256" | "RS384" | "RS512" | "ES256" | "ES384" | "ES512") {
            return Err(format!(
                "jwt.algorithm {} is not supported (use HS256/384/512, RS256/384/512 or ES256/384/512)",
                quote(name)
            ));
        }
        match read_public_key(&cfg.public_key_file).map_err(|e| format!("jwt.public_key_file: {e}"))? {
            PublicKey::Rsa { der, bits } => rsa_key(name, &der, bits),
            PublicKey::Ec { curve, point } => ec_key(name, curve, &point),
            PublicKey::Other(kind) => Err(format!("jwt.public_key_file holds an unsupported key type {kind}")),
        }
    }

    /// Checks the signature of `message`; the error is the reason a token
    /// with it is refused.
    pub(crate) fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), &'static str> {
        match self {
            // Compares in constant time.
            Key::Hmac(key) => hmac::verify(key, message, signature).map_err(|_| "signature is invalid"),
            Key::Rsa(key) => key.verify_sig(message, signature).map_err(|_| "crypto/rsa: verification error"),
            Key::Ecdsa(key) => key.verify_sig(message, signature).map_err(|_| "crypto/ecdsa: verification error"),
        }
    }
}

fn rsa_key(name: &str, der: &[u8], bits: usize) -> Result<Key, String> {
    let alg: &'static dyn VerificationAlgorithm = match name {
        "RS256" => &RSA_PKCS1_2048_8192_SHA256,
        "RS384" => &RSA_PKCS1_2048_8192_SHA384,
        "RS512" => &RSA_PKCS1_2048_8192_SHA512,
        _ => return Err(format!("jwt.public_key_file holds an RSA key but jwt.algorithm is {name}")),
    };
    // Such a key could never verify a token: say so at startup. Keys below
    // 2048 bits can be factored with feasible effort (NIST SP 800-131A
    // disallows them), so tokens signed with one could be forged.
    if !(2048..=8192).contains(&bits) {
        return Err(format!(
            "jwt.public_key_file holds a {bits}-bit RSA key but {name} needs one of 2048 to 8192 bits"
        ));
    }
    let key =
        ParsedPublicKey::new(alg, der).map_err(|_| "jwt.public_key_file: x509: invalid RSA public key".to_owned())?;
    Ok(Key::Rsa(key))
}

fn ec_key(name: &str, curve: &str, point: &[u8]) -> Result<Key, String> {
    let (want, alg): (_, &'static dyn VerificationAlgorithm) = match name {
        "ES256" => ("P-256", &ECDSA_P256_SHA256_FIXED),
        "ES384" => ("P-384", &ECDSA_P384_SHA384_FIXED),
        "ES512" => ("P-521", &ECDSA_P521_SHA512_FIXED),
        _ => return Err(format!("jwt.public_key_file holds an EC key but jwt.algorithm is {name}")),
    };
    // Such a key could never verify a token: say so at startup.
    if curve != want {
        return Err(format!("jwt.public_key_file holds a {curve} key but jwt.algorithm {name} needs a {want} key"));
    }
    if point.first() != Some(&4) {
        return Err("jwt.public_key_file: ecdsa: invalid uncompressed public key".to_owned());
    }
    // Checks that the point is on the curve.
    let key = ParsedPublicKey::new(alg, point)
        .map_err(|_| "jwt.public_key_file: ecdsa: invalid uncompressed public key".to_owned())?;
    Ok(Key::Ecdsa(key))
}

#[derive(Debug, PartialEq)]
enum PublicKey {
    /// A PKCS#1 `RSAPublicKey` and the size of its modulus.
    Rsa {
        der: Vec<u8>,
        bits: usize,
    },
    Ec {
        curve: &'static str,
        point: Vec<u8>,
    },
    Other(&'static str),
}

fn read_public_key(path: &str) -> Result<PublicKey, String> {
    let raw = std::fs::read(path).map_err(|e| read_error(path, &e))?;
    let (kind, der) = pem_block(&raw).ok_or_else(|| format!("no PEM block found in {path}"))?;
    match kind.as_slice() {
        b"CERTIFICATE" => parse_certificate(&der),
        b"RSA PUBLIC KEY" => parse_pkcs1(&der),
        _ => parse_spki(&der), // "PUBLIC KEY" and friends
    }
}

fn read_error(path: &str, err: &std::io::Error) -> String {
    match err.kind() {
        ErrorKind::NotFound => format!("open {path}: no such file or directory"),
        ErrorKind::PermissionDenied => format!("open {path}: permission denied"),
        ErrorKind::IsADirectory => format!("read {path}: is a directory"),
        _ => format!("open {path}: {err}"),
    }
}

// --- PEM -------------------------------------------------------------------

const PEM_BASE64: GeneralPurpose =
    GeneralPurpose::new(&alphabet::STANDARD, GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true));

/// The type and contents of the first well-formed PEM block; anything around
/// it is ignored (e.g. the text `openssl x509 -text` writes).
fn pem_block(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    const END: &[u8] = b"\n-----END ";
    let mut rest = data;
    loop {
        let end = find(rest, END)?;
        let (before, after) = (&rest[..end], &rest[end + END.len()..]);
        if let Some(block) = pem_between(before, after) {
            return Some(block);
        }
        rest = after;
    }
}

/// The block that starts at the last BEGIN line of `before` and whose END
/// line continues with `after`.
fn pem_between(before: &[u8], after: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    const BEGIN: &[u8] = b"-----BEGIN ";
    let begin = before.windows(BEGIN.len()).rposition(|w| w == BEGIN)?;
    if begin > 0 && before[begin - 1] != b'\n' {
        return None;
    }
    let (first, mut body) = split_line(&before[begin + BEGIN.len()..]);
    let kind = first.strip_suffix(b"-----")?;
    // The END line repeats the type.
    let (last, _) = split_line(after);
    if last.strip_suffix(b"-----") != Some(kind) {
        return None;
    }
    // Headers ("Proc-Type: 4,ENCRYPTED") come before the data.
    while let (line, next) = split_line(body)
        && line.contains(&b':')
    {
        body = next;
    }
    let base64: Vec<u8> = body.iter().copied().filter(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n')).collect();
    Some((kind.to_vec(), PEM_BASE64.decode(base64).ok()?))
}

/// The first line without its trailing whitespace, and what follows it.
fn split_line(data: &[u8]) -> (&[u8], &[u8]) {
    let (line, rest) = match data.iter().position(|c| *c == b'\n') {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    (line.trim_ascii_end(), rest)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// --- DER -------------------------------------------------------------------

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const NULL: u8 = 0x05;
const OID: u8 = 0x06;
const SEQUENCE: u8 = 0x30;

const MALFORMED: &str = "asn1: the PEM block does not hold a valid key";

/// Reads one DER element after the other.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    /// The next element's tag and contents.
    fn element(&mut self) -> Option<(u8, &'a [u8])> {
        let (&tag, rest) = self.0.split_first()?;
        let (&first, rest) = rest.split_first()?;
        // Tag numbers above 30 are not used by any structure read here.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (len, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let (bytes, rest) = rest.split_at_checked(usize::from(first & 0x7f))?;
            let len = bytes.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
            // DER requires the shortest form, so also rejects 0x80.
            if bytes.len() > 4 || bytes.first().is_none_or(|b| *b == 0) || len < 0x80 {
                return None;
            }
            (len, rest)
        };
        let (contents, rest) = rest.split_at_checked(len)?;
        self.0 = rest;
        Some((tag, contents))
    }

    fn expect(&mut self, tag: u8) -> Option<&'a [u8]> {
        self.element().filter(|(t, _)| *t == tag).map(|(_, contents)| contents)
    }
}

/// A `Certificate`: its key is what counts, not its issuer or validity.
fn parse_certificate(der: &[u8]) -> Result<PublicKey, String> {
    let spki = || {
        let mut tbs = Der(Der(Der(der).expect(SEQUENCE)?).expect(SEQUENCE)?);
        // The version is optional; the serial number follows it.
        if tbs.0.first() == Some(&0xa0) {
            tbs.element()?;
        }
        tbs.expect(INTEGER)?;
        for _signature_issuer_validity_subject in 0..4 {
            tbs.expect(SEQUENCE)?;
        }
        tbs.expect(SEQUENCE)
    };
    parse_key_info(spki().ok_or("x509: malformed certificate")?)
}

/// A `SubjectPublicKeyInfo`.
fn parse_spki(der: &[u8]) -> Result<PublicKey, String> {
    let mut outer = Der(der);
    let info = outer.expect(SEQUENCE).ok_or(MALFORMED)?;
    if !outer.0.is_empty() {
        return Err("x509: trailing data after ASN.1 of public-key".to_owned());
    }
    if info.first() == Some(&INTEGER) && parse_pkcs1(der).is_ok() {
        return Err("x509: failed to parse public key (use ParsePKCS1PublicKey instead for this key format)".to_owned());
    }
    parse_key_info(info)
}

fn parse_key_info(info: &[u8]) -> Result<PublicKey, String> {
    let mut info = Der(info);
    let mut algorithm = Der(info.expect(SEQUENCE).ok_or(MALFORMED)?);
    let oid = algorithm.expect(OID).ok_or(MALFORMED)?;
    // The unused-bits count of a key's bit string is always 0.
    let key = info.expect(BIT_STRING).and_then(|b| b.strip_prefix(&[0])).ok_or(MALFORMED)?;
    match oid {
        // 1.2.840.113549.1.1.1
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01] => {
            if algorithm.element() != Some((NULL, &[])) {
                return Err("x509: RSA key missing NULL parameters".to_owned());
            }
            parse_pkcs1(key)
        }
        // 1.2.840.10045.2.1
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01] => {
            let curve = match algorithm.expect(OID).ok_or("x509: invalid ECDSA parameters")? {
                [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07] => "P-256",
                [0x2b, 0x81, 0x04, 0x00, 0x21] => "P-224",
                [0x2b, 0x81, 0x04, 0x00, 0x22] => "P-384",
                [0x2b, 0x81, 0x04, 0x00, 0x23] => "P-521",
                _ => return Err("x509: unsupported elliptic curve".to_owned()),
            };
            Ok(PublicKey::Ec { curve, point: key.to_vec() })
        }
        [0x2b, 0x65, 0x70] => Ok(PublicKey::Other("ed25519.PublicKey")),
        [0x2b, 0x65, 0x6e] => Ok(PublicKey::Other("*ecdh.PublicKey")),
        // 1.2.840.10040.4.1
        [0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x01] => Ok(PublicKey::Other("*dsa.PublicKey")),
        _ => Err("x509: unknown public key algorithm".to_owned()),
    }
}

/// A PKCS#1 `RSAPublicKey`.
fn parse_pkcs1(der: &[u8]) -> Result<PublicKey, String> {
    let mut outer = Der(der);
    let mut fields = Der(outer.expect(SEQUENCE).ok_or(MALFORMED)?);
    if !outer.0.is_empty() {
        return Err("asn1: syntax error: trailing data".to_owned());
    }
    if fields.0.first() == Some(&SEQUENCE) {
        return Err("x509: failed to parse public key (use ParsePKIXPublicKey instead for this key format)".to_owned());
    }
    let modulus = fields.expect(INTEGER).ok_or("x509: invalid RSA modulus")?;
    fields.expect(INTEGER).ok_or("x509: invalid RSA public exponent")?;
    let digits = match modulus {
        [first, ..] if *first >= 0x80 => &[][..], // negative
        [0, digits @ ..] => digits,
        digits => digits,
    };
    let Some(first) = digits.first() else {
        return Err("x509: RSA modulus is not a positive number".to_owned());
    };
    let bits = digits.len() * 8 - first.leading_zeros() as usize;
    Ok(PublicKey::Rsa { der: der.to_vec(), bits })
}

#[cfg(test)]
#[path = "key_tests.rs"]
mod tests;
