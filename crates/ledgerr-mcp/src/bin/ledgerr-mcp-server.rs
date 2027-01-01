use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::sync::{Mutex, OnceLock};

use ledgerr_mcp::mcp_adapter;
use serde_json::{json, Value};

#[cfg(feature = "b00t")]
use ledgerr_mcp::providers::definitions::register_default_providers;
#[cfg(feature = "b00t")]
use ledgerr_mcp_core::McpProviderRegistry;

fn main() {
    // Pre-warm: construct and spawn the service actor on startup so all
    // tool calls route through the channel-based gate system.  The raw
    // service reference stays available for the existing mcp_adapter path;
    // future phases will retire the raw adapter in favor of actor dispatch.
    let _ = global_raw_service();

    // Phase 2: deploy authority bootstrap — build the deploy state from env
    // (domain registry + ledger) and apply operator-declared Admin-ring
    // assignments to the AGT gateway. Fail-closed on malformed config.
    bootstrap_deploy_authority();

    #[cfg(feature = "b00t")]
    initialize_providers();

    #[cfg(feature = "http-transport")]
    if std::env::var("LEDGERR_MCP_TRANSPORT").as_deref() == Ok("http") {
        serve_http();
        return;
    }

    serve(io::stdin().lock(), io::stdout());
}

/// Process-wide deploy state (registry + chain-of-trust ledger), built once
/// from the environment. Mirrors the `global_gateway()` OnceLock pattern.
fn global_deploy_state() -> &'static ledgerr_mcp::deploy_tool::DeployState {
    static STATE: OnceLock<ledgerr_mcp::deploy_tool::DeployState> = OnceLock::new();
    STATE.get_or_init(|| {
        ledgerr_mcp::deploy_tool::DeployState::from_env()
            .unwrap_or_else(|e| {
                eprintln!("ledgerr_deploy state init failed: {e}");
                std::process::exit(1);
            })
    })
}

/// Phase 2 deploy-authority bootstrap (runs for both stdio and http
/// transports):
///
/// 1. Register every agent in `LEDGERR_DEPLOY_DOMAINS` with the AGT gateway
///    (`register_agent` → `Ring::Standard` + lifecycle activation).
/// 2. Promote each id in `LEDGERR_DEPLOY_ADMIN_AGENTS` to `Ring::Admin` via
///    `promote_to_admin` — this is the operator-approval flow
///    `capability_bridge::accept_capability_offer` defers to: the env var is
///    set by the operator who has ALREADY approved out-of-band. Admin ids
///    must be a subset of the domain registry (fail-closed otherwise).
///
/// Malformed config (bad domain roster, unknown admin id, persist failure)
/// exits the process — a half-bootstrapped deploy authority is worse than
/// none.
fn bootstrap_deploy_authority() {
    let state = global_deploy_state();
    let gw = global_gateway();

    for agent_id in state.registry.agent_ids() {
        gw.register_agent(&agent_id);
        tracing::info!(agent_id, "ledgerr_deploy: agent registered at Standard (domain registry)");
    }

    let Ok(admins_raw) = std::env::var("LEDGERR_DEPLOY_ADMIN_AGENTS") else {
        return;
    };
    for agent_id in admins_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !state.registry.contains(agent_id) {
            eprintln!(
                "LEDGERR_DEPLOY_ADMIN_AGENTS: '{agent_id}' is not in LEDGERR_DEPLOY_DOMAINS — \
                 admin agents must be provisioned in the domain registry"
            );
            std::process::exit(1);
        }
        match gw.promote_to_admin(agent_id) {
            Ok(()) => tracing::info!(agent_id, "ledgerr_deploy: operator-promoted to Admin"),
            Err(e) => {
                eprintln!("promote_to_admin({agent_id}) failed: {e}");
                std::process::exit(1);
            }
        }
    }
}

