//! Ledgrrr-specific AGT policy — maps ring-gated published MCP tools onto the
//! AGT policy engine's YAML rule format.
//!
//! Action dot-notation: `{tool_name}.{action}` — e.g. `ledgerr_documents.ingest_pdf`.
//! Patterns use the same underscore-joined tool names so namespace scoping matches.
//!
//! Note: `ledgerr_schema` and `ledgerr_manifest` are in `CORE_TOOL_FAMILIES`
//! (rings.rs) — always visible, outside the ring model. They are intentionally
//! excluded from PUBLISHED_TOOL_NAMES here. The mutating schema actions
//! (`register_kind`/`remove_kind`) are gated at the policy level below.

/// Ring-gated top-level capability families published by ledgrrr.
/// Does NOT include `ledgerr_schema`/`ledgerr_manifest` (those are CORE — always visible).
pub const PUBLISHED_TOOL_NAMES: &[&str] = &[
    "ledgerr_documents",
    "ledgerr_review",
    "ledgerr_reconciliation",
    "ledgerr_workflow",
    "ledgerr_audit",
    "ledgerr_tax",
    "ledgerr_ontology",
    "ledgerr_xero",
    "ledgerr_evidence",
    "ledgerr_focus",
    "ledgerr_gcp_billing",
    "ledgerr_budget",
    "ledgerr_scope",
    // Phase 2 — deploy authorization + chain-of-trust recording. Admin-ring
    // capability (see `capability_bridge::ring_for_offer` and the
    // `ledgerr-deploy-admin-only` deny rule below): only `Ring::Admin` agents
    // pass `check_tool_call` for this family; Standard/Restricted are denied
    // by the YAML policy because they do not get the Admin bypass.
    "ledgerr_deploy",
];

/// Capabilities advertised in the DID document for this agent.
pub const LEDGERR_CAPABILITIES: &[&str] = &[
    "ledgerr_documents.*",
    "ledgerr_review.*",
    "ledgerr_reconciliation.read",
    "ledgerr_workflow.read",
    "ledgerr_audit.read",
    "ledgerr_tax.read",
    "ledgerr_ontology.*",
    "ledgerr_evidence.*",
    "ledgerr_focus.*",
    "ledgerr_gcp_billing.query_last_run",
    "ledgerr_gcp_billing.dry_run_map_row",
    "ledgerr_budget.reconcile",
    "ledgerr_deploy.*",
];

/// YAML policy applied to every `AgentMeshClient` created by this crate.
///
/// Action format: `{tool_name}.{action}` where tool_name uses underscores,
/// matching the `format!("{}.{}", tool, action)` in `check_tool_call`.
///
/// Rules evaluated in priority order (highest first):
/// 1. Block shell/system access (priority 100)
/// 2. Admin-only deploy authorization (priority 95)
/// 3. Require approval for commit/reverse operations (priority 90)
/// 4. Rate-limit ingest operations to 120/min (priority 80)
/// 5. Rate-limit Xero to 30/min (priority 75)
/// 6. Allow all read + safe write operations (priority 50)
pub const LEDGERR_POLICY_YAML: &str = r#"
version: "1.0"
agent: ledgerr-mcp-server
policies:
  - name: block-shell
    type: capability
    priority: 100
    denied_actions:
      - "shell:*"
      - "system:*"
      - "os:*"

  # Phase 2 — `ledgerr_deploy` is an Admin-ring capability (see
  # capability_bridge::ring_for_offer). `check_tool_call` bypasses this YAML
  # entirely for Ring::Admin agents, so this rule only bites Standard /
  # Restricted callers: they are denied instead of falling through to
  # allow-all-ledgerr-ops (the engine's default for unmatched actions is
  # Allow). MUST stay above allow-all-ledgerr-ops in list order — the engine
  # evaluates rules in declaration order, not priority order.
  - name: ledgerr-deploy-admin-only
    type: capability
    priority: 95
    denied_actions:
      - "ledgerr_deploy.*"

  - name: commit-approval-gate
    type: approval
    priority: 90
    actions:
      - "ledgerr_reconciliation.commit*"
      - "ledgerr_reconciliation.reverse*"
      - "ledgerr_workflow.commit*"
      - "ledgerr_workflow.approve*"
      - "ledgerr_budget.reconcile*"
      - "ledgerr_schema.register_kind"
      - "ledgerr_schema.remove_kind"
    min_approvals: 1

  - name: ingest-rate-limit
    type: rate_limit
    priority: 80
    actions:
      - "ledgerr_documents.ingest_pdf"
      - "ledgerr_documents.ingest_rows"
    max_calls: 120
    window: "60s"

  - name: xero-rate-limit
    type: rate_limit
    priority: 75
    actions:
      - "ledgerr_xero.*"
    max_calls: 30
    window: "60s"

  - name: allow-all-ledgerr-ops
    type: capability
    priority: 50
    allowed_actions:
      - "ledgerr_documents.*"
      - "ledgerr_review.*"
      - "ledgerr_audit.*"
      - "ledgerr_tax.*"
      - "ledgerr_ontology.*"
      - "ledgerr_evidence.*"
      - "ledgerr_focus.*"
      - "ledgerr_xero.*"
      - "ledgerr_workflow.*"
      - "ledgerr_reconciliation.*"
      - "ledgerr_budget.*"
      - "ledgerr_gcp_billing.*"
      - "ledgerr_scope.*"
"#;
