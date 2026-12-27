//! Labels every charge in a FOCUS billing feed as compliant or non-compliant spending against a
//! post-quantum cryptography policy. See the crate README.

pub mod algorithm;
#[cfg(feature = "attest")]
pub mod attest;
pub mod audit;
pub mod config;
pub mod evidence;
pub mod feed;
pub mod lockscan;

pub use audit::{audit, tags, AuditReport, Verdict};
pub use config::{Policy, Register, DEFAULT_POLICY};
pub use feed::read_feed;

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("feed line {line}: {reason}")]
    Feed { line: usize, reason: String },
    #[error("register: {0}")]
    Register(String),
    #[error("policy: {0}")]
    Policy(String),
    #[error("cost total overflows")]
    Overflow,
    #[error("evidence graph: {0}")]
    Evidence(String),
    #[error("Cargo.lock: {0}")]
    Lock(String),
    #[error("attestation: {0}")]
    Attestation(String),
    #[error("serialize: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn sha384_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha384};
    format!("{:x}", Sha384::digest(bytes))
}
