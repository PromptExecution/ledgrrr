//! Error paths and secret hygiene (task item 4): insufficient scope in both
//! spellings, 429 with Retry-After, invalid_grant, and no secret, token, code,
//! state, client secret or organisation id/name in ANY error, Debug output or
//! log line.
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use support::{FakeResponse, FakeServer};

use ledgerr_xero::auth::{XeroAuth, XeroConfig, XeroTokens};
use ledgerr_xero::types::XeroTenant;
use ledgerr_xero::{XeroClient, XeroEndpoints, XeroError};

const MARKERS: [&str; 6] = [
    "MARKER-SECRET-9f3",
    "MARKER-TOKEN-7a",
    "MARKER-CODE-2b",
    "MARKER-STATE-5c",
    "MARKER-TENANT-1d",
    "MARKER-ORG-4e",
];

fn assert_clean(text: &str) {
    for marker in MARKERS {
        assert!(
            !text.contains(marker),
            "secret marker {marker} leaked into: {text}"
        );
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

fn marked_config() -> XeroConfig {
    XeroConfig {
        client_id: "MARKER-CODE-2b".into(),
        client_secret: "MARKER-SECRET-9f3".into(),
        redirect_port: 8080,
        scopes: Vec::new(),
    }
}

fn client_with_tokens(dir: &tempfile::TempDir, server: &FakeServer) -> XeroClient {
    let tokens = XeroTokens {
        access_token: "MARKER-TOKEN-7a".into(),
        refresh_token: Some("MARKER-TOKEN-7a-refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
        tenant_id: Some("MARKER-TENANT-1d".into()),
        tenant_name: Some("MARKER-ORG-4e".into()),
    };
    let path: PathBuf = dir.path().join("xero-tokens.json");
    std::fs::write(&path, serde_json::to_string(&tokens).unwrap()).unwrap();
    XeroClient::with_endpoints(marked_config(), path, endpoints(server)).unwrap()
}

fn date(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

// ── Insufficient scope, both spellings, per endpoint ─────────────────────────

fn insufficient_response(status: u16, spelling: &str) -> FakeResponse {
    FakeResponse::with_status(status, "{}")
        .with_header("WWW-Authenticate", &format!("Bearer error=\"{spelling}\""))
}

#[test]
fn missing_scope_names_the_right_scope_per_endpoint_401_both_spellings() {
    let endpoints_by_scope: Vec<(&str, &str)> = vec![
        ("BankTransactions", "accounting.banktransactions.read"),
        ("Invoices", "accounting.invoices.read"),
        ("Contacts", "accounting.contacts.read"),
        ("Accounts", "accounting.settings.read"),
        ("Payments", "accounting.payments.read"),
    ];

    for spelling in ["insufficient_scope", "insufficent_scope"] {
        for (path, required) in &endpoints_by_scope {
            for status in [401u16, 403] {
                let dir = tempfile::tempdir().unwrap();
                let server = FakeServer::start(Arc::new(move |_req| {
                    insufficient_response(status, spelling)
                }));
                let mut client = client_with_tokens(&dir, &server);
                let err = endpoint_error(&mut client, path)
                    .expect("endpoint must fail on a missing scope");
                let text = format!("{err}");
                assert!(
                    text.contains(required),
                    "{status} {spelling} on {path} must name {required}, got: {text}"
                );
                assert_clean(&text);
                assert_clean(&format!("{err:?}"));
                server.stop();
            }
        }
    }
}

fn endpoint_error(client: &mut XeroClient, path: &str) -> Option<XeroError> {
    match path {
        "BankTransactions" => client
            .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
            .err(),
        "Invoices" => client.get_invoices(None).err(),
        "Contacts" => client.get_contacts().err(),
        "Accounts" => client.get_accounts().err(),
        "Payments" => client.get_payment("pay-1").err(),
        _ => None,
    }
}

#[test]
fn missing_scope_also_on_payments() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::with_status(403, "{}")
            .with_header("WWW-Authenticate", "Bearer error=\"insufficient_scope\"")
    }));
    let mut client = client_with_tokens(&dir, &server);
    let err = client.get_payment("pay-1").unwrap_err();
    let text = format!("{err}");
    assert!(
        text.contains("accounting.payments.read"),
        "403 on Payments must name the payments scope, got: {text}"
    );
    server.stop();
}

// ── 429 ───────────────────────────────────────────────────────────────────────

#[test]
fn rate_limit_error_carries_retry_after_seconds_and_does_not_retry() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::with_status(429, "{}").with_header("Retry-After", "30")
    }));
    let mut client = client_with_tokens(&dir, &server);
    let err = client
        .get_bank_transactions(date(2026, 8, 1), date(2026, 9, 1))
        .unwrap_err();
    let text = format!("{err}");
    assert!(
        text.contains("30"),
        "429 error must carry the seconds: {text}"
    );
    assert_clean(&text);
    assert_eq!(server.log().len(), 1, "no sleep, no retry");
    server.stop();
}

// ── Token endpoint errors ─────────────────────────────────────────────────────