/// HTTP transport: axum-based Streamable HTTP + SSE (issue #227).
/// Router built by `http_transport::build_http_app`; see that module for
/// route documentation and design notes.
#[cfg(feature = "http-transport")]
fn serve_http() {
    use ledgerr_mcp::http_transport::build_http_app;
    use msft_agent_gov_ledgrrr::{
        build_ledgrrr_mcp_gateway_with_auth, session_secret, HttpGatewayDecision,
        LedgrrHttpGateway,
    };
    use tokio::sync::broadcast;

    // Build the AGT McpGateway once at startup (issue #228).
    // Without a gateway nothing authenticates callers, so do not serve.
    let gateway = msft_agent_gov_ledgrrr::LedgrrAgtGateway::new("ledgerr-mcp-http")
        .and_then(|agt| {
            let secret = session_secret(std::env::var("LEDGERR_HTTP_SESSION_SECRET").ok())?;
            build_ledgrrr_mcp_gateway_with_auth(std::sync::Arc::new(agt), secret)
        });
    let http_gw: LedgrrHttpGateway = match gateway {
        Ok(gateway) => gateway,
        Err(e) => {
            eprintln!("HTTP transport not started: {e}");
            std::process::exit(1);
        }
    };
    let http_gw = std::sync::Arc::new(http_gw);

    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let addr = format!("0.0.0.0:{port}");

    let (notify_tx, _) = broadcast::channel::<String>(64);
    let gw_for_session = std::sync::Arc::clone(&http_gw);
    let app = build_http_app(
        move |req, agent_id, session_token| {
            // Issue #228: run the McpGateway gate before dispatch. The
            // caller presents its session token (issued via POST /session)
            // in `Authorization: Bearer <token>`; the gateway validates the
            // token signature + agent binding before the request reaches
            // dispatch.
            let tool_name = req
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let aid = agent_id.as_deref().unwrap_or("");
            let token = session_token.as_deref().unwrap_or("");
            match http_gw.check_request(aid, tool_name, &req, token) {
                HttpGatewayDecision::Allowed => {}
                HttpGatewayDecision::RateLimited => return Some(json!({"error": "rate limited", "code": 429})),
                HttpGatewayDecision::Denied { reason } => return Some(json!({"error": format!("gateway denied: {reason}"), "code": 403})),
            }
            handle_request(req, agent_id.as_deref())
        },
        notify_tx,
    );

    // Issue #228: POST /session — issue HTTP session tokens for agents.
    // Restored on the axum transport: the original #228 wiring (PR #262)
    // was lost when the tiny_http→axum merge (#264) was resolved, leaving
    // check_request gated on a hardcoded empty token (every tools/call
    // denied). The issuer delegates to LedgrrHttpGateway::issue_session.
    //
    // b00t task #4 (deploy-authority sprint 2): issuance is gated behind the
    // operator credential LEDGERR_MCP_ISSUE_TOKEN, read once at startup.
    // Unset → issuance DISABLED (fail-closed); set → callers must present it
    // as `Authorization: Bearer <token>` (constant-time compare).
    let issue_credential = std::env::var("LEDGERR_MCP_ISSUE_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if issue_credential.is_none() {
        tracing::warn!(
            "LEDGERR_MCP_ISSUE_TOKEN unset: POST /session token issuance is DISABLED (fail-closed)"
        );
    }
    let app = ledgerr_mcp::http_transport::with_session_route(
        app,
        ledgerr_mcp::http_transport::gated_issue_session(issue_credential, move |body| {
            let agent_id = body.get("agent_id").and_then(Value::as_str).unwrap_or("");
            if agent_id.is_empty() {
                return json!({"error": "agent_id required", "code": 400});
            }
            match gw_for_session.issue_session(agent_id) {
                Ok(issued) => json!({
                    "token": issued.token,
                    "agent_id": issued.session.agent_id,
                    "expires_at_secs": issued.session.expires_at_secs,
                }),
                Err(e) => json!({"error": format!("session issuance failed: {e}"), "code": 500}),
            }
        }),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for HTTP transport");

    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
        tracing::info!(%addr, "ledgerr-mcp HTTP transport listening (axum/SSE)");
        axum::serve(listener, app)
            .await
            .expect("axum serve must not fail");
    });
}

#[cfg(feature = "b00t")]
fn initialize_providers() {
    let mut registry = McpProviderRegistry::new();
    register_default_providers(&mut registry, None, None);
    let results = registry.initialize_all();
    for (name, result) in &results {
        match result {
            Ok(info) => {
                tracing::info!(provider = %name, tools = info.tools.len(), "external provider registered")
            }
            Err(e) => tracing::warn!(provider = %name, error = %e, "external provider init failed"),
        }
    }
    // Store in both the local static (for handle_external_tool) and
    // the mcp_adapter global (for tools/list merging).
    ledgerr_mcp::mcp_adapter::set_global_provider_registry(registry);
}

