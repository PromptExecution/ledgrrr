//! `ledgerr_focus` action `audit_crypto`: verdicts reach the caller and the project event bus.

use std::sync::{Arc, Mutex};

use ledgerr_mcp::{event_bus::ProjectEvent, mcp_adapter::dispatch_tool, TurboLedgerService};
use serde_json::{json, Value};

const REGISTER: &str = r#"
schema = 1
[[asset]]
id = "signing"
product = "platform"
match = { ServiceName = "(?i)signing" }
[[asset.use]]
purpose = "code-signing"
algorithm = "RSA-4096"
evidence = "https://example.com"
checked = "2026-12-01"
[[asset]]
id = "tax"
product = "none"
match = { ChargeCategory = "^Tax$" }
not_applicable = "tax"
"#;

fn call(service: &TurboLedgerService, arguments: Value) -> (Value, bool) {
    let response = dispatch_tool(service, "ledgerr_focus", &arguments);
    let text = response["content"][0]["text"].as_str().expect("text");
    let failed = response["isError"].as_bool().expect("isError");
    (serde_json::from_str(text).expect("json payload"), failed)
}

#[test]
fn audit_crypto_returns_verdicts_and_fires_one_event_per_asset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| dir.path().join(name).display().to_string();
    let row = json!({
        "BillingAccountId": "acct-example", "BillingCurrency": "USD",
        "BillingPeriodStart": "2026-12-01T00:00:00Z", "BillingPeriodEnd": "2027-01-01T00:00:00Z",
        "ChargePeriodStart": "2026-12-02T00:00:00Z", "ChargePeriodEnd": "2026-12-03T00:00:00Z",
        "ChargeCategory": "Usage", "ChargeFrequency": "Usage-Based",
        "BilledCost": "10.00", "EffectiveCost": "10.00", "ServiceProviderName": "Example Cloud",
        "ServiceName": "Artifact Signing", "SkuId": "", "Tags": {}
    });
    std::fs::write(path("feed.jsonl"), format!("{row}\n")).expect("feed");
    std::fs::write(path("register.toml"), REGISTER).expect("register");
    let manifest = format!(
        "[session]\nworkbook_path = \"{}\"\nactive_year = 2026\n\n[accounts]\n",
        path("ledger.xlsx")
    );
    let service = TurboLedgerService::from_manifest_str(&manifest).expect("service");
    let events: Arc<Mutex<Vec<ProjectEvent>>> = Arc::default();
    let sink = Arc::clone(&events);
    service.register_project_hook(Arc::new(move |event| {
        if event.kind == "crypto_verdict" {
            sink.lock().expect("lock").push(event.clone());
        }
    }));

    std::env::set_var("LEDGRRR_AUDIT_DIR", dir.path());
    let arguments = json!({
        "action": "audit_crypto", "feed": "feed.jsonl",
        "register": path("register.toml"), "as_of": "2026-12-27"
    });
    let mut files: Vec<_> = std::fs::read_dir(dir.path())
        .expect("dir")
        .flatten()
        .map(|f| f.path())
        .collect();
    let (report, failed) = call(&service, arguments.clone());
    assert!(!failed, "{report}");
    assert_eq!(report["satisfied"], false);
    assert_eq!(report["assets"][0]["verdict"], "non_compliant");
    assert_eq!(
        report["currencies"][0]["by_verdict"]["non_compliant"],
        "10.00"
    );
    let mut after: Vec<_> = std::fs::read_dir(dir.path())
        .expect("dir")
        .flatten()
        .map(|f| f.path())
        .collect();
    files.sort();
    after.sort();
    assert_eq!(files, after, "the audit must not write files");

    let expected = [
        ProjectEvent::crypto_verdict("signing", "platform", "non_compliant", "2026-12-27"),
        ProjectEvent::crypto_verdict("tax", "none", "not_applicable", "2026-12-27"),
    ];
    assert_eq!(*events.lock().expect("lock"), expected);

    // Nothing outside the audit directory is read, whether or not it exists.
    for outside in ["/etc/passwd", "../nowhere", "/dev/zero"] {
        let mut escape = arguments.clone();
        escape["feed"] = json!(outside);
        let (error, failed) = call(&service, escape);
        assert!(
            failed && error.to_string().contains("LEDGRRR_AUDIT_DIR"),
            "{error}"
        );
    }

    // A bad request is an error, and fires no verdicts.
    let mut bad = arguments;
    bad["as_of"] = json!("yesterday");
    assert!(call(&service, bad).1);
    assert_eq!(events.lock().expect("lock").len(), 2);

    let subscribe = json!({"action": "register_project_hook", "event_kind": "crypto_verdict"});
    let response = dispatch_tool(&service, "ledgerr_workflow", &subscribe);
    assert_eq!(response["isError"], false, "{response}");
}
