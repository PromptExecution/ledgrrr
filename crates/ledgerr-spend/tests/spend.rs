use std::path::PathBuf;
use std::process::{Command, Output};

use chrono::{DateTime, NaiveDate, Utc};
use ledgerr_crypto_audit::{audit, read_feed, sha384_hex, Policy, Register, DEFAULT_POLICY};
use ledgerr_spend::{
    evaluate, read_azure_csv, read_export, read_focus_jsonl, status, totals_by_tag, FeedStore,
    Inputs, KpiFile, KpiState, KpiStatus, RecordOutcome, SpendError, StatusReport, StatusRequest,
    UsageRecord,
};
use rust_decimal::Decimal;
use serde_json::Value;
use tempfile::TempDir;

fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(path(name)).unwrap()
}

fn azure(name: &str) -> Vec<String> {
    read_azure_csv(&fixture(name)).unwrap()
}

fn rows(lines: &[String]) -> Vec<Value> {
    lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn store() -> (TempDir, FeedStore) {
    let dir = TempDir::new().unwrap();
    let store = FeedStore::new(dir.path().join("audit"));
    (dir, store)
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn day(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

/// After every date in these tests, so they do not depend on the day they run.
fn now() -> DateTime<Utc> {
    "2026-12-30T00:00:00Z".parse().unwrap()
}

fn billed(store: &FeedStore) -> Decimal {
    read_feed(&store.feed_bytes().unwrap())
        .unwrap()
        .iter()
        .map(|c| c.row.billed_cost)
        .sum()
}

fn judge(store: &FeedStore, register: &str, as_of: &str) -> Result<StatusReport, SpendError> {
    let kpis = String::from_utf8(fixture("kpis.toml")).unwrap();
    judge_with(store, register, &kpis, as_of)
}

fn judge_with(
    store: &FeedStore,
    register: &str,
    kpis: &str,
    as_of: &str,
) -> Result<StatusReport, SpendError> {
    status(
        store,
        &StatusRequest {
            register: &fixture(register),
            policy: None,
            kpis: Some(kpis.as_bytes()),
            as_of: day(as_of),
            now: now(),
            dry_run: false,
            group_by: Some("kpi"),
        },
    )
}

fn kpi<'a>(kpis: &'a [KpiStatus], id: &str) -> &'a KpiStatus {
    kpis.iter().find(|k| k.id == id).unwrap()
}

fn record() -> UsageRecord {
    serde_json::from_slice(&fixture("record.json")).unwrap()
}

// --- reading exports ---

#[test]
fn azure_rows_keep_every_cost_and_column() {
    let rows = rows(&azure("azure-2026-12.csv"));
    assert_eq!(rows.len(), 4);
    let (signing, storage, nameless, credit) = (&rows[0], &rows[1], &rows[2], &rows[3]);
    assert_eq!(signing["ServiceProviderName"], "Microsoft");
    assert_eq!(signing["BilledCost"], "14.20");
    assert_eq!(signing["SkuId"], "DZH318Z0GMNC");
    assert_eq!(signing["PricingUnit"], "1/Month");
    assert_eq!(signing["x_SkuMeterCategory"], "Trusted Signing");
    assert_eq!(signing["Tags"]["kpi"], "ledgrrr");
    assert!(signing.get("x_CostCenter").is_none(), "empty cell = absent");
    assert_eq!(storage["BilledCost"], "0.00001234567");
    assert_eq!(
        storage["Tags"]["product"], "example-app",
        "tags without braces"
    );
    assert_eq!(nameless["ServiceName"], "Rounding Adjustment");
    assert_eq!(nameless["SkuId"], "");
    assert_eq!(credit["ServiceName"], ledgerr_spend::azure::NO_SERVICE_NAME);
    assert_eq!(credit["BilledCost"], "-2.50");
}

#[test]
fn canonical_lines_have_sorted_keys() {
    let line = &azure("azure-2026-12.csv")[0];
    let at = |key: &str| line.find(&format!("\"{key}\"")).unwrap();
    assert!(at("BilledCost") < at("ServiceProviderName"));
    assert!(at("ServiceProviderName") < at("Tags"));
    assert!(at("kpi") < at("org"));
}

#[test]
fn old_dates_without_seconds_are_normalised() {
    let rows = rows(&azure("azure-2026-11-v1.0-dates.csv"));
    assert_eq!(rows[0]["BillingPeriodStart"], "2026-11-01T00:00:00Z");
    assert_eq!(rows[0]["ChargePeriodStart"], "2026-11-02T10:30:00Z");
}

#[test]
fn byte_order_mark_and_crlf_read_the_same() {
    let plain = fixture("azure-2026-12.csv");
    let text = String::from_utf8(plain.clone()).unwrap();
    let windows = format!("\u{feff}{}", text.replace('\n', "\r\n"));
    assert_eq!(
        read_azure_csv(windows.as_bytes()).unwrap(),
        read_azure_csv(&plain).unwrap()
    );
}

#[test]
fn a_bad_row_is_an_error_with_its_line() {
    // The row before it holds a line break, so the third record starts on line 5.
    let unix = String::from_utf8(fixture("azure-bad-cost.csv")).unwrap();
    for text in [unix.clone(), unix.replace('\n', "\r\n")] {
        let error = read_azure_csv(text.as_bytes()).unwrap_err().to_string();
        assert_eq!(error, "line 5: BilledCost is not a decimal number");
    }
    let short = format!("{unix}1,2\n");
    let short = short.replace("n/a", "1");
    let error = read_azure_csv(short.as_bytes()).unwrap_err().to_string();
    assert_eq!(error, "line 6: has 2 cells, the header has 105");
}

#[test]
fn a_tag_given_twice_is_refused() {
    let error = read_azure_csv(&fixture("azure-duplicate-tag.csv")).unwrap_err();
    assert!(matches!(error, SpendError::Row { line: 2, .. }), "{error}");
    assert!(error.to_string().contains("appears twice"), "{error}");
}

#[test]
fn header_problems_are_named() {
    let text = String::from_utf8(fixture("azure-2026-12.csv")).unwrap();
    for (from, to, want) in [
        (
            "EffectiveCost,",
            "CostInBillingCurrency,",
            "missing EffectiveCost",
        ),
        ("ProviderName,", "Provider,", "missing ProviderName"),
        ("InvoiceId,", ",", "column 28 has no name"),
        ("InvoiceId,", "BilledCost,", "column 28 repeats"),
    ] {
        let error = read_azure_csv(text.replacen(from, to, 1).as_bytes()).unwrap_err();
        assert!(matches!(error, SpendError::Header(_)));
        assert!(error.to_string().contains(want), "{error}");
    }
    assert!(matches!(read_azure_csv(b""), Err(SpendError::Header(_))));
}

#[test]
fn tiny_float_residue_is_rounded_not_refused() {
    let text = String::from_utf8(fixture("azure-2026-12.csv")).unwrap();
    for (cost, want) in [
        ("1.2345678901234567E-15", "0.0000000000000012345678901235"),
        ("-3.5E-40", "0"),
        ("1.5E+2", "150"),
    ] {
        let rows = rows(&read_azure_csv(text.replace("1.234567E-05", cost).as_bytes()).unwrap());
        assert_eq!(dec(rows[1]["BilledCost"].as_str().unwrap()), dec(want));
    }
}

#[test]
fn focus_jsonl_goes_through_the_audits_rules() {
    let good = fixture("other-provider.jsonl");
    assert_eq!(read_focus_jsonl(&good).unwrap().len(), 2);
    let bad = String::from_utf8(good).unwrap().replace("\"4.00\"", "4.00");
    let error = read_focus_jsonl(bad.as_bytes()).unwrap_err();
    assert!(matches!(error, SpendError::Row { line: 2, .. }), "{error}");
}

// --- the store ---

#[test]
fn importing_again_does_not_count_twice() {
    let (_dir, store) = store();
    let mut lines = azure("azure-2026-12.csv");
    let first = store.import(&lines, false).unwrap();
    assert_eq!((first.rows, first.added, first.replaced), (4, 4, 0));
    assert_eq!(first.periods.len(), 1);
    assert_eq!(first.periods[0].rows_before, 0);
    assert_eq!(first.periods[0].billed_after["AUD"], dec("11.71001234567"));
    let bytes = store.feed_bytes().unwrap();

    lines.reverse();
    let again = store.import(&lines, false).unwrap();
    assert_eq!((again.rows, again.added, again.replaced), (4, 0, 4));
    assert_eq!(
        again.periods[0].billed_before,
        again.periods[0].billed_after
    );
    assert_eq!(store.feed_bytes().unwrap(), bytes);
}

#[test]
fn a_corrected_month_replaces_only_itself() {
    let (_dir, store) = store();
    store
        .import(&azure("azure-2026-11-v1.0-dates.csv"), false)
        .unwrap();
    store
        .import(
            &read_focus_jsonl(&fixture("other-provider.jsonl")).unwrap(),
            false,
        )
        .unwrap();
    let mut other_account = azure("azure-2026-12.csv");
    for line in &mut other_account {
        *line = line.replace("billingProfiles/EXAMPLE", "billingProfiles/OTHER");
    }
    store.import(&other_account, false).unwrap();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();

    let change = store
        .import(&azure("azure-2026-12-corrected.csv"), true)
        .unwrap();
    assert_eq!(change.periods.len(), 1);
    let period = &change.periods[0];
    assert_eq!((period.rows_before, period.rows_after), (4, 2));
    assert_eq!(period.billed_after["AUD"], dec("25.90"));
    // November 14.20, the other provider 7.00, the other account 11.71001234567.
    assert_eq!(billed(&store), dec("25.90") + dec("32.91001234567"));
}

#[test]
fn an_export_in_two_files_equals_the_export_in_one() {
    let ((_d1, one), (_d2, two)) = (store(), store());
    one.import(&azure("azure-2026-12.csv"), false).unwrap();
    let mut lines = azure("azure-2026-12-part1.csv");
    lines.extend(azure("azure-2026-12-part2.csv"));
    two.import(&lines, false).unwrap();
    assert_eq!(one.feed_bytes().unwrap(), two.feed_bytes().unwrap());
}

#[test]
fn a_refused_import_leaves_the_feed_alone() {
    let (_dir, store) = store();
    assert!(matches!(
        store.import(&[], false),
        Err(SpendError::EmptyImport)
    ));
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let bytes = store.feed_bytes().unwrap();
    let mut lines = azure("azure-2026-12-corrected.csv");
    lines.push("{}".into());
    assert!(store.import(&lines, false).is_err());
    assert_eq!(store.feed_bytes().unwrap(), bytes);
}

#[test]
fn records_upsert_by_id() {
    let (_dir, store) = store();
    let record = record();
    assert_eq!(store.record(&record, now()).unwrap(), RecordOutcome::Added);
    let retry = UsageRecord {
        billed_cost: dec("1.5"),
        period_start: "2026-12-03T00:00:00Z".into(),
        ..record.clone()
    };
    assert_eq!(
        store.record(&retry, now()).unwrap(),
        RecordOutcome::Unchanged
    );
    let changed = UsageRecord {
        billed_cost: dec("2"),
        ..record.clone()
    };
    assert!(matches!(
        store.record(&changed, now()),
        Err(SpendError::Record { .. })
    ));
    assert_eq!(billed(&store), dec("1.5"));

    let row = &rows(&[String::from_utf8(store.feed_bytes().unwrap()).unwrap()])[0];
    assert_eq!(row["BillingPeriodStart"], "2026-12-01T00:00:00Z");
    assert_eq!(row["BillingPeriodEnd"], "2027-01-01T00:00:00Z");
    assert_eq!(row["x_DecisionId"], "decision-0001");
    assert_eq!(row["EffectiveCost"], "1.5");

    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    assert_eq!(
        billed(&store),
        dec("13.21001234567"),
        "imports keep records"
    );
}

#[test]
fn only_a_credit_may_be_negative() {
    let (_dir, store) = store();
    let negative = |id: &str, category: Option<&str>| UsageRecord {
        record_id: id.into(),
        billed_cost: dec("-1"),
        charge_category: category.map(String::from),
        ..record()
    };
    assert!(store.record(&negative("a", None), now()).is_err());
    assert!(store.record(&negative("a", Some("Tax")), now()).is_err());
    for category in ["Credit", "Adjustment", "Correction"] {
        store
            .record(&negative(category, Some(category)), now())
            .unwrap();
    }
    assert_eq!(billed(&store), dec("-3"));
    let correction = store.feed_bytes().unwrap();
    assert!(String::from_utf8(correction)
        .unwrap()
        .contains("\"ChargeClass\":\"Correction\""));
}

#[test]
fn malformed_records_are_refused() {
    let (_dir, store) = store();
    let bad = [
        UsageRecord {
            currency: "aud".into(),
            ..record()
        },
        UsageRecord {
            period_end: "2026-12-03T10:00:00+10:00".into(),
            ..record()
        },
        UsageRecord {
            period_start: "yesterday".into(),
            ..record()
        },
        UsageRecord {
            record_id: " ".into(),
            ..record()
        },
        UsageRecord {
            charge_category: Some("usage".into()),
            ..record()
        },
    ];
    for record in bad {
        assert!(store.record(&record, now()).is_err(), "{record:?}");
    }
    let text = String::from_utf8(fixture("record.json")).unwrap();
    for text in [
        text.replace("\"1.50\"", "1.50"),
        text.replace("decision_id", "desicion_id"),
    ] {
        assert!(serde_json::from_str::<UsageRecord>(&text).is_err());
    }
}

#[test]
fn concurrent_writers_lose_nothing() {
    let (_dir, store) = store();
    std::thread::scope(|scope| {
        for writer in 0..8 {
            let store = &store;
            scope.spawn(move || {
                for i in 0..10 {
                    let record = UsageRecord {
                        record_id: format!("{writer}-{i}"),
                        ..record()
                    };
                    store.record(&record, now()).unwrap();
                }
            });
        }
    });
    assert_eq!(billed(&store), dec("120"));
}

/// The rows of a file, with text replaced in every one.
fn edited(name: &str, from: &str, to: &str) -> Vec<String> {
    let lines = azure(name);
    assert!(lines.iter().any(|l| l.contains(from)), "{from}");
    lines.iter().map(|l| l.replace(from, to)).collect()
}

#[test]
fn an_import_that_would_lose_charges_is_refused() {
    let (_dir, store) = store();
    let month = azure("azure-2026-12.csv");
    store.import(&month, false).unwrap();
    let bytes = store.feed_bytes().unwrap();

    // A stray row for a stored month, as in the export of the month after it.
    let mut january = edited("azure-2026-12.csv", "2026-12-01", "2027-01-01");
    january.retain(|l| l.contains("Trusted Signing"));
    january.push(month[0].clone());
    let error = store.import(&january, false).unwrap_err().to_string();
    assert!(error.contains("from 2026-12-01"), "{error}");
    assert!(error.contains("1 rows and 4 are stored"), "{error}");

    // As many rows, but those of another service.
    let other = edited("azure-2026-12.csv", "Trusted Signing", "Storage");
    let error = store.import(&other, false).unwrap_err().to_string();
    assert!(error.contains("no charge for Trusted Signing"), "{error}");
    assert_eq!(store.feed_bytes().unwrap(), bytes);

    store.import(&january, true).unwrap();
    assert_ne!(store.feed_bytes().unwrap(), bytes);
}

#[test]
fn providers_with_the_same_account_do_not_replace_each_other() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let other = edited("azure-2026-12.csv", "\"Microsoft\"", "\"Other Cloud\"");
    let summary = store.import(&other, false).unwrap();
    assert_eq!((summary.added, summary.replaced), (4, 0));
    assert_eq!(billed(&store), dec("23.42002469134"));
}