#[test]
fn invalid_grant_says_the_sign_in_must_be_done_again() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::with_status(
            400,
            r#"{"error":"invalid_grant","error_description":"MARKER-TOKEN-7a expired"}"#,
        )
    }));
    let mut auth = XeroAuth::with_endpoints(
        marked_config(),
        dir.path().join("t.json"),
        endpoints(&server),
    );
    let url = auth.get_auth_url().unwrap();
    let state = query_param(&url, "state");
    let err = auth
        .exchange_code("MARKER-CODE-2b".into(), state)
        .unwrap_err();
    let text = format!("{err}");
    assert!(
        text.to_lowercase().contains("sign"),
        "invalid_grant must say the sign-in must be done again: {text}"
    );
    assert_clean(&text);
    assert_clean(&format!("{err:?}"));
    server.stop();
}

#[test]
fn token_endpoint_http_error_is_status_not_a_json_error() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::with_status(500, "not json at all MARKER-SECRET-9f3")
    }));
    let mut auth = XeroAuth::with_endpoints(
        marked_config(),
        dir.path().join("t.json"),
        endpoints(&server),
    );
    let url = auth.get_auth_url().unwrap();
    let state = query_param(&url, "state");
    let err = auth
        .exchange_code("MARKER-CODE-2b".into(), state)
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("500"), "error must carry the status: {text}");
    assert!(
        !text.contains("not json"),
        "body must not be passed on: {text}"
    );
    assert_clean(&text);
    server.stop();
}

#[test]
fn refresh_with_a_garbage_body_is_not_a_json_error_with_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json("MARKER-TOKEN-7a is not valid json")
    }));
    let auth = XeroAuth::with_endpoints(
        marked_config(),
        dir.path().join("t.json"),
        endpoints(&server),
    );
    let old = XeroTokens {
        access_token: "old".into(),
        refresh_token: Some("MARKER-TOKEN-7a".into()),
        expires_at: chrono::Utc::now(),
        tenant_id: None,
        tenant_name: None,
    };
    let err = auth.refresh_tokens(&old).unwrap_err();
    let text = format!("{err}");
    assert!(
        !text.contains("MARKER"),
        "body must not be passed on: {text}"
    );
    assert_clean(&text);
    server.stop();
}

// ── No secrets in Debug output ────────────────────────────────────────────────

#[test]
fn config_and_tokens_debug_output_is_redacted() {
    let config = marked_config();
    assert_clean(&format!("{config:?}"));

    let tokens = XeroTokens {
        access_token: "MARKER-TOKEN-7a".into(),
        refresh_token: Some("MARKER-TOKEN-7a".into()),
        expires_at: chrono::Utc::now(),
        tenant_id: Some("MARKER-TENANT-1d".into()),
        tenant_name: Some("MARKER-ORG-4e".into()),
    };
    assert_clean(&format!("{tokens:?}"));

    let tenant = XeroTenant {
        tenant_id: "MARKER-TENANT-1d".into(),
        tenant_name: "MARKER-ORG-4e".into(),
        tenant_type: "ORGANISATION".into(),
    };
    assert_clean(&format!("{tenant:?}"));
}

#[test]
fn no_url_in_http_errors_and_no_body_in_api_errors() {
    // Connection failure: the reqwest error would embed the URL.
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![]);
    let addr = server.base();
    server.stop();
    // Give the port a moment to be closed, then use it as a dead endpoint.
    let endpoints = XeroEndpoints {
        authorize_url: "http://unused.invalid".into(),
        token_url: format!("{addr}/connect/token"),
        connections_url: format!("{addr}/connections"),
        api_base: format!("{addr}/api.xro/2.0"),
    };
    let tokens = XeroTokens {
        access_token: "MARKER-TOKEN-7a".into(),
        refresh_token: None,
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
        tenant_id: Some("MARKER-TENANT-1d".into()),
        tenant_name: None,
    };
    let path = dir.path().join("t.json");
    std::fs::write(&path, serde_json::to_string(&tokens).unwrap()).unwrap();
    let mut client = XeroClient::with_endpoints(marked_config(), path, endpoints).unwrap();
    let err = client.get_contacts().unwrap_err();
    let text = format!("{err}");
    assert!(!text.contains("127.0.0.1"), "no URL in HTTP errors: {text}");
    assert!(!text.contains("http"), "no URL in HTTP errors: {text}");
    assert_clean(&text);
    assert_clean(&format!("{err:?}"));

    // Server error with a marked body: status only.
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::with_status(500, "MARKER-ORG-4e internal detail")
    }));
    let mut client = client_with_tokens(&dir, &server);
    let err = client.get_contacts().unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("500"), "status must be carried: {text}");
    assert_clean(&text);
    server.stop();
}

#[test]
fn garbage_response_body_is_not_passed_on() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::start(Arc::new(|_req| {
        FakeResponse::json("MARKER-ORG-4e <<<not json>>>")
    }));
    let mut client = client_with_tokens(&dir, &server);
    let err = client.get_contacts().unwrap_err();
    let text = format!("{err}");
    assert_clean(&text);
    assert_clean(&format!("{err:?}"));
    server.stop();
}

fn query_param(url: &str, name: &str) -> String {
    let parsed = url::Url::parse(url).expect("auth URL parses");
    parsed
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| panic!("auth URL has no {name} parameter"))
}
