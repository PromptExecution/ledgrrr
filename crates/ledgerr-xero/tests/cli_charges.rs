//! `ledgerr-xero charges` driven against the fake server (task item 5).
//!
//! Bodies are built as raw strings so money literals such as `35.10` reach the
//! parser exactly as Xero sends them.
mod support;

use std::collections::HashMap;
use std::sync::Arc;

use support::{token_response, FakeResponse, FakeServer};

use ledgerr_xero::cli::{self, CliSettings};
use ledgerr_xero::XeroEndpoints;

fn settings(dir: &tempfile::TempDir) -> CliSettings {
    CliSettings {
        client_id: "client-a".into(),
        client_secret: "secret-a".into(),
        scopes: None,
        redirect_port: 8080,
        token_file: dir.path().join("xero-tokens.json"),
    }
}

fn endpoints(server: &FakeServer) -> XeroEndpoints {
    XeroEndpoints {
        authorize_url: "http://unused.invalid/authorize".into(),
        token_url: format!("{}/connect/token", server.base()),
        connections_url: format!("{}/connections", server.base()),
        api_base: format!("{}/api.xro/2.0", server.base()),
    }
}

fn put_tokens(dir: &tempfile::TempDir) {
    let tokens = ledgerr_xero::auth::XeroTokens {
        access_token: "token-a".into(),
        refresh_token: Some("refresh-a".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
        tenant_id: Some("tenant-a".into()),
        tenant_name: Some("Example Org".into()),
    };
    std::fs::write(
        dir.path().join("xero-tokens.json"),
        serde_json::to_string(&tokens).unwrap(),
    )
    .unwrap();
}

fn date(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

// ── Raw wire bodies (money literals kept verbatim) ───────────────────────────

#[allow(clippy::too_many_arguments)]
fn bank_body(
    id: &str,
    kind: &str,
    status: &str,
    reconciled: Option<bool>,
    datestr: &str,
    contact: Option<&str>,
    reference: Option<&str>,
    total: &str,
    currency: Option<&str>,
    lines: &[&str],
) -> String {
    // A missing IsReconciled stays missing on the wire: the field is omitted.
    let reconciled_part = match reconciled {
        Some(value) => format!(r#""IsReconciled":{value},"#),
        None => String::new(),
    };
    let contact_part = match contact {
        Some(name) => format!(r#""Contact":{{"ContactID":"contact-x","Name":"{name}"}},"#),
        None => String::new(),
    };
    let reference_part = match reference {
        Some(r) => format!(r#""Reference":"{r}","#),
        None => String::new(),
    };
    let currency_part = match currency {
        Some(c) => format!(r#""CurrencyCode":"{c}","#),
        None => String::new(),
    };
    let lines_part: String = lines
        .iter()
        .map(|l| format!(r#"{{"Description":"{l}"}}"#))
        .collect::<Vec<String>>()
        .join(",");
    format!(
        r#"{{"BankTransactionID":"{id}","Type":"{kind}","Status":"{status}",{reconciled_part}{contact_part}"DateString":"{datestr}",{reference_part}"Total":{total},{currency_part}"LineItems":[{lines_part}]}}"#
    )
}

#[allow(clippy::too_many_arguments)]
fn bill_body(
    id: &str,
    status: &str,
    datestr: &str,
    contact: &str,
    reference: &str,
    total: &str,
    currency: &str,
    lines: &[&str],
    payments: &[&str],
) -> String {
    let payments_part: String = payments
        .iter()
        .map(|p| format!(r#"{{"PaymentID":"{p}","Amount":1.0,"Date":"{datestr}"}}"#))
        .collect::<Vec<String>>()
        .join(",");
    let lines_part: String = lines
        .iter()
        .map(|l| format!(r#"{{"Description":"{l}"}}"#))
        .collect::<Vec<String>>()
        .join(",");
    format!(
        r#"{{"InvoiceID":"{id}","Type":"ACCPAY","Status":"{status}","Contact":{{"ContactID":"contact-y","Name":"{contact}"}},"DateString":"{datestr}","Reference":"{reference}","CurrencyCode":"{currency}","Total":{total},"LineItems":[{lines_part}],"Payments":[{payments_part}]}}"#
    )
}

/// A server that answers list endpoints from per-month datasets and the
/// Payments endpoint from an id → reconciled map. Every response is a `get`.
fn charges_server(
    banks: HashMap<(i32, u32), Vec<String>>,
    bills: HashMap<(i32, u32), Vec<String>>,
    payments: HashMap<String, Option<bool>>,
) -> FakeServer {
    let banks = Arc::new(banks);
    let bills = Arc::new(bills);
    let payments = Arc::new(payments);
    FakeServer::start(Arc::new(move |req| {
        if req.path.ends_with("/BankTransactions") {
            let ym = month_of(req.where_clause().as_deref().unwrap_or(""));
            let rows = banks.get(&ym).cloned().unwrap_or_default();
            return FakeResponse::json(&page("BankTransactions", &rows));
        }
        if req.path.ends_with("/Invoices") {
            let ym = month_of(req.where_clause().as_deref().unwrap_or(""));
            let rows = bills.get(&ym).cloned().unwrap_or_default();
            return FakeResponse::json(&page("Invoices", &rows));
        }
        if req.path.contains("/Payments/") {
            let id = req.path.rsplit('/').next().unwrap_or("");
            let reconciled = payments.get(id).copied().unwrap_or(None);
            let reconciled_json = match reconciled {
                Some(true) => "true",
                Some(false) => "false",
                None => "null",
            };
            let body = format!(
                r#"{{"Payments":[{{"PaymentID":"{id}","Status":"AUTHORISED","IsReconciled":{reconciled_json},"Amount":1.0,"Date":"2026-08-21T00:00:00"}}]}}"#
            );
            return FakeResponse::json(&body);
        }
        FakeResponse::with_status(404, "{}")
    }))
}

fn page(key: &str, rows: &[String]) -> String {
    format!(
        r#"{{"pagination":{{"page":1,"pageSize":100,"pageCount":1,"itemCount":{}}},"{}":[{}]}}"#,
        rows.len(),
        key,
        rows.join(","),
    )
}

fn month_of(where_clause: &str) -> (i32, u32) {
    // "…Date>=DateTime(2026, 08, 01)…" or with a Status==… prefix.
    let (_, rest) = where_clause
        .split_once("DateTime(")
        .unwrap_or(("", where_clause));
    let ym: Vec<&str> = rest.split([',', ')']).collect();
    (
        ym.first().and_then(|s| s.trim().parse().ok()).unwrap_or(0),
        ym.get(1).and_then(|s| s.trim().parse().ok()).unwrap_or(0),
    )
}

fn run_charges(
    dir: &tempfile::TempDir,
    server: &FakeServer,
    since: chrono::NaiveDate,
    today: chrono::NaiveDate,
    contact: Option<&str>,
) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = cli::charges(
        &settings(dir),
        &endpoints(server),
        since,
        contact,
        today,
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[test]
fn charges_lists_every_kind_hides_the_rest_and_ends_with_the_caveat() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut banks: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    banks.insert(
        (2026, 8),
        vec![
            // A genuine charge, reconciled.
            bank_body(
                "bt-1",
                "SPEND",
                "AUTHORISED",
                Some(true),
                "2026-08-13T00:00:00",
                Some("Example Pty Ltd"),
                Some("REF-1"),
                "10.5",
                Some("AUD"),
                &["Consulting"],
            ),
            // Not charges. Each row below carries its own amount so the
            // absence checks look for money the output never prints.
            bank_body(
                "bt-2",
                "SPEND-TRANSFER",
                "AUTHORISED",
                Some(false),
                "2026-08-14T00:00:00",
                Some("Example Pty Ltd"),
                Some("T-1"),
                "13.79",
                Some("AUD"),
                &["Transfer"],
            ),
            bank_body(
                "bt-3",
                "RECEIVE",
                "AUTHORISED",
                Some(false),
                "2026-08-15T00:00:00",
                Some("Example Pty Ltd"),
                Some("R-1"),
                "21.47",
                Some("AUD"),
                &["Sale"],
            ),
            bank_body(
                "bt-4",
                "SPEND",
                "DELETED",
                Some(false),
                "2026-08-16T00:00:00",
                Some("Example Pty Ltd"),
                Some("D-1"),
                "23.87",
                Some("AUD"),
                &["Gone"],
            ),
            bank_body(
                "bt-v",
                "SPEND",
                "VOIDED",
                Some(false),
                "2026-08-18T00:00:00",
                Some("Example Pty Ltd"),
                Some("V-1"),
                "31.19",
                Some("AUD"),
                &["Voided line"],
            ),
            // Right kind, wrong contact.
            bank_body(
                "bt-5",
                "SPEND",
                "AUTHORISED",
                Some(false),
                "2026-08-17T00:00:00",
                Some("Other Co"),
                Some("O-1"),
                "99.0",
                Some("AUD"),
                &["Other"],
            ),
        ],
    );
    banks.insert(
        (2026, 10),
        vec![bank_body(
            "bt-6",
            "SPEND",
            "AUTHORISED",
            Some(false),
            "2026-10-02T00:00:00",
            Some("Example Pty Ltd"),
            Some("REF-6"),
            "0.1",
            Some("AUD"),
            &["Small"],
        )],
    );

    let mut bills: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    bills.insert(
        (2026, 8),
        vec![
            // Partly reconciled bill: payments exist, not all reconciled.
            bill_body(
                "inv-1",
                "AUTHORISED",
                "2026-08-20T00:00:00",
                "example pty ltd",
                "BILL-1",
                "35.10",
                "NZD",
                &["Printer paper"],
                &["pay-1", "pay-2"],
            ),
            // Not charges: a DRAFT bill, a DELETED bill and a VOIDED bill,
            // each with its own amount.
            bill_body(
                "inv-2",
                "DRAFT",
                "2026-08-21T00:00:00",
                "Example Pty Ltd",
                "BILL-2",
                "37.41",
                "AUD",
                &["Draft"],
                &[],
            ),
            bill_body(
                "inv-5",
                "DELETED",
                "2026-08-24T00:00:00",
                "Example Pty Ltd",
                "BILL-5",
                "43.67",
                "AUD",
                &["Deleted"],
                &[],
            ),
            bill_body(
                "inv-6",
                "VOIDED",
                "2026-08-25T00:00:00",
                "Example Pty Ltd",
                "BILL-6",
                "47.29",
                "AUD",
                &["Voided"],
                &[],
            ),
            bill_body(
                "inv-3",
                "AUTHORISED",
                "2026-08-22T00:00:00",
                "Other Co",
                "BILL-3",
                "9.0",
                "AUD",
                &["Other"],
                &[],
            ),
            // A bill with no payments at all: not paid.
            bill_body(
                "inv-4",
                "AUTHORISED",
                "2026-08-23T00:00:00",
                "Example Pty Ltd",
                "BILL-4",
                "7.25",
                "AUD",
                &["No payments yet"],
                &[],
            ),
        ],
    );

    let mut payments: HashMap<String, Option<bool>> = HashMap::new();
    payments.insert("pay-1".into(), Some(true));
    payments.insert("pay-2".into(), Some(false));

    let server = charges_server(banks, bills, payments);
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 8, 1),
        date(2026, 10, 15),
        Some("example"),
    );

    assert_eq!(code, 0, "stderr: {err}");
    // The reconciled bank charge.
    assert!(out.contains("2026-08-13"), "out: {out}");
    assert!(out.contains("bank transaction"), "out: {out}");
    assert!(out.contains("10.5"), "out: {out}");
    assert!(out.contains("AUD"), "out: {out}");
    assert!(out.contains("reconciled: yes"), "out: {out}");
    // The partly reconciled bill, matched through a lower-case contact name.
    assert!(out.contains("2026-08-20"), "out: {out}");
    assert!(out.contains("bill"), "out: {out}");
    assert!(out.contains("35.10"), "money printed exactly: {out}");
    assert!(out.contains("NZD"), "out: {out}");
    assert!(out.contains("reconciled: no"), "out: {out}");
    // The unpaid bill.
    assert!(out.contains("7.25"), "out: {out}");
    assert!(out.contains("not paid"), "out: {out}");
    // The exact small amount in October.
    assert!(out.contains("0.1"), "out: {out}");
    assert!(out.contains("reconciled: no"), "out: {out}");
    // A month without charges.
    assert!(out.contains("2026-09 not found"), "out: {out}");
    // Nothing hidden: no transfer, no RECEIVE, no DELETED or VOIDED bank
    // line, no DRAFT, DELETED or VOIDED bill, no Other Co. Each check looks
    // for the row's own amount, which only a printed charge could show.
    assert!(!out.contains("13.79"), "a transfer is not a charge: {out}");
    assert!(!out.contains("21.47"), "a RECEIVE is not a charge: {out}");
    assert!(
        !out.contains("23.87"),
        "a DELETED bank line is not a charge: {out}"
    );
    assert!(
        !out.contains("31.19"),
        "a VOIDED bank line is not a charge: {out}"
    );
    assert!(
        !out.contains("37.41"),
        "a DRAFT bill is not a charge: {out}"
    );
    assert!(
        !out.contains("43.67"),
        "a DELETED bill is not a charge: {out}"
    );
    assert!(
        !out.contains("47.29"),
        "a VOIDED bill is not a charge: {out}"
    );
    assert!(!out.contains("Other Co"), "out: {out}");
    assert!(!out.contains("99.0"), "out: {out}");
    // The closing caveat.
    assert!(
        out.contains("not visible to this API") && out.contains("not found"),
        "closing caveat missing: {out}"
    );
    // Only get calls, only to list/payment endpoints.
    for req in server.log() {
        assert_eq!(req.method, "GET");
        assert!(
            req.path.ends_with("/BankTransactions")
                || req.path.ends_with("/Invoices")
                || req.path.contains("/Payments/"),
            "unexpected path: {}",
            req.path
        );
    }
    server.stop();
}

#[test]
fn charges_crosses_a_year_boundary() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut banks: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    banks.insert(
        (2026, 1),
        vec![bank_body(
            "bt-y",
            "SPEND",
            "AUTHORISED",
            Some(true),
            "2026-01-15T00:00:00",
            Some("Example Pty Ltd"),
            Some("NY-1"),
            "12.0",
            Some("AUD"),
            &["January"],
        )],
    );
    let mut bills: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    bills.insert(
        (2025, 12),
        vec![bill_body(
            "inv-y",
            "AUTHORISED",
            "2025-12-20T00:00:00",
            "Example Pty Ltd",
            "DEC-1",
            "8.0",
            "AUD",
            &["December"],
            &["pay-9"],
        )],
    );
    let mut payments: HashMap<String, Option<bool>> = HashMap::new();
    payments.insert("pay-9".into(), Some(true));

    let server = charges_server(banks, bills, payments);
    // `--contact ""` sees every charge, whatever the supplier.
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2025, 11, 15),
        date(2026, 2, 10),
        Some(""),
    );

    assert_eq!(code, 0, "stderr: {err}");
    // Four months walked: 2025-11, 2025-12, 2026-01, 2026-02.
    assert!(out.contains("2025-11 not found"), "out: {out}");
    assert!(out.contains("2025-12-20"), "out: {out}");
    assert!(out.contains("8.0"), "out: {out}");
    assert!(out.contains("2026-01-15"), "out: {out}");
    assert!(out.contains("2026-02 not found"), "out: {out}");
    server.stop();
}

#[test]
fn charges_exits_zero_when_every_month_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let server = charges_server(HashMap::new(), HashMap::new(), HashMap::new());
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 1, 1),
        date(2026, 1, 31),
        Some("nobody"),
    );

    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("2026-01 not found"), "out: {out}");
    assert!(out.contains("not visible to this API"), "out: {out}");
    server.stop();
}

#[test]
fn charges_without_sign_in_fails_with_one_line() {
    let dir = tempfile::tempdir().unwrap();
    // No token file at all.
    let server = FakeServer::queued(vec![]);
    let (code, _out, err) = run_charges(&dir, &server, date(2026, 8, 1), date(2026, 8, 31), None);
    assert_eq!(code, 1);
    assert_eq!(err.lines().count(), 1, "one line on stderr: {err}");
    assert!(err.to_lowercase().contains("login"), "err: {err}");
    server.stop();
}

#[test]
fn charges_refreshes_an_expired_access_token_and_stores_the_new_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xero-tokens.json");
    // Signed in yesterday: the access token lapsed, the refresh token did not.
    let expired = ledgerr_xero::auth::XeroTokens {
        access_token: "token-old".into(),
        refresh_token: Some("refresh-old".into()),
        expires_at: chrono::Utc::now() - chrono::Duration::days(1),
        tenant_id: Some("tenant-a".into()),
        tenant_name: Some("Example Org".into()),
    };
    std::fs::write(&path, serde_json::to_string(&expired).unwrap()).unwrap();

    let bank_row = bank_body(
        "bt-1",
        "SPEND",
        "AUTHORISED",
        Some(true),
        "2026-08-13T00:00:00",
        Some("Example Pty Ltd"),
        Some("REF-1"),
        "10.5",
        Some("AUD"),
        &["Consulting"],
    );
    let server = FakeServer::start(Arc::new(move |req| {
        if req.path.ends_with("/connect/token") {
            return FakeResponse::json(&token_response("token-new", "refresh-new"));
        }
        if req.path.ends_with("/BankTransactions") {
            return FakeResponse::json(&format!(
                r#"{{"pagination":{{"page":1,"pageSize":100,"pageCount":1,"itemCount":1}},"BankTransactions":[{bank_row}]}}"#
            ));
        }
        if req.path.ends_with("/Invoices") {
            return FakeResponse::json(
                r#"{"pagination":{"page":1,"pageSize":100,"pageCount":1,"itemCount":0},"Invoices":[]}"#,
            );
        }
        FakeResponse::with_status(404, "{}")
    }));

    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 8, 1),
        date(2026, 8, 31),
        Some("example"),
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("2026-08-13"), "out: {out}");
    // The token file holds the new refresh token, not the old one.
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["refresh_token"].as_str(), Some("refresh-new"));
    server.stop();
}

