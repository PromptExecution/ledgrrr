//! Client paging, date filters, is_reconciled and payments (task item 3).
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use support::{bank_page, bank_tx, bill, invoice_page, strict_rows, FakeResponse, FakeServer};

use ledgerr_xero::auth::{XeroConfig, XeroTokens};
use ledgerr_xero::client::MAX_PAGES;
use ledgerr_xero::{XeroClient, XeroEndpoints};

fn endpoints(server: &FakeServer) -> XeroEndpoints {
    XeroEndpoints {
        authorize_url: "http://unused.invalid/authorize".into(),
        token_url: format!("{}/connect/token", server.base()),
        connections_url: format!("{}/connections", server.base()),
        api_base: format!("{}/api.xro/2.0", server.base()),
    }
}

/// A client with a valid, unexpired token file so no refresh happens.
fn client(dir: &tempfile::TempDir, server: &FakeServer) -> XeroClient {
    let tokens = XeroTokens {
        access_token: "token-a".into(),
        refresh_token: Some("refresh-a".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
        tenant_id: Some("tenant-a".into()),
        tenant_name: Some("Example Org".into()),
    };
    let path: PathBuf = dir.path().join("xero-tokens.json");
    std::fs::write(&path, serde_json::to_string(&tokens).unwrap()).unwrap();
    let config = XeroConfig {
        client_id: "client-a".into(),
        client_secret: "secret-a".into(),
        redirect_port: 8080,
        scopes: Vec::new(),
    };
    XeroClient::with_endpoints(config, path, endpoints(server)).unwrap()
}

fn rows(n: usize) -> Vec<serde_json::Value> {
    (0..n)
        .map(|i| {
            let mut row = bank_tx(&format!("bt-{i}"), "SPEND", "AUTHORISED");
            row["Total"] = serde_json::json!(10.5);
            row
        })
        .collect()
}

fn date(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

#[test]
fn bank_transactions_page_until_pagination_page_count() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|req| {
        let page: u32 = req.query_value("page").unwrap().parse().unwrap();
        if page == 1 {
            FakeResponse::json(&bank_page(&rows(100), 1, 2))
        } else {
            FakeResponse::json(&bank_page(&rows(5), 2, 2))
        }
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    assert_eq!(txs.len(), 105);

    let log = server.log();
    assert_eq!(log.len(), 2);
    // The date filter text, exactly as Xero documents it.
    assert_eq!(
        log[0].where_clause().as_deref(),
        Some("Date>=DateTime(2026, 08, 01) AND Date<DateTime(2026, 09, 01)")
    );
    assert_eq!(
        log[0].query_value("order").as_deref(),
        Some("BankTransactionID")
    );
    assert_eq!(log[0].query_value("pageSize").as_deref(), Some("100"));
    assert_eq!(log[0].query_value("page").as_deref(), Some("1"));
    assert_eq!(log[1].query_value("page").as_deref(), Some("2"));
    server.stop();
}

#[test]
fn bank_transactions_stop_at_a_short_page_without_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|req| {
        let page: u32 = req.query_value("page").unwrap().parse().unwrap();
        let body = if page == 1 {
            serde_json::json!({"BankTransactions": rows(100)}).to_string()
        } else {
            serde_json::json!({"BankTransactions": rows(3)}).to_string()
        };
        FakeResponse::json(&body)
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    assert_eq!(txs.len(), 103);
    assert_eq!(server.log().len(), 2);
    server.stop();
}

#[test]
fn exactly_one_hundred_rows_on_one_page() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json(&bank_page(&rows(100), 1, 1))
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    assert_eq!(txs.len(), 100);
    assert_eq!(server.log().len(), 1);
    server.stop();
}

#[test]
fn an_endless_server_stops_with_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        // No pagination object and always a full page: never ends on its own.
        FakeResponse::json(&serde_json::json!({"BankTransactions": rows(100)}).to_string())
    }));

    let mut client = client(&dir, &server);
    let err = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap_err();
    let text = format!("{err}");
    assert!(
        text.to_lowercase().contains("page"),
        "error must mention paging: {text}"
    );
    assert_eq!(server.log().len(), MAX_PAGES);
    server.stop();
}