#[test]
fn an_account_in_other_case_is_the_same_account() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let lower = edited(
        "azure-2026-12.csv",
        "billingProfiles/EXAMPLE",
        "billingprofiles/example",
    );
    assert_eq!(store.import(&lower, false).unwrap().replaced, 4);
    assert_eq!(billed(&store), dec("11.71001234567"));
}

#[test]
fn nothing_is_counted_twice_by_way_of_the_input() {
    let (_dir, store) = store();
    store.record(&record(), now()).unwrap();
    let own = read_focus_jsonl(&store.feed_bytes().unwrap()).unwrap();
    let error = store.import(&own, false).unwrap_err().to_string();
    assert!(error.contains("our own usage records"), "{error}");

    let file = |name: &str| (name.to_string(), fixture("azure-2026-12.csv"));
    let error = read_export(&[file("a.csv"), file("b.csv")], read_azure_csv).unwrap_err();
    assert_eq!(error.to_string(), "b.csv: has the same content as a.csv");
}

#[test]
fn a_slip_that_could_not_be_undone_is_refused() {
    let (_dir, store) = store();
    let future = UsageRecord {
        period_start: "2099-01-01T00:00:00Z".into(),
        period_end: "2099-01-02T00:00:00Z".into(),
        ..record()
    };
    let huge = UsageRecord {
        billed_cost: Decimal::MAX,
        ..record()
    };
    let huge_effective = UsageRecord {
        effective_cost: Some(dec("1000000000001")),
        ..record()
    };
    for record in [future, huge, huge_effective] {
        assert!(store.record(&record, now()).is_err(), "{record:?}");
    }
    let huge = edited("azure-2026-12.csv", "\"14.20\"", "\"9000000000000\"");
    assert!(store.import(&huge, false).is_err());
    assert!(store.feed_bytes().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn stored_files_are_private_and_follow_no_links() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let store = FeedStore::new(dir.path());
    let outside = TempDir::new().unwrap();
    let target = outside.path().join("target");
    std::fs::write(&target, "keep").unwrap();
    for name in ["feed.jsonl", "feed.jsonl.tmp"] {
        std::os::unix::fs::symlink(&target, dir.path().join(name)).unwrap();
    }
    std::fs::write(&target, "").unwrap();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    let feed = std::fs::symlink_metadata(dir.path().join("feed.jsonl")).unwrap();
    assert!(feed.is_file());
    assert_eq!(feed.permissions().mode() & 0o777, 0o600);
}

// --- status and KPIs ---

/// A tagged record of ours; `Trusted Signing` is non-compliant under register.toml.
fn spend(id: &str, service: &str, cost: &str, effective: &str) -> UsageRecord {
    UsageRecord {
        record_id: id.into(),
        service_name: service.into(),
        billed_cost: dec(cost),
        effective_cost: Some(dec(effective)),
        charge_category: dec(cost).is_sign_negative().then(|| "Credit".into()),
        ..record()
    }
}

const BOTH: &str = r#"
schema = 1
[[asset]]
id = "signing"
product = "p"
match = { ServiceName = "^Trusted Signing$" }
[[asset.use]]
purpose = "code-signing"
algorithm = "RSA-4096"
evidence = "https://example.com"
checked = "2026-12-01"
[[asset]]
id = "good"
product = "p"
match = { ServiceName = "^Good$" }
[[asset.use]]
purpose = "code-signing"
algorithm = "ML-DSA-87"
evidence = "https://example.com"
checked = "2026-12-01"
"#;

/// Status and value of `compliant_share` with the given minimum.
fn share(records: &[UsageRecord], min: &str) -> (KpiState, Option<Decimal>) {
    let (_dir, store) = store();
    for record in records {
        store.record(record, now()).unwrap();
    }
    let kpis = String::from_utf8(fixture("kpis.toml")).unwrap();
    let kpis = kpis.replacen("\"100\"", &format!("\"{min}\""), 1);
    let report = status(
        &store,
        &StatusRequest {
            register: BOTH.as_bytes(),
            policy: None,
            kpis: Some(kpis.as_bytes()),
            as_of: day("2026-12-27"),
            now: now(),
            dry_run: true,
            group_by: None,
        },
    )
    .unwrap();
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    (pqc.status, pqc.value)
}

#[test]
fn a_credit_does_not_add_to_the_compliant_side() {
    let bad = spend("bad", "Trusted Signing", "100", "100");
    let good = spend("good", "Good", "500", "500");
    let credit = spend("credit", "Good", "-500", "-500");
    let want = (KpiState::Missed, Some(dec("83.33")));
    assert_eq!(share(&[bad.clone(), good.clone()], "90"), want);
    assert_eq!(share(&[bad, good, credit], "90"), want);
}

#[test]
fn a_prepaid_charge_counts_at_its_effective_cost() {
    let prepaid = spend("bad", "Trusted Signing", "0", "50");
    let good = spend("good", "Good", "50", "50");
    assert_eq!(
        share(&[prepaid, good], "60"),
        (KpiState::Missed, Some(dec("50")))
    );
}

#[test]
fn a_free_non_compliant_charge_still_misses_all_compliant() {
    // 28 digits cannot hold the second one beside its billion.
    for cost in ["0", "0.00000000000000000001"] {
        let bad = spend("bad", "Trusted Signing", cost, cost);
        let good = spend("good", "Good", "1000000000", "1000000000");
        assert_eq!(
            share(&[bad, good], "100"),
            (KpiState::Missed, Some(dec("100")))
        );
    }
}

#[test]
fn a_tag_in_other_case_is_the_same_tag() {
    let (_dir, store) = store();
    let lines = edited("azure-2026-12.csv", "\"kpi\":", "\"KPI\":");
    store.import(&lines, false).unwrap();
    let report = judge(&store, "register.toml", "2026-12-27").unwrap();
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    assert_eq!((pqc.status, pqc.charges), (KpiState::Missed, 1));
    assert_eq!(report.totals[0].value.as_deref(), Some("ledgrrr"));
}

#[test]
fn a_monthly_kpi_sees_only_its_month() {
    let (_dir, store) = store();
    store
        .import(&azure("azure-2026-11-v1.0-dates.csv"), false)
        .unwrap();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let kpis = String::from_utf8(fixture("kpis.toml")).unwrap();
    let monthly = kpis.replace("max = \"20\"", "max = \"20\"\nperiod = \"month\"");
    let budget = |kpis: &str, as_of: &str| {
        let report = judge_with(&store, "register.toml", kpis, as_of).unwrap();
        kpi(&report.kpis, "ledgrrr-budget").value
    };
    assert_eq!(budget(&kpis, "2026-12-27"), Some(dec("28.40")));
    assert_eq!(budget(&monthly, "2026-12-27"), Some(dec("14.20")));
    assert_eq!(budget(&monthly, "2026-11-30"), Some(dec("14.20")));
}

#[test]
fn later_charges_are_left_out_and_reported() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let report = judge(&store, "register.toml", "2026-11-30").unwrap();
    assert_eq!(report.later_charges, 4);
    assert_eq!(kpi(&report.kpis, "ledgrrr-pqc").status, KpiState::NoData);
    assert!(report
        .to_markdown(None)
        .contains("4 stored charges start after"));
}

