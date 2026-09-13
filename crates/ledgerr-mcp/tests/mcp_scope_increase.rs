//! E2E coverage for the ledgerr_scope tool (issue #226: whoami /
//! request_increase). Stdio only — HTTP transport's request/response
//! model can't push notifications/tools/list_changed (that needs #227),
//! and this tool's core behavior (governance-gated request_increase) is
//! transport-agnostic, so stdio is sufficient coverage here.
//!
//! Client struct duplicated from `mcp_caller_identity.rs` rather than
//! factored into `tests/common.rs`, matching this crate's existing
//! per-test-file E2E client convention.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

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
        let payload = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&payload).unwrap())
            .expect("write request");
        self.stdin.flush().expect("flush request");

        let mut response = String::new();
        self.stdout
            .read_line(&mut response)
            .expect("read response line");
        serde_json::from_str::<Value>(response.trim()).expect("parse response json")
    }

    fn send_notification_initialized(&mut self) {
        let payload =
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} });
        writeln!(self.stdin, "{}", serde_json::to_string(&payload).unwrap())
            .expect("write notification");
        self.stdin.flush().expect("flush notification");
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn initialize_stdio(client: &mut McpStdioClient) -> Value {
    let initialize = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "mcp-scope-increase-e2e", "version": "0.1.0" }
        }),
    );
    assert!(
        initialize.get("result").is_some(),
        "initialize must succeed"
    );
    client.send_notification_initialized();
    initialize
}

fn call_scope(client: &mut McpStdioClient, arguments: Value) -> Value {
    client.request(
        "tools/call",
        json!({ "name": "ledgerr_scope", "arguments": arguments }),
    )
}

fn payload_of(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    serde_json::from_str(text).expect("parse tool payload json")
}

#[test]
fn initialize_advertises_list_changed() {
    let mut client = McpStdioClient::spawn("scope-initialize", None);
    let initialize = initialize_stdio(&mut client);
    assert_eq!(
        initialize["result"]["capabilities"]["tools"]["listChanged"],
        json!(true)
    );
}

#[test]
fn whoami_reports_sandboxed_before_any_governed_call() {
    let mut client = McpStdioClient::spawn("scope-whoami-fresh", Some("fresh-scope-agent"));
    initialize_stdio(&mut client);

    let response = call_scope(&mut client, json!({ "action": "whoami" }));
    let payload = payload_of(&response);
    assert_eq!(payload["ring"], json!("Sandboxed"));
}

#[test]
fn whoami_reports_standard_after_auto_registration() {
    let mut client =
        McpStdioClient::spawn("scope-whoami-registered", Some("registered-scope-agent"));
    initialize_stdio(&mut client);

    // Any AGT-gated call auto-registers the agent at Standard (issue #224/#225).
    let _ = client.request(
        "tools/call",
        json!({ "name": "ledgerr_documents", "arguments": { "action": "list_accounts" } }),
    );

    let response = call_scope(&mut client, json!({ "action": "whoami" }));
    let payload = payload_of(&response);
    assert_eq!(payload["ring"], json!("Standard"));
}

#[test]
fn request_increase_before_registration_is_denied() {
    let mut client = McpStdioClient::spawn(
        "scope-increase-unregistered",
        Some("unregistered-scope-agent"),
    );
    initialize_stdio(&mut client);

    let response = call_scope(
        &mut client,
        json!({ "action": "request_increase", "ring": "standard" }),
    );
    assert_eq!(response["result"]["isError"], json!(true));
}

#[test]
fn request_increase_after_registration_is_pending_not_granted() {
    let mut client = McpStdioClient::spawn("scope-increase-pending", Some("pending-scope-agent"));
    initialize_stdio(&mut client);

    let _ = client.request(
        "tools/call",
        json!({ "name": "ledgerr_documents", "arguments": { "action": "list_accounts" } }),
    );

    // Admin is the only ring more privileged than Standard, so it's the only
    // genuine "increase" a Standard caller can request.
    let response = call_scope(
        &mut client,
        json!({ "action": "request_increase", "ring": "admin" }),
    );
    assert_eq!(response["result"]["isError"], json!(false));
    let payload = payload_of(&response);
    assert_eq!(payload["status"], json!("pending_approval"));

    // Ring must be unchanged.
    let whoami = payload_of(&call_scope(&mut client, json!({ "action": "whoami" })));
    assert_eq!(whoami["ring"], json!("Standard"));
}

// Restricted (Ring 2) is LESS privileged than Standard (Ring 1) — see
// `restricted_visible_families_are_a_subset_of_standard` in
// `msft-agent-gov-ledgrrr::rings`. Requesting "restricted" from a Standard
// agent is not an increase at all, so the post-I1/I2 direction check now
// rejects it immediately rather than deferring it as pending_approval.
#[test]
fn request_increase_of_non_increasing_ring_is_rejected_immediately() {
    let mut client = McpStdioClient::spawn(
        "scope-increase-non-increase",
        Some("non-increase-scope-agent"),
    );
    initialize_stdio(&mut client);

    let _ = client.request(
        "tools/call",
        json!({ "name": "ledgerr_documents", "arguments": { "action": "list_accounts" } }),
    );

    let response = call_scope(
        &mut client,
        json!({ "action": "request_increase", "ring": "restricted" }),
    );
    assert_eq!(response["result"]["isError"], json!(true));
    let payload = payload_of(&response);
    assert_eq!(payload["error_type"], json!("InvalidInput"));
    assert!(payload["message"]
        .as_str()
        .unwrap()
        .contains("not an increase"));

    // Ring must be unchanged.
    let whoami = payload_of(&call_scope(&mut client, json!({ "action": "whoami" })));
    assert_eq!(whoami["ring"], json!("Standard"));
}