fn serve<R: BufRead, W: Write>(reader: R, mut writer: W) {
    for line in reader.lines() {
        let Ok(raw) = line else { continue };
        let Ok(request) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let agent_id = env_agent_id();
        if let Some(mut response) = handle_request(request, agent_id.as_deref()) {
            // Scope increase (issue #226): if the handler set _list_changed, strip
            // the marker and emit a notifications/tools/list_changed notification
            // after the response.
            let list_changed = response
                .as_object_mut()
                .and_then(|o| o.remove("_list_changed"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Ok(serialized) = serde_json::to_string(&response) {
                let _ = writeln!(writer, "{serialized}");
                let _ = writer.flush();
            }
            if list_changed {
                let notif =
                    json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
                if let Ok(s) = serde_json::to_string(&notif) {
                    let _ = writeln!(writer, "{s}");
                    let _ = writer.flush();
                }
            }
        }
    }
}

/// Read the calling agent's identity from `LEDGERR_MCP_AGENT_ID` (issue
/// #224). Unset or blank → `None`, meaning "no identity configured" — the
/// same fail-open default `authorize_tool_call` uses to leave `tools/call`
/// completely unenforced, matching pre-#224 behavior.
fn env_agent_id() -> Option<String> {
    std::env::var("LEDGERR_MCP_AGENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Process-wide ring for `tools/list` visibility filtering, from the
/// `LEDGERR_MCP_RING` env var (`admin` | `standard` | `restricted` |
/// `sandboxed`, case-insensitive). Unset or unrecognized values return
/// `None`, which `filter_tools_for_ring` treats as "no filtering" — the
/// server's long-standing default of showing every tool to every caller.
///
/// This is a stand-in for real per-caller identity (see
/// `docs/progressive-tool-scoping-design.md`): neither the stdio nor the
/// additive HTTP transport (#223) currently carries a calling-agent
/// identity, so this option applies one ring to the whole server process
/// rather than gating per request. It exists to prove the
/// `RingEnforcer`-derived `tools/list` filtering path end-to-end ahead of
/// that larger, separately-tracked identity-plumbing work.
fn configured_ring() -> Option<msft_agent_gov_ledgrrr::Ring> {
    std::env::var("LEDGERR_MCP_RING")
        .ok()
        .and_then(|s| msft_agent_gov_ledgrrr::rings::ring_from_env_str(&s))
}

/// One shared `LedgrrAgtGateway` for the process (issue #224/#225).
///
/// `LedgrrAgtGateway::new(agent_id)` takes an `agent_id` only to seed the
/// gateway's *own* `AgentMeshClient` identity (its DID, audit-log actor,
/// etc.) — it is not the identity of any MCP caller. `check_tool_call` and
/// `register_agent` already take the calling agent's id as a per-call
/// parameter (see `authorize_tool_call` below), so a single gateway
/// instance is correctly multi-agent-capable; only the *caller* identity
/// needs to vary per request, not the gateway itself. Mirrors the existing
/// `global_raw_service()` `OnceLock` pattern in this file.
fn global_gateway() -> &'static msft_agent_gov_ledgrrr::LedgrrAgtGateway {
    static GATEWAY: OnceLock<msft_agent_gov_ledgrrr::LedgrrAgtGateway> = OnceLock::new();
    GATEWAY.get_or_init(|| {
        msft_agent_gov_ledgrrr::LedgrrAgtGateway::new("ledgerr-mcp-server")
            .expect("LedgrrAgtGateway::new must succeed with the default policy")
    })
}

/// Register `agent_id` with `gw` at most once per process, the first time
/// it's seen. `LedgrrAgtGateway::register_agent` is not a pure no-op on an
/// already-known agent — it unconditionally re-assigns `Ring::Standard` —
/// so calling it on every request would silently undo any later promotion
/// (e.g. `promote_to_admin`). A process-local "seen" set makes onboarding a
/// new caller idempotent without that clobbering risk.
///
/// Phase 2 addition: agents the deploy bootstrap already registered AND
/// promoted (lifecycle entry present, `Ring::Admin`) are skipped entirely —
/// `register_agent` would clobber their Admin assignment back to Standard on
/// the first request. The lifecycle map is the gateway's authoritative
/// "is this agent known" signal (both `register_agent` and
/// `register_agent_at_ring` upsert it).
fn auto_register_once(gw: &msft_agent_gov_ledgrrr::LedgrrAgtGateway, agent_id: &str) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.insert(agent_id.to_string()) {
        if gw.agent_lifecycle_state(agent_id).is_none() {
            gw.register_agent(agent_id);
        }
    }
}

/// Top-level `ledgerr_*` tool-family names actually modeled by
/// `msft_agent_gov_ledgrrr`'s AGT policy contract — i.e.
/// `msft_agent_gov_ledgrrr::policy::PUBLISHED_TOOL_NAMES`, spelled out here
/// as the `mcp_adapter` constants already used in the `tools/call` match
/// below (`policy` is not a public module of `msft-agent-gov-ledgrrr`).
const AGT_GATED_TOOL_FAMILIES: &[&str] = &[
    mcp_adapter::DOCUMENTS_TOOL,
    mcp_adapter::REVIEW_TOOL,
    mcp_adapter::RECONCILIATION_TOOL,
    mcp_adapter::WORKFLOW_TOOL,
    mcp_adapter::AUDIT_TOOL,
    mcp_adapter::TAX_TOOL,
    mcp_adapter::ONTOLOGY_TOOL,
    mcp_adapter::XERO_TOOL,
    mcp_adapter::EVIDENCE_TOOL,
    mcp_adapter::FOCUS_TOOL,
    // GCP billing ingest spawns a `bq` subprocess against live billing data
    // and writes the FOCUS sink — same trust class as documents/focus
    // ingests, so it gets the same call-time governance gate.
    mcp_adapter::GCP_BILLING_TOOL,
    // Budget reconciliation is a write op that reconciles cloud spend —
    // same trust class as reconciliation/ingest tools.
    mcp_adapter::BUDGET_TOOL,
    // Scope increase (request_increase) can promote an agent to a higher ring —
    // must be AGT-gated so an unregistered Sandboxed agent cannot self-promote.
    mcp_adapter::SCOPE_TOOL,
    // Phase 2 deploy authorization: Admin-ring capability (denied for
    // Standard/Restricted by the `ledgerr-deploy-admin-only` YAML rule;
    // Admin bypasses). Gating here means the #225 gate runs for the HTTP
    // caller identity BEFORE dispatch; `deploy_tool::dispatch` additionally
    // gates the bearer field itself (anti-spoofing + stdio parity).
    mcp_adapter::DEPLOY_TOOL,
];

/// Governance gate for `tools/call` (issue #225: "Wire
/// `LedgrrAgtGateway::check_tool_call` into `tools/call` dispatch").
///
/// Returns `None` when the call may proceed, `Some(error_result)` (an MCP
/// tool-result envelope with `isError: true`) when it's denied.
///
/// Scope, deliberately narrow:
/// - `agent_id: None` (no `LEDGERR_MCP_AGENT_ID` / `X-Agent-Id` configured)
///   → always `None` (proceed). Preserves exact pre-#224 behavior — identity
///   and enforcement are both strictly opt-in.
/// - Only tool names in `AGT_GATED_TOOL_FAMILIES` are gated. `ledgerr_schema`,
///   `ledgerr_manifest`, every legacy `l3dg3rr_*` tool, and
///   external b00t-provider tools have no action-pattern mapping in
///   `rings.rs`/`policy.rs` at all — gating them here would be an
///   undocumented blanket deny bolted onto identity plumbing, not a real
///   authorization decision. This matches `rings::CORE_TOOL_FAMILIES`'s
///   existing precedent (schema/manifest are already "outside the AGT
///   policy contract" for `tools/list` filtering, per PR #232).
///
/// Known limitation, not fixed here (flagged in issue #225 itself):
/// `LedgrrAgtGateway::check_tool_call` does not consult
/// `RingEnforcer::check_access`'s per-ring permission table — the
/// Allow/Deny/RequiresApproval decision for Standard and Restricted rings
/// both come from the same ring-blind `LEDGERR_POLICY_YAML` evaluation, so
/// they are authorized identically here. This wiring is still a real
/// improvement (`tools/call` previously enforced *nothing at all*, for any
/// caller), but ring-differentiated call-time enforcement remains separate
/// follow-up work — seeding `RingEnforcer`'s configured permission lists
/// with the wildcard action-patterns from `rings.rs` also does not
/// glob-match today (`RingEnforcer::check_access` compares actions for
/// exact string equality), so wiring it in naively would misfire on every
/// `"family.*"`-pattern entry.
fn authorize_tool_call(agent_id: Option<&str>, tool_name: &str, params: &Value) -> Option<Value> {
    let agent_id = agent_id?;
    if !AGT_GATED_TOOL_FAMILIES.contains(&tool_name) {
        return None;
    }

    let gw = global_gateway();
    auto_register_once(gw, agent_id);

    let action = params
        .get("arguments")
        .and_then(|a| a.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let decision = gw.check_tool_call(agent_id, tool_name, action);
    if decision.allowed {
        return None;
    }

    let reason = decision
        .reason
        .unwrap_or_else(|| format!("{:?}", decision.policy));
    Some(mcp_adapter::governance_denied_result(tool_name, &reason))
}

fn handle_request(request: Value, agent_id: Option<&str>) -> Option<Value> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": true }
                },
                "serverInfo": {
                    "name": "ledgerr-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "notifications/initialized" => None,
        "tools/list" => {
            let tools = mcp_adapter::tool_descriptors();
            let tools = mcp_adapter::filter_tools_for_ring(tools, configured_ring());
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools }
            }))
        }
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");

            // Fire a hook for every tool/call so PM hooks observe all activity.
            global_raw_service().fire_tool_event(tool_name, "dispatch", true);

            // Issue #225: governance gate for tools/call. No-op (returns
            // None) when `agent_id` is `None` — same unenforced default as
            // before this change — or when `tool_name` isn't one of the
            // AGT-modeled `ledgerr_*` families. See `authorize_tool_call`.
            if let Some(denial) = authorize_tool_call(agent_id, tool_name, &params) {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": denial
                }));
            }

            // Issue #226: scope tool dispatch returns (result, list_changed).
            // Handle it early so we can annotate the response with _list_changed
            // and let serve() emit notifications/tools/list_changed after the reply.
            if tool_name == mcp_adapter::SCOPE_TOOL {
                let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                let (result, list_changed) = ledgerr_mcp::scope_tool::dispatch(
                    agent_id,
                    configured_ring(),
                    &arguments,
                    global_gateway(),
                );
                let mut response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                });
                if list_changed {
                    response["_list_changed"] = Value::Bool(true);
                }
                return Some(response);
            }

            let result = match tool_name {
                // Phase 2: ledgerr_deploy — deploy authorization +
                // chain-of-trust recording. The #225 gate above already ran
                // for the caller identity; the handler additionally gates
                // the bearer field and enforces domain/witness policy.
                mcp_adapter::DEPLOY_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    ledgerr_mcp::deploy_tool::dispatch(
                        agent_id,
                        &arguments,
                        global_gateway(),
                        global_deploy_state(),
                    )
                }
                mcp_adapter::DOCUMENTS_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_documents_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::REVIEW_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_review_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::RECONCILIATION_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_reconciliation_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::WORKFLOW_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_workflow_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::AUDIT_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_audit_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::TAX_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_tax_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::ONTOLOGY_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ontology_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::XERO_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_xero_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::EVIDENCE_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_evidence_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::FOCUS_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_focus_tool(global_raw_service(), &arguments)
                }
                mcp_adapter::BUDGET_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_budget_tool(&arguments)
                }
                mcp_adapter::GCP_BILLING_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_gcp_billing_tool(&arguments)
                }
                mcp_adapter::VALIDATE_PROCESS_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_validate_process_tool(&arguments)
                }
                "l3dg3rr_list_accounts" => mcp_adapter::handle_list_accounts(global_raw_service()),
                "l3dg3rr_get_pipeline_status" => {
                    let docling_ready =
                        b00t_iface::docling::DoclingProcessSurface::new().is_ready();
                    mcp_adapter::handle_pipeline_status(true, true, docling_ready, Vec::new())
                }
                "proxy_docling_ingest_pdf" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ingest_pdf(
                        global_raw_service(),
                        &arguments,
                        Some(format!("mcp-call-{id}")),
                    )
                }
                "proxy_rustledger_ingest_statement_rows" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ingest_statement_rows(
                        global_raw_service(),
                        &arguments,
                        Some(format!("mcp-call-{id}")),
                    )
                }
                "l3dg3rr_get_raw_context" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_get_raw_context(global_raw_service(), &arguments)
                }
                "l3dg3rr_ontology_query_path" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ontology_query_path(global_raw_service(), &arguments)
                }
                "l3dg3rr_ontology_export_snapshot" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ontology_export_snapshot(global_raw_service(), &arguments)
                }
                "l3dg3rr_validate_reconciliation" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_reconciliation(
                        global_raw_service(),
                        "validate",
                        &arguments,
                    )
                }
                "l3dg3rr_reconcile_postings" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_reconciliation(
                        global_raw_service(),
                        "reconcile",
                        &arguments,
                    )
                }
                "l3dg3rr_commit_guarded" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_reconciliation(global_raw_service(), "commit", &arguments)
                }
                "l3dg3rr_hsm_transition" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_hsm(global_raw_service(), "transition", &arguments)
                }
                "l3dg3rr_hsm_status" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_hsm(global_raw_service(), "status", &arguments)
                }
                "l3dg3rr_hsm_resume" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::dispatch_hsm(global_raw_service(), "resume", &arguments)
                }
                "l3dg3rr_event_history" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_event_history(global_raw_service(), &arguments)
                }
                "l3dg3rr_event_replay" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_event_replay(global_raw_service(), &arguments)
                }
                "l3dg3rr_tax_assist" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_tax_assist(global_raw_service(), &arguments)
                }
                "l3dg3rr_tax_evidence_chain" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_tax_evidence_chain(global_raw_service(), &arguments)
                }
                "l3dg3rr_tax_ambiguity_review" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_tax_ambiguity_review(global_raw_service(), &arguments)
                }
                "l3dg3rr_classify_ingested" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_classify_ingested(global_raw_service(), &arguments)
                }
                "l3dg3rr_query_flags" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_query_flags(global_raw_service(), &arguments)
                }
                "l3dg3rr_query_audit_log" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_query_audit_log(global_raw_service(), &arguments)
                }
                "l3dg3rr_classify_transaction" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_classify_transaction(global_raw_service(), &arguments)
                }
                "l3dg3rr_reconcile_excel_classification" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_reconcile_excel_classification(
                        global_raw_service(),
                        &arguments,
                    )
                }
                "l3dg3rr_get_schedule_summary" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_get_schedule_summary(global_raw_service(), &arguments)
                }
                "l3dg3rr_export_cpa_workbook" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_export_cpa_workbook(global_raw_service(), &arguments)
                }
                "l3dg3rr_ontology_upsert_entities" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ontology_upsert_entities(global_raw_service(), &arguments)
                }
                "l3dg3rr_ontology_upsert_edges" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_ontology_upsert_edges(global_raw_service(), &arguments)
                }
                "l3dg3rr_plugin_info" => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_workflow_tool(
                        global_raw_service(),
                        &json!({ "action": "plugin_info", "subcommand": arguments.get("subcommand").cloned().unwrap_or(Value::String("check".to_string())) }),
                    )
                }
                _ => {
                    #[cfg(feature = "b00t")]
                    {
                        // Registry is accessed internally by handle_external_tool
                        // via mcp_adapter's GLOBAL_PROVIDER_REGISTRY.
                        let ext_args = params.get("arguments").cloned().unwrap_or(Value::Null);
                        mcp_adapter::handle_external_tool(tool_name, &ext_args)
                    }
                    #[cfg(not(feature = "b00t"))]
                    {
                        mcp_adapter::unknown_tool_result(tool_name)
                    }
                }
            };

            // Fire a `tool_called` project event for every successful tools/call.
            // `isError` in the result content indicates dispatch-level failure.
            let success = result.get("isError").and_then(|v| v.as_bool()) != Some(true);
            global_raw_service().fire_tool_event(tool_name, "", success);

            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
        _ => Some(mcp_adapter::protocol_method_not_found(id, method)),
    }
}

/// Build the service and leak a raw reference for the adapter path.
fn build_service() -> &'static ledgerr_mcp::TurboLedgerService {
    let manifest = std::env::var("LEDGERR_MCP_MANIFEST").unwrap_or_else(|_| {
        "[session]\nworkbook_path=\"tax-ledger.xlsx\"\nactive_year=2023\n\n[accounts]\nWF-BH-CHK = { institution = \"Wells Fargo\", type = \"checking\", currency = \"USD\" }\n".to_string()
    });
    let raw = Box::new(
        ledgerr_mcp::TurboLedgerService::from_manifest_str(&manifest)
            .expect("default manifest must parse"),
    );
    Box::leak(raw)
}

fn global_raw_service() -> &'static ledgerr_mcp::TurboLedgerService {
    static SERVICE: OnceLock<&'static ledgerr_mcp::TurboLedgerService> = OnceLock::new();
    *SERVICE.get_or_init(build_service)
}