#[test]
fn a_status_from_the_future_is_refused() {
    let (_dir, store) = store();
    assert!(judge(&store, "register.toml", "2026-12-31").is_ok());
    assert!(judge(&store, "register.toml", "2027-01-01").is_err());
}

#[test]
fn history_says_what_it_was_decided_on_and_a_dry_run_leaves_none() {
    let (_dir, store) = store();
    let record = spend("good", "Good", "5", "5");
    store.record(&record, now()).unwrap();
    let request = |dry_run| StatusRequest {
        register: BOTH.as_bytes(),
        policy: None,
        kpis: Some(KPIS),
        as_of: day("2026-12-27"),
        now: now(),
        dry_run,
        group_by: None,
    };
    let trial = status(&store, &request(true)).unwrap();
    assert!(trial.changes.is_empty() && store.history(None).unwrap().is_empty());
    status(&store, &request(false)).unwrap();
    let inputs = &store.history(None).unwrap()[0].inputs;
    assert_eq!(inputs.register, sha384_hex(BOTH.as_bytes()));
    assert_eq!(inputs.kpis, sha384_hex(KPIS));
    assert_eq!(inputs.policy, sha384_hex(DEFAULT_POLICY));
    assert_eq!(inputs.feed, sha384_hex(&store.feed_bytes().unwrap()));
}

