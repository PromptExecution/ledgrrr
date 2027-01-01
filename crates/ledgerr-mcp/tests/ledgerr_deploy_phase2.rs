//! Phase 2 proof test — the ledgerr gateway enforces the EXACT agent-id /
//! domain shapes Phase 1 (infrastructure `containers/bicep-ops/`, commit
//! `8e8609ec`) established.
//!
//! Phase 1 substrate (delivered):
//! - mates = agent-id-shaped ids: `bicep-ops-mate` (bearer, domain bicep),
//!   `peer-witness-mate` (domain bicep), `terraform-mate` (domain terraform —
//!   out-of-domain for bicep).
//! - domain = closed enum (`"bicep"`, `"terraform"`).
//! - chain-of-trust records carry actor + peer + seq linkage.
//!
//! This test drives the REAL `LedgrrAgtGateway` (ring gate + YAML policy) and
//! the REAL `deploy_tool::dispatch` (domain separation + witness policy +
//! hash-chained ledger) — no mocks, no stubs. It mirrors Phase 1 test §8a/§8b:
//!
//! (a) `terraform-mate` attempting a bicep-domain `ledgerr_deploy` → DENIED
//!     (domain separation — §8a mirror);
//! (b) `bicep-ops-mate` `ledgerr_deploy` with NO peer witness → DENIED
//!     (witness-required — §8b mirror);
//! (c) `bicep-ops-mate` `ledgerr_deploy` WITH `peer-witness-mate` as witness
//!     → ALLOWED (in-domain, witnessed);
//! (d) the decisions are recorded (chain of trust — seq linkage + valid chain);
//! (e) bonus — ring enforcement: an unpromoted Standard-ring agent is denied
//!     at the gateway (`ledgerr_deploy` is an Admin-only capability).

use ledgerr_mcp::deploy_tool::{self, DeployState};
use msft_agent_gov_ledgrrr::LedgrrAgtGateway;
use serde_json::{json, Value};

/// Parse the MCP text envelope into the inner JSON payload.
fn payload(resp: &Value) -> Value {
    let text = resp["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("response has no text content: {resp}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("text payload not JSON ({e}): {text}"))
}

