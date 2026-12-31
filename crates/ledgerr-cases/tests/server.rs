//! What a caller gets over HTTP, with no ticket system connected.

use std::sync::Arc;

use ledgerr_cases::{app, Config, Gate, NoBackend};
use reqwest::StatusCode;
use serde_json::{json, Value};

// sha256 of "windyux-token" and "other-token"
const CONFIG: &str = r#"
schema = 1
recipient = "owner@example.com"
[backend]
kind = "none"
[[caller]]
name = "windyux"
token_hash = "sha256:WINDYUX"
[[caller]]
name = "other"
token_hash = "sha256:OTHER"
"#;

fn config() -> String {
    use sha2::{Digest, Sha256};
    let hash = |t: &str| format!("{:x}", Sha256::digest(t));
    CONFIG
        .replace("WINDYUX", &hash("windyux-token"))
        .replace("OTHER", &hash("other-token"))
}

struct Server {
    url: String,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let config = Config::parse(&config()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gate = Gate::open(
            &dir.path().join("cases.db"),
            Box::new(NoBackend),
            &config.recipient,
            config.limits,
        )
        .unwrap();
        let router = app(Arc::new(gate), &config.callers, &config.allowed_hosts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, _dir: dir }
    }
    async fn post(&self, token: &str, method: &str, params: Value) -> (StatusCode, Value) {
        let request = reqwest::Client::new().post(&self.url).bearer_auth(token);
        let request = request
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25");
        let response = request
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap();
        (
            response.status(),
            response.json().await.unwrap_or(Value::Null),
        )
    }
    async fn call(&self, token: &str, tool: &str, arguments: Value) -> Value {
        self.post(
            token,
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
        )
        .await
        .1
    }
}

fn answer(v: &Value) -> &Value {
    &v["result"]["structuredContent"]
}

#[tokio::test]
async fn two_tools_and_no_way_to_name_a_recipient() {
    let s = Server::start().await;
    let (_, v) = s.post("windyux-token", "tools/list", json!({})).await;
    let mut names: Vec<_> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["case_status", "case_submit"]);
    let v = s
        .call(
            "windyux-token",
            "case_submit",
            json!({"request_id": "r1", "kind": "bug", "title": "t", "body": "b", "recipient": "x"}),
        )
        .await;
    assert!(answer(&v).is_null(), "{v}");
}

#[tokio::test]
async fn without_a_ticket_system_it_waits_without_a_number() {
    let s = Server::start().await;
    let ticket = json!({"request_id": "r1", "kind": "bug", "title": "t", "body": "b"});
    let v = s.call("windyux-token", "case_submit", ticket).await;
    assert_eq!(answer(&v), &json!({"status": "pending"}), "{v}");
    let v = s
        .call("windyux-token", "case_status", json!({"request_id": "r1"}))
        .await;
    assert_eq!(answer(&v), &json!({"status": "pending"}));
    let v = s
        .call("other-token", "case_status", json!({"request_id": "r1"}))
        .await;
    assert_eq!(answer(&v)["status"], "refused");
    assert_eq!(v["result"]["isError"], true);
}

#[tokio::test]
async fn health_says_when_a_ticket_waits_too_long() {
    let s = Server::start().await;
    let at = s.url.replace("/mcp", "/healthz");
    let health = || async { reqwest::get(&at).await.unwrap() };
    assert_eq!(health().await.status(), StatusCode::OK);
    let ticket = json!({"request_id": "r1", "kind": "bug", "title": "t", "body": "b"});
    s.call("windyux-token", "case_submit", ticket).await;
    let now = health().await;
    assert_eq!(now.status(), StatusCode::OK);
    assert_eq!(now.json::<Value>().await.unwrap()["waiting"], 1);
    let db = rusqlite::Connection::open(s._dir.path().join("cases.db")).unwrap();
    db.execute(
        "UPDATE request SET received_at = '2020-01-01T00:00:00Z'",
        [],
    )
    .unwrap();
    assert_eq!(health().await.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn an_unknown_token_gets_nothing() {
    let s = Server::start().await;
    for token in ["", "nobody"] {
        assert_eq!(
            s.post(token, "tools/list", json!({})).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
}

#[test]
fn a_config_that_would_lose_tickets_or_mix_callers_is_refused() {
    let good = config();
    Config::parse(&good).unwrap();
    for (from, to) in [
        ("owner@example.com", " "),
        ("recipient = \"owner@example.com\"\n", ""),
        ("schema = 1", "schema = 2"),
        ("name = \"other\"", "name = \"windyux\""),
        ("sha256:", ""),
        ("kind = \"none\"", "kind = \"nonsense\""),
    ] {
        assert!(good.contains(from));
        assert!(Config::parse(&good.replace(from, to)).is_err(), "{to:?}");
    }
    let error = Config::parse(&good.replace("schema = 1", "schema = 1\nsecret = \"abc\""))
        .unwrap_err()
        .to_string();
    assert!(!error.contains("abc"), "{error}");
}
