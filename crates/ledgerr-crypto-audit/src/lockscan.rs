//! Which crates in a Cargo.lock can do quantum-vulnerable cryptography.

use serde::Serialize;

use crate::AuditError;

pub const NOTE: &str = "Presence is capability, not proof of use.";

/// Crate name and the vulnerable algorithms it can perform.
const KNOWN: &[(&str, &str)] = &[
    ("aws-lc-rs", "RSA, ECDSA, ECDH, EdDSA"),
    ("aws-lc-sys", "RSA, ECDSA, ECDH, EdDSA"),
    ("boring", "RSA, ECDSA, ECDH, EdDSA"),
    ("crypto_box", "X25519"),
    ("curve25519-dalek", "X25519, Ed25519"),
    ("dsa", "DSA"),
    ("ecdsa", "ECDSA"),
    ("ed25519", "Ed25519"),
    ("ed25519-dalek", "Ed25519"),
    ("elliptic-curve", "ECDSA, ECDH"),
    ("jsonwebtoken", "RSA, ECDSA, EdDSA"),
    ("k256", "ECDSA, ECDH"),
    ("libsodium-sys", "X25519, Ed25519"),
    ("native-tls", "RSA, ECDSA, ECDH"),
    ("nkeys", "Ed25519"),
    ("openssl", "RSA, ECDSA, ECDH, DH"),
    ("openssl-sys", "RSA, ECDSA, ECDH, DH"),
    ("p256", "ECDSA, ECDH"),
    ("p384", "ECDSA, ECDH"),
    ("p521", "ECDSA, ECDH"),
    ("rcgen", "RSA, ECDSA, EdDSA"),
    ("ring", "RSA, ECDSA, ECDH, EdDSA"),
    ("rsa", "RSA"),
    ("russh", "RSA, ECDSA, ECDH, EdDSA"),
    ("rustls", "RSA, ECDSA, ECDH, EdDSA"),
    ("rustls-webpki", "RSA, ECDSA, EdDSA"),
    ("schannel", "RSA, ECDSA, ECDH"),
    ("secp256k1", "ECDSA, ECDH"),
    ("security-framework", "RSA, ECDSA, ECDH"),
    ("snow", "X25519"),
    ("x25519-dalek", "X25519"),
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Finding {
    pub krate: String,
    pub version: String,
    pub can_do: &'static str,
}

pub fn scan(lock: &str) -> Result<Vec<Finding>, AuditError> {
    let bad = |why: &str| AuditError::Lock(why.to_string());
    let lock: toml::Table = toml::from_str(lock).map_err(|e| bad(e.message()))?;
    let packages = lock.get("package").and_then(toml::Value::as_array);
    let mut found = Vec::new();
    for package in packages.ok_or_else(|| bad("no [[package]] entries"))? {
        let field = |key| package.get(key).and_then(toml::Value::as_str);
        let name = field("name").ok_or_else(|| bad("package without a name"))?;
        if let Some((_, can_do)) = KNOWN.iter().find(|(known, _)| *known == name) {
            let version = field("version").unwrap_or_default().to_string();
            found.push(Finding {
                krate: name.to_string(),
                version,
                can_do,
            });
        }
    }
    found.sort();
    Ok(found)
}