const KPIS: &[u8] = include_bytes!("fixtures/kpis.toml");

#[test]
fn rsa_signing_is_non_compliant_and_misses_the_kpi() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let report = judge(&store, "register.toml", "2026-12-27").unwrap();
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    assert_eq!((pqc.status, pqc.value), (KpiState::Missed, Some(dec("0"))));
    assert_eq!((pqc.charges, pqc.billed), (1, dec("14.20")));
    assert_eq!(pqc.by_verdict["non_compliant"], dec("14.20"));
    assert_eq!(pqc.target, ">= 100");
    let assessed = kpi(&report.kpis, "ledgrrr-assessed");
    assert_eq!(assessed.status, KpiState::Met);
    let budget = kpi(&report.kpis, "ledgrrr-budget");
    assert_eq!(
        (budget.status, budget.value),
        (KpiState::Met, Some(dec("14.20")))
    );
    assert!(!report.all_met());
}

#[test]
fn post_quantum_signing_meets_the_kpi_under_either_service_name() {
    for name in ["Trusted Signing", "Artifact Signing"] {
        let (_dir, store) = store();
        let csv = String::from_utf8(fixture("azure-2026-12.csv")).unwrap();
        let csv = csv.replace("Trusted Signing", name);
        store
            .import(&read_azure_csv(csv.as_bytes()).unwrap(), false)
            .unwrap();
        let report = judge(&store, "register-post-quantum.toml", "2026-12-27").unwrap();
        let pqc = kpi(&report.kpis, "ledgrrr-pqc");
        assert_eq!((pqc.status, pqc.value), (KpiState::Met, Some(dec("100"))));
    }
}