#[test]
fn charges_with_a_token_file_without_an_organisation_says_sign_in_is_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    // A sign-in that failed after the code exchange left tokens without an
    // organisation.
    let tokens = ledgerr_xero::auth::XeroTokens {
        access_token: "token-a".into(),
        refresh_token: Some("refresh-a".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
        tenant_id: None,
        tenant_name: None,
    };
    std::fs::write(
        dir.path().join("xero-tokens.json"),
        serde_json::to_string(&tokens).unwrap(),
    )
    .unwrap();

    let server = FakeServer::queued(vec![]);
    let (code, _out, err) = run_charges(&dir, &server, date(2026, 8, 1), date(2026, 8, 31), None);
    assert_eq!(code, 1);
    assert_eq!(err.lines().count(), 1, "one line on stderr: {err}");
    assert!(err.contains("sign-in incomplete"), "err: {err}");
    assert!(err.contains("ledgerr-xero login"), "err: {err}");
    assert!(server.log().is_empty(), "no API call may follow");
    server.stop();
}

#[test]
fn charges_contact_defaults_to_xero_and_an_empty_contact_sees_all() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut banks: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    banks.insert(
        (2026, 8),
        vec![
            // No "xero" anywhere: hidden by the default contact.
            bank_body(
                "bt-a",
                "SPEND",
                "AUTHORISED",
                Some(false),
                "2026-08-11T00:00:00",
                Some("Example Supplies"),
                Some("INV-77"),
                "4.25",
                Some("AUD"),
                &["Paper"],
            ),
            // Matches through a line description: visible by default.
            bank_body(
                "bt-b",
                "SPEND",
                "AUTHORISED",
                Some(false),
                "2026-08-12T00:00:00",
                Some("Other Co"),
                Some("SUB-1"),
                "6.50",
                Some("AUD"),
                &["Xero subscription"],
            ),
        ],
    );
    let server = charges_server(banks, HashMap::new(), HashMap::new());

    // Default: only the row that mentions the default contact text.
    let (code, out, err) = run_charges(&dir, &server, date(2026, 8, 1), date(2026, 8, 31), None);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Other Co"), "default shows the match: {out}");
    assert!(
        !out.contains("Example Supplies") && !out.contains("4.25"),
        "another supplier stays hidden: {out}"
    );

    // `--contact ""` sees all.
    let (code, out, err) =
        run_charges(&dir, &server, date(2026, 8, 1), date(2026, 8, 31), Some(""));
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("Example Supplies"),
        "empty contact sees all: {out}"
    );
    assert!(out.contains("Other Co"), "out: {out}");
    server.stop();
}

