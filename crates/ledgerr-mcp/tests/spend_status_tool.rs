//! `ledgerr_focus` spend actions: import, own usage, status by tag, KPI history and events.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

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
id = "ledgrrr-usage"
product = "ledgrrr"
match = { ServiceName = "^ledgrrr" }
[[asset.use]]
purpose = "sign audits"
algorithm = "ML-DSA-87"
evidence = "https://example.com"
checked = "2026-12-01"
"#;

const KPIS: &str = r#"
schema = 1
[[kpi]]
id = "ledgrrr-pqc"
select = { "tag:kpi" = "^ledgrrr$" }
metric = "compliant_share"
currency = "AUD"
min = "100"
"#;

/// `LEDGRRR_AUDIT_DIR` is per process, so tests take turns.
static ENVIRONMENT: Mutex<()> = Mutex::new(());

struct Fixture {
    service: TurboLedgerService,
    events: Arc<Mutex<Vec<ProjectEvent>>>,
    root: tempfile::TempDir,
    _turn: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        let turn = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().expect("tempdir");
        std::env::set_var("LEDGRRR_AUDIT_DIR", root.path().join("audit"));
        let manifest = format!(
            "[session]\nworkbook_path = \"{}\"\nactive_year = 2026\n\n[accounts]\n",
            root.path().join("ledger.xlsx").display()
        );
        let service = TurboLedgerService::from_manifest_str(&manifest).expect("service");
        let events: Arc<Mutex<Vec<ProjectEvent>>> = Arc::default();
        let sink = Arc::clone(&events);
        service.register_project_hook(Arc::new(move |event| {
            sink.lock().expect("lock").push(event.clone());
        }));
        Self {
            service,
            events,
            root,
            _turn: turn,
        }
    }

    fn audit_dir(&self) -> PathBuf {
        self.root.path().join("audit")
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        std::fs::create_dir_all(self.audit_dir()).expect("audit dir");
        std::fs::write(self.audit_dir().join(name), content).expect("input");
    }

    fn call(&self, arguments: &Value) -> (Value, bool) {
        let response = dispatch_tool(&self.service, "ledgerr_focus", arguments);
        let text = response["content"][0]["text"].as_str().expect("text");
        let failed = response["isError"].as_bool().expect("isError");
        (serde_json::from_str(text).expect("json payload"), failed)
    }

    fn ok(&self, arguments: &Value) -> Value {
        let (reply, failed) = self.call(arguments);
        assert!(!failed, "{reply}");
        reply
    }

    fn refused(&self, arguments: &Value) -> String {
        let (reply, failed) = self.call(arguments);
        assert!(failed, "expected an error, got {reply}");
        reply.to_string()
    }

    fn events(&self, kind: &str) -> Vec<ProjectEvent> {
        let events = self.events.lock().expect("lock");
        events.iter().filter(|e| e.kind == kind).cloned().collect()
    }
}

fn charge(service: &str, cost: &str, tags: &Value) -> String {
    let row = json!({
        "BillingAccountId": "acct-example", "BillingCurrency": "AUD",
        "BillingPeriodStart": "2026-12-01T00:00:00Z", "BillingPeriodEnd": "2027-01-01T00:00:00Z",
        "ChargePeriodStart": "2026-12-02T00:00:00Z", "ChargePeriodEnd": "2026-12-03T00:00:00Z",
        "ChargeCategory": "Usage", "ChargeFrequency": "Usage-Based",
        "BilledCost": cost, "EffectiveCost": cost, "ServiceProviderName": "Example Cloud",
        "ServiceName": service, "SkuId": "", "Tags": tags
    });
    format!("{row}\n")
}

fn ingest(feed: &str) -> Value {
    json!({"action": "ingest_focus_feed", "feeds": [feed], "format": "focus_jsonl"})
}

fn usage(id: &str, cost: &str) -> Value {
    json!({
        "action": "record_usage", "record_id": id, "billing_account_id": "internal-example",
        "provider": "example-org", "service_name": "ledgrrr audits", "billed_cost": cost,
        "currency": "AUD", "quantity": "3", "unit": "audits",
        "period_start": "2026-12-05T00:00:00Z", "period_end": "2026-12-06T00:00:00Z",
        "tags": {"kpi": "ledgrrr"}
    })
}

fn status() -> Value {
    json!({
        "action": "spend_status", "register": "register.toml", "kpis": "kpis.toml",
        "as_of": "2026-12-27", "group_by": "kpi"
    })
}