#[test]
fn an_unassessed_charge_misses_the_kpi() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let report = judge(&store, "register-empty.toml", "2026-12-27").unwrap();
    for id in ["ledgrrr-pqc", "ledgrrr-assessed"] {
        assert_eq!(kpi(&report.kpis, id).status, KpiState::Missed);
    }
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    assert_eq!(pqc.by_verdict["unassessed"], dec("14.20"));
}

#[test]
fn nothing_spent_is_no_data_never_met() {
    let (_dir, empty) = store();
    let report = judge(&empty, "register.toml", "2026-12-27").unwrap();
    assert!(report
        .kpis
        .iter()
        .all(|k| k.status == KpiState::NoData && k.value.is_none()));

    let (_dir, free) = store();
    free.record(
        &UsageRecord {
            billed_cost: Decimal::ZERO,
            ..record()
        },
        now(),
    )
    .unwrap();
    let report = judge(&free, "register.toml", "2026-12-27").unwrap();
    assert_eq!(kpi(&report.kpis, "ledgrrr-pqc").status, KpiState::NoData);
    assert_eq!(kpi(&report.kpis, "ledgrrr-budget").status, KpiState::Met);
}

#[test]
fn a_credit_does_not_cancel_a_non_compliant_charge() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    store
        .record(
            &UsageRecord {
                service_name: "Artifact Signing".into(),
                billed_cost: dec("-14.20"),
                charge_category: Some("Credit".into()),
                ..record()
            },
            now(),
        )
        .unwrap();
    let report = judge(&store, "register.toml", "2026-12-27").unwrap();
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    assert_eq!(pqc.billed, dec("0"));
    assert_eq!((pqc.status, pqc.value), (KpiState::Missed, Some(dec("0"))));
}