#[test]
fn bank_transaction_fields_and_is_reconciled() {
    let dir = tempfile::tempdir().unwrap();
    let mut row = bank_tx("bt-1", "SPEND", "AUTHORISED");
    row["IsReconciled"] = serde_json::json!(true);
    let server = FakeServer::start(Arc::new(move |_req| {
        FakeResponse::json(&bank_page(std::slice::from_ref(&row), 1, 1))
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    assert_eq!(txs.len(), 1);
    let tx = &txs[0];
    assert_eq!(tx.is_reconciled, Some(true));
    assert_eq!(tx.date.as_deref(), Some("2026-08-13T00:00:00"));
    assert_eq!(tx.tx_type, "SPEND");
    assert_eq!(tx.status, "AUTHORISED");
    assert_eq!(tx.contact.as_deref(), Some("Example Pty Ltd"));
    assert_eq!(tx.reference.as_deref(), Some("REF-1"));
    // The wire says BankTransactionID; a PascalCase guess reads BankTransactionId.
    assert_eq!(tx.bank_transaction_id.as_deref(), Some("bt-1"));
    assert_eq!(tx.total.unwrap().to_string(), "10.5");
    assert_eq!(tx.currency.as_deref(), Some("AUD"));
    assert_eq!(tx.line_descriptions, vec!["Consulting for Example Pty Ltd"]);
    server.stop();
}

#[test]
fn missing_optional_fields_stay_missing() {
    let dir = tempfile::tempdir().unwrap();
    let bare = serde_json::json!({
        "BankTransactionID": "bt-bare",
        "Type": "SPEND",
        "Status": "AUTHORISED",
        "IsReconciled": false,
        "Total": 0.1,
    });
    let server = FakeServer::start(Arc::new(move |_req| {
        FakeResponse::json(&serde_json::json!({"BankTransactions": [bare]}).to_string())
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    let tx = &txs[0];
    assert_eq!(tx.is_reconciled, Some(false));
    assert_eq!(tx.date, None);
    assert_eq!(tx.contact, None);
    assert_eq!(tx.reference, None);
    assert_eq!(tx.currency, None);
    assert!(tx.line_descriptions.is_empty());
    // A missing value stays missing, never becomes zero.
    assert_eq!(tx.total.unwrap().to_string(), "0.1");
    server.stop();
}

#[test]
fn a_missing_is_reconciled_stays_missing() {
    let dir = tempfile::tempdir().unwrap();
    let bare = serde_json::json!({
        "BankTransactionID": "bt-norec",
        "Type": "SPEND",
        "Status": "AUTHORISED",
        "Total": 1.0,
    });
    let server = FakeServer::start(Arc::new(move |_req| {
        FakeResponse::json(&serde_json::json!({"BankTransactions": [bare]}).to_string())
    }));

    let mut client = client(&dir, &server);
    let txs = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap();
    // Missing stays missing: not a fabricated "no".
    assert_eq!(txs[0].is_reconciled, None);
    server.stop();
}

#[test]
fn invoices_page_and_filter_by_status_and_dates() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|req| {
        let page: u32 = req.query_value("page").unwrap().parse().unwrap();
        let row = bill(
            if page == 1 { "inv-1" } else { "inv-2" },
            serde_json::json!(if page == 1 { 35.1 } else { 0.1 }),
        );
        match strict_rows(req, vec![row]) {
            Err(rejection) => rejection,
            Ok(rows) => FakeResponse::json(&invoice_page(&rows, page, 2)),
        }
    }));

    let mut client = client(&dir, &server);
    let invoices = client
        .get_invoices_filtered(
            None,
            Some("ACCPAY"),
            Some(date(2026, 8, 1)),
            Some(date(2026, 9, 1)),
        )
        .unwrap();
    assert_eq!(invoices.len(), 2);
    assert_eq!(invoices[0].invoice_id, "inv-1");

    let log = server.log();
    assert_eq!(log.len(), 2);
    // ACCPAY is a Type, not a Status: it must be its own Type== clause.
    assert_eq!(
        log[0].where_clause().as_deref(),
        Some("Type==\"ACCPAY\" AND Date>=DateTime(2026, 08, 01) AND Date<DateTime(2026, 09, 01)")
    );
    assert_eq!(log[0].query_value("order").as_deref(), Some("InvoiceID"));
    server.stop();
}

#[test]
fn the_fake_server_rejects_a_status_filter_that_is_not_a_status() {
    // A strict fake answers 400 to Status=="ACCPAY", like Xero would.
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|req| {
        match strict_rows(req, vec![bill("inv-1", serde_json::json!(35.1))]) {
            Err(rejection) => rejection,
            Ok(rows) => FakeResponse::json(&invoice_page(&rows, 1, 1)),
        }
    }));

    let mut client = client(&dir, &server);
    let err = client.get_invoices(Some("ACCPAY")).unwrap_err();
    assert!(
        format!("{err}").contains("400"),
        "the strict fake must answer 400: {err}"
    );
    server.stop();
}

#[test]
fn get_invoices_keeps_its_existing_signature_and_pages() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json(&invoice_page(
            &[bill("inv-1", serde_json::json!(35.1))],
            1,
            1,
        ))
    }));

    let mut client = client(&dir, &server);
    let invoices = client.get_invoices(Some("ACCPAY")).unwrap();
    assert_eq!(invoices.len(), 1);
    assert_eq!(invoices[0].invoice_type, "ACCPAY");
    assert_eq!(server.log().len(), 1);
    server.stop();
}

