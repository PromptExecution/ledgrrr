use std::path::Path;
use std::process::{Command, Output};

use ledgerr_crypto_audit::attest::{self, Subject};
use ledgerr_crypto_audit::{
    audit, evidence, read_feed, tags, AuditReport, Policy, Register, Verdict, DEFAULT_POLICY,
};
use serde_json::{json, Value};

const REGISTER: &str = r#"
schema = 1
[[asset]]
id = "tax"
product = "none"
match = { ChargeCategory = "^Tax$" }
not_applicable = "tax buys no cryptography"
[[asset]]
id = "legacy-signing"
product = "platform"
match = { ServiceName = "(?i)^(trusted|artifact) signing$" }
[[asset.use]]
purpose = "code-signing"
algorithm = "RSA-4096"
evidence = "https://example.com/rsa"
checked = "2026-12-01"
[[asset]]
id = "pq-signing"
product = "platform"
match = { ServiceName = "^PQ Signing$", "tag:team" = "^core$" }
[[asset.use]]
purpose = "code-signing"
algorithm = "ML-DSA-87"
evidence = "https://example.com/mldsa"
checked = "2026-12-01"
"#;

fn row(service: &str, category: &str, cost: &str, tags: Value) -> Value {
    json!({
        "BillingAccountId": "acct-example", "BillingCurrency": "USD",
        "BillingPeriodStart": "2026-12-01T00:00:00Z", "BillingPeriodEnd": "2027-01-01T00:00:00Z",
        "ChargePeriodStart": "2026-12-02T00:00:00Z", "ChargePeriodEnd": "2026-12-03T00:00:00Z",
        "ChargeCategory": category, "ChargeFrequency": "Usage-Based",
        "BilledCost": cost, "EffectiveCost": cost,
        "ServiceProviderName": "Example Cloud", "ServiceName": service, "SkuId": "", "Tags": tags,
    })
}

fn feed(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{r}\n")).collect()
}

fn mixed_feed() -> String {
    feed(&[
        row(
            "Artifact Signing",
            "Usage",
            "10.00",
            json!({"pqc-status": "compliant"}),
        ),
        row(
            "PQ Signing",
            "Usage",
            "30.00",
            json!({"team": "core", "pqc-status": "compliant"}),
        ),
        row("GST", "Tax", "4.00", json!({})),
        row("Mystery | Service", "Usage", "6.00", json!({})),
    ])
}

fn run_audit(feed: &str, register: &str, as_of: &str) -> AuditReport {
    let register = Register::load(register.as_bytes()).unwrap();
    let policy = Policy::load(DEFAULT_POLICY).unwrap();
    audit(
        &read_feed(feed.as_bytes()).unwrap(),
        &register,
        &policy,
        as_of.parse().unwrap(),
    )
    .unwrap()
}

