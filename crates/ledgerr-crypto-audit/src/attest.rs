//! Signed statement that ties one report to its exact inputs and to the previous statement.

use std::io::Write;
use std::path::{Path, PathBuf};

use aws_lc_rs::signature::{
    KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_87, ML_DSA_87_SIGNING,
};
use serde::{Deserialize, Serialize};

use crate::{sha384_hex, AuditError, AuditReport};

/// Signed ahead of the statement, so this signature can never pass for one made for another purpose.
const DOMAIN: &[u8] = b"ledgrrr-crypto-audit/attestation/v1\0";
const SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    pub schema: u32,
    pub signature_algorithm: String,
    pub engine: String,
    pub as_of: String,
    pub policy_id: String,
    pub policy_version: String,
    pub feed_sha384: String,
    pub register_sha384: String,
    pub policy_sha384: String,
    pub report_sha384: String,
    pub markdown_sha384: String,
    pub evidence_sha384: String,
    pub previous_sha384: Option<String>,
}

/// The exact bytes a statement covers.
#[derive(Clone, Copy)]
pub struct Subject<'a> {
    pub feed: &'a [u8],
    pub register: &'a [u8],
    pub policy: &'a [u8],
    pub report: &'a [u8],
    pub markdown: &'a [u8],
    pub evidence: &'a [u8],
    /// Previous statement and its signature, or `None` for the first in a chain. The same key must have
    /// signed it, so a new key starts a new chain.
    pub previous: Option<(&'a [u8], &'a [u8])>,
}

fn err(why: impl std::fmt::Display) -> AuditError {
    AuditError::Attestation(why.to_string())
}

fn message(statement: &[u8]) -> Vec<u8> {
    [DOMAIN, statement].concat()
}

/// Returns the statement's bytes and the detached raw signature over `DOMAIN || statement`.
pub fn attest(
    key: &PqdsaKeyPair,
    subject: Subject<'_>,
    report: &AuditReport,
) -> Result<(Vec<u8>, Vec<u8>), AuditError> {
    check_previous(subject, key.public_key().as_ref())?;
    let statement = serde_json::to_vec_pretty(&Statement {
        schema: SCHEMA,
        signature_algorithm: "ML-DSA-87".into(),
        engine: report.engine.clone(),
        as_of: report.as_of.to_string(),
        policy_id: report.policy_id.clone(),
        policy_version: report.policy_version.clone(),
        feed_sha384: sha384_hex(subject.feed),
        register_sha384: sha384_hex(subject.register),
        policy_sha384: sha384_hex(subject.policy),
        report_sha384: sha384_hex(subject.report),
        markdown_sha384: sha384_hex(subject.markdown),
        evidence_sha384: sha384_hex(subject.evidence),
        previous_sha384: subject.previous.map(|(statement, _)| sha384_hex(statement)),
    })?;
    let mut signature = vec![0; ML_DSA_87_SIGNING.signature_len()];
    let len = key
        .sign(&message(&statement), &mut signature)
        .map_err(|_| err("signing failed"))?;
    signature.truncate(len);
    Ok((statement, signature))
}

fn check_signature(
    statement: &[u8],
    signature: &[u8],
    public_key: &[u8],
) -> Result<(), AuditError> {
    UnparsedPublicKey::new(&ML_DSA_87, public_key)
        .verify(&message(statement), signature)
        .map_err(|_| err("signature does not verify with this public key"))
}

fn check_previous(subject: Subject<'_>, public_key: &[u8]) -> Result<(), AuditError> {
    let Some((statement, signature)) = subject.previous else {
        return Ok(());
    };
    check_signature(statement, signature, public_key)
        .and_then(|()| parse(statement).map(drop))
        .map_err(|e| err(format!("previous {e}")))
}

fn parse(statement: &[u8]) -> Result<Statement, AuditError> {
    let parsed: Statement = serde_json::from_slice(statement).map_err(err)?;
    if parsed.schema != SCHEMA || parsed.signature_algorithm != "ML-DSA-87" {
        return Err(err("unsupported schema or signature algorithm"));
    }
    Ok(parsed)
}

/// `public_key` must come from the caller's own trust store, never from beside the attestation.
pub fn verify(
    statement: &[u8],
    signature: &[u8],
    public_key: &[u8],
    subject: Subject<'_>,
) -> Result<Statement, AuditError> {
    check_signature(statement, signature, public_key)?;
    check_previous(subject, public_key)?;
    let parsed = parse(statement)?;
    for (name, claimed, bytes) in [
        ("feed", &parsed.feed_sha384, subject.feed),
        ("register", &parsed.register_sha384, subject.register),
        ("policy", &parsed.policy_sha384, subject.policy),
        ("report", &parsed.report_sha384, subject.report),
        ("markdown", &parsed.markdown_sha384, subject.markdown),
        ("evidence", &parsed.evidence_sha384, subject.evidence),
    ] {
        if *claimed != sha384_hex(bytes) {
            return Err(err(format!("{name} is not the file that was attested")));
        }
    }
    let previous = subject.previous.map(|(statement, _)| sha384_hex(statement));
    match (&parsed.previous_sha384, previous) {
        (Some(_), None) => Err(err(
            "names a previous attestation; supply it with --previous",
        )),
        (claimed, actual) if *claimed != actual => Err(err("chain link is broken")),
        _ => Ok(parsed),
    }
}

/// Writes a new private key (PKCS#8, mode 0600) and `<path>.pub` (hex). Never overwrites either.
pub fn keygen(path: &Path) -> Result<PathBuf, AuditError> {
    let public_path = PathBuf::from(format!("{}.pub", path.display()));
    if public_path.exists() {
        return Err(err(format!("{} already exists", public_path.display())));
    }
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).map_err(|_| err("keygen failed"))?;
    let pkcs8 = key.to_pkcs8v1().map_err(|_| err("key encoding failed"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let create = |options: &std::fs::OpenOptions, path: &Path, bytes: &[u8]| {
        let mut file = options.open(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    };
    let at = |path: &Path| {
        let path = path.display().to_string();
        move |e: std::io::Error| err(format!("{path}: {e}"))
    };
    let mut private = options.clone();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut private, 0o600);
    create(&private, path, pkcs8.as_ref()).map_err(at(path))?;
    let public: String = key
        .public_key()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    create(&options, &public_path, format!("{public}\n").as_bytes()).map_err(at(&public_path))?;
    Ok(public_path)
}

pub fn load_key(path: &Path) -> Result<PqdsaKeyPair, AuditError> {
    let at = |e: std::io::Error| err(format!("{}: {e}", path.display()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).map_err(at)?.permissions().mode() & 0o077 != 0 {
            return Err(err(format!(
                "{} is readable by others; chmod 600 it",
                path.display()
            )));
        }
    }
    let bytes = std::fs::read(path).map_err(at)?;
    PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, &bytes).map_err(|_| err("not an ML-DSA-87 key"))
}

pub fn parse_public_key(text: &str) -> Result<Vec<u8>, AuditError> {
    text.trim()
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let hex = std::str::from_utf8(pair).ok().filter(|h| h.len() == 2);
            hex.and_then(|h| u8::from_str_radix(h, 16).ok())
        })
        .collect::<Option<_>>()
        .ok_or_else(|| err("public key is not hex"))
}
