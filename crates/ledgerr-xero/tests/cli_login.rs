//! `ledgerr-xero login` driven end to end against the fake server (task item 5).
mod support;

use std::io::Write;
use std::sync::{Arc, Mutex};

use support::{connection, token_response, FakeResponse, FakeServer};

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
        authorize_url: format!("{}/authorize", server.base()),
        token_url: format!("{}/connect/token", server.base()),
        connections_url: format!("{}/connections", server.base()),
        api_base: format!("{}/api.xro/2.0", server.base()),
    }
}

/// An output sink that also keeps a live copy so the input closure can read
/// what login printed before it asks for the pasted address.
struct SharedOut {
    shared: Arc<Mutex<Vec<u8>>>,
}

impl Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.shared.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn one_org_server() -> FakeServer {
    FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-a", "refresh-a")),
        FakeResponse::json(
            &serde_json::to_string(&vec![connection(
                "tenant-a",
                "ORGANISATION",
                Some("Example Org"),
            )])
            .unwrap(),
        ),
    ])
}

/// Run login with a fixed pasted address (or a closure over the printed output
/// to build one, for the state-carrying case).
fn run_login(
    dir: &tempfile::TempDir,
    server: &FakeServer,
    answer: impl Fn(&str) -> Option<String>,
) -> (i32, String, String) {
    let shared: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let mut out = SharedOut {
        shared: Arc::clone(&shared),
    };
    let mut err = Vec::new();
    let printed_at_call = {
        let mut reader = || -> Option<String> {
            let printed = String::from_utf8_lossy(&shared.lock().unwrap()).to_string();
            answer(&printed)
        };
        cli::login(
            &settings(dir),
            &endpoints(server),
            &mut reader,
            &mut out,
            &mut err,
        )
    };
    let out_text = String::from_utf8_lossy(&shared.lock().unwrap()).to_string();
    (printed_at_call, out_text, String::from_utf8(err).unwrap())
}

fn extract_state(printed: &str) -> String {
    let line = printed
        .lines()
        .find(|l| l.contains("state="))
        .expect("login printed an auth URL with a state");
    let parsed = url::Url::parse(line.trim()).expect("printed line is the auth URL");
    parsed
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .expect("state parameter")
}

#[test]
fn login_with_the_right_address_says_signed_in_without_the_org_name() {
    let dir = tempfile::tempdir().unwrap();
    let server = one_org_server();

    let (code, out, err) = run_login(&dir, &server, |printed| {
        let state = extract_state(printed);
        Some(format!(
            "http://localhost:8080/xero/callback?code=CODE-1&state={state}"
        ))
    });

    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("signed in"), "out: {out}");
    assert!(
        out.to_lowercase().contains("laps"),
        "must state when the sign-in lapses: {out}"
    );
    // 60 days from today, UTC.
    let lapse = chrono::Utc::now().date_naive() + chrono::Duration::days(60);
    assert!(
        out.contains(&lapse.format("%Y-%m-%d").to_string()),
        "out: {out}"
    );
    // No organisation name anywhere.
    assert!(!out.contains("Example Org"), "out: {out}");
    assert!(!err.contains("Example Org"), "err: {err}");
    assert_eq!(err, "", "a good login writes nothing to stderr");
    server.stop();
}

#[test]
fn login_with_a_wrong_state_fails_without_echoing() {
    let dir = tempfile::tempdir().unwrap();
    let server = one_org_server();

    let (code, out, err) = run_login(&dir, &server, |_printed| {
        Some(
            "http://localhost:8080/xero/callback?code=MARKER-CODE-2b&state=MARKER-STATE-5c"
                .to_string(),
        )
    });

    assert_eq!(code, 1);
    assert!(!err.is_empty(), "a clear line on stderr");
    assert!(!err.contains("MARKER-CODE-2b"), "err: {err}");
    assert!(!err.contains("MARKER-STATE-5c"), "err: {err}");
    assert!(!out.contains("MARKER-CODE-2b"), "out: {out}");
    server.stop();
}

#[test]
fn login_with_access_denied_says_so_once() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![]);

    let (code, out, err) = run_login(&dir, &server, |printed| {
        let state = extract_state(printed);
        Some(format!(
            "http://localhost:8080/xero/callback?error=access_denied&state={state}"
        ))
    });

    assert_eq!(code, 1);
    assert!(err.to_lowercase().contains("denied"), "err: {err}");
    assert_eq!(
        server.log().len(),
        0,
        "a denied sign-in must not call the token endpoint"
    );
    assert!(!out.contains("signed in"), "out: {out}");
    server.stop();
}

#[test]
fn login_with_garbage_or_wrong_addresses_fails_without_echoing() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![]);

    // Garbage.
    let (code, _out, err) = run_login(&dir, &server, |_printed| {
        Some("MARKER-GARBAGE-1 not a address at all".to_string())
    });
    assert_eq!(code, 1);
    assert!(!err.is_empty());
    assert!(!err.contains("MARKER-GARBAGE-1"), "err: {err}");

    // A well-formed URL to the wrong host.
    let (code, _out, err) = run_login(&dir, &server, |printed| {
        let state = extract_state(printed);
        Some(format!(
            "http://example.invalid/callback?code=CODE-1&state={state}"
        ))
    });
    assert_eq!(code, 1);
    assert!(!err.is_empty());

    // Right host, wrong path.
    let (code, _out, err) = run_login(&dir, &server, |printed| {
        let state = extract_state(printed);
        Some(format!(
            "http://localhost:8080/other?code=CODE-1&state={state}"
        ))
    });
    assert_eq!(code, 1);
    assert!(!err.is_empty());

    // No code parameter at all.
    let (code, _out, err) = run_login(&dir, &server, |printed| {
        let state = extract_state(printed);
        Some(format!("http://localhost:8080/xero/callback?state={state}"))
    });
    assert_eq!(code, 1);
    assert!(!err.is_empty());
    assert!(!err.contains("CODE-1"), "err: {err}");

    server.stop();
}

#[test]
fn login_with_no_pasted_line_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![]);
    let (code, _out, err) = run_login(&dir, &server, |_printed| None);
    assert_eq!(code, 1);
    assert!(!err.is_empty());
    server.stop();
}
