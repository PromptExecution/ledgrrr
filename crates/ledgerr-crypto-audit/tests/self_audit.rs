//! ledgrrr held to its own rule.

use ledgerr_crypto_audit::{audit, lockscan, Policy, Register, Verdict, DEFAULT_POLICY};

const REGISTER: &[u8] = include_bytes!("../self/register.toml");

#[test]
fn own_attestation_is_compliant_and_the_rest_is_reported_as_is() {
    let register = Register::load(REGISTER).unwrap();
    let policy = Policy::load(DEFAULT_POLICY).unwrap();
    let report = audit(&[], &register, &policy, "2026-12-27".parse().unwrap()).unwrap();
    let verdicts: Vec<_> = report
        .assets
        .iter()
        .map(|a| (a.id.as_str(), a.assessment.verdict))
        .collect();
    assert_eq!(
        verdicts,
        [
            ("ledgrrr-attestation", Verdict::Compliant),
            ("tls-client", Verdict::NonCompliant),
            ("agent-identity", Verdict::NonCompliant),
            ("nats-auth", Verdict::NonCompliant),
            ("windows-test-signing", Verdict::NonCompliant),
            ("sha-256-integrity", Verdict::NonCompliant),
            ("content-identity", Verdict::Unassessed),
        ]
    );
}

#[test]
fn every_vulnerable_crate_in_cargo_lock_is_registered() {
    let register = Register::load(REGISTER).unwrap();
    let lock = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let found = lockscan::scan(&std::fs::read_to_string(lock).unwrap()).unwrap();
    assert!(
        found.iter().any(|f| f.krate == "ring"),
        "scan finds nothing"
    );
    let missing: Vec<_> = found
        .iter()
        .filter(|f| {
            let lookup = |key: &str| match key {
                "cargo-crate" => f.krate.clone(),
                _ => String::new(),
            };
            register.find(lookup).is_none()
        })
        .collect();
    assert!(missing.is_empty(), "add to self/register.toml: {missing:?}");
}
