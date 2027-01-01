//! Covers per-request caller identity plumbing (issue #224:
//! `LEDGERR_MCP_AGENT_ID` for stdio, `X-Agent-Id` for HTTP) and its wiring
//! into the `tools/call` governance gate (issue #225:
//! `LedgrrAgtGateway::check_tool_call`).
//!
//! Matches the layering established by `tool_visibility_ring_filter.rs`:
//! - stdio E2E: spawns the real `ledgerr-mcp-server` binary over stdio.
//! - HTTP E2E (`http-transport` feature only): spawns the real binary with
//!   `LEDGERR_MCP_TRANSPORT=http` and talks raw HTTP/1.1 over a `TcpStream`
//!   (no HTTP client crate is available as a non-optional dev-dependency;
//!   PR #223 added no HTTP-transport tests of its own to extend).
//!
//! Stdio behaviors (both transports' identity plumbing, issue #224/#225):
//! 1. No identity configured → `tools/call` is completely unenforced, byte-
//!    for-byte the pre-#224 default (a `ledgerr_reconciliation.commit` call
//!    reaches the real handler and fails on missing arguments, not on
//!    governance).
//! 2. An identity is configured and the requested action is permitted (a
//!    freshly-seen agent is auto-registered at `Ring::Standard`, which
//!    allows `ledgerr_documents.list_accounts`) → call proceeds normally.
//! 3. An identity is configured and the action requires approval
//!    (`ledgerr_reconciliation.commit`, per `LEDGERR_POLICY_YAML`'s
//!    `ledgerr_reconciliation.commit*` approval rule) → denied with
//!    `error_type: "GovernanceDenied"`, never reaching the real handler.
//!
//! HTTP E2E differs on one axis (issue #228, restored on the axum
//! transport): the HTTP surface has no ambient identity, so EVERY
//! tools/call must present a session token (POST /session) bound to its
//! X-Agent-Id. Unauthenticated calls are denied by the session gateway
//! before the AGT gate runs; authenticated calls follow behaviors 2–3
//! above. (Before the #228 restoration, `serve_http` gated on a hardcoded
//! empty token and every HTTP tools/call was denied — these tests encoded
//! the pre-#228 contract and were failing on main@881d83b.)
//!
//! A tool family outside `AGT_GATED_TOOL_FAMILIES` (`ledgerr_schema`) stays
//! ungated even with an identity configured, matching the design doc's
//! "core group" precedent from PR #232 (`ledgerr_schema`/`ledgerr_manifest`).

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

// --- stdio E2E --------------------------------------------------------

struct McpStdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpStdioClient {
    fn spawn(label: &str, agent_id: Option<&str>) -> Self {
        let server_bin = env!("CARGO_BIN_EXE_ledgerr-mcp-server");
        let mut cmd = Command::new(server_bin);
        cmd.env("LEDGERR_MCP_MANIFEST", common::stdio_test_manifest(label))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(id) = agent_id {
            cmd.env("LEDGERR_MCP_AGENT_ID", id);
        } else {
            cmd.env_remove("LEDGERR_MCP_AGENT_ID");
        }
        let mut child = cmd.spawn().expect("spawn ledgerr-mcp-server");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = BufReader::new(child.stdout.take().expect("server stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload).expect("serialize request");
        writeln!(self.stdin, "{line}").expect("write request");
        self.stdin.flush().expect("flush request");

        let mut response = String::new();
        self.stdout
            .read_line(&mut response)
            .expect("read response line");
        serde_json::from_str::<Value>(response.trim()).expect("parse response json")
    }

    fn send_notification_initialized(&mut self) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        });
        let line = serde_json::to_string(&payload).expect("serialize notification");
        writeln!(self.stdin, "{line}").expect("write notification");
        self.stdin.flush().expect("flush notification");
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn initialize_stdio(client: &mut McpStdioClient) {
    let initialize = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "mcp-caller-identity-e2e", "version": "0.1.0" }
        }),
    );
    assert!(
        initialize.get("result").is_some(),
        "initialize must succeed"
    );
    client.send_notification_initialized();
}