/// Numeric comparison, so `10` and `10.00` are the same amount.
fn amount(value: &Value) -> rust_decimal::Decimal {
    value
        .as_str()
        .expect("decimal string")
        .parse()
        .expect("decimal")
}

#[test]
fn a_month_is_replaced_not_added_and_status_changes_fire_once() {
    let fx = Fixture::new();
    fx.write("register.toml", REGISTER);
    fx.write("kpis.toml", KPIS);
    let tagged = json!({"kpi": "ledgrrr"});
    let month = [
        charge("Artifact Signing", "10.00", &tagged),
        charge("Storage", "4.00", &json!({})),
    ];
    fx.write("month.jsonl", month.concat());

    let first = fx.ok(&ingest("month.jsonl"));
    assert_eq!(first["rows"], 2);
    assert_eq!(
        amount(&first["periods"][0]["billed_after"]["AUD"]),
        14.into()
    );
    let again = fx.ok(&ingest("month.jsonl"));
    assert_eq!(
        amount(&again["periods"][0]["billed_before"]["AUD"]),
        14.into()
    );
    assert_eq!(
        amount(&again["periods"][0]["billed_after"]["AUD"]),
        14.into()
    );
    let imports = fx.events("spend_ingested");
    assert_eq!(imports.len(), 2);
    assert_eq!(imports[0].attr("rows"), Some("2"));
    assert_eq!(imports[0].attr("periods"), Some("1"));

    let report = fx.ok(&status());
    assert_eq!(report["satisfied"], false);
    assert_eq!(report["assets"][0]["verdict"], "non_compliant");
    assert_eq!(report["unassessed_services"][0]["service"], "Storage");
    assert_eq!(report["kpis"][0]["status"], "missed");
    assert_eq!(report["kpis"][0]["target"], ">= 100");
    assert_eq!(report["charges"], 2, "a count, not the rows");
    let totals = report["totals"].as_array().expect("totals");
    let billed: rust_decimal::Decimal = totals.iter().map(|t| amount(&t["billed"])).sum();
    assert_eq!(billed, amount(&report["currencies"][0]["billed"]));
    assert_eq!(billed, 14.into());
    assert!(
        totals.iter().any(|t| t["value"].is_null()),
        "untagged spend is shown"
    );
    assert_eq!(
        report["changed"],
        json!([{"kpi": "ledgrrr-pqc", "before": null, "status": "missed"}])
    );

    assert_eq!(report["repeated_lines"], 0);
    assert_eq!(report["later_charges"], 0);

    // Unchanged: no event, no history entry.
    assert_eq!(fx.ok(&status())["changed"], json!([]));
    assert_eq!(fx.events("kpi_status").len(), 1);

    // The provider corrects the month and the KPI recovers.
    fx.write("corrected.jsonl", charge("ledgrrr audits", "6.00", &tagged));
    let mut correction = ingest("corrected.jsonl");
    let error = fx.refused(&correction);
    assert!(error.contains("would lose stored charges"), "{error}");
    correction["allow_loss"] = json!(true);
    let corrected = fx.ok(&correction);
    assert_eq!(
        amount(&corrected["periods"][0]["billed_after"]["AUD"]),
        6.into()
    );
    assert_eq!(fx.ok(&status())["kpis"][0]["status"], "met");
    let events = fx.events("kpi_status");
    assert_eq!(events.len(), 2);
    for (key, value) in [
        ("kpi", "ledgrrr-pqc"),
        ("status", "met"),
        ("before", "missed"),
        ("value", "100"),
        ("target", ">= 100"),
        ("as_of", "2026-12-27"),
    ] {
        assert_eq!(events[1].attr(key), Some(value), "{key}");
    }
    let history = fx.ok(&json!({"action": "kpi_history", "id": "ledgrrr-pqc"}));
    assert_eq!(history["history"].as_array().expect("history").len(), 2);
    let other = fx.ok(&json!({"action": "kpi_history", "id": "other"}));
    assert_eq!(other["history"], json!([]));
}