#[test]
fn money_prints_at_least_two_decimals_and_keeps_more() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut bills: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    bills.insert(
        (2026, 8),
        vec![
            bill_body(
                "inv-a",
                "AUTHORISED",
                "2026-08-20T00:00:00",
                "Example Pty Ltd",
                "BILL-A",
                "35.1",
                "AUD",
                &["Paper"],
                &[],
            ),
            bill_body(
                "inv-b",
                "AUTHORISED",
                "2026-08-21T00:00:00",
                "Example Pty Ltd",
                "BILL-B",
                "35.125",
                "AUD",
                &["More"],
                &[],
            ),
        ],
    );
    let server = charges_server(HashMap::new(), bills, HashMap::new());
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 8, 1),
        date(2026, 8, 31),
        Some("example"),
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("35.10"), "at least two decimals: {out}");
    assert!(out.contains("35.125"), "never round away more: {out}");
    server.stop();
}

#[test]
fn charges_survives_an_odd_date_string() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut banks: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    // A DateString whose byte 10 sits inside a multi-byte character: a byte
    // slice would panic here.
    banks.insert(
        (2026, 8),
        vec![bank_body(
            "bt-odd",
            "SPEND",
            "AUTHORISED",
            Some(false),
            "2026-08-1éT00:00:00",
            Some("Example Pty Ltd"),
            Some("ODD-1"),
            "3.50",
            Some("AUD"),
            &["Odd"],
        )],
    );
    let server = charges_server(banks, HashMap::new(), HashMap::new());
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 8, 1),
        date(2026, 8, 31),
        Some("example"),
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("3.50"), "out: {out}");
    server.stop();
}