fn call_tool(client: &mut McpStdioClient, name: &str, arguments: Value) -> Value {
    client.request(
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
}

fn is_error_result(response: &Value) -> bool {
    response["result"]["isError"].as_bool().unwrap_or(false)
}

fn error_type(response: &Value) -> Option<String> {
    response["result"]["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|payload| payload["error_type"].as_str().map(String::from))
}

#[test]
fn stdio_default_no_identity_leaves_tools_call_unenforced() {
    let mut client = McpStdioClient::spawn("caller-identity-default", None);
    initialize_stdio(&mut client);

    // Commit requires approval under the shared policy YAML, but with no
    // identity configured the governance gate must never run — the call
    // reaches the real handler and fails on missing required arguments
    // (InvalidInput), not on governance.
    let response = call_tool(
        &mut client,
        "ledgerr_reconciliation",
        json!({ "action": "commit" }),
    );
    assert!(
        is_error_result(&response),
        "missing args must still error: {response:?}"
    );
    assert_ne!(
        error_type(&response).as_deref(),
        Some("GovernanceDenied"),
        "no LEDGERR_MCP_AGENT_ID configured — governance must not run: {response:?}"
    );
}

#[test]
fn stdio_agent_id_allows_permitted_action() {
    let mut client = McpStdioClient::spawn("caller-identity-allow", Some("stdio-agent-allow"));
    initialize_stdio(&mut client);

    let response = call_tool(
        &mut client,
        "ledgerr_documents",
        json!({ "action": "list_accounts" }),
    );
    assert!(
        !is_error_result(&response),
        "a freshly-registered (Standard ring) agent must be allowed to list_accounts: {response:?}"
    );
}

#[test]
fn stdio_agent_id_denies_action_requiring_approval() {
    let mut client = McpStdioClient::spawn("caller-identity-deny", Some("stdio-agent-deny"));
    initialize_stdio(&mut client);

    let response = call_tool(
        &mut client,
        "ledgerr_reconciliation",
        json!({ "action": "commit" }),
    );
    assert!(
        is_error_result(&response),
        "commit must be denied: {response:?}"
    );
    assert_eq!(
        error_type(&response).as_deref(),
        Some("GovernanceDenied"),
        "must be denied by the governance gate specifically, before reaching the real handler: {response:?}"
    );
}

#[test]
fn stdio_agent_id_does_not_gate_non_agt_tool_family() {
    let mut client = McpStdioClient::spawn("caller-identity-core", Some("stdio-agent-core"));
    initialize_stdio(&mut client);

    // ledgerr_schema is a CORE_TOOL_FAMILY (outside AGT_GATED_TOOL_FAMILIES) —
    // it has no action-pattern mapping in rings.rs/policy.rs, so an identity
    // being configured must not start gating it. Omitting the required
    // arguments makes the real handler fail with InvalidInput; the point is
    // that it's never reached via the governance path (GovernanceDenied),
    // proving the gate was skipped.
    let response = call_tool(&mut client, "ledgerr_schema", json!({}));
    assert_ne!(
        error_type(&response).as_deref(),
        Some("GovernanceDenied"),
        "ledgerr_schema is not AGT-gated — governance must not run: {response:?}"
    );
}

#[test]
fn stdio_agent_id_gates_budget_tool_family() {
    let mut client = McpStdioClient::spawn("caller-identity-core", Some("stdio-agent-core"));
    initialize_stdio(&mut client);

    // ledgerr_budget is now in AGT_GATED_TOOL_FAMILIES with
    // ledgerr_budget.reconcile* in the approval gate — an identity
    // being configured must gate it. Sending "reconcile" triggers
    // the approval policy (RequiresApproval → GovernanceDenied).
    let response = call_tool(
        &mut client,
        "ledgerr_budget",
        json!({"action": "reconcile"}),
    );
    assert_eq!(
        error_type(&response).as_deref(),
        Some("GovernanceDenied"),
        "ledgerr_budget.reconcile is AGT-gated — governance must deny: {response:?}"
    );
}

// --- HTTP E2E (http-transport feature only) ----------------------------

#[cfg(feature = "http-transport")]
mod http_e2e {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::{AtomicU16, Ordering};

    // Distinctive port range: this is a shared build host, and the old
    // 18100 range repeatedly collided with other processes' servers (the
    // readiness poll would then silently test a stranger's router).
    static NEXT_PORT: AtomicU16 = AtomicU16::new(31810);

    fn alloc_port() -> u16 {
        NEXT_PORT.fetch_add(1, Ordering::Relaxed)
    }

    struct HttpServer {
        child: Child,
        port: u16,
    }

    impl HttpServer {
        fn spawn(label: &str) -> Self {
            let port = alloc_port();
            let server_bin = env!("CARGO_BIN_EXE_ledgerr-mcp-server");
            let child = Command::new(server_bin)
                .env("LEDGERR_MCP_MANIFEST", common::stdio_test_manifest(label))
                .env("LEDGERR_MCP_TRANSPORT", "http")
                // b00t task #4: /session issuance is gated behind the
                // operator credential; the e2e harness plays the operator
                // (the credential is test infrastructure, not a secret).
                .env("LEDGERR_MCP_ISSUE_TOKEN", "e2e-issue-credential")
                .env("PORT", port.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn ledgerr-mcp-server (http)");
            let mut server = Self { child, port };
            server.wait_ready();
            server
        }

        fn wait_ready(&mut self) {
            for _ in 0..200 {
                // Liveness guard: if our child died (e.g. bind failure —
                // the port is squatted by another process on this shared
                // build host), fail loudly instead of polling whatever
                // stranger answers on the port (which would silently test
                // someone else's router).
                match self.child.try_wait() {
                    Ok(Some(status)) => panic!(
                        "ledgerr-mcp-server (http) exited before ready on port {} (status {status}) — port squatted or startup failure",
                        self.port
                    ),
                    Ok(None) => {}
                    Err(e) => panic!("failed to poll server status: {e}"),
                }
                if raw_http_request(self.port, "GET", "/health", &[], None).is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            panic!(
                "ledgerr-mcp-server (http) did not become ready on port {}",
                self.port
            );
        }

        /// Issue a session token for `agent_id` via `POST /session` (issue
        /// #228). Presents the operator credential (`LEDGERR_MCP_ISSUE_TOKEN`,
        /// b00t task #4 gate). Panics if issuance fails — every tools/call
        /// below depends on it, so a failure here is the thing under test.
        fn issue_token(&self, agent_id: &str) -> String {
            let body = serde_json::to_vec(&json!({ "agent_id": agent_id }))
                .expect("serialize session request");
            let (status, resp_body) = raw_http_request(
                self.port,
                "POST",
                "/session",
                &[
                    ("Content-Type".to_string(), "application/json".to_string()),
                    (
                        "Authorization".to_string(),
                        "Bearer e2e-issue-credential".to_string(),
                    ),
                ],
                Some(&body),
            )
            .expect("session response");
            assert_eq!(status, 200, "POST /session must return 200: {resp_body}");
            let parsed: Value =
                serde_json::from_str(&resp_body).expect("parse session response JSON");
            parsed["token"]
                .as_str()
                .unwrap_or_else(|| panic!("session response lacks token: {parsed}"))
                .to_string()
        }

        /// Low-level tools/call with explicit headers. `agent_id` semantics:
        /// `Some(id)` → issue a session token for `id` and present BOTH
        /// `X-Agent-Id: id` and `Authorization: Bearer <token>` (issue #228:
        /// the HTTP gateway authenticates the session and binds the token to
        /// the caller identity before dispatch); `None` → no identity, no
        /// token (the session gateway then denies — see
        /// `http_session_token_is_required`).
        fn call_tool(&self, name: &str, arguments: Value, agent_id: Option<&str>) -> Value {
            let mut headers: Vec<(String, String)> = Vec::new();
            if let Some(id) = agent_id {
                let token = self.issue_token(id);
                headers.push(("X-Agent-Id".to_string(), id.to_string()));
                headers.push(("Authorization".to_string(), format!("Bearer {token}")));
            }
            self.call_tool_with_headers(name, arguments, &headers)
        }

        fn call_tool_with_headers(
            &self,
            name: &str,
            arguments: Value,
            headers: &[(String, String)],
        ) -> Value {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            });
            let body = serde_json::to_vec(&payload).expect("serialize request");
            let (status, resp_body) =
                raw_http_request(self.port, "POST", "/", headers, Some(&body))
                    .expect("http response");
            assert_eq!(status, 200, "tools/call must return HTTP 200: {resp_body}");
            serde_json::from_str(&resp_body).expect("parse JSON-RPC response body")
        }
    }

    impl Drop for HttpServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Minimal synchronous HTTP/1.1 client over a raw `TcpStream` — no HTTP
    /// client crate is a non-optional dev-dependency of this crate. Returns
    /// `None` on connection failure (used for the readiness poll), else
    /// `Some((status_code, body))`.
    fn raw_http_request(
        port: u16,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Option<(u16, String)> {
        use std::net::TcpStream;

        let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            ));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).ok()?;
        if let Some(b) = body {
            stream.write_all(b).ok()?;
        }

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).ok()?;
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let mut parts = raw.splitn(2, "\r\n\r\n");
        let head = parts.next().unwrap_or("");
        let resp_body = parts.next().unwrap_or("").to_string();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())?;
        Some((status, resp_body))
    }

    // Issue #228 contract (restored on the axum transport): every HTTP
    // tools/call must present a session token (POST /session) bound to the
    // X-Agent-Id caller identity. The session gateway authenticates FIRST;
    // only authenticated requests reach the #225 AGT governance gate. The
    // pre-#228 contract ("no identity → tools/call unenforced") survives on
    // stdio only — HTTP has no ambient identity to fall back on.

    /// A tools/call with NO session token is denied by the session gateway
    /// before dispatch (and before the AGT gate — the denial is the gateway's,
    /// `code: 403`, never `GovernanceDenied`).
    #[test]
    fn http_session_token_is_required() {
        let server = HttpServer::spawn("caller-identity-http-default");
        let response = server.call_tool(
            "ledgerr_reconciliation",
            json!({ "action": "commit" }),
            None,
        );
        assert!(
            response.get("error").is_some(),
            "no session token — the session gateway must deny: {response:?}"
        );
        assert_eq!(response["code"], 403, "{response:?}");
        assert!(
            response["error"]
                .as_str()
                .unwrap_or("")
                .contains("gateway denied"),
            "denial must come from the session gateway: {response:?}"
        );
        assert!(
            error_type(&response).is_none(),
            "the AGT governance gate must never run for an unauthenticated caller: {response:?}"
        );
    }

    /// An authenticated caller (session token + matching X-Agent-Id) whose
    /// action is permitted reaches the real handler and succeeds. Guards
    /// against the vacuous pass the pre-#228 helper allowed: `result` must be
    /// present and not an error.
    #[test]
    fn http_agent_id_header_allows_permitted_action() {
        let server = HttpServer::spawn("caller-identity-http-allow");
        let response = server.call_tool(
            "ledgerr_documents",
            json!({ "action": "list_accounts" }),
            Some("http-agent-allow"),
        );
        assert!(
            response.get("result").is_some(),
            "authenticated + permitted call must produce a JSON-RPC result (not a gateway denial): {response:?}"
        );
        assert!(
            !is_error_result(&response),
            "a freshly-registered (Standard ring) agent must be allowed to list_accounts: {response:?}"
        );
    }

    /// An authenticated caller requesting an approval-gated action is denied
    /// by the AGT governance gate (#225) — the session gateway lets the
    /// authenticated request through, then the ring/policy gate denies.
    #[test]
    fn http_agent_id_header_denies_action_requiring_approval() {
        let server = HttpServer::spawn("caller-identity-http-deny");
        let response = server.call_tool(
            "ledgerr_reconciliation",
            json!({ "action": "commit" }),
            Some("http-agent-deny"),
        );
        assert!(
            is_error_result(&response),
            "commit must be denied: {response:?}"
        );
        assert_eq!(
            error_type(&response).as_deref(),
            Some("GovernanceDenied"),
            "must be denied by the governance gate specifically: {response:?}"
        );
    }

    /// A token issued for agent A presented as agent B is denied — the
    /// authenticator binds the token payload's agent to the requested caller
    /// identity (anti-spoofing at the session layer).
    #[test]
    fn http_session_token_is_bound_to_caller_identity() {
        let server = HttpServer::spawn("caller-identity-http-binding");
        let token = server.issue_token("http-agent-token-owner");
        let response = server.call_tool_with_headers(
            "ledgerr_documents",
            json!({ "action": "list_accounts" }),
            &[
                ("X-Agent-Id".to_string(), "http-agent-impostor".to_string()),
                ("Authorization".to_string(), format!("Bearer {token}")),
            ],
        );
        assert!(
            response.get("error").is_some(),
            "token/identity mismatch must be denied: {response:?}"
        );
        assert!(
            error_type(&response).is_none(),
            "mismatch is a session-gateway denial, not an AGT governance denial: {response:?}"
        );
    }

    #[test]
    fn http_agent_id_is_per_request_not_process_wide() {
        // Same server process, two different callers on consecutive requests,
        // each with its own session token — proves identity is read fresh per
        // request rather than latched from the first request seen (the gap
        // #224 exists to close, since HTTP is stateless/multi-tenant per
        // process unlike stdio's one-process-per-agent model).
        let server = HttpServer::spawn("caller-identity-http-per-request");

        let denied = server.call_tool(
            "ledgerr_reconciliation",
            json!({ "action": "commit" }),
            Some("http-agent-first"),
        );
        assert!(
            is_error_result(&denied),
            "commit must be denied: {denied:?}"
        );
        assert_eq!(error_type(&denied).as_deref(), Some("GovernanceDenied"));

        let allowed = server.call_tool(
            "ledgerr_documents",
            json!({ "action": "list_accounts" }),
            Some("http-agent-second"),
        );
        assert!(
            allowed.get("result").is_some(),
            "second caller must get a real JSON-RPC result: {allowed:?}"
        );
        assert!(
            !is_error_result(&allowed),
            "a second, distinct caller's permitted action must still succeed: {allowed:?}"
        );
    }
}