#[test]
fn a_share_just_under_the_target_is_not_rounded_up_to_it() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    store
        .record(
            &UsageRecord {
                billed_cost: dec("0.0001"),
                ..record()
            },
            now(),
        )
        .unwrap();
    let report = judge(&store, "register-post-quantum.toml", "2026-12-27").unwrap();
    let pqc = kpi(&report.kpis, "ledgrrr-pqc");
    assert_eq!(
        (pqc.status, pqc.value),
        (KpiState::Missed, Some(dec("99.99")))
    );
}

#[test]
fn a_kpi_over_another_currency_fails_alone() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    store
        .import(
            &read_focus_jsonl(&fixture("other-provider.jsonl")).unwrap(),
            false,
        )
        .unwrap();
    let kpis = String::from_utf8(fixture("kpis.toml")).unwrap().replacen(
        "{ \"tag:kpi\"",
        "{ BillingCurrency = \"^AUD$\", \"tag:kpi\"",
        1,
    );
    let report = judge_with(&store, "register.toml", &kpis, "2026-12-27").unwrap();
    assert_eq!(kpi(&report.kpis, "ledgrrr-pqc").status, KpiState::Missed);
    let budget = kpi(&report.kpis, "ledgrrr-budget");
    assert_eq!((budget.status, budget.value), (KpiState::Error, None));
    let note = budget.note.as_deref().unwrap();
    assert!(
        note.contains("is in AUD but selects charges in USD"),
        "{note}"
    );
    assert!(!report.all_met());
    assert!(report.to_markdown(None).contains("**ERROR**"));
}