#[test]
fn gateway_enforces_phase1_mate_policy() {
    // ── Provisioning: Phase 1 mate roster via the host's env surface ──
    let roster = "bicep-ops-mate=bicep,peer-witness-mate=bicep,terraform-mate=terraform";
    std::env::set_var("LEDGERR_DEPLOY_DOMAINS", roster);
    let ledger_path = std::env::temp_dir().join(format!(
        "ledgerr-deploy-phase2-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&ledger_path);
    std::env::set_var("LEDGERR_DEPLOY_LEDGER", &ledger_path);

    let state = DeployState::from_env().expect("deploy state must build from the roster env");
    assert_eq!(state.registry.agent_ids().len(), 3);

    let gw = LedgrrAgtGateway::new("phase2-proof-gateway").expect("gateway init");

    // Register the Phase 1 mates as gateway agents; the two deploy-authority
    // bearers are operator-promoted to Admin (the capability_bridge flow:
    // register at Standard, promote out-of-band). peer-witness-mate stays
    // Standard — a witness needs presence, not deploy authority.
    for mate in ["bicep-ops-mate", "peer-witness-mate", "terraform-mate"] {
        gw.register_agent(mate);
    }
    gw.promote_to_admin("bicep-ops-mate").expect("promote bicep-ops-mate");
    gw.promote_to_admin("terraform-mate").expect("promote terraform-mate");

    // ── (a) terraform-mate → bicep domain: DENIED (domain separation, §8a) ──
    let resp_a = deploy_tool::dispatch(
        Some("terraform-mate"),
        &json!({
            "action": "authorize",
            "actor": "terraform-mate",
            "domain": "bicep",
            "target": "rg-bicep-ops-prod",
            "witness": "peer-witness-mate",
        }),
        &gw,
        &state,
    );
    let pa = payload(&resp_a);
    assert_eq!(pa["authorized"], false, "(a) must be denied: {pa}");
    assert_eq!(pa["reason"], "bearer_domain_mismatch", "(a) {pa}");
    assert_eq!(resp_a["isError"], true);

    // ── (b) bicep-ops-mate, NO witness: DENIED (witness required, §8b) ──
    let resp_b = deploy_tool::dispatch(
        Some("bicep-ops-mate"),
        &json!({
            "action": "authorize",
            "actor": "bicep-ops-mate",
            "domain": "bicep",
            "target": "rg-bicep-ops-prod",
        }),
        &gw,
        &state,
    );
    let pb = payload(&resp_b);
    assert_eq!(pb["authorized"], false, "(b) must be denied: {pb}");
    assert_eq!(pb["reason"], "witness_required", "(b) {pb}");

    // ── (c) bicep-ops-mate WITH peer-witness-mate: ALLOWED ──
    let resp_c = deploy_tool::dispatch(
        Some("bicep-ops-mate"),
        &json!({
            "action": "authorize",
            "actor": "bicep-ops-mate",
            "domain": "bicep",
            "target": "rg-bicep-ops-prod",
            "witness": "peer-witness-mate",
        }),
        &gw,
        &state,
    );
    let pc = payload(&resp_c);
    assert_eq!(pc["authorized"], true, "(c) must be allowed: {pc}");
    assert_eq!(pc["reason"], "witnessed_in_domain", "(c) {pc}");
    assert_eq!(resp_c["isError"], false);
    // Sprint 2: the authorization surface records; cloud mutation happens
    // only via owner-granted execute of operator-provisioned plans. The
    // response states that boundary explicitly and carries no cloud-action
    // artifact. (Phase 2 asserted "no cloud mutation" — sprint 2 made the
    // governed-execution path real, so the note names the grant instead.)
    assert!(pc["note"]
        .as_str()
        .unwrap_or("")
        .contains("owner-granted execute"));

    // ── (d) decisions recorded — chain of trust ──
    let resp_d = deploy_tool::dispatch(
        Some("bicep-ops-mate"),
        &json!({ "action": "query_ledger", "limit": 10 }),
        &gw,
        &state,
    );
    let pd = payload(&resp_d);
    assert_eq!(pd["chain_valid"], true, "(d) ledger chain must verify: {pd}");
    assert_eq!(pd["total"], 3, "(d) three decisions recorded: {pd}");
    let records = pd["records"].as_array().expect("records array");
    // seq linkage: 1, 2, 3 — each record chains to the previous hash.
    assert_eq!(records[0]["seq"], 1);
    assert_eq!(records[1]["seq"], 2);
    assert_eq!(records[2]["seq"], 3);
    assert_eq!(records[1]["prev_hash"], records[0]["hash"], "seq linkage");
    assert_eq!(records[2]["prev_hash"], records[1]["hash"], "seq linkage");
    // Actor + peer + closed-enum decision per record (Phase 1 record shape).
    assert_eq!(records[0]["actor"], "terraform-mate");
    assert_eq!(records[0]["decision"], "denied");
    assert_eq!(records[0]["domain"], "bicep");
    assert_eq!(records[2]["actor"], "bicep-ops-mate");
    assert_eq!(records[2]["peer"], "peer-witness-mate");
    assert_eq!(records[2]["decision"], "allowed");
    // Low-cardinality guard: the deploy target never appears in the ledger.
    let ledger_dump = serde_json::to_string(records).unwrap();
    assert!(
        !ledger_dump.contains("rg-bicep-ops-prod"),
        "raw target must NOT be recorded in the ledger"
    );
    // Write-through artifact exists and mirrors the in-memory chain.
    assert!(ledger_path.exists(), "ledger JSONL write-through");
    let lines = std::fs::read_to_string(&ledger_path).unwrap();
    assert_eq!(lines.lines().count(), 3, "three JSONL records");

    // ── (e) ring enforcement: Standard-ring agent denied at the gateway ──
    // `ledgerr_deploy` is Admin-only (capability_bridge + rings + the
    // `ledgerr-deploy-admin-only` YAML rule). An unpromoted Standard agent —
    // even one WITH a valid in-domain witness — is denied by the ring gate
    // before any domain policy is consulted.
    gw.register_agent("unpromoted-mate"); // Standard ring, not promoted
    let resp_e = deploy_tool::dispatch(
        Some("unpromoted-mate"),
        &json!({
            "action": "authorize",
            "actor": "unpromoted-mate",
            "domain": "bicep",
            "target": "rg-x",
            "witness": "peer-witness-mate",
        }),
        &gw,
        &state,
    );
    let pe = payload(&resp_e);
    assert_eq!(pe["authorized"], false, "(e) Standard ring must be denied: {pe}");
    assert_eq!(pe["reason"], "gateway_denied", "(e) {pe}");

    // ── (f) anti-spoofing: caller identity ≠ bearer is denied ──
    let resp_f = deploy_tool::dispatch(
        Some("peer-witness-mate"),
        &json!({
            "action": "authorize",
            "actor": "bicep-ops-mate",
            "domain": "bicep",
            "target": "rg-x",
            "witness": "peer-witness-mate",
        }),
        &gw,
        &state,
    );
    let pf = payload(&resp_f);
    assert_eq!(pf["authorized"], false, "(f) spoofed bearer must be denied: {pf}");
    assert_eq!(pf["reason"], "identity_mismatch", "(f) {pf}");

    // Final chain state: 5 records, all chained, chain verifies.
    assert_eq!(state.ledger.len(), 5);
    assert!(state.ledger.verify_chain());

    std::env::remove_var("LEDGERR_DEPLOY_DOMAINS");
    std::env::remove_var("LEDGERR_DEPLOY_LEDGER");
    let _ = std::fs::remove_file(&ledger_path);
}
