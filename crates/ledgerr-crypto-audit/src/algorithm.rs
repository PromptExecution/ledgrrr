//! Algorithm names and the one fact a policy file may not override: which ones a quantum computer breaks.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantum {
    /// Broken by Shor's algorithm (factoring and every discrete log, elliptic curve or not).
    Vulnerable,
    PostQuantum,
    Symmetric,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Family {
    Rsa,
    Ecdsa,
    Ecdh,
    EdDsa,
    Dh,
    Dsa,
    MlKem,
    MlDsa,
    SlhDsa,
    /// Classical + ML-KEM key exchange; safe while either half holds.
    HybridKem,
    Aes,
    Sha2,
    Sha3,
    Unknown,
}

impl Family {
    pub fn quantum(self) -> Quantum {
        match self {
            Self::Rsa | Self::Ecdsa | Self::Ecdh | Self::EdDsa | Self::Dh | Self::Dsa => {
                Quantum::Vulnerable
            }
            Self::MlKem | Self::MlDsa | Self::SlhDsa | Self::HybridKem => Quantum::PostQuantum,
            Self::Aes | Self::Sha2 | Self::Sha3 => Quantum::Symmetric,
            Self::Unknown => Quantum::Unknown,
        }
    }
}

/// A parsed name. `name` is canonical for the safe families, so `sha384` equals `SHA-384`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub struct Algorithm {
    pub name: String,
    pub family: Family,
}

impl From<String> for Algorithm {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl Algorithm {
    /// Safe families must match a full name with its parameter set. Anything else is either a known
    /// vulnerable prefix or `Unknown`, so a typo can never turn into an approval.
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        // Dashes are dropped below, which would read "SHA-3-84" as SHA-384.
        let upper = raw.to_ascii_uppercase();
        let split = ["SHA2-", "SHA-2-", "SHA3-", "SHA-3-"]
            .iter()
            .find_map(|p| upper.strip_prefix(p));
        if split.is_some_and(|size| !["224", "256", "384", "512"].contains(&size)) {
            return Self {
                name: raw.into(),
                family: Family::Unknown,
            };
        }
        let compact: String = raw
            .to_ascii_uppercase()
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .collect();
        let (family, name) = safe(&compact)
            .unwrap_or_else(|| (vulnerable(&compact).unwrap_or(Family::Unknown), raw.into()));
        Self { name, family }
    }

    pub fn quantum(&self) -> Quantum {
        self.family.quantum()
    }
}

fn safe(c: &str) -> Option<(Family, String)> {
    let one_of = |rest: &str, sizes: &[&str]| sizes.contains(&rest).then(|| rest.to_string());
    for (prefix, name, family, sizes) in [
        (
            "MLKEM",
            "ML-KEM",
            Family::MlKem,
            &["512", "768", "1024"][..],
        ),
        ("MLDSA", "ML-DSA", Family::MlDsa, &["44", "65", "87"]),
        ("SHA3", "SHA3", Family::Sha3, &["224", "256", "384", "512"]),
        ("SHA2", "SHA", Family::Sha2, &["224", "256", "384", "512"]),
        ("SHA", "SHA", Family::Sha2, &["224", "256", "384", "512"]),
    ] {
        if let Some(size) = c.strip_prefix(prefix).and_then(|rest| one_of(rest, sizes)) {
            return Some((family, format!("{name}-{size}")));
        }
    }
    if let Some(rest) = c.strip_prefix("AES") {
        let (size, mode) = rest.split_at_checked(3)?;
        let known = ["", "GCM", "GCMSIV", "CBC", "CTR", "CCM", "XTS", "KW"].contains(&mode);
        return (known && ["128", "192", "256"].contains(&size))
            .then(|| (Family::Aes, format!("AES-{size}")));
    }
    if let Some(rest) = c.strip_prefix("SLHDSA") {
        let hash = ["SHA2", "SHAKE"]
            .into_iter()
            .find(|h| rest.starts_with(h))?;
        let size = one_of(
            &rest[hash.len()..],
            &["128S", "128F", "192S", "192F", "256S", "256F"],
        )?;
        let name = format!("SLH-DSA-{hash}-{}", size.to_ascii_lowercase());
        return Some((Family::SlhDsa, name));
    }
    ["X25519MLKEM768", "SECP256R1MLKEM768", "SECP384R1MLKEM1024"]
        .contains(&c)
        .then(|| (Family::HybridKem, c.to_string()))
}

fn vulnerable(c: &str) -> Option<Family> {
    // A composite with a post-quantum half that `safe` does not know needs a human.
    if ["MLKEM", "MLDSA", "SLHDSA", "KYBER"]
        .iter()
        .any(|pq| c.contains(pq))
    {
        return None;
    }
    [
        ("RSA", Family::Rsa),
        ("ECDSA", Family::Ecdsa),
        ("ECDH", Family::Ecdh),
        ("X25519", Family::Ecdh),
        ("X448", Family::Ecdh),
        ("EDDSA", Family::EdDsa),
        ("ED25519", Family::EdDsa),
        ("ED448", Family::EdDsa),
        ("DIFFIEHELLMAN", Family::Dh),
        ("FFDHE", Family::Dh),
        ("DH", Family::Dh),
        ("DSA", Family::Dsa),
    ]
    .into_iter()
    .find_map(|(prefix, family)| c.starts_with(prefix).then_some(family))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantum_facts() {
        for (quantum, names) in [
            (
                Quantum::Vulnerable,
                "RSA RSA-4096 RSASSA-PSS ECDSA ECDSA-P384 ECDH ECDHE X25519 Ed25519 EdDSA DH DHE ffdhe3072 DSA",
            ),
            (
                Quantum::PostQuantum,
                "ML-KEM-1024 mlkem768 ML-DSA-87 SLH-DSA-SHA2-256s X25519MLKEM768 SecP384r1MLKEM1024",
            ),
            (Quantum::Symmetric, "AES-256 aes-256-gcm SHA-384 sha512 SHA2-256 SHA3-512"),
            (
                Quantum::Unknown,
                "ML-DSA ML-DSA-88 ML-DSA-87-RSA-4096 X25519Kyber768 AES AES-256-ECB SHA-1 BLAKE3 ROT13 AES€€ SHA-3-84 SHA2-56",
            ),
        ] {
            for name in names.split(' ') {
                assert_eq!(Algorithm::parse(name).quantum(), quantum, "{name}");
            }
        }
        assert_eq!(Algorithm::parse("aes-256-gcm").name, "AES-256");
        assert_eq!(Algorithm::parse("sha2-384"), Algorithm::parse("SHA-384"));
    }
}