#[test]
fn max_pages_is_fifty() {
    // The hard stop is a published contract: a server that never ends stops
    // after exactly this many pages.
    assert_eq!(MAX_PAGES, 50);
}

#[test]
fn a_single_date_bound_is_used_alone() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json(&invoice_page(
            &[bill("inv-1", serde_json::json!(35.1))],
            1,
            1,
        ))
    }));

    let mut client = client(&dir, &server);
    // Only `from` is given: the filter must carry the Date>= half alone.
    client
        .get_invoices_filtered(None, None, Some(date(2026, 8, 1)), None)
        .unwrap();
    // Only `to` is given: the filter must carry the Date< half alone.
    client
        .get_invoices_filtered(None, None, None, Some(date(2026, 9, 1)))
        .unwrap();

    let log = server.log();
    assert_eq!(
        log[0].where_clause().as_deref(),
        Some("Date>=DateTime(2026, 08, 01)")
    );
    assert_eq!(
        log[1].where_clause().as_deref(),
        Some("Date<DateTime(2026, 09, 01)")
    );
    server.stop();
}

#[test]
fn payment_is_reconciled_true_or_false() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|req| {
        let reconciled = req.path.ends_with("pay-1");
        FakeResponse::json(
            &serde_json::json!({"Payments": [{
                "PaymentID": if reconciled { "pay-1" } else { "pay-2" },
                "Status": "AUTHORISED",
                "IsReconciled": reconciled,
                "Amount": 12.5,
                "Date": "2026-08-21T00:00:00",
            }]})
            .to_string(),
        )
    }));

    let mut client = client(&dir, &server);
    let yes = client.get_payment("pay-1").unwrap().unwrap();
    assert_eq!(yes.is_reconciled, Some(true));
    assert_eq!(yes.payment_id, "pay-1");
    let no = client.get_payment("pay-2").unwrap().unwrap();
    assert_eq!(no.is_reconciled, Some(false));
    server.stop();
}

#[test]
fn a_missing_payment_is_reconciled_stays_missing() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json(
            &serde_json::json!({"Payments": [{
                "PaymentID": "pay-u",
                "Status": "AUTHORISED",
                "Amount": 12.5,
            }]})
            .to_string(),
        )
    }));

    let mut client = client(&dir, &server);
    let payment = client.get_payment("pay-u").unwrap().unwrap();
    assert_eq!(payment.is_reconciled, None);
    server.stop();
}