#[test]
fn our_own_usage_is_recorded_once_and_credits_reduce_the_bill() {
    let fx = Fixture::new();
    // The first write creates the directory.
    assert!(!fx.audit_dir().exists());
    let reply = fx.ok(&usage("run-1", "10.10"));
    assert_eq!(reply, json!({"record_id": "run-1", "outcome": "added"}));
    assert_eq!(fx.ok(&usage("run-1", "10.10"))["outcome"], "unchanged");
    assert!(fx.refused(&usage("run-1", "11.00")).contains("run-1"));

    let mut credit = usage("credit-1", "-0.10");
    assert!(fx.refused(&credit).contains("credit-1"), "negative usage");
    credit["charge_category"] = json!("Credit");
    assert_eq!(fx.ok(&credit)["outcome"], "added");

    fx.write("register.toml", REGISTER);
    fx.write("kpis.toml", KPIS);
    let report = fx.ok(&status());
    assert_eq!(report["charges"], 2);
    assert_eq!(amount(&report["currencies"][0]["billed"]), 10.into());
    assert_eq!(report["totals"][0]["value"], "ledgrrr");
    assert_eq!(report["kpis"][0]["status"], "met");
}

#[test]
fn bad_input_is_an_error_and_changes_nothing() {
    let fx = Fixture::new();
    fx.write("register.toml", REGISTER);
    fx.write("kpis.toml", KPIS);
    fx.write("bad.jsonl", charge("Storage", "4.00", &json!({})) + "{}\n");
    std::fs::write(fx.root.path().join("outside.toml"), REGISTER).expect("outside");

    for outside in ["/etc/passwd", "../outside.toml", "/dev/zero"] {
        assert!(fx.refused(&ingest(outside)).contains("LEDGRRR_AUDIT_DIR"));
        for input in ["register", "policy", "kpis"] {
            let mut escape = status();
            escape[input] = json!(outside);
            assert!(fx.refused(&escape).contains("LEDGRRR_AUDIT_DIR"), "{input}");
        }
    }

    let error = fx.refused(&ingest("bad.jsonl"));
    assert!(
        error.contains("bad.jsonl") && error.contains("line 2"),
        "{error}"
    );
    fx.refused(&json!({"action": "ingest_focus_feed", "feeds": [], "format": "azure_csv"}));
    let mut unknown_format = ingest("bad.jsonl");
    unknown_format["format"] = json!("xml");
    fx.refused(&unknown_format);

    // 0.1 + 0.2 is why amounts are strings.
    let mut number = usage("run-1", "0");
    number["billed_cost"] = json!(0.3);
    assert!(fx.refused(&number).contains("JSON strings"));
    let mut quantity = usage("run-1", "1");
    quantity["quantity"] = json!(3);
    assert!(fx.refused(&quantity).contains("JSON strings"));
    fx.refused(&usage("run-1", "ten"));

    let mut bad_date = status();
    bad_date["as_of"] = json!("yesterday");
    assert!(fx.refused(&bad_date).contains("YYYY-MM-DD"));

    assert_eq!(fx.events("spend_ingested"), []);
    assert_eq!(fx.events("kpi_status"), []);
    for written in ["feed.jsonl", "records.jsonl", "kpi-history.jsonl"] {
        assert!(
            !Path::new(&fx.audit_dir()).join(written).exists(),
            "{written}"
        );
    }
}

#[test]
fn spend_events_can_be_subscribed_to_over_mcp() {
    let fx = Fixture::new();
    for kind in ["spend_ingested", "kpi_status"] {
        let subscribe = json!({"action": "register_project_hook", "event_kind": kind});
        let response = dispatch_tool(&fx.service, "ledgerr_workflow", &subscribe);
        assert_eq!(response["isError"], false, "{response}");
    }
}

#[test]
fn a_dry_run_is_neither_stored_nor_announced() {
    let fx = Fixture::new();
    fx.write("register.toml", REGISTER);
    fx.write("kpis.toml", KPIS);
    fx.ok(&usage("run-1", "10.10"));
    let mut trial = status();
    trial["dry_run"] = json!(true);
    let report = fx.ok(&trial);
    assert_eq!(report["kpis"][0]["status"], "met");
    assert_eq!(report["changed"], json!([]));
    assert_eq!(fx.events("kpi_status"), []);
    let history = fx.ok(&json!({"action": "kpi_history"}));
    assert_eq!(history["history"], json!([]));

    let mut future = status();
    future["as_of"] = json!("9999-01-01");
    assert!(fx.refused(&future).contains("future"));
}

#[test]
fn our_own_records_cannot_be_imported_as_a_feed() {
    let fx = Fixture::new();
    fx.ok(&usage("run-1", "10.10"));
    assert!(fx.refused(&ingest("records.jsonl")).contains("our own"));
}