#[test]
fn totals_add_up_to_the_bill() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    store
        .import(
            &read_focus_jsonl(&fixture("other-provider.jsonl")).unwrap(),
            false,
        )
        .unwrap();
    let charges = read_feed(&store.feed_bytes().unwrap()).unwrap();
    let report = audit(
        &charges,
        &Register::load(&fixture("register.toml")).unwrap(),
        &Policy::load(DEFAULT_POLICY).unwrap(),
        day("2026-12-27"),
    )
    .unwrap();
    let totals = totals_by_tag(&charges, &report, "org").unwrap();
    let shape: Vec<_> = totals
        .iter()
        .map(|t| (t.value.as_deref(), t.currency.as_str(), t.charges, t.billed))
        .collect();
    assert_eq!(
        shape,
        [
            (Some("example"), "AUD", 2, dec("14.20001234567")),
            (Some("example"), "USD", 1, dec("3.00")),
            (None, "AUD", 2, dec("-2.49")),
            (None, "USD", 1, dec("4.00")),
        ]
    );
    for currency in &report.currencies {
        let same = totals.iter().filter(|t| t.currency == currency.currency);
        assert_eq!(
            same.clone().map(|t| t.billed).sum::<Decimal>(),
            currency.billed
        );
        assert_eq!(
            same.map(|t| t.effective).sum::<Decimal>(),
            currency.effective
        );
    }
    for t in &totals {
        assert_eq!(t.by_verdict.values().sum::<Decimal>(), t.billed);
    }

    let kpis = KpiFile::load(&fixture("kpis.toml")).unwrap();
    let mismatch = evaluate(&charges[1..], &report, &kpis, &Inputs::default());
    assert!(matches!(mismatch, Err(SpendError::ReportMismatch)));
}

#[test]
fn history_grows_only_on_change() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    let first = judge(&store, "register.toml", "2026-12-27").unwrap();
    assert_eq!(first.changes.len(), 3);
    assert!(first.changes.iter().all(|c| c.before.is_none()));
    let same = judge(&store, "register.toml", "2026-12-28").unwrap();
    assert!(same.changes.is_empty());
    assert_eq!(store.history(None).unwrap().len(), 3);

    // The value moves, the status does not: stored, but not a change to announce.
    store
        .record(
            &UsageRecord {
                service_name: "Trusted Signing".into(),
                ..record()
            },
            now(),
        )
        .unwrap();
    let dearer = judge(&store, "register.toml", "2026-12-29").unwrap();
    assert!(dearer.changes.is_empty());
    assert_eq!(store.history(Some("ledgrrr-budget")).unwrap().len(), 2);

    let fixed = judge(&store, "register-post-quantum.toml", "2026-12-30").unwrap();
    assert_eq!(fixed.changes.len(), 1);
    assert_eq!(fixed.changes[0].before, Some(KpiState::Missed));
    assert_eq!(fixed.changes[0].now.status, KpiState::Met);
    let history = store.history(Some("ledgrrr-pqc")).unwrap();
    assert_eq!(history.last(), Some(&fixed.changes[0].now));
}

#[test]
fn a_backdated_status_leaves_the_history_alone() {
    let (_dir, store) = store();
    store.import(&azure("azure-2026-12.csv"), false).unwrap();
    judge(&store, "register-post-quantum.toml", "2026-12-30").unwrap();
    let before = store.history(None).unwrap();
    let backdated = judge(&store, "register.toml", "2026-12-28").unwrap();
    assert_eq!(kpi(&backdated.kpis, "ledgrrr-pqc").status, KpiState::Missed);
    assert!(backdated.changes.is_empty());
    assert_eq!(store.history(None).unwrap(), before);
}