/// Verdict and reason codes of an asset with these (algorithm, checked) uses, as of 2026-12-27.
fn verdict(uses: &[(&str, &str)]) -> (Verdict, Vec<String>) {
    let mut register =
        "schema = 1\n[[asset]]\nid = \"a\"\nproduct = \"p\"\nmatch = { ServiceName = \"S\" }\n"
            .to_string();
    for (algorithm, checked) in uses {
        register += &format!("[[asset.use]]\npurpose = \"x\"\nalgorithm = \"{algorithm}\"\nevidence = \"e\"\nchecked = \"{checked}\"\n");
    }
    let report = run_audit("", &register, "2026-12-27");
    let assessment = &report.assets[0].assessment;
    let codes = assessment
        .reasons
        .iter()
        .map(|r| serde_json::to_value(r.code).unwrap());
    (
        assessment.verdict,
        codes.map(|c| c.as_str().unwrap().to_string()).collect(),
    )
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ledgrrr-crypto-audit"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn end_to_end_through_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (feed, register, key) = (path("feed.jsonl"), path("register.toml"), path("key.p8"));
    std::fs::write(&feed, mixed_feed()).unwrap();
    std::fs::write(&register, REGISTER).unwrap();
    assert!(cli(&["keygen", "--out", &key]).status.success());

    let base = |out: &str| {
        [
            "audit",
            "--feed",
            &feed,
            "--register",
            &register,
            "--as-of",
            "2026-12-27",
            "--sign-key",
        ]
        .map(str::to_string)
        .into_iter()
        .chain([
            key.clone(),
            "--require-compliant".into(),
            "--out-dir".into(),
            path(out),
        ])
        .collect::<Vec<_>>()
    };
    let run = |args: Vec<String>| cli(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let first = run(base("one"));
    assert_eq!(first.status.code(), Some(2), "{first:?}");
    let previous = path("one/attestation.json");
    let mut chained = base("two");
    chained.extend(["--previous".into(), previous.clone()]);
    assert_eq!(run(chained).status.code(), Some(2));
    // A signed audit is never overwritten, and errors are not mistaken for "non-compliant".
    assert_eq!(run(base("one")).status.code(), Some(1));
    assert_eq!(cli(&["audit"]).status.code(), Some(1));

    let read = |name: &str| std::fs::read(path(name)).unwrap();
    assert_eq!(read("one/report.json"), read("two/report.json"));
    assert_eq!(read("one/evidence.json"), read("two/evidence.json"));
    let report: Value = serde_json::from_slice(&read("one/report.json")).unwrap();
    let verdicts: Vec<_> = report["charges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["verdict"].clone())
        .collect();
    assert_eq!(
        verdicts,
        ["non_compliant", "compliant", "not_applicable", "unassessed"]
    );
    let usd = &report["currencies"][0];
    assert_eq!(usd["billed"], "50.00");
    assert_eq!(usd["by_verdict"]["non_compliant"], "10.00");
    assert_eq!(usd["coverage_percent"], "88");
    assert_eq!(report["assets"][1]["deadline"]["last_day"], "2030-12-31");
    let markdown = String::from_utf8(read("one/report.md")).unwrap();
    assert!(
        markdown.contains("**This spending is NOT compliant: 1 of 4"),
        "{markdown}"
    );
    assert!(markdown.contains("Mystery \\| Service"));

    let verify = |extra: &[&str]| {
        let out = path("two");
        let public = format!("{key}.pub");
        let mut args = vec!["verify", "--out-dir", &out, "--feed", &feed];
        args.extend(["--register", &register, "--public-key", &public]);
        args.extend(extra);
        cli(&args).status.code()
    };
    assert_eq!(verify(&["--previous", &previous]), Some(0));
    assert_eq!(
        verify(&[]),
        Some(1),
        "a chained attestation needs its predecessor"
    );
}

#[test]
fn feed_lines_that_do_not_map_are_errors_naming_the_line() {
    let good = row("S", "Usage", "1", json!({}));
    let without = |key: &str| {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(key);
        bad.to_string()
    };
    let with = |key: &str, value: Value| {
        let mut bad = good.clone();
        bad[key] = value;
        bad.to_string()
    };
    for (bad, expect) in [
        ("{oops".to_string(), "invalid JSON"),
        (String::new(), "invalid JSON"),
        (without("BilledCost"), "BilledCost"),
        (without("ServiceProviderName"), "ServiceProviderName"),
        (
            with("ServiceProviderName", json!(" ")),
            "ServiceProviderName",
        ),
        (with("BilledCost", json!(1.1)), "must be a string"),
        (with("BillingCurrency", json!("usd")), "upper case"),
        (
            good.to_string().replacen('{', "{\"BilledCost\":\"9\",", 1),
            "appears twice",
        ),
        (
            with("Tags", json!({"a": "1"})).replace("\"a\":", "\"a\":\"2\",\"a\":"),
            "appears twice",
        ),
        (with("Tags", json!("team=core")), "Tags"),
    ] {
        let error = read_feed(format!("{good}\n{bad}\n{good}\n").as_bytes())
            .err()
            .unwrap();
        let error = error.to_string();
        assert!(
            error.starts_with("feed line 2:") && error.contains(expect),
            "{error}"
        );
    }
}

#[test]
fn register_and_policy_load_errors() {
    let used = "[[asset.use]]\npurpose = \"p\"\nalgorithm = \"RSA\"\nevidence = \"e\"\nchecked = \"2026-01-01\"\n";
    let asset = "[[asset]]\nid = \"a\"\nproduct = \"p\"\nmatch = { ServiceName = \"x\" }\n";
    let load = |text: String| Register::load(text.as_bytes()).err().map(|e| e.to_string());
    assert_eq!(load(format!("schema = 1\n{asset}{used}")), None);
    for (text, expect) in [
        (format!("schema = 2\n{asset}{used}"), "schema"),
        (
            format!("schema = 1\n{asset}surprise = 1\n{used}"),
            "unknown field",
        ),
        (
            format!("schema = 1\n{asset}{used}{asset}{used}"),
            "duplicate",
        ),
        (
            format!("schema = 1\n{asset}{used}").replace("\"x\"", "\"(\""),
            "regex",
        ),
        (
            format!("schema = 1\n{asset}{used}").replace("ServiceName = \"x\"", ""),
            "every charge",
        ),
        (
            format!("schema = 1\n{asset}{used}").replace("\"x\"", "\".*\""),
            "empty text",
        ),
        (format!("schema = 1\n{asset}"), "needs either"),
        (
            format!("schema = 1\n{asset}not_applicable = \"n\"\n{used}"),
            "needs either",
        ),
        (
            format!("schema = 1\n{asset}{}", used.replace("\"e\"", "\"\"")),
            "no evidence",
        ),
    ] {
        let error = load(text).unwrap();
        assert!(error.contains(expect), "{error}");
    }
    // A file that is not a register must not be echoed back to the caller.
    assert!(!load("PASSWORD=hunter2".into()).unwrap().contains("hunter2"));

    let policy = std::str::from_utf8(DEFAULT_POLICY).unwrap();
    for sneaky in ["RSA-4096", "ecdh", "Ed25519", "ML-DSA-78"] {
        let text = policy.replace("\"AES-256\"", &format!("\"{sneaky}\""));
        assert!(
            Policy::load(text.as_bytes()).is_err(),
            "{sneaky} was approved"
        );
    }
}

#[test]
fn verdict_rules() {
    use Verdict::*;
    let fresh = "2026-12-27";
    let codes = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    for (uses, expect, reasons) in [
        (
            vec![("ML-DSA-87", fresh)],
            Compliant,
            codes(&["algorithm_approved"]),
        ),
        // Exactly 365 days old is still fresh; one more is not.
        (
            vec![("ML-DSA-87", "2025-12-27")],
            Compliant,
            codes(&["algorithm_approved"]),
        ),
        (
            vec![("ML-DSA-87", "2025-12-26")],
            Unassessed,
            codes(&["algorithm_approved", "evidence_stale"]),
        ),
        (
            vec![("ML-DSA-87", "2026-12-28")],
            Unassessed,
            codes(&["algorithm_approved", "evidence_after_as_of"]),
        ),
        (
            vec![("ROT13", fresh)],
            Unassessed,
            codes(&["unknown_algorithm"]),
        ),
        (
            vec![("X25519MLKEM768", fresh)],
            NonCompliant,
            codes(&["algorithm_not_approved"]),
        ),
        (
            vec![("ROT13", fresh), ("Ed25519", "2020-01-01")],
            NonCompliant,
            codes(&["unknown_algorithm", "quantum_vulnerable", "evidence_stale"]),
        ),
    ] {
        assert_eq!(verdict(&uses), (expect, reasons), "{uses:?}");
    }
}

#[test]
fn provider_tag_is_only_a_claim() {
    let feed = feed(&[
        row(
            "Artifact Signing",
            "Usage",
            "1",
            json!({"PQC-Status": "Compliant"}),
        ),
        row(
            "Artifact Signing",
            "Usage",
            "1",
            json!({"pqc-status": "non-compliant"}),
        ),
        row("Unknown", "Usage", "1", json!({"pqc-status": "compliant"})),
    ]);
    let report = run_audit(&feed, REGISTER, "2026-12-27");
    let got: Vec<_> = report
        .charges
        .iter()
        .map(|c| (c.verdict, c.tag_conflict.as_deref()))
        .collect();
    assert_eq!(
        got,
        [
            (Verdict::NonCompliant, Some("Compliant")),
            (Verdict::NonCompliant, None),
            (Verdict::Unassessed, Some("compliant")),
        ]
    );
    assert_eq!(report.assets[1].tag_conflicts, 1);
}

#[test]
fn totals_are_per_currency_and_credits_do_not_distort_coverage() {
    let mut euro = row("Mystery", "Usage", "0", json!({}));
    euro["BillingCurrency"] = json!("EUR");
    let feed = feed(&[
        row("Artifact Signing", "Usage", "100", json!({})),
        row("Mystery", "Credit", "-100", json!({})),
        row("Cheap", "Usage", "1", json!({})),
        euro,
    ]);
    let report = run_audit(&feed, REGISTER, "2026-12-27");
    let summary = |i: usize| {
        let c = &report.currencies[i];
        (
            c.currency.as_str(),
            c.billed.to_string(),
            c.coverage_percent.map(|p| p.to_string()),
        )
    };
    assert_eq!(summary(0), ("EUR", "0".into(), None));
    assert_eq!(summary(1), ("USD", "1".into(), Some("99".into())));
    let services: Vec<_> = report
        .unassessed_services
        .iter()
        .map(|s| (s.currency.as_str(), s.service.as_str()))
        .collect();
    assert_eq!(
        services,
        [("EUR", "Mystery"), ("USD", "Mystery"), ("USD", "Cheap")]
    );
}

#[test]
fn only_real_compliant_spending_satisfies() {
    let paid = |service: &str| row(service, "Usage", "0", json!({"team": "core"}));
    for (rows, satisfied, headline) in [
        (vec![], false, "no charges"),
        (vec![paid("PQ Signing")], true, "is compliant"),
        // Free, so coverage is not reduced, but still not proven.
        (
            vec![paid("PQ Signing"), paid("Mystery")],
            false,
            "NOT PROVEN",
        ),
    ] {
        let report = run_audit(&feed(&rows), REGISTER, "2026-12-27");
        assert_eq!(report.satisfied, satisfied);
        assert!(report.headline.contains(headline), "{}", report.headline);
    }
}

#[test]
fn evidence_graph_links_costs_to_decisions_to_the_requirement() {
    use arc_kit_au::{EdgeType, EvidenceStore, NodeType};
    let feed = mixed_feed();
    let report = run_audit(&feed, REGISTER, "2026-12-27");
    let graph = evidence::build(&report, feed.as_bytes(), DEFAULT_POLICY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = EvidenceStore::new(dir.path().join("evidence.json"));
    store.save(&graph).unwrap();
    let graph = store.load().unwrap();
    let nodes = |t| graph.nodes_of_type(t).len();
    assert_eq!(
        (
            nodes(NodeType::Requirement),
            nodes(NodeType::Decision),
            nodes(NodeType::Cost)
        ),
        (1, 3, 4)
    );
    let satisfied = graph.edges_of_type(EdgeType::SatisfiesConstraint);
    assert_eq!(satisfied.len(), 1);
    let decision = serde_json::to_string(graph.get_node(&satisfied[0].from).unwrap()).unwrap();
    assert!(decision.contains("pq-signing"), "{decision}");
    assert_eq!(graph.edges_of_type(EdgeType::ValidatedAs).len(), 1);
    // The unassessed charge has a cost node and no edge.
    assert_eq!(graph.edges_of_type(EdgeType::ClassifiedAs).len(), 3);
}

#[test]
fn attestation_detects_tampering_with_every_part() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("key.p8");
    let public_path = attest::keygen(&key_path).unwrap();
    assert!(attest::keygen(&key_path).is_err());
    std::fs::rename(&public_path, dir.path().join("moved")).unwrap();
    assert!(
        attest::keygen(&key_path).is_err(),
        "must not overwrite the private key"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |m| std::fs::set_permissions(&key_path, PermissionsExt::from_mode(m)).unwrap();
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        mode(0o644);
        assert!(attest::load_key(&key_path).is_err());
        mode(0o600);
    }
    let key = attest::load_key(&key_path).unwrap();
    let public = std::fs::read_to_string(dir.path().join("moved")).unwrap();
    let public = attest::parse_public_key(&public).unwrap();

    let feed = mixed_feed();
    let report = run_audit(&feed, REGISTER, "2026-12-27");
    let report_bytes = serde_json::to_vec(&report).unwrap();
    let first = Subject {
        feed: feed.as_bytes(),
        register: REGISTER.as_bytes(),
        policy: DEFAULT_POLICY,
        report: &report_bytes,
        markdown: b"# report",
        evidence: b"{}",
        previous: None,
    };
    let (statement1, signature1) = attest::attest(&key, first, &report).unwrap();
    assert!(attest::verify(&statement1, &signature1, &public, first).is_ok());
    let second = Subject {
        previous: Some((&statement1, &signature1)),
        ..first
    };
    let (statement, signature) = attest::attest(&key, second, &report).unwrap();
    assert!(attest::verify(&statement, &signature, &public, second).is_ok());

    let x: &[u8] = b"tampered";
    let edited = String::from_utf8(statement.clone())
        .unwrap()
        .replace("2026-12-27", "2027-12-27");
    let mut flipped = signature.clone();
    flipped[100] ^= 1;
    let other = attest::keygen(&dir.path().join("other")).unwrap();
    let other = attest::parse_public_key(&std::fs::read_to_string(other).unwrap()).unwrap();
    // The bare statement without the domain prefix must not verify either.
    let mut bare = vec![0; signature.len()];
    key.sign(&statement, &mut bare).unwrap();
    for (what, statement, signature, public, subject) in [
        (
            "feed",
            &statement[..],
            &signature[..],
            &public,
            Subject { feed: x, ..second },
        ),
        (
            "register",
            &statement,
            &signature,
            &public,
            Subject {
                register: x,
                ..second
            },
        ),
        (
            "policy",
            &statement,
            &signature,
            &public,
            Subject {
                policy: x,
                ..second
            },
        ),
        (
            "report",
            &statement,
            &signature,
            &public,
            Subject {
                report: x,
                ..second
            },
        ),
        (
            "markdown",
            &statement,
            &signature,
            &public,
            Subject {
                markdown: x,
                ..second
            },
        ),
        (
            "evidence",
            &statement,
            &signature,
            &public,
            Subject {
                evidence: x,
                ..second
            },
        ),
        (
            "previous attestation",
            &statement,
            &signature,
            &public,
            Subject {
                previous: Some((x, &signature1)),
                ..second
            },
        ),
        ("previous", &statement, &signature, &public, first),
        ("chain", &statement1, &signature1, &public, second),
        ("signature", edited.as_bytes(), &signature, &public, second),
        ("signature", &statement, &flipped, &public, second),
        ("signature", &statement, &bare, &public, second),
        ("signature", &statement, &signature, &other, second),
    ] {
        let error = attest::verify(statement, signature, public, subject)
            .unwrap_err()
            .to_string();
        assert!(error.contains(what), "{what}: {error}");
    }
}

#[test]
fn tags_fit_every_cloud() {
    let policy = std::str::from_utf8(DEFAULT_POLICY).unwrap();
    let policy = policy.replace("asd-ism-pqc", &"Ünusual Policy.".repeat(9));
    let policy = Policy::load(policy.as_bytes()).unwrap();
    let register = Register::load(REGISTER.as_bytes()).unwrap();
    let tags = tags(&register, &policy, "2026-12-27".parse().unwrap());
    assert_eq!(tags["legacy-signing"]["pqc-status"], "non_compliant");
    assert_eq!(tags["legacy-signing"]["pqc-checked"], "2026-12-01");
    for value in tags.values().flat_map(|t| t.values()) {
        assert!(value.len() <= 63);
        assert!(
            value
                .chars()
                .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-')),
            "{value}"
        );
    }
}

#[test]
fn public_key_file_is_not_a_private_key() {
    let dir = tempfile::tempdir().unwrap();
    let public = attest::keygen(Path::new(&dir.path().join("k"))).unwrap();
    assert!(attest::parse_public_key("zz").is_err() && attest::parse_public_key("abc").is_err());
    #[cfg(unix)]
    std::fs::set_permissions(&public, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert!(attest::load_key(&public).is_err());
}

#[test]
fn a_tag_cannot_stand_in_for_a_column_and_a_mistyped_key_matches_nothing() {
    let register = REGISTER.replace("ChargeCategory", "ResourceType");
    let spoof = feed(&[row("Mystery", "Tax", "1", json!({"ResourceType": "Tax"}))]);
    let report = run_audit(&spoof, &register, "2026-12-27");
    assert_eq!(report.charges[0].verdict, Verdict::Unassessed);
}

#[test]
fn a_charge_after_the_as_of_date_is_an_error() {
    let charges = read_feed(mixed_feed().as_bytes()).unwrap();
    let register = Register::load(REGISTER.as_bytes()).unwrap();
    let policy = Policy::load(DEFAULT_POLICY).unwrap();
    let error = audit(&charges, &register, &policy, "2026-12-01".parse().unwrap());
    assert!(error.unwrap_err().to_string().contains("as-of"));
}

#[test]
fn offsets_prepayment_repeats_and_the_policy_file_stay_visible() {
    let mut prepaid = row("Mystery", "Usage", "0", json!({}));
    prepaid["EffectiveCost"] = json!("50");
    let charge = row("Artifact Signing", "Usage", "100", json!({}));
    let credit = row("Artifact Signing", "Credit", "-100", json!({}));
    let feed = feed(&[charge.clone(), credit, prepaid, charge]);
    let report = run_audit(&feed, REGISTER, "2026-12-27");
    let usd = &report.currencies[0];
    assert_eq!(usd.charges_by_verdict[&Verdict::NonCompliant], 3);
    assert_eq!(
        usd.gross_by_verdict[&Verdict::NonCompliant].to_string(),
        "200"
    );
    assert_eq!(usd.coverage_percent.unwrap().to_string(), "80");
    assert_eq!(report.repeated_lines, [4]);
    let markdown = report.to_markdown();
    assert!(markdown.contains("Warning: 1 feed lines repeat"));
    assert!(markdown.contains(&report.policy_sha384) && report.policy_sha384.len() == 96);
}

#[test]
fn the_report_does_not_blame_an_approved_algorithm() {
    let approved = r#"
[[asset.use]]
purpose = "digest"
algorithm = "SHA-384"
evidence = "https://example.com/sha384"
checked = "2026-12-01"
[[asset]]
id = "pq-signing""#;
    let register = REGISTER.replace("[[asset]]\nid = \"pq-signing\"", approved.trim_start());
    let markdown = run_audit(&mixed_feed(), &register, "2026-12-27").to_markdown();
    assert!(markdown.contains("code-signing: RSA-4096"), "{markdown}");
    assert!(markdown.contains("code-signing: ML-DSA-87"), "{markdown}");
    assert!(!markdown.contains("digest: SHA-384"), "{markdown}");
}

fn asset(id: &str, matches: &str, algorithm: &str) -> String {
    format!(
        "[[asset]]\nid = \"{id}\"\nproduct = \"p\"\nmatch = {{ {matches} }}\n[[asset.use]]\npurpose = \"p\"\n\
         algorithm = \"{algorithm}\"\nevidence = \"e\"\nchecked = \"2026-12-01\"\n"
    )
}

#[test]
fn of_several_matching_assets_the_strictest_verdict_counts_in_any_order() {
    let feed = feed(&[row(
        "Artifact Signing",
        "Usage",
        "1",
        json!({"crypto": "pq"}),
    )]);
    let rsa = asset("rsa", "ServiceName = \"^Artifact Signing$\"", "RSA-4096");
    for loose in [
        asset("loose", "ServiceName = \"(?i)signing\"", "ML-DSA-87"),
        asset("loose", "\"tag:crypto\" = \"^pq$\"", "ML-DSA-87"),
        asset("loose", "ServiceName = \"Signing\"", "ROT13"),
    ] {
        for register in [format!("{loose}{rsa}"), format!("{rsa}{loose}")] {
            let report = run_audit(&feed, &format!("schema = 1\n{register}"), "2026-12-27");
            assert_eq!(report.charges[0].verdict, Verdict::NonCompliant);
            assert_eq!(report.charges[0].asset.as_deref(), Some("rsa"));
            assert_eq!(report.charges[0].also_matches, ["loose"]);
            assert!(!report.satisfied);
        }
    }
}

#[test]
fn a_tag_alone_cannot_make_spending_compliant() {
    let feed = feed(&[row("Anything", "Usage", "1", json!({"crypto": "pq"}))]);
    let verdict = |matches: &str| {
        let register = format!("schema = 1\n{}", asset("a", matches, "ML-DSA-87"));
        run_audit(&feed, &register, "2026-12-27").charges[0].verdict
    };
    for claim in [
        "\"tag:crypto\" = \"^pq$\"",
        "\"tag:crypto\" = \"^pq$\", BillingCurrency = \"^USD$\"",
    ] {
        assert_eq!(verdict(claim), Verdict::Unassessed, "{claim}");
    }
    let both = "\"tag:crypto\" = \"^pq$\", ServiceName = \"^Anything$\"";
    assert_eq!(verdict(both), Verdict::Compliant);
}

#[test]
fn an_asset_that_would_claim_everything_does_not_load() {
    for pattern in [".", ".+", "^[^x]", r"\\w"] {
        let register = asset("a", &format!("ServiceName = \"{pattern}\""), "ML-DSA-87");
        let error = Register::load(format!("schema = 1\n{register}").as_bytes()).unwrap_err();
        assert!(error.to_string().contains("every charge"), "{error}");
    }
}

#[test]
fn impossible_periods_and_currencies_are_errors() {
    for (key, value) in [
        ("ChargePeriodStart", "20271202"),
        ("ChargePeriodStart", "NaN"),
        ("ChargePeriodEnd", "2001-01-01T00:00:00Z"),
        ("BillingCurrency", "USD "),
    ] {
        let mut bad = row("S", "Usage", "1", json!({}));
        bad[key] = json!(value);
        assert!(read_feed(feed(&[bad]).as_bytes()).is_err(), "{key}={value}");
    }
}

#[test]
fn the_page_shows_non_compliant_spending_that_a_credit_offsets() {
    let feed = feed(&[
        row("Artifact Signing", "Usage", "1000", json!({})),
        row("Artifact Signing", "Credit", "-1000", json!({})),
    ]);
    let page = run_audit(&feed, REGISTER, "2026-12-27").to_markdown();
    assert!(
        page.contains("Non-compliant before credits: 1000"),
        "{page}"
    );
}

#[test]
fn verify_rejects_a_signed_report_that_does_not_follow_from_the_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let feed = mixed_feed();
    std::fs::write(path("feed.jsonl"), &feed).unwrap();
    std::fs::write(path("register.toml"), REGISTER).unwrap();
    let public = attest::keygen(dir.path().join("key").as_path()).unwrap();
    let key = attest::load_key(dir.path().join("key").as_path()).unwrap();
    let mut report = run_audit(&feed, REGISTER, "2026-12-27");
    for honest in [true, false] {
        if !honest {
            report.headline = "This spending is compliant".into();
        }
        let bytes = serde_json::to_vec_pretty(&report).unwrap();
        let markdown = report.to_markdown();
        let subject = Subject {
            feed: feed.as_bytes(),
            register: REGISTER.as_bytes(),
            policy: DEFAULT_POLICY,
            report: &bytes,
            markdown: markdown.as_bytes(),
            evidence: b"{}",
            previous: None,
        };
        let (statement, signature) = attest::attest(&key, subject, &report).unwrap();
        for (name, content) in [
            ("report.json", &bytes[..]),
            ("report.md", markdown.as_bytes()),
            ("evidence.json", b"{}"),
            ("attestation.json", &statement),
            ("attestation.sig", &signature),
        ] {
            std::fs::write(path(name), content).unwrap();
        }
        let out = cli(&[
            "verify",
            "--out-dir",
            &dir.path().display().to_string(),
            "--feed",
            &path("feed.jsonl"),
            "--register",
            &path("register.toml"),
            "--public-key",
            &public.display().to_string(),
        ]);
        assert_eq!(out.status.success(), honest, "{out:?}");
    }
}