#[test]
fn a_bill_with_an_unknown_payment_is_unknown_unless_another_is_a_clear_no() {
    let dir = tempfile::tempdir().unwrap();
    put_tokens(&dir);

    let mut banks: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    banks.insert(
        (2026, 8),
        // A bank transaction with no IsReconciled at all: unknown, not "no".
        vec![bank_body(
            "bt-u",
            "SPEND",
            "AUTHORISED",
            None,
            "2026-08-13T00:00:00",
            Some("Example Pty Ltd"),
            Some("REF-U"),
            "2.0",
            Some("AUD"),
            &["Unknown reconciliation"],
        )],
    );

    let mut bills: HashMap<(i32, u32), Vec<String>> = HashMap::new();
    bills.insert(
        (2026, 8),
        vec![
            // One payment, its state unknown.
            bill_body(
                "inv-u",
                "AUTHORISED",
                "2026-08-20T00:00:00",
                "Example Pty Ltd",
                "BILL-U",
                "4.0",
                "AUD",
                &["One payment"],
                &["pay-u"],
            ),
            // One unknown plus one clear no: the clear no wins.
            bill_body(
                "inv-x",
                "AUTHORISED",
                "2026-08-21T00:00:00",
                "Example Pty Ltd",
                "BILL-X",
                "5.0",
                "AUD",
                &["Two payments"],
                &["pay-u2", "pay-n2"],
            ),
        ],
    );

    let mut payments: HashMap<String, Option<bool>> = HashMap::new();
    payments.insert("pay-u".into(), None);
    payments.insert("pay-u2".into(), None);
    payments.insert("pay-n2".into(), Some(false));

    let server = charges_server(banks, bills, payments);
    let (code, out, err) = run_charges(
        &dir,
        &server,
        date(2026, 8, 1),
        date(2026, 8, 31),
        Some("example"),
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("reconciled: unknown"), "out: {out}");
    // The unknown bank row and the unknown-only bill print unknown; the
    // unknown-plus-no bill prints no.
    assert_eq!(out.matches("reconciled: unknown").count(), 2, "out: {out}");
    assert!(out.contains("BILL-X") || out.contains("5.00"), "out: {out}");
    assert!(out.contains("reconciled: no"), "out: {out}");
    server.stop();
}