#[test]
fn bad_kpi_files_are_refused() {
    let good = String::from_utf8(fixture("kpis.toml")).unwrap();
    for (from, to, want) in [
        ("schema = 1", "schema = 2", "schema"),
        ("ledgrrr-assessed", "ledgrrr-pqc", "duplicate id"),
        ("min = \"100\"", "", "exactly one"),
        ("min = \"100\"", "min = \"100\"\nmax = \"1\"", "exactly one"),
        ("min = \"100\"", "min = \"101\"", "between 0 and 100"),
        ("min = \"100\"", "min = \"lots\"", "decimal"),
        ("\"AUD\"", "\"aud\"", "currency"),
        ("^ledgrrr$", "", "matches empty text"),
        ("^ledgrrr$", "(", "select"),
        ("{ \"tag:kpi\" = \"^ledgrrr$\" }", "{}", "every charge"),
        ("compliant_share", "vibes", "unknown variant"),
    ] {
        let error = KpiFile::load(good.replacen(from, to, 1).as_bytes()).unwrap_err();
        assert!(error.to_string().contains(want), "{to}: {error}");
    }
    assert!(KpiFile::load(b"schema = 1").is_err());
}

// --- the command line ---

fn cli(store: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ledgrrr-billing"))
        .env("LEDGRRR_AUDIT_DIR", store.path())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn command_line_round_trip() {
    let dir = TempDir::new().unwrap();
    let file = |name: &str| path(name).to_str().unwrap().to_string();
    let import = cli(
        &dir,
        &[
            "import",
            "--format",
            "azure-csv",
            &file("azure-2026-12-part1.csv"),
            &file("azure-2026-12-part2.csv"),
        ],
    );
    assert!(import.status.success(), "{import:?}");
    assert!(cli(&dir, &["record", &file("record.json")])
        .status
        .success());

    let (register, kpis) = (file("register.toml"), file("kpis.toml"));
    let args = [
        "status",
        "--register",
        &register,
        "--kpis",
        &kpis,
        "--as-of",
        "2026-12-27",
        "--group-by",
        "org",
        "--require-met",
    ];
    let status = cli(&dir, &args);
    assert_eq!(status.status.code(), Some(2), "{status:?}");
    let page = String::from_utf8(status.stdout).unwrap();
    for want in [
        "**1 of 3 KPIs met.**",
        "| ledgrrr-pqc (compliant_share) | **MISSED** | 0% | >= 100% | 2 | 15.70 AUD |",
        "| (untagged) | 2 | -2.49 AUD |",
        "NOT compliant",
        "code-signing: RSA-4096",
    ] {
        assert!(page.contains(want), "{want}\n{page}");
    }
    let json = cli(&dir, &[&args[..], &["--json"]].concat());
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["kpis"][0]["status"], "missed");

    let history = String::from_utf8(cli(&dir, &["history", "--id", "ledgrrr-pqc"]).stdout).unwrap();
    assert_eq!(history.lines().count(), 3, "{history}");

    let bad = cli(
        &dir,
        &[
            "import",
            "--format",
            "azure-csv",
            &file("azure-bad-cost.csv"),
        ],
    );
    assert_eq!(bad.status.code(), Some(1));
    let error = String::from_utf8(bad.stderr).unwrap();
    assert!(error.contains("azure-bad-cost.csv: line 5"), "{error}");
}

/// Azure Marketplace rows carry their own billing period inside the month, and a re-export may move it.
#[test]
fn a_charge_whose_billing_period_start_moves_within_the_month_is_counted_once() {
    let (_dir, store) = store();
    let month = azure("azure-2026-12.csv");
    let mut moved = month.clone();
    moved[0] = moved[0].replace(
        "\"BillingPeriodStart\":\"2026-12-01T",
        "\"BillingPeriodStart\":\"2026-12-26T",
    );
    assert_ne!(moved[0], month[0]);
    store.import(&moved, false).unwrap();
    let again = store.import(&month, false).unwrap();
    assert_eq!((again.added, again.replaced), (0, 4));
    assert_eq!(billed(&store), dec("11.71001234567"));
}

#[test]
fn an_import_never_shows_the_whole_billing_account_id() {
    let (_dir, store) = store();
    let summary = store.import(&azure("azure-2026-12.csv"), false).unwrap();
    assert_eq!(summary.periods[0].billing_account, "...mple");
    let fewer = &azure("azure-2026-12.csv")[..1];
    let error = store.import(fewer, false).unwrap_err().to_string();
    assert!(error.contains("...mple"), "{error}");
    assert!(!error.contains("billingprofiles"), "{error}");
}
