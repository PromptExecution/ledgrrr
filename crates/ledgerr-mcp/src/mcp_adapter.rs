//! MCP adapter — direct TurboLedgerService dispatch.
//!
//! Each MCP tool call goes directly through `&TurboLedgerService` method
//! calls. Gated behind the `legacy` feature flag, which is on by default.
//!
//! ──ℹ── Historical note ──ℹ──
//! An actor/gate channel-based dispatch system (actor.rs/gate.rs) was
//! built alongside this module but never wired into any of its handlers;
//! it was retired (gh#119) rather than finished, since direct dispatch
//! here already works and channel-based dispatch would have needed its
//! own regression-risk migration plan to adopt safely.

use std::collections::BTreeMap;
use std::path::PathBuf;
#[cfg(feature = "b00t")]
use std::sync::OnceLock;

use ledger_core::ingest::{deterministic_tx_id, TransactionInput};
#[cfg(feature = "b00t")]
use ledgerr_mcp_core::ToolDescriptor;
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    contract::{
        self, ApplyMappingBulkRequest, AuditArgs, BatchClassifyRequest, BatchItemStatus,
        BatchResolveFlagsRequest, DocumentsArgs, EvidenceArgs, OntologyArgs, ReconciliationArgs,
        ReviewArgs, TaxArgs, WorkflowArgs,
    },
    ClassifyIngestedRequest, ClassifyTransactionRequest, DocumentInventoryRequest,
    DocumentQueueStatusRequest, EventHistoryFilter, ExportCpaWorkbookRequest, FetchQueueRequest,
    FlagStatusRequest, GetRawContextRequest, GetScheduleSummaryRequest, HsmResumeRequest,
    HsmStatusRequest, HsmTransitionRequest, RegisterHookRequest, IngestPdfRequest, IngestStatementRowsRequest,
    ListAccountsRequest, OntologyExportSnapshotRequest, OntologyQueryPathRequest,
    OntologyUpsertEdgesRequest, OntologyUpsertEntitiesRequest, QueryAuditLogRequest,
    QueryFlagsRequest, QueryTransactionsRequest, QueueItemType, QueueStatus,
    ReconcileExcelClassificationRequest, ReconciliationStageRequest, ReplayLifecycleRequest,
    RunRhaiRuleRequest, SampleTxRequest, ScheduleKindRequest, TaxAmbiguityReviewRequest,
    TaxAssistRequest, TaxEvidenceChainRequest, ToolError, TurboLedgerService, TurboLedgerTools,
};

// Global provider registry — set once at startup by the server binary.
// Feature-gated because the registry type comes from ledgerr-mcp-core (b00t feature).
#[cfg(feature = "b00t")]
static GLOBAL_PROVIDER_REGISTRY: OnceLock<ledgerr_mcp_core::McpProviderRegistry> = OnceLock::new();

/// Register the global provider registry for external tool dispatch.
/// Called once at startup by the server binary.
#[cfg(feature = "b00t")]
pub fn set_global_provider_registry(registry: ledgerr_mcp_core::McpProviderRegistry) {
    let _ = GLOBAL_PROVIDER_REGISTRY.set(registry);
}

/// Return all external provider tool descriptors for inclusion in tools/list.
#[cfg(feature = "b00t")]
fn external_tool_descriptors() -> Vec<Value> {
    let Some(registry) = GLOBAL_PROVIDER_REGISTRY.get() else {
        return Vec::new();
    };
    registry
        .all_tool_descriptors()
        .into_iter()
        .map(|td: ToolDescriptor| json!({ "name": td.name, "inputSchema": td.input_schema }))
        .collect()
}

#[cfg(not(feature = "b00t"))]
fn external_tool_descriptors() -> Vec<Value> {
    Vec::new()
}

// Public re-exports are always available (they're just constants).
pub use crate::contract::{
    AUDIT_TOOL, BUDGET_TOOL, DEPLOY_TOOL, DOCUMENTS_TOOL, EVIDENCE_TOOL, FOCUS_TOOL,
    GCP_BILLING_TOOL, MANIFEST_TOOL, ONTOLOGY_TOOL, RECONCILIATION_TOOL, REVIEW_TOOL, SCHEMA_TOOL,
    SCOPE_TOOL, TAX_TOOL, VALIDATE_PROCESS_TOOL, WORKFLOW_TOOL, XERO_TOOL,
};

// ── Default dispatch ──────────────────────────────────────────────────────────
// These always-compiled functions provide the core dispatch surface.  When the
// `legacy` feature is active they are joined by the original direct-dispatch
// functions (tool_names, tool_names_for, tool_input_schema, handle_*_tool, etc.)
// which are compiled alongside these.

/// Non-legacy tool descriptors: returns built-in + external provider tools.
pub fn tool_descriptors() -> Vec<Value> {
    let mut tools: Vec<Value> = BUILTIN_TOOL_NAMES
        .iter()
        .map(|name| {
            let mut schema = builtin_tool_input_schema(name);
            // Strip $schema — opencode's strict parser rejects it in inputSchema
            if let Some(obj) = schema.as_object_mut() {
                obj.remove("$schema");
                // Ensure type: object at top level for validators that require it
                if !obj.contains_key("type") {
                    obj.insert("type".to_string(), json!("object"));
                }
            }
            json!({ "name": name, "description": builtin_tool_description(name), "inputSchema": schema })
        })
        .collect();
    let ext_tools = external_tool_descriptors();
    for ext in ext_tools {
        let ext_name = ext["name"].as_str().unwrap_or("");
        if !tools.iter().any(|t| t["name"].as_str() == Some(ext_name)) {
            tools.push(ext);
        }
    }
    tools
}

/// Filter a full `tool_descriptors()`-style list down to what's visible for
/// `ring`, per issue #222's progressive tool-discovery design
/// (`docs/progressive-tool-scoping-design.md`).
///
/// `ring = None` means "no `LEDGERR_MCP_RING` configured" — returns `tools`
/// unchanged, preserving the server's original behavior exactly (every
/// caller sees every tool). This is the default; ring filtering is opt-in.
///
/// `Ring::Admin` also returns `tools` unchanged — Admin sees everything,
/// matching `RingEnforcer::check_access`'s implicit-allow-everything rule
/// for that ring.
///
/// For `Standard` / `Restricted` / `Sandboxed`, a tool is visible if its
/// name is in `msft_agent_gov_ledgrrr::rings::CORE_TOOL_FAMILIES` (always
/// visible, any ring), in `ring_visible_tool_families(ring)`, or is an
/// external provider tool (name does not start with `ledgerr_`) shown to
/// Standard+ rings (issue #230 decision: Standard agents are trusted to see
/// b00t-registered operational tools; Restricted and Sandboxed do not).
///
/// This function only affects what `tools/list` reports; it does not gate
/// `tools/call` dispatch, which is unchanged by this increment.
pub fn filter_tools_for_ring(
    tools: Vec<Value>,
    ring: Option<msft_agent_gov_ledgrrr::Ring>,
) -> Vec<Value> {
    use msft_agent_gov_ledgrrr::{rings, Ring};

    let Some(ring) = ring else {
        return tools;
    };
    if ring == Ring::Admin {
        return tools;
    }

    let visible = rings::ring_visible_tool_families(ring);
    let standard_or_above = ring == Ring::Standard;
    tools
        .into_iter()
        .filter(|t| {
            let name = t["name"].as_str().unwrap_or("");
            let is_core = rings::CORE_TOOL_FAMILIES.contains(&name);
            let is_ring_visible = visible.contains(name);
            // External providers: non-ledgerr_ tools visible to Standard+
            let is_external = !name.starts_with("ledgerr_") && standard_or_above;
            is_core || is_ring_visible || is_external
        })
        .collect()
}

pub fn handle_focus_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    use crate::contract::parse_focus;
    use crate::event_bus::ProjectEvent;
    use crate::focus_tool::{self, FocusToolInput, FocusToolRecord};

    let request = match parse_focus(arguments) {
        Ok(r) => r,
        Err(err) => return error_envelope(&err),
    };

    match request {
        crate::contract::FocusArgs::AppendFocusRecord {
            billing_account_id,
            service_name,
            billed_cost,
            effective_cost,
            experiment_id,
            variant,
            agent_id,
        } => {
            let record = FocusToolRecord {
                billing_account_id,
                service_name,
                billed_cost,
                effective_cost,
                experiment_id: experiment_id.clone(),
                variant: variant.clone(),
                agent_id: agent_id.clone(),
            };
            let input = FocusToolInput {
                action: "append_focus_record".into(),
                records: vec![record],
                experiment_id: experiment_id.clone(),
                personality: None,
            };
            match focus_tool::handle_focus_tool(input) {
                Ok(output) => json!({
                    "content": [text_content(json!(output))],
                    "isError": false
                }),
                Err(err) => error_envelope(&ToolError::Internal(err)),
            }
        }
        crate::contract::FocusArgs::QueryFocusSummary => {
            let input = FocusToolInput {
                action: "query_focus_summary".into(),
                records: vec![],
                experiment_id: None,
                personality: None,
            };
            match focus_tool::handle_focus_tool(input) {
                Ok(output) => json!({ "content": [text_content(json!(output))], "isError": false }),
                Err(err) => error_envelope(&ToolError::Internal(err)),
            }
        }
        crate::contract::FocusArgs::ComputeFocusDelta {
            experiment_id,
            control_billed,
            treatment_billed,
        } => {
            let input = FocusToolInput {
                action: "compute_focus_delta".into(),
                records: vec![
                    FocusToolRecord {
                        billing_account_id: "ledgrrr".into(),
                        service_name: "experiment-eval".into(),
                        billed_cost: control_billed,
                        effective_cost: control_billed * 0.85,
                        experiment_id: Some(experiment_id.clone()),
                        variant: Some("control".into()),
                        agent_id: None,
                    },
                    FocusToolRecord {
                        billing_account_id: "ledgrrr".into(),
                        service_name: "experiment-eval".into(),
                        billed_cost: treatment_billed,
                        effective_cost: treatment_billed * 0.85,
                        experiment_id: Some(experiment_id.clone()),
                        variant: Some("treatment".into()),
                        agent_id: None,
                    },
                ],
                experiment_id: Some(experiment_id),
                personality: None,
            };
            match focus_tool::handle_focus_tool(input) {
                Ok(output) => json!({ "content": [text_content(json!(output))], "isError": false }),
                Err(err) => error_envelope(&ToolError::Internal(err)),
            }
        }
        crate::contract::FocusArgs::ExperimentScore {
            experiment_id,
            personality,
            variant: _variant,
        } => {
            let input = FocusToolInput {
                action: "experiment_score".into(),
                records: vec![],
                experiment_id: Some(experiment_id),
                personality,
            };
            match focus_tool::handle_focus_tool(input) {
                Ok(output) => json!({ "content": [text_content(json!(output))], "isError": false }),
                Err(err) => error_envelope(&ToolError::Internal(err)),
            }
        }
        crate::contract::FocusArgs::AuditCrypto {
            feed,
            register,
            policy,
            as_of,
        } => match focus_tool::audit_crypto(&feed, &register, policy.as_deref(), &as_of) {
            Ok(report) => {
                for asset in &report.assets {
                    service
                        .project_event_bus
                        .fire(&ProjectEvent::crypto_verdict(
                            &asset.id,
                            &asset.product,
                            asset.assessment.verdict.as_str(),
                            &as_of,
                        ));
                }
                focus_reply(Ok(focus_tool::audit_summary("audit_crypto", &report)))
            }
            Err(err) => focus_reply(Err(err)),
        },
        crate::contract::FocusArgs::IngestFocusFeed { feeds, format, allow_loss } => focus_reply(
            focus_tool::ingest_focus_feed(&feeds, format, allow_loss).map(|summary| {
                service.project_event_bus.fire(&ProjectEvent::spend_ingested(
                    summary.rows,
                    summary.added,
                    summary.replaced,
                    summary.periods.len(),
                ));
                json!(summary)
            }),
        ),
        crate::contract::FocusArgs::RecordUsage {
            record_id,
            billing_account_id,
            provider,
            service_name,
            sku_id,
            billed_cost,
            effective_cost,
            currency,
            quantity,
            unit,
            period_start,
            period_end,
            charge_category,
            tags,
            decision_id,
        } => {
            let record = ledgerr_spend::UsageRecord {
                record_id,
                billing_account_id,
                provider,
                service_name,
                sku_id,
                billed_cost,
                effective_cost,
                currency,
                quantity,
                unit,
                period_start,
                period_end,
                charge_category,
                tags,
                decision_id,
            };
            focus_reply(
                focus_tool::record_usage(&record)
                    .map(|outcome| json!({"record_id": record.record_id, "outcome": outcome})),
            )
        }
        crate::contract::FocusArgs::SpendStatus {
            register,
            policy,
            kpis,
            as_of,
            group_by,
            dry_run,
        } => focus_reply(
            focus_tool::spend_status(
                &register,
                policy.as_deref(),
                kpis.as_deref(),
                &as_of,
                group_by.as_deref(),
                dry_run,
            )
            .map(|report| {
                let changed: Value = report
                    .changes
                    .iter()
                    .map(|change| {
                        let event = ProjectEvent::kpi_status(change);
                        service.project_event_bus.fire(&event);
                        json!({
                            "kpi": change.now.id,
                            "before": change.before.map(|state| state.as_str()),
                            "status": change.now.status.as_str(),
                        })
                    })
                    .collect();
                let mut reply = focus_tool::audit_summary("spend_status", &report.audit);
                if let Some(fields) = reply.as_object_mut() {
                    fields.insert("kpis".into(), json!(report.kpis));
                    fields.insert("totals".into(), json!(report.totals));
                    fields.insert("changed".into(), changed);
                    fields.insert("later_charges".into(), json!(report.later_charges));
                }
                reply
            }),
        ),
        crate::contract::FocusArgs::KpiHistory { id } => focus_reply(
            focus_tool::kpi_history(id.as_deref()).map(|history| json!({ "history": history })),
        ),
    }
}

fn focus_reply(result: Result<Value, String>) -> Value {
    match result {
        Ok(value) => json!({ "content": [text_content(value)], "isError": false }),
        Err(err) => error_envelope(&ToolError::InvalidInput(err)),
    }
}

/// Handler for `ledgerr_manifest` — returns the full canonical viz-manifest.
pub fn handle_manifest_tool(_arguments: &Value) -> Value {
    let map = ledger_core::iso_objects::canonical_viz_dsl_map();
    let entries: Vec<Value> = map
        .into_iter()
        .map(|(type_id, source)| json!({ "type_id": type_id, "rhai_dsl": source }))
        .collect();
    json!({
        "content": [text_content(json!({
            "manifest": entries,
            "count": entries.len(),
        }))],
        "isError": false,
    })
}

/// Handler for `ledgerr_budget` — GPU-training cloud budget reconciliation
/// across AWS, GCP, Azure, and HuggingFace Jobs.
///
/// `ReconcileRunner::run` is async (each provider shells out via
/// `tokio::process::Command`); this MCP server's request loop is
/// synchronous (see `bin/ledgerr-mcp-server.rs`), so this handler drives it
/// to completion on a scratch current-thread runtime rather than requiring
/// the whole server to become async for one tool.
pub fn handle_budget_tool(arguments: &Value) -> Value {
    use crate::contract::{parse_budget, BudgetArgs};
    use ledgerr_cloud::ReconcileRunner;

    let request = match parse_budget(arguments) {
        Ok(r) => r,
        Err(err) => return error_envelope(&err),
    };

    match request {
        BudgetArgs::Reconcile => {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    return error_envelope(&ToolError::Internal(format!(
                        "failed to start budget-reconcile runtime: {e}"
                    )))
                }
            };
            let report =
                runtime.block_on(async { ReconcileRunner::default_providers().run().await });
            json!({
                "content": [text_content(json!(report))],
                "isError": false
            })
        }
    }
}

/// Handler for `ledgerr_gcp_billing` — GCP BigQuery Billing Export
/// (FOCUS-conformant) ingestion into `ledgerr_focus::CostAndUsageRow`.
///
/// `BigQueryFocusSource::query_rows` is async (it shells out to the `bq`
/// CLI via `tokio::process::Command`, same convention as
/// `handle_budget_tool`'s `ReconcileRunner`); this handler drives it to
/// completion on a scratch current-thread runtime for the same reason
/// `handle_budget_tool` does — see that function's doc comment.
///
/// `ingest_since` and `query_last_run` locate the billing export table via
/// the `GCP_BILLING_PROJECT_ID`, `GCP_BILLING_DATASET`, and
/// `GCP_BILLING_TABLE` environment variables (no live export exists yet —
/// see `ledgerr_gcp_billing`'s crate docs — so a missing `bq` binary or
/// unset export surfaces as a normal `isError: true` envelope, not a
/// panic). `dry_run_map_row` needs none of them, since it only exercises
/// `map_row_to_focus` on an inline row and never queries BigQuery.
pub fn handle_gcp_billing_tool(arguments: &Value) -> Value {
    use crate::contract::{parse_gcp_billing, GcpBillingArgs};
    use ledgerr_gcp_billing::map_row_to_focus;

    let request = match parse_gcp_billing(arguments) {
        Ok(r) => r,
        Err(err) => return error_envelope(&err),
    };

    match request {
        GcpBillingArgs::IngestSince { since } => {
            let since = match chrono::DateTime::parse_from_rfc3339(&since) {
                Ok(dt) => dt.with_timezone(&chrono::Utc),
                Err(e) => {
                    return error_envelope(&ToolError::InvalidInput(format!(
                        "invalid RFC 3339 'since' timestamp '{since}': {e}"
                    )))
                }
            };
            let source = match gcp_billing_source_from_env() {
                Ok(s) => s,
                Err(err) => return error_envelope(&err),
            };

            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    return error_envelope(&ToolError::Internal(format!(
                        "failed to start gcp-billing-ingest runtime: {e}"
                    )))
                }
            };
            let result = match runtime.block_on(async { source.query_rows(since).await }) {
                Ok(r) => r,
                Err(e) => {
                    return error_envelope(&ToolError::Internal(format!("bq query failed: {e}")))
                }
            };

            let mut mapped_rows = Vec::with_capacity(result.rows.len());
            let mut row_errors: Vec<Value> = Vec::new();
            for (row_index, row) in result.rows.iter().enumerate() {
                match map_row_to_focus(row) {
                    Ok(focus_row) => mapped_rows.push(focus_row),
                    Err(e) => row_errors.push(json!({
                        "row_index": row_index,
                        "error": e.to_string(),
                    })),
                }
            }

            // Persist mapped rows to the FOCUS sidecar sink (content-hash
            // deduped). This is the actual ingest — previously rows were
            // counted and discarded.
            let sink = ledgerr_gcp_billing::FocusSink::from_env();
            let (rows_written, rows_deduped) = match sink.append(&mapped_rows) {
                Ok(counts) => counts,
                Err(e) => {
                    return error_envelope(&ToolError::Internal(format!(
                        "FOCUS sink append failed: {e}"
                    )))
                }
            };

            let mut issues: Vec<String> = Vec::new();
            if result.truncated {
                issues.push(
                    "bq result hit the --max_rows cap: window contains more rows than \
                     returned; narrow `since` or raise GCP_BILLING_MAX_ROWS"
                        .to_string(),
                );
            }

            json!({
                "content": [text_content(json!({
                    "rows_queried": result.rows.len(),
                    "rows_mapped": mapped_rows.len(),
                    "rows_written": rows_written,
                    "rows_deduped": rows_deduped,
                    "sink_path": sink.path().display().to_string(),
                    "truncated": result.truncated,
                    "issues": issues,
                    "row_errors": row_errors,
                }))],
                "isError": false
            })
        }
        GcpBillingArgs::QueryLastRun => {
            // No persisted last-run watermark exists yet — see
            // `ledger_core::ledger_ops::BigQueryFocusIngestOp`'s doc comment
            // on idempotency, which explains why a fixed lookback window
            // stands in for one today. Report "never run" rather than
            // fabricating a value.
            json!({
                "content": [text_content(json!({
                    "last_run": Value::Null,
                    "note": "no persisted last-run watermark; each ingest_since call re-queries the window it is given",
                }))],
                "isError": false
            })
        }
        GcpBillingArgs::DryRunMapRow { raw_row_json } => match map_row_to_focus(&raw_row_json) {
            Ok(focus_row) => json!({
                "content": [text_content(json!(focus_row))],
                "isError": false
            }),
            Err(e) => error_envelope(&ToolError::InvalidInput(e.to_string())),
        },
    }
}

fn gcp_billing_source_from_env() -> Result<ledgerr_gcp_billing::BigQueryFocusSource, ToolError> {
    let project_id = std::env::var("GCP_BILLING_PROJECT_ID").map_err(|_| {
        ToolError::InvalidInput(
            "GCP_BILLING_PROJECT_ID environment variable is not set".to_string(),
        )
    })?;
    let dataset = std::env::var("GCP_BILLING_DATASET").map_err(|_| {
        ToolError::InvalidInput("GCP_BILLING_DATASET environment variable is not set".to_string())
    })?;
    let table = std::env::var("GCP_BILLING_TABLE").map_err(|_| {
        ToolError::InvalidInput("GCP_BILLING_TABLE environment variable is not set".to_string())
    })?;
    Ok(ledgerr_gcp_billing::BigQueryFocusSource::new(
        project_id, dataset, table,
    ))
}

/// Validate a SysML-v2 process graph (Turtle) against kr0ki SHACL shapes.
///
/// Expected `arguments`: `{ "graph": "<turtle text>", "format": "turtle" | "json-ld" }`
/// Returns `{ "conformant": bool, "violations": [...] }`.
pub fn handle_validate_process_tool(arguments: &Value) -> Value {
    use crate::validate_process::{validate_process_graph, GraphFormat};

    let graph = match arguments.get("graph").and_then(|v| v.as_str()) {
        Some(g) => g,
        None => {
            return error_envelope(&ToolError::InvalidInput(
                "missing required field: 'graph' (Turtle or JSON-LD string)".into(),
            ))
        }
    };

    let format = match arguments
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("turtle")
    {
        "json-ld" | "jsonld" => GraphFormat::JsonLd,
        _ => GraphFormat::Turtle,
    };

    match validate_process_graph(graph, format) {
        Ok(result) => json!({
            "content": [text_content(serde_json::to_value(&result)
                .unwrap_or(Value::Null))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

/// Hardcoded list of published tool names (always available).
const BUILTIN_TOOL_NAMES: &[&str] = &[
    DOCUMENTS_TOOL,
    REVIEW_TOOL,
    RECONCILIATION_TOOL,
    WORKFLOW_TOOL,
    AUDIT_TOOL,
    TAX_TOOL,
    ONTOLOGY_TOOL,
    XERO_TOOL,
    FOCUS_TOOL,
    EVIDENCE_TOOL,
    SCHEMA_TOOL,
    MANIFEST_TOOL,
    BUDGET_TOOL,
    GCP_BILLING_TOOL,
    SCOPE_TOOL,
    DEPLOY_TOOL,
    VALIDATE_PROCESS_TOOL,
];

fn builtin_tool_input_schema(name: &str) -> Value {
    crate::contract::tool_input_schema(name)
}

fn builtin_tool_description(name: &str) -> &'static str {
    match name {
        DOCUMENTS_TOOL => "Document ingestion, listing, tagging, and pipeline management",
        REVIEW_TOOL => "Transaction classification, rule execution, and flag management",
        RECONCILIATION_TOOL => "Financial reconciliation: validate, reconcile, and commit",
        WORKFLOW_TOOL => "Workflow lifecycle: status, transitions, and plugin info",
        AUDIT_TOOL => "Audit trail: event history, replay, and query",
        TAX_TOOL => "Tax assistance: evidence chains, schedule summaries, and workbook export",
        ONTOLOGY_TOOL => "Ontology graph: query paths, upsert entities/edges, export snapshots",
        XERO_TOOL => "Xero integration: contacts, accounts, invoices, and entity linking",
        EVIDENCE_TOOL => "Evidence provenance: trace transactions and identify gaps",
        BUDGET_TOOL => "GPU-training cloud budget reconciliation: AWS, GCP, Azure, HuggingFace Jobs",
        GCP_BILLING_TOOL => "GCP BigQuery Billing Export (FOCUS-conformant) ingestion into ledgerr_focus::CostAndUsageRow",
        SCOPE_TOOL => "Runtime identity and scope-increase: whoami, request_increase (issue #226)",
        DEPLOY_TOOL => "Deploy authorization + chain-of-trust recording (Phase 2): authorize / query_ledger — never executes cloud mutation",
        VALIDATE_PROCESS_TOOL => "SHACL validation of SysML-v2 process graphs against kr0ki process-model shapes",
        _ => "Ledgerr MCP tool",
    }
}

/// Returns the names of all top-level published tools.
/// When the `legacy` feature is inactive this is derived from `BUILTIN_TOOL_NAMES`.
#[cfg(not(feature = "legacy"))]
pub fn tool_names() -> Vec<String> {
    BUILTIN_TOOL_NAMES.iter().map(|s| s.to_string()).collect()
}

/// Hook for external MCP providers.  Dispatches via the global provider registry.
#[cfg(feature = "b00t")]
pub fn handle_external_tool(tool_name: &str, arguments: &Value) -> Value {
    let Some(reg) = GLOBAL_PROVIDER_REGISTRY.get() else {
        return unknown_tool_result(tool_name);
    };
    match reg.call_tool("", tool_name, arguments.clone()) {
        Ok(result) => json!({
            "content": [text_content(result)],
            "isError": false
        }),
        Err(_) => unknown_tool_result(tool_name),
    }
}

#[cfg(not(feature = "b00t"))]
pub fn handle_external_tool(tool_name: &str, _arguments: &Value) -> Value {
    unknown_tool_result(tool_name)
}

// ── Legacy dispatch (cfg-gated) ───────────────────────────────────────────────
// The functions below are the original direct-dispatch path.  They are kept for
// historical reference and are only compiled when the `legacy` feature is active.

#[cfg(feature = "legacy")]
#[allow(clippy::vec_init_then_push)]
pub fn tool_names() -> Vec<String> {
    let mut features = Vec::new();

    #[cfg(feature = "core")]
    features.push("core");
    #[cfg(feature = "events")]
    features.push("events");
    #[cfg(feature = "reconciliation")]
    features.push("reconciliation");
    #[cfg(feature = "hsm")]
    features.push("hsm");
    #[cfg(feature = "ontology")]
    features.push("ontology");
    #[cfg(feature = "classification")]
    features.push("classification");
    #[cfg(feature = "audit")]
    features.push("audit");
    #[cfg(feature = "tax")]
    features.push("tax");
    #[cfg(feature = "xero")]
    features.push("xero");

    if features.is_empty() {
        features.push("core");
    }

    tool_names_for(&features)
}

pub fn tool_names_for(features: &[&str]) -> Vec<String> {
    let mut tools = Vec::new();

    let want_core = features.is_empty() || features.contains(&"core");
    if want_core {
        tools.extend(BUILTIN_TOOL_NAMES.iter().map(|s| s.to_string()));
    }
    if features.contains(&"classification") {
        tools.push(REVIEW_TOOL.to_string());
    }
    if features.contains(&"reconciliation") {
        tools.push(RECONCILIATION_TOOL.to_string());
    }
    if features.contains(&"events") || features.contains(&"audit") {
        tools.push(AUDIT_TOOL.to_string());
    }
    if features.contains(&"tax") {
        tools.push(TAX_TOOL.to_string());
    }
    if features.contains(&"ontology") {
        tools.push(ONTOLOGY_TOOL.to_string());
    }
    if features.contains(&"xero") {
        tools.push(XERO_TOOL.to_string());
    }

    tools.sort();
    tools.dedup();
    tools
}

/// Returns the JSON Schema for the input arguments of a named tool.
#[cfg(feature = "legacy")]
pub fn tool_input_schema(name: &str) -> Value {
    contract::tool_input_schema(name)
}

#[cfg(feature = "legacy")]
pub fn handle_list_accounts(service: &TurboLedgerService) -> Value {
    match service.list_accounts_tool(ListAccountsRequest) {
        Ok(response) => {
            let accounts = response
                .accounts
                .into_iter()
                .map(|account| json!({ "account_id": account.account_id }))
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({ "accounts": accounts }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_document_inventory(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_document_inventory_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.document_inventory_tool(request) {
        Ok(response) => {
            let documents = response
                .documents
                .into_iter()
                .map(|document| {
                    json!({
                        "file_name": document.file_name,
                        "document_path": document.document_path,
                        "raw_context_ref": document.raw_context_ref,
                        "status": document.status.as_str(),
                        "blocked_reason": document.blocked_reason,
                        "next_hint": document.next_hint,
                        "vendor": document.vendor,
                        "account_id": document.account_id,
                        "year_month": document.year_month,
                        "document_type": document.document_type,
                        "ingested_tx_ids": document.ingested_tx_ids,
                    })
                })
                .collect::<Vec<_>>();
            let status_counts = document_status_counts(&documents);
            json!({
                "content": [text_content(json!({
                    "documents": documents,
                    "summary": {
                        "total_documents": status_counts.values().copied().sum::<usize>(),
                        "status_counts": status_counts,
                    }
                }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_get_raw_context(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_get_raw_context_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.get_raw_context(request) {
        Ok(response) => json!({
            "content": [text_content(json!({ "bytes": response.bytes }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PipelineStatusResponse {
    pub status: String,
    pub blockers: Vec<String>,
    pub next_hint: String,
}

#[cfg(feature = "legacy")]
pub fn get_pipeline_status(
    manifest_ready: bool,
    rustledger_ready: bool,
    docling_ready: bool,
    mut blockers: Vec<String>,
) -> PipelineStatusResponse {
    if !manifest_ready {
        blockers.push("manifest_unavailable".to_string());
    }
    if !rustledger_ready {
        blockers.push("rustledger_unreachable".to_string());
    }
    if !docling_ready {
        blockers.push("docling_unreachable".to_string());
    }
    blockers.sort();
    blockers.dedup();

    if blockers.is_empty() {
        PipelineStatusResponse {
            status: "ready".to_string(),
            blockers,
            next_hint: "call_proxy_ingest_pdf".to_string(),
        }
    } else {
        PipelineStatusResponse {
            status: "blocked".to_string(),
            blockers,
            next_hint: "resolve_blockers_then_retry".to_string(),
        }
    }
}

#[cfg(feature = "legacy")]
pub fn handle_pipeline_status(
    manifest_ready: bool,
    rustledger_ready: bool,
    docling_ready: bool,
    blockers: Vec<String>,
) -> Value {
    let status = get_pipeline_status(manifest_ready, rustledger_ready, docling_ready, blockers);
    json!({
        "content": [text_content(json!({
            "status": status.status,
            "blockers": status.blockers,
            "next_hint": status.next_hint,
        }))],
        "isError": false
    })
}

#[cfg(feature = "legacy")]
pub fn rows_to_json_with_provenance(
    provider: &str,
    backend_tool: &str,
    backend_version: Option<&str>,
    backend_call_id: Option<&str>,
    rows: Vec<TransactionInput>,
) -> Vec<Value> {
    rows.into_iter()
        .map(|row| {
            let account_id = row.account_id;
            let currency = infer_currency(&account_id);
            json!({
                "account": account_id,
                "date": row.date,
                "amount": row.amount,
                "description": row.description,
                "currency": currency,
                "source_ref": row.source_ref,
                "provider": provider,
                "backend_tool": backend_tool,
                "backend_version": backend_version,
                "backend_call_id": backend_call_id,
            })
        })
        .collect()
}

fn text_content(payload: Value) -> Value {
    json!({ "type": "text", "text": payload.to_string() })
}

fn error_envelope(err: &ToolError) -> Value {
    json!({
        "content": [text_content(error_payload(err))],
        "isError": true
    })
}

pub fn error_payload(error: &ToolError) -> Value {
    match error {
        ToolError::InvalidInput(message) => json!({
            "isError": true,
            "error_type": "InvalidInput",
            "message": message,
        }),
        ToolError::Internal(message) => json!({
            "isError": true,
            "error_type": "Internal",
            "message": message,
        }),
        ToolError::PolicyDenied(reason) => json!({
            "isError": true,
            "error_type": "PolicyDenied",
            "message": reason,
        }),
        ToolError::RateLimited { retry_after_secs } => json!({
            "isError": true,
            "error_type": "RateLimited",
            "message": format!("Rate limited. Retry after {} seconds", retry_after_secs),
            "retry_after_secs": retry_after_secs,
        }),
    }
}

/// Return a well-formed MCP error envelope for an unknown tool name.
///
/// Not gated behind any feature flag because it is used by both the `legacy`
/// dispatch path and the `b00t` external-provider path.
pub fn unknown_tool_result(tool_name: &str) -> Value {
    json!({
        "content": [text_content(json!({
                "isError": true,
                "error_type": "InvalidInput",
                "message": format!("unknown tool: {tool_name}")
            }))],
        "isError": true
    })
}

/// MCP tool-result envelope for a call denied by AGT governance (issue
/// #225 — `LedgrrAgtGateway::check_tool_call` wired into `tools/call`
/// dispatch). Mirrors `unknown_tool_result`'s shape.
pub fn governance_denied_result(tool_name: &str, reason: &str) -> Value {
    json!({
        "content": [text_content(json!({
                "isError": true,
                "error_type": "GovernanceDenied",
                "message": format!("tool call denied for {tool_name}: {reason}")
            }))],
        "isError": true
    })
}

fn handle_plugin_info(arguments: &Value) -> Value {
    let payload = crate::plugin_info::handle(arguments);
    json!({
        "content": [text_content(payload)],
        "isError": false
    })
}

#[cfg(feature = "legacy")]
pub fn handle_documents_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_documents(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        DocumentsArgs::ListAccounts => handle_list_accounts(service),
        DocumentsArgs::GetRawContext { rkyv_ref } => {
            handle_get_raw_context(service, &json!({ "rkyv_ref": rkyv_ref }))
        }
        DocumentsArgs::PipelineStatus => handle_pipeline_status(true, true, true, Vec::new()),
        DocumentsArgs::ValidateFilename { file_name } => {
            match service.validate_source_filename(&file_name) {
                Ok(parsed) => json!({
                    "content": [text_content(json!({
                        "vendor": parsed.vendor,
                        "account": parsed.account,
                        "year": parsed.year,
                        "month": parsed.month,
                        "doc_type": parsed.doc_type,
                    }))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }
        DocumentsArgs::IngestPdf {
            pdf_path,
            journal_path,
            workbook_path,
            ontology_path,
            raw_context_bytes,
            extracted_rows,
        } => handle_ingest_pdf(
            service,
            &json!({
                "pdf_path": pdf_path,
                "journal_path": journal_path,
                "workbook_path": workbook_path,
                "ontology_path": ontology_path,
                "raw_context_bytes": raw_context_bytes,
                "extracted_rows": extracted_rows,
            }),
            None,
        ),
        DocumentsArgs::IngestRows {
            journal_path,
            workbook_path,
            ontology_path,
            rows,
        } => handle_ingest_statement_rows(
            service,
            &json!({
                "journal_path": journal_path,
                "workbook_path": workbook_path,
                "ontology_path": ontology_path,
                "rows": rows,
            }),
            None,
        ),
        DocumentsArgs::DocumentInventory {
            directory,
            recursive,
            statuses,
        } => {
            let status_filter: Vec<DocumentQueueStatusRequest> = statuses
                .into_iter()
                .filter_map(|s| DocumentQueueStatusRequest::parse(s.as_str()))
                .collect();
            handle_document_inventory(
                service,
                &json!({
                    "directory": directory,
                    "recursive": recursive,
                    "statuses": status_filter.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                }),
            )
        }
        DocumentsArgs::IngestImage {
            image_path,
            doc_type,
            tags,
            extract_with_llm,
        } => {
            use crate::IngestImageRequest;
            match service.ingest_image_tool(IngestImageRequest {
                image_path,
                doc_type,
                tags,
                extract_with_llm,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({
                        "doc_id": r.doc_id,
                        "file_name": r.file_name,
                        "doc_type": r.doc_type,
                        "tags": r.tags,
                        "llm_extracted": r.llm_extracted,
                    }))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
        DocumentsArgs::ApplyTags {
            doc_ref,
            tags,
            sync_fs,
        } => {
            use crate::ApplyTagsRequest;
            match service.apply_tags_tool(ApplyTagsRequest {
                doc_ref,
                tags,
                sync_fs,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({"doc_id": r.doc_id, "tags": r.tags}))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
        DocumentsArgs::RemoveTags {
            doc_ref,
            tags,
            sync_fs,
        } => {
            use crate::ApplyTagsRequest;
            match service.remove_tags_tool(ApplyTagsRequest {
                doc_ref,
                tags,
                sync_fs,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({"doc_id": r.doc_id, "tags": r.tags}))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
        DocumentsArgs::ListTagged {
            tags,
            doc_type,
            directory,
        } => {
            use crate::ListTaggedRequest;
            match service.list_tagged_tool(ListTaggedRequest {
                tags,
                doc_type,
                directory,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({
                        "documents": r.documents.iter().map(|d| json!({
                            "doc_id": d.doc_id,
                            "file_name": d.file_name,
                            "doc_type": d.doc_type,
                            "tags": d.tags,
                            "status": d.status,
                        })).collect::<Vec<_>>(),
                        "count": r.documents.len(),
                    }))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
        DocumentsArgs::SyncFsMetadata {
            directory,
            recursive,
        } => {
            use crate::SyncFsMetadataRequest;
            match service.sync_fs_metadata_tool(SyncFsMetadataRequest {
                directory,
                recursive,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({
                        "files_scanned": r.files_scanned,
                        "files_synced": r.files_synced,
                    }))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
        DocumentsArgs::ImportOfx {
            ofx_path,
            journal_path,
            workbook_path,
            ontology_path,
            asset_code,
            asset_name,
            offset_code,
            offset_name,
            offset_kind,
        } => handle_import_ofx(
            service,
            &json!({
                "ofx_path": ofx_path,
                "journal_path": journal_path,
                "workbook_path": workbook_path,
                "ontology_path": ontology_path,
                "asset_code": asset_code,
                "asset_name": asset_name,
                "offset_code": offset_code,
                "offset_name": offset_name,
                "offset_kind": offset_kind,
            }),
        ),
        DocumentsArgs::NormalizeFilename {
            file_path,
            vendor,
            account,
            year_month,
            doc_type,
            apply,
        } => {
            use crate::NormalizeFilenameRequest;
            match service.normalize_filename_tool(NormalizeFilenameRequest {
                file_path,
                vendor,
                account,
                year_month,
                doc_type,
                apply,
            }) {
                Ok(r) => json!({
                    "content": [text_content(json!({
                        "proposed_name": r.proposed_name,
                        "original_name": r.original_name,
                        "renamed": r.renamed,
                    }))],
                    "isError": false
                }),
                Err(e) => error_envelope(&e),
            }
        }
    }
}

#[cfg(feature = "legacy")]
pub fn handle_xero_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    use contract::{parse_xero, XeroArgs};

    let request = match parse_xero(arguments) {
        Ok(r) => r,
        Err(e) => return error_envelope(&e),
    };

    let result: Result<serde_json::Value, crate::ToolError> = match request {
        XeroArgs::GetAuthUrl => service
            .xero_get_auth_url()
            .map(|url| json!({ "auth_url": url })),
        XeroArgs::ExchangeCode { code, state } => service.xero_exchange_code(code, state),
        XeroArgs::FetchContacts => service.xero_fetch_contacts(None),
        XeroArgs::SearchContacts { query } => service.xero_fetch_contacts(Some(query.as_str())),
        XeroArgs::FetchAccounts => service.xero_fetch_accounts(),
        XeroArgs::FetchBankAccounts => service.xero_fetch_bank_accounts(),
        XeroArgs::FetchInvoices { status } => service.xero_fetch_invoices(status.as_deref()),
        XeroArgs::LinkEntity {
            local_id,
            xero_entity_type,
            xero_id,
            display_name,
            ontology_path,
        } => service.xero_link_entity(
            local_id,
            xero_entity_type,
            xero_id,
            display_name,
            ontology_path,
        ),
        XeroArgs::SyncCatalog { ontology_path } => service.xero_sync_catalog(ontology_path),
    };

    match result {
        Ok(payload) => json!({
            "content": [text_content(payload)],
            "isError": false
        }),
        Err(e) => error_envelope(&e),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_review_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_review(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        ReviewArgs::RunRule {
            rule_file,
            sample_tx,
        } => {
            let request = match parse_run_rhai_rule_request(&json!({
                "rule_file": rule_file,
                "sample_tx": sample_tx,
            })) {
                Ok(request) => request,
                Err(err) => return error_envelope(&err),
            };
            match service.run_rhai_rule(request) {
                Ok(response) => json!({
                    "content": [text_content(json!({
                        "category": response.category,
                        "confidence": response.confidence,
                        "review": response.review,
                        "reason": response.reason,
                    }))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }
        ReviewArgs::ClassifyIngested {
            rule_file,
            review_threshold,
        } => handle_classify_ingested(
            service,
            &json!({
                "rule_file": rule_file,
                "review_threshold": review_threshold.as_json(),
            }),
        ),
        ReviewArgs::QueryFlags { year, status } => handle_query_flags(
            service,
            &json!({
                "year": year,
                "status": match status {
                    crate::contract::ReviewStatusInput::Open => "open",
                    crate::contract::ReviewStatusInput::Resolved => "resolved",
                }
            }),
        ),
        ReviewArgs::ClassifyTransaction {
            tx_id,
            category,
            confidence,
            note,
            actor,
        } => handle_classify_transaction(
            service,
            &json!({
                "tx_id": tx_id,
                "category": category,
                "confidence": confidence,
                "note": note,
                "actor": actor,
            }),
        ),
        ReviewArgs::ReconcileExcelClassification {
            tx_id,
            category,
            confidence,
            actor,
            note,
        } => handle_reconcile_excel_classification(
            service,
            &json!({
                "tx_id": tx_id,
                "category": category,
                "confidence": confidence,
                "actor": actor,
                "note": note,
            }),
        ),
        ReviewArgs::QueryTransactions {
            filters,
            sort,
            pagination,
        } => {
            match service.query_transactions(QueryTransactionsRequest {
                filters,
                sort,
                pagination,
            }) {
                Ok(response) => json!({
                    "content": [text_content(json!({
                        "transactions": response.transactions,
                        "total_count": response.total_count,
                    }))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }
        ReviewArgs::BatchClassify { request } => {
            handle_batch_classify(service, &json!({ "request": request }))
        }
        ReviewArgs::BatchResolveFlags { request } => {
            handle_bulk_resolve_flags(service, &json!({ "request": request }))
        }
        ReviewArgs::ApplyMappingBulk { request } => {
            handle_apply_mapping_bulk(service, &json!({ "request": request }))
        }
        ReviewArgs::FetchQueue { request } => handle_fetch_queue(
            service,
            &serde_json::json!({ "item_types": request.item_types, "statuses": request.statuses, "updated_after": request.updated_after, "limit": request.limit, "offset": request.offset }),
        ),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_reconciliation_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_reconciliation(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        ReconciliationArgs::Validate {
            source_total,
            extracted_total,
            posting_amounts,
        } => dispatch_reconciliation(
            service,
            "validate",
            &json!({
                "source_total": source_total,
                "extracted_total": extracted_total,
                "posting_amounts": posting_amounts,
            }),
        ),
        ReconciliationArgs::Reconcile {
            source_total,
            extracted_total,
            posting_amounts,
        } => dispatch_reconciliation(
            service,
            "reconcile",
            &json!({
                "source_total": source_total,
                "extracted_total": extracted_total,
                "posting_amounts": posting_amounts,
            }),
        ),
        ReconciliationArgs::Commit {
            source_total,
            extracted_total,
            posting_amounts,
        } => dispatch_reconciliation(
            service,
            "commit",
            &json!({
                "source_total": source_total,
                "extracted_total": extracted_total,
                "posting_amounts": posting_amounts,
            }),
        ),
        ReconciliationArgs::AssertCoverage {
            account_ids,
            tax_year,
        } => {
            use crate::coverage::CoverageRequest;
            let request = CoverageRequest {
                account_ids,
                tax_year,
            };
            match service.assert_account_coverage_tool(request) {
                Ok(report) => json!({
                    "content": [text_content(json!(report))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }
    }
}

fn task_named<'a>(
    store: &'a mut std::collections::BTreeMap<String, crate::TaskEntry>,
    name: &str,
) -> Result<&'a mut crate::TaskEntry, ToolError> {
    store
        .get_mut(name)
        .ok_or_else(|| ToolError::InvalidInput(format!("task '{name}' not found")))
}

#[cfg(feature = "legacy")]
pub fn handle_workflow_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_workflow(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        WorkflowArgs::Status => dispatch_hsm(service, "status", &json!({})),
        WorkflowArgs::Transition {
            target_state,
            target_substate,
        } => dispatch_hsm(
            service,
            "transition",
            &json!({
                "target_state": target_state,
                "target_substate": target_substate,
            }),
        ),
        WorkflowArgs::Resume { state_marker } => dispatch_hsm(
            service,
            "resume",
            &json!({
                "state_marker": state_marker,
            }),
        ),
        WorkflowArgs::PluginInfo { payload } => handle_plugin_info(&json!({
            "subcommand": payload.subcommand.map(|value| value.0),
        })),
        WorkflowArgs::RegisterProjectHook { event_kind, tag } => {
            use crate::event_bus::RegisterProjectHookRequest;
            match service.register_project_hook_tool(RegisterProjectHookRequest {
                event_kind,
                tag,
            }) {
                Ok(result) => json!({
                    "content": [text_content(json!({
                        "registered": result.registered,
                        "event_kind": result.event_kind,
                        "tag": result.tag,
                    }))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }

        WorkflowArgs::TaskCreate { name, description } => {
            use crate::TaskEntry;
            use crate::event_bus::ProjectEvent;
            let entry = TaskEntry {
                name: name.clone(),
                description: description.clone(),
                status: "pending".to_string(),
                notes: Vec::new(),
            };
            let created = service.change_tasks(|store| {
                if store.contains_key(&name) {
                    return Err(crate::ToolError::InvalidInput(format!("task '{name}' already exists")));
                }
                store.insert(name.clone(), entry);
                Ok(())
            });
            if let Err(err) = created {
                return error_envelope(&err);
            }
            service.project_event_bus.fire(
                &ProjectEvent::task_created(&name, description.as_deref().unwrap_or("")),
            );
            service.fire_tool_event("ledgerr_workflow", "task_create", true);
            json!({"content":[text_content(json!({"created": name, "status": "pending"}))], "isError": false})
        }

        WorkflowArgs::TaskList => {
            let tasks: Vec<_> = match service.tasks() {
                Ok(tasks) => tasks.into_values().collect(),
                Err(err) => return error_envelope(&err),
            };
            service.fire_tool_event("ledgerr_workflow", "task_list", true);
            json!({"content":[text_content(json!({"tasks": tasks, "count": tasks.len()}))], "isError": false})
        }

        WorkflowArgs::TaskDone { name } => {
            use crate::event_bus::ProjectEvent;
            let done = service.change_tasks(|store| {
                task_named(store, &name)?.status = "done".to_string();
                Ok(())
            });
            if let Err(err) = done {
                return error_envelope(&err);
            }
            service.project_event_bus.fire(&ProjectEvent::task_done(&name));
            service.fire_tool_event("ledgerr_workflow", "task_done", true);
            json!({"content":[text_content(json!({"done": name}))], "isError": false})
        }

        WorkflowArgs::TaskUpdate { name, status, note } => {
            use crate::event_bus::ProjectEvent;
            let updated = service.change_tasks(|store| {
                let task = task_named(store, &name)?;
                task.status = status.clone();
                task.notes.extend(note.clone());
                Ok(())
            });
            if let Err(err) = updated {
                return error_envelope(&err);
            }
            service.project_event_bus.fire(
                &ProjectEvent::task_updated(&name, &status, note.as_deref()),
            );
            service.fire_tool_event("ledgerr_workflow", "task_update", true);
            json!({"content":[text_content(json!({"updated": name, "status": status}))], "isError": false})
        }

        WorkflowArgs::TaskStatus => {
            let snapshot = service.task_status_tool();
            service.fire_tool_event("ledgerr_workflow", "task_status", true);
            json!({
                "content": [text_content(serde_json::to_value(snapshot).unwrap_or(serde_json::Value::Null))],
                "isError": false
            })
        }
    }
}

#[cfg(feature = "legacy")]
pub fn handle_audit_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_audit(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        AuditArgs::EventHistory {
            tx_id,
            document_ref,
            time_start,
            time_end,
        } => handle_event_history(
            service,
            &json!({
                "tx_id": tx_id,
                "document_ref": document_ref,
                "time_start": time_start,
                "time_end": time_end,
            }),
        ),
        AuditArgs::EventReplay {
            tx_id,
            document_ref,
        } => handle_event_replay(
            service,
            &json!({
                "tx_id": tx_id,
                "document_ref": document_ref,
            }),
        ),
        AuditArgs::QueryAuditLog => handle_query_audit_log(service, &json!({})),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_tax_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_tax(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        TaxArgs::Assist {
            ontology_path,
            from_entity_id,
            max_depth,
            reconciliation,
        } => handle_tax_assist(
            service,
            &json!({
                "ontology_path": ontology_path,
                "from_entity_id": from_entity_id,
                "max_depth": max_depth,
                "reconciliation": reconciliation,
            }),
        ),
        TaxArgs::EvidenceChain {
            ontology_path,
            from_entity_id,
            tx_id,
            document_ref,
        } => handle_tax_evidence_chain(
            service,
            &json!({
                "ontology_path": ontology_path,
                "from_entity_id": from_entity_id,
                "tx_id": tx_id,
                "document_ref": document_ref,
            }),
        ),
        TaxArgs::AmbiguityReview {
            ontology_path,
            from_entity_id,
            max_depth,
            reconciliation,
        } => handle_tax_ambiguity_review(
            service,
            &json!({
                "ontology_path": ontology_path,
                "from_entity_id": from_entity_id,
                "max_depth": max_depth,
                "reconciliation": reconciliation,
            }),
        ),
        TaxArgs::ScheduleSummary { year, schedule } => handle_get_schedule_summary(
            service,
            &json!({
                "year": year,
                "schedule": match schedule {
                    crate::contract::ScheduleInput::ScheduleC => "ScheduleC",
                    crate::contract::ScheduleInput::ScheduleD => "ScheduleD",
                    crate::contract::ScheduleInput::ScheduleE => "ScheduleE",
                    crate::contract::ScheduleInput::Fbar => "Fbar",
                }
            }),
        ),
        TaxArgs::ExportWorkbook { workbook_path } => handle_export_cpa_workbook(
            service,
            &json!({
                "workbook_path": workbook_path,
            }),
        ),
        TaxArgs::AuRdCheckEligibility {
            lei,
            activity_id,
            activity_name,
            has_hypothesis,
            has_technical_uncertainty,
            is_systematic,
            is_core,
        } => crate::au_rd::handle_au_rd_check_eligibility(
            &lei,
            &activity_id,
            &activity_name,
            has_hypothesis,
            has_technical_uncertainty,
            is_systematic,
            is_core,
        ),
        TaxArgs::AuRdClassifyExpenditure {
            lei,
            tx_id,
            category,
            amount_aud,
        } => crate::au_rd::handle_au_rd_classify_expenditure(&lei, &tx_id, &category, &amount_aud),
        TaxArgs::AuRdCalculateOffset {
            lei,
            total_eligible_aud,
            is_refundable,
        } => crate::au_rd::handle_au_rd_calculate_offset(&lei, &total_eligible_aud, is_refundable),
        TaxArgs::UsRdcFourPartTestCheck {
            lei,
            activity_id,
            activity_name,
            technical_in_nature,
            permits_experimentation,
            technological_uncertainty,
            systematic_process,
        } => crate::us_rdc::handle_us_rdc_four_part_test(
            &lei,
            &activity_id,
            &activity_name,
            technical_in_nature,
            permits_experimentation,
            technological_uncertainty,
            systematic_process,
        ),
        TaxArgs::CryptoCostBasisCheck {
            lei,
            tx_hash,
            tx_type,
            gross_proceeds,
            cost_basis,
            date,
            acquisition_date,
            jurisdiction,
            currency,
            cost_basis_method,
            chain,
            address,
        } => crate::crypto::handle_crypto_cost_basis_check(
            &lei,
            &tx_hash,
            &tx_type,
            &gross_proceeds,
            &cost_basis,
            &date,
            acquisition_date.as_deref(),
            &jurisdiction,
            &currency,
            &cost_basis_method,
            &chain,
            &address,
        ),
        TaxArgs::ComputeFeie {
            tax_year,
            foreign_earned_income,
            days_qualified,
            housing_exclusion,
            test,
            test_start,
            test_end,
            qualifying_days,
            window_start,
            window_end,
        } => crate::feie::handle_compute_feie(
            tax_year,
            &foreign_earned_income,
            days_qualified,
            housing_exclusion.as_deref(),
            &test,
            &test_start,
            test_end.as_deref(),
            qualifying_days,
            window_start.as_deref(),
            window_end.as_deref(),
        ),
        TaxArgs::ComputeDepreciation {
            tax_year,
            placed_in_service,
            total_basis,
            land_value,
            improvements,
            prior_accumulated,
        } => crate::schedule_e::handle_compute_depreciation(
            tax_year,
            placed_in_service,
            total_basis,
            land_value,
            improvements,
            prior_accumulated,
        ),
        TaxArgs::ComputeFbar {
            tax_year,
            filing_status,
            living_abroad,
            accounts,
        } => {
            let input = crate::fbar::FbarInput {
                tax_year,
                filing_status,
                living_abroad,
                accounts: accounts
                    .into_iter()
                    .map(|a| crate::fbar::ForeignAccountInput {
                        account_id: a.account_id,
                        institution: a.institution,
                        country: a.country,
                        currency: a.currency,
                        daily_balances: a
                            .daily_balances
                            .into_iter()
                            .map(|d| crate::fbar::DailyBalance {
                                date: d.date,
                                balance: d.balance,
                            })
                            .collect(),
                        year_end_rate: a.year_end_rate,
                    })
                    .collect(),
            };
            let result = crate::fbar::compute_fbar(&input);
            let payload = serde_json::to_value(&result).unwrap_or_default();
            json!({
                "content": [{ "type": "text", "text": payload.to_string() }],
                "isError": false,
            })
        }
        TaxArgs::ComputeCapitalLoss {
            tax_year,
            filing_status,
            short_term_losses,
            long_term_losses,
            short_term_gains,
            long_term_gains,
            prior_short_term_carryforward,
            prior_long_term_carryforward,
        } => crate::capital_loss::handle_compute_capital_loss(
            tax_year,
            &filing_status,
            &short_term_losses,
            &long_term_losses,
            &short_term_gains,
            &long_term_gains,
            prior_short_term_carryforward.as_deref(),
            prior_long_term_carryforward.as_deref(),
        ),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ontology_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_ontology(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        OntologyArgs::QueryPath {
            ontology_path,
            from_entity_id,
            max_depth,
        } => handle_ontology_query_path(
            service,
            &json!({
                "ontology_path": ontology_path,
                "from_entity_id": from_entity_id,
                "max_depth": max_depth,
            }),
        ),
        OntologyArgs::ExportSnapshot { ontology_path } => handle_ontology_export_snapshot(
            service,
            &json!({
                "ontology_path": ontology_path,
            }),
        ),
        OntologyArgs::UpsertEntities {
            ontology_path,
            schema_store_path,
            entities,
        } => handle_ontology_upsert_entities(
            service,
            &json!({
                "ontology_path": ontology_path,
                "schema_store_path": schema_store_path,
                "entities": entities,
            }),
        ),
        OntologyArgs::UpsertEdges {
            ontology_path,
            edges,
        } => handle_ontology_upsert_edges(
            service,
            &json!({
                "ontology_path": ontology_path,
                "edges": edges,
            }),
        ),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_schema_tool(_service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match contract::parse_schema(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match request {
        contract::SchemaArgs::ListKinds { schema_path } => {
            match crate::schema::SchemaStore::load(&schema_path) {
                Ok(store) => {
                    let kinds = store.list_kinds();
                    json!({
                        "content": [text_content(json!(kinds))],
                        "isError": false
                    })
                }
                Err(err) => error_envelope(&err),
            }
        }
        contract::SchemaArgs::RegisterKind {
            schema_path,
            name,
            description,
            attrs_schema,
        } => {
            let mut store = match crate::schema::SchemaStore::load(&schema_path) {
                Ok(s) => s,
                Err(err) => return error_envelope(&err),
            };
            match store.register_kind(&name, &description, attrs_schema) {
                Ok(()) => {
                    if let Err(err) = store.persist(&schema_path) {
                        return error_envelope(&err);
                    }
                    json!({
                        "content": [text_content(json!({
                            "status": "ok",
                            "kind": name,
                            "message": format!("registered custom kind '{}'", name)
                        }))],
                        "isError": false
                    })
                }
                Err(err) => error_envelope(&err),
            }
        }
        contract::SchemaArgs::RemoveKind { schema_path, name } => {
            let mut store = match crate::schema::SchemaStore::load(&schema_path) {
                Ok(s) => s,
                Err(err) => return error_envelope(&err),
            };
            match store.remove_kind(&name) {
                Ok(()) => {
                    if let Err(err) = store.persist(&schema_path) {
                        return error_envelope(&err);
                    }
                    json!({
                        "content": [text_content(json!({
                            "status": "ok",
                            "message": format!("removed custom kind '{}'", name)
                        }))],
                        "isError": false
                    })
                }
                Err(err) => error_envelope(&err),
            }
        }
        contract::SchemaArgs::GetKind { schema_path, name } => {
            match crate::schema::SchemaStore::load(&schema_path) {
                Ok(store) => match store.get_kind(&name) {
                    Some(crate::schema::KindInfo::BuiltIn(n)) => {
                        json!({
                            "content": [text_content(json!({
                                "name": n,
                                "category": "built_in"
                            }))],
                            "isError": false
                        })
                    }
                    Some(crate::schema::KindInfo::Custom(custom)) => {
                        json!({
                            "content": [text_content(json!(custom))],
                            "isError": false
                        })
                    }
                    None => {
                        error_envelope(&ToolError::InvalidInput(format!("unknown kind '{}'", name)))
                    }
                },
                Err(err) => error_envelope(&err),
            }
        }
    }
}

#[cfg(feature = "legacy")]
pub fn protocol_method_not_found(id: Value, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32601,
            "message": format!("method not found: {method}")
        }
    })
}

fn unknown_tool_action_result(tool_name: &str, action: &str) -> Value {
    json!({
        "content": [text_content(json!({
            "isError": true,
            "error_type": "InvalidInput",
            "message": format!("unknown action `{action}` for tool `{tool_name}`")
        }))],
        "isError": true
    })
}

fn parse_ingest_pdf_request(arguments: &Value) -> Result<IngestPdfRequest, ToolError> {
    let pdf_path = required_str(arguments, "pdf_path")?.to_string();
    let journal_path = PathBuf::from(required_str(arguments, "journal_path")?);
    let workbook_path = PathBuf::from(required_str(arguments, "workbook_path")?);
    let ontology_path = arguments
        .get("ontology_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let raw_context_bytes = parse_optional_bytes(arguments.get("raw_context_bytes"))?;
    let extracted_rows = match arguments.get("extracted_rows") {
        None | Some(Value::Null) => Vec::new(),
        some => parse_rows(some, "extracted_rows")?,
    };

    Ok(IngestPdfRequest {
        pdf_path,
        journal_path,
        workbook_path,
        ontology_path,
        raw_context_bytes,
        extracted_rows,
    })
}

fn parse_ingest_statement_rows_request(
    arguments: &Value,
) -> Result<IngestStatementRowsRequest, ToolError> {
    let journal_path = PathBuf::from(required_str(arguments, "journal_path")?);
    let workbook_path = PathBuf::from(required_str(arguments, "workbook_path")?);
    let ontology_path = arguments
        .get("ontology_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let rows = parse_rows(arguments.get("rows"), "rows")?;

    Ok(IngestStatementRowsRequest {
        journal_path,
        workbook_path,
        ontology_path,
        rows,
    })
}

#[cfg(feature = "legacy")]
pub fn handle_ingest_pdf<T: TurboLedgerTools>(
    service: &T,
    arguments: &Value,
    backend_call_id: Option<String>,
) -> Value {
    let request = match parse_ingest_pdf_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    let canonical_rows = rows_to_json_with_provenance(
        "docling",
        "ingest_pdf",
        Some(env!("CARGO_PKG_VERSION")),
        backend_call_id.as_deref(),
        request.extracted_rows.clone(),
    );

    match service.ingest_pdf(request.clone()) {
        Ok(response) => {
            let tx_ids = if response.tx_ids.is_empty() {
                request
                    .extracted_rows
                    .iter()
                    .map(deterministic_tx_id)
                    .collect::<Vec<_>>()
            } else {
                response.tx_ids
            };
            json!({
                "content": [text_content(json!({
                        "inserted_count": response.inserted_count,
                        "tx_ids": tx_ids,
                        "canonical_rows": canonical_rows,
                    }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ingest_statement_rows<T: TurboLedgerTools>(
    service: &T,
    arguments: &Value,
    backend_call_id: Option<String>,
) -> Value {
    let request = match parse_ingest_statement_rows_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    let canonical_rows = rows_to_json_with_provenance(
        "rustledger",
        "ingest_statement_rows",
        Some(env!("CARGO_PKG_VERSION")),
        backend_call_id.as_deref(),
        request.rows.clone(),
    );

    match service.ingest_statement_rows(request.clone()) {
        Ok(response) => {
            let tx_ids = if response.tx_ids.is_empty() {
                request
                    .rows
                    .iter()
                    .map(deterministic_tx_id)
                    .collect::<Vec<_>>()
            } else {
                response.tx_ids
            };
            json!({
                "content": [text_content(json!({
                        "inserted_count": response.inserted_count,
                        "tx_ids": tx_ids,
                        "canonical_rows": canonical_rows,
                        "provider": "rustledger",
                        "backend_tool": "ingest_statement_rows",
                    }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

pub fn handle_import_ofx(service: &TurboLedgerService, arguments: &Value) -> Value {
    use beankeeper_bridge::OffsetKind;

    let ofx_path = match arguments.get("ofx_path").and_then(Value::as_str) {
        Some(p) => std::path::PathBuf::from(p),
        None => return error_envelope(&ToolError::InvalidInput("missing ofx_path".into())),
    };
    let journal_path = match arguments.get("journal_path").and_then(Value::as_str) {
        Some(p) => std::path::PathBuf::from(p),
        None => return error_envelope(&ToolError::InvalidInput("missing journal_path".into())),
    };
    let workbook_path = match arguments.get("workbook_path").and_then(Value::as_str) {
        Some(p) => std::path::PathBuf::from(p),
        None => return error_envelope(&ToolError::InvalidInput("missing workbook_path".into())),
    };
    let ontology_path = arguments
        .get("ontology_path")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from);
    let asset_code = match required_str(arguments, "asset_code") {
        Ok(s) => s.to_string(),
        Err(e) => return error_envelope(&e),
    };
    let asset_name = match required_str(arguments, "asset_name") {
        Ok(s) => s.to_string(),
        Err(e) => return error_envelope(&e),
    };
    let offset_code = match required_str(arguments, "offset_code") {
        Ok(s) => s.to_string(),
        Err(e) => return error_envelope(&e),
    };
    let offset_name = match required_str(arguments, "offset_name") {
        Ok(s) => s.to_string(),
        Err(e) => return error_envelope(&e),
    };
    let offset_kind_str = match required_str(arguments, "offset_kind") {
        Ok(s) => s.to_string(),
        Err(e) => return error_envelope(&e),
    };
    let offset_kind = match offset_kind_str.as_str() {
        "revenue" => OffsetKind::Revenue,
        "expense" => OffsetKind::Expense,
        "equity" => OffsetKind::Equity,
        "liability" => OffsetKind::Liability,
        _ => {
            return error_envelope(&ToolError::InvalidInput(format!(
                "invalid offset_kind '{}': expected revenue, expense, equity, or liability",
                offset_kind_str
            )))
        }
    };

    let config = beankeeper_bridge::ConversionConfig {
        asset_code,
        asset_name,
        offset_code,
        offset_name,
        offset_kind,
    };

    let rows = match crate::beankeeper_import::parse_ofx_to_rows(&ofx_path, &config) {
        Ok(r) => r,
        Err(e) => return error_envelope(&ToolError::Internal(e.to_string())),
    };

    let ingest_request = IngestStatementRowsRequest {
        journal_path,
        workbook_path,
        ontology_path: ontology_path.clone(),
        rows,
    };

    match service.ingest_statement_rows(ingest_request.clone()) {
        Ok(response) => {
            let tx_ids = if response.tx_ids.is_empty() {
                ingest_request
                    .rows
                    .iter()
                    .map(ledger_core::ingest::deterministic_tx_id)
                    .collect::<Vec<_>>()
            } else {
                response.tx_ids
            };
            json!({
                "content": [text_content(json!({
                    "inserted_count": response.inserted_count,
                    "tx_ids": tx_ids,
                    "provider": "beankeeper-bridge",
                    "backend_tool": "import_ofx",
                }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ontology_query_path(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_ontology_query_path_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.ontology_query_path_tool(request) {
        Ok(response) => json!({
            "content": [text_content(json!({
                    "nodes": response.nodes,
                    "edges": response.edges,
                }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ontology_export_snapshot(service: &TurboLedgerService, arguments: &Value) -> Value {
    let ontology_path = match parse_ontology_path(arguments) {
        Ok(path) => path,
        Err(err) => return error_envelope(&err),
    };

    match service.ontology_export_snapshot(OntologyExportSnapshotRequest { ontology_path }) {
        Ok(response) => json!({
            "content": [text_content(json!({
                    "entities": response.entities,
                    "edges": response.edges,
                    "snapshot": {
                        "entity_count": response.entity_count,
                        "edge_count": response.edge_count,
                    }
                }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn dispatch_reconciliation(
    service: &TurboLedgerService,
    tool_name: &str,
    arguments: &Value,
) -> Value {
    let request = match parse_reconciliation_stage_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    let response = match tool_name {
        "validate" => service.validate_reconciliation_stage_tool(request),
        "reconcile" => service.reconcile_reconciliation_stage_tool(request),
        "commit" => service.commit_reconciliation_stage_tool(request),
        _ => {
            return unknown_tool_action_result(RECONCILIATION_TOOL, tool_name);
        }
    };

    match response {
        Ok(stage_response) => {
            let blocked = stage_response.status == "blocked";
            let stage = stage_response.stage;
            let status = stage_response.status;
            let stage_marker = stage_response.stage_marker;
            let blocked_reasons = stage_response.blocked_reasons;
            let diagnostics = stage_response
                .diagnostics
                .into_iter()
                .map(|diag| json!({ "key": diag.key, "message": diag.message }))
                .collect::<Vec<_>>();

            let payload = if blocked {
                json!({
                    "isError": true,
                    "error_type": "ReconciliationBlocked",
                    "message": format!("{stage} blocked by reconciliation guardrails"),
                    "stage": stage,
                    "status": status,
                    "stage_marker": stage_marker,
                    "blocked_reasons": blocked_reasons,
                    "diagnostics": diagnostics,
                })
            } else {
                json!({
                    "stage": stage,
                    "status": status,
                    "stage_marker": stage_marker,
                    "blocked_reasons": blocked_reasons,
                    "diagnostics": diagnostics,
                })
            };

            json!({
                "content": [text_content(payload)],
                "isError": blocked
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn dispatch_hsm(service: &TurboLedgerService, tool_name: &str, arguments: &Value) -> Value {
    match tool_name {
        "transition" => {
            let request = match parse_hsm_transition_request(arguments) {
                Ok(request) => request,
                Err(err) => return error_envelope(&err),
            };

            match service.hsm_transition_tool(request) {
                Ok(response) => {
                    let blocked = response.status == "blocked";
                    let success = !blocked;
                    service.fire_tool_event("ledgerr_workflow", "transition", success);
                    if success {
                        let to = format!("{}.{}", response.state, response.substate);
                        // lifecycle_transition event is now fired inside
                        // hsm_transition_tool (chart-driven via HsmChart).
                        // Only fire additional PM events here.
                        if response.state.to_ascii_lowercase() == "summarize" {
                            service.project_event_bus.fire(
                                &crate::event_bus::ProjectEvent::task_done(&to),
                            );
                        }
                    }
                    let payload = if blocked {
                        json!({
                            "isError": true,
                            "error_type": "HsmTransitionBlocked",
                            "message": "hsm transition blocked by lifecycle guard",
                            "state": response.state,
                            "substate": response.substate,
                            "status": response.status,
                            "guard_reason": response.guard_reason,
                            "transition_evidence": response.transition_evidence,
                            "state_marker": response.state_marker,
                        })
                    } else {
                        json!({
                            "state": response.state,
                            "substate": response.substate,
                            "status": response.status,
                            "guard_reason": response.guard_reason,
                            "transition_evidence": response.transition_evidence,
                            "state_marker": response.state_marker,
                        })
                    };
                    json!({
                        "content": [text_content(payload)],
                        "isError": blocked
                    })
                }
                Err(err) => error_envelope(&err),
            }
        }
        "status" => match service.hsm_status_tool(HsmStatusRequest) {
            Ok(response) => json!({
                "content": [text_content(json!({
                        "state": response.state,
                        "substate": response.substate,
                        "display_state": response.display_state,
                        "next_hint": response.next_hint,
                        "resume_hint": response.resume_hint,
                        "blockers": response.blockers,
                    }))],
                "isError": false
            }),
            Err(err) => error_envelope(&err),
        },
        "resume" => {
            let request = match parse_hsm_resume_request(arguments) {
                Ok(request) => request,
                Err(err) => return error_envelope(&err),
            };

            match service.hsm_resume_tool(request) {
                Ok(response) => {
                    let blocked = !response.resumed;
                    if !blocked {
                        // Resuming a checkpoint = agent picking up a workflow task.
                        service.project_event_bus.fire(
                            &crate::event_bus::ProjectEvent::task_created(
                                &response.resume_from,
                                "hsm checkpoint resumed",
                            ),
                        );
                    }
                    let payload = if blocked {
                        json!({
                            "isError": true,
                            "error_type": "HsmResumeBlocked",
                            "message": "hsm resume blocked by checkpoint guard",
                            "resumed": response.resumed,
                            "resume_from": response.resume_from,
                            "resume_hint": response.resume_hint,
                            "blockers": response.blockers,
                        })
                    } else {
                        json!({
                            "resumed": response.resumed,
                            "resume_from": response.resume_from,
                            "resume_hint": response.resume_hint,
                            "blockers": response.blockers,
                        })
                    };
                    json!({
                        "content": [text_content(payload)],
                        "isError": blocked
                    })
                }
                Err(err) => error_envelope(&err),
            }
        }
        "register_hook" => {
            let hook_name = match arguments.get("hook_name").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => return error_envelope(&ToolError::InvalidInput("hook_name is required".to_string())),
            };
            match service.register_hook_tool(RegisterHookRequest { hook_name }) {
                Ok(response) => json!({
                    "content": [text_content(json!({
                        "registered": response.registered,
                        "hook_name": response.hook_name,
                        "fires_on": response.fires_on,
                        "reason": response.reason,
                    }))],
                    "isError": false
                }),
                Err(err) => error_envelope(&err),
            }
        }
        _ => unknown_tool_action_result(WORKFLOW_TOOL, tool_name),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_event_history(service: &TurboLedgerService, arguments: &Value) -> Value {
    let filter = match parse_event_history_filter(arguments) {
        Ok(filter) => filter,
        Err(err) => return error_envelope(&err),
    };

    match service.event_history(filter.clone()) {
        Ok(response) => {
            let events = response
                .events
                .into_iter()
                .map(|event| {
                    json!({
                        "event_id": event.event_id,
                        "sequence": event.sequence,
                        "event_type": event.event_type,
                        "tx_id": event.tx_id,
                        "document_ref": event.document_ref,
                        "occurred_at": event.occurred_at,
                        "payload": event.payload,
                        "identity_inputs": event.identity_inputs,
                    })
                })
                .collect::<Vec<_>>();

            json!({
                "content": [text_content(json!({
                        "filter": {
                            "tx_id": filter.tx_id,
                            "document_ref": filter.document_ref,
                            "time_start": filter.time_start,
                            "time_end": filter.time_end,
                        },
                        "events": events,
                    }))],
                "isError": false
            })
        }
        Err(ToolError::InvalidInput(message))
            if message.contains("time_start must be <= time_end") =>
        {
            json!({
                "content": [text_content(json!({
                        "isError": true,
                        "error_type": "EventHistoryBlocked",
                        "reason": "time_range_invalid",
                        "message": message,
                    }))],
                "isError": true
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_event_replay(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_replay_lifecycle_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.replay_lifecycle(request) {
        Ok(response) => json!({
            "content": [text_content(json!({
                    "reconstructed_state": response.reconstructed_state,
                    "event_count": response.event_count,
                    "diagnostics": response.diagnostics,
                    "filter": {
                        "tx_id": response.filter.tx_id,
                        "document_ref": response.filter.document_ref,
                        "time_start": response.filter.time_start,
                        "time_end": response.filter.time_end,
                    }
                }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_tax_assist(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_tax_assist_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.tax_assist_tool(request) {
        Ok(response) => {
            let blocked = response.status == "blocked";
            let payload = if blocked {
                json!({
                    "isError": true,
                    "error_type": "TaxAssistBlocked",
                    "reason": response.blocked_reasons.first().cloned().unwrap_or_default(),
                    "status": response.status,
                    "stage_marker": response.stage_marker,
                    "blocked_reasons": response.blocked_reasons,
                    "summary": response.summary,
                    "schedule_rows": response.schedule_rows,
                    "fbar_rows": response.fbar_rows,
                    "ambiguity": response.ambiguity,
                })
            } else {
                json!({
                    "status": response.status,
                    "stage_marker": response.stage_marker,
                    "blocked_reasons": response.blocked_reasons,
                    "summary": response.summary,
                    "schedule_rows": response.schedule_rows,
                    "fbar_rows": response.fbar_rows,
                    "ambiguity": response.ambiguity,
                })
            };
            json!({
                "content": [text_content(payload)],
                "isError": blocked
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_tax_evidence_chain(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_tax_evidence_chain_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.tax_evidence_chain_tool(request) {
        Ok(response) => json!({
            "content": [text_content(json!({
                    "source": response.source,
                    "events": response.events,
                    "current_state": response.current_state,
                    "ambiguity": response.ambiguity,
                }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_tax_ambiguity_review(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_tax_ambiguity_review_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.tax_ambiguity_review_tool(request) {
        Ok(response) => {
            let blocked = response.status == "blocked";
            let payload = if blocked {
                json!({
                    "isError": true,
                    "error_type": "TaxAmbiguityReviewBlocked",
                    "reason": response.blocked_reasons.first().cloned().unwrap_or_default(),
                    "status": response.status,
                    "stage_marker": response.stage_marker,
                    "blocked_reasons": response.blocked_reasons,
                    "ambiguity": response.ambiguity,
                })
            } else {
                json!({
                    "status": response.status,
                    "stage_marker": response.stage_marker,
                    "blocked_reasons": response.blocked_reasons,
                    "ambiguity": response.ambiguity,
                })
            };
            json!({
                "content": [text_content(payload)],
                "isError": blocked
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_classify_ingested(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_classify_ingested_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.classify_ingested(request) {
        Ok(response) => {
            let classifications = response
                .classifications
                .into_iter()
                .map(|c| {
                    json!({
                        "tx_id": c.tx_id,
                        "category": c.category,
                        "confidence": c.confidence,
                        "needs_review": c.needs_review,
                        "reason": c.reason,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({ "classifications": classifications }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_query_flags(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_query_flags_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.query_flags(request) {
        Ok(response) => {
            let flags = response
                .flags
                .into_iter()
                .map(|f| {
                    json!({
                        "tx_id": f.tx_id,
                        "year": f.year,
                        "status": match f.status {
                            FlagStatusRequest::Open => "open",
                            FlagStatusRequest::Resolved => "resolved",
                        },
                        "reason": f.reason,
                        "category": f.category,
                        "confidence": f.confidence,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({ "flags": flags }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_query_audit_log(service: &TurboLedgerService, arguments: &Value) -> Value {
    let _request = match parse_query_audit_log_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.query_audit_log(QueryAuditLogRequest) {
        Ok(response) => {
            let entries = response
                .entries
                .into_iter()
                .map(|e| {
                    json!({
                        "timestamp": e.timestamp,
                        "actor": e.actor,
                        "tx_id": e.tx_id,
                        "field": e.field,
                        "old_value": e.old_value,
                        "new_value": e.new_value,
                        "note": e.note,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({ "entries": entries }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_classify_transaction(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_classify_transaction_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.classify_transaction(request) {
        Ok(response) => {
            let audit_entries = response
                .audit_entries
                .into_iter()
                .map(|e| {
                    json!({
                        "timestamp": e.timestamp,
                        "actor": e.actor,
                        "tx_id": e.tx_id,
                        "field": e.field,
                        "old_value": e.old_value,
                        "new_value": e.new_value,
                        "note": e.note,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({
                        "tx_id": response.tx_id,
                        "category": response.category,
                        "confidence": response.confidence,
                        "audit_entries": audit_entries,
                    }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_reconcile_excel_classification(
    service: &TurboLedgerService,
    arguments: &Value,
) -> Value {
    let request = match parse_reconcile_excel_classification_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.reconcile_excel_classification(request) {
        Ok(response) => {
            let audit_entries = response
                .audit_entries
                .into_iter()
                .map(|e| {
                    json!({
                        "timestamp": e.timestamp,
                        "actor": e.actor,
                        "tx_id": e.tx_id,
                        "field": e.field,
                        "old_value": e.old_value,
                        "new_value": e.new_value,
                        "note": e.note,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({
                        "tx_id": response.tx_id,
                        "category": response.category,
                        "confidence": response.confidence,
                        "audit_entries": audit_entries,
                    }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

pub fn handle_batch_classify(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request_obj = match arguments.get("request") {
        Some(req) => req,
        None => {
            return error_envelope(&ToolError::InvalidInput(
                "missing 'request' field".to_string(),
            ))
        }
    };

    let request = match serde_json::from_value::<BatchClassifyRequest>(request_obj.clone()) {
        Ok(req) => req,
        Err(err) => {
            return error_envelope(&ToolError::InvalidInput(format!(
                "invalid BatchClassifyRequest: {}",
                err
            )))
        }
    };

    match service.batch_classify(request) {
        Ok(response) => {
            let items_json: Vec<Value> = response
                .items
                .into_iter()
                .map(|item| {
                    let audit_entries_json: Vec<Value> = item
                        .audit_entries
                        .into_iter()
                        .map(|e| {
                            json!({
                                "timestamp": e.timestamp,
                                "actor": e.actor,
                                "tx_id": e.tx_id,
                                "field": e.field,
                                "old_value": e.old_value,
                                "new_value": e.new_value,
                                "note": e.note,
                            })
                        })
                        .collect();

                    {
                        let mut obj = serde_json::Map::new();
                        obj.insert("tx_id".to_string(), json!(item.tx_id));

                        match item.status {
                            BatchItemStatus::Succeeded => {
                                obj.insert("status".to_string(), json!("succeeded"));
                            }
                            BatchItemStatus::Failed { error } => {
                                obj.insert("status".to_string(), json!("failed"));
                                obj.insert("error".to_string(), json!(error));
                            }
                            BatchItemStatus::Skipped { reason } => {
                                obj.insert("status".to_string(), json!("skipped"));
                                obj.insert("reason".to_string(), json!(reason));
                            }
                        }

                        obj.insert("audit_entries".to_string(), json!(audit_entries_json));
                        json!(obj)
                    }
                })
                .collect();

            json!({
                "content": [text_content(json!({
                    "summary": {
                        "total_requested": response.summary.total_requested,
                        "succeeded": response.summary.succeeded,
                        "failed": response.summary.failed,
                        "skipped": response.summary.skipped,
                        "batch_duration_ms": response.summary.batch_duration_ms,
                    },
                    "items": items_json,
                }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

pub fn handle_bulk_resolve_flags(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request_obj = match arguments.get("request") {
        Some(req) => req,
        None => {
            return error_envelope(&ToolError::InvalidInput(
                "missing 'request' field".to_string(),
            ))
        }
    };

    let request = match serde_json::from_value::<BatchResolveFlagsRequest>(request_obj.clone()) {
        Ok(req) => req,
        Err(err) => {
            return error_envelope(&ToolError::InvalidInput(format!(
                "invalid BatchResolveFlagsRequest: {}",
                err
            )))
        }
    };

    match service.bulk_resolve_flags(request) {
        Ok(response) => {
            let items_json: Vec<Value> = response
                .items
                .into_iter()
                .map(|item| {
                    let audit_entries_json: Vec<Value> = item
                        .audit_entries
                        .into_iter()
                        .map(|e| {
                            json!({
                                "timestamp": e.timestamp,
                                "actor": e.actor,
                                "tx_id": e.tx_id,
                                "field": e.field,
                                "old_value": e.old_value,
                                "new_value": e.new_value,
                                "note": e.note,
                            })
                        })
                        .collect();

                    {
                        let mut obj = serde_json::Map::new();
                        obj.insert("tx_id".to_string(), json!(item.tx_id));

                        match item.status {
                            BatchItemStatus::Succeeded => {
                                obj.insert("status".to_string(), json!("succeeded"));
                            }
                            BatchItemStatus::Failed { error } => {
                                obj.insert("status".to_string(), json!("failed"));
                                obj.insert("error".to_string(), json!(error));
                            }
                            BatchItemStatus::Skipped { reason } => {
                                obj.insert("status".to_string(), json!("skipped"));
                                obj.insert("reason".to_string(), json!(reason));
                            }
                        }

                        obj.insert("audit_entries".to_string(), json!(audit_entries_json));
                        json!(obj)
                    }
                })
                .collect();

            json!({
                "content": [text_content(json!({
                    "summary": {
                        "total_requested": response.summary.total_requested,
                        "succeeded": response.summary.succeeded,
                        "failed": response.summary.failed,
                        "skipped": response.summary.skipped,
                        "batch_duration_ms": response.summary.batch_duration_ms,
                    },
                    "items": items_json,
                }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

pub fn handle_apply_mapping_bulk(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request_obj = match arguments.get("request") {
        Some(req) => req,
        None => {
            return error_envelope(&ToolError::InvalidInput(
                "missing 'request' field".to_string(),
            ))
        }
    };

    let request = match serde_json::from_value::<ApplyMappingBulkRequest>(request_obj.clone()) {
        Ok(req) => req,
        Err(err) => {
            return error_envelope(&ToolError::InvalidInput(format!(
                "invalid ApplyMappingBulkRequest: {}",
                err
            )))
        }
    };

    match service.apply_mapping_bulk(request) {
        Ok(response) => {
            let items_json: Vec<Value> = response
                .items
                .into_iter()
                .map(|item| {
                    let audit_entries_json: Vec<Value> = item
                        .audit_entries
                        .into_iter()
                        .map(|e| {
                            json!({
                                "timestamp": e.timestamp,
                                "actor": e.actor,
                                "tx_id": e.tx_id,
                                "field": e.field,
                                "old_value": e.old_value,
                                "new_value": e.new_value,
                                "note": e.note,
                            })
                        })
                        .collect();

                    {
                        let mut obj = serde_json::Map::new();
                        obj.insert("tx_id".to_string(), json!(item.tx_id));

                        match item.status {
                            BatchItemStatus::Succeeded => {
                                obj.insert("status".to_string(), json!("succeeded"));
                            }
                            BatchItemStatus::Failed { error } => {
                                obj.insert("status".to_string(), json!("failed"));
                                obj.insert("error".to_string(), json!(error));
                            }
                            BatchItemStatus::Skipped { reason } => {
                                obj.insert("status".to_string(), json!("skipped"));
                                obj.insert("reason".to_string(), json!(reason));
                            }
                        }

                        obj.insert("audit_entries".to_string(), json!(audit_entries_json));
                        json!(obj)
                    }
                })
                .collect();

            json!({
                "content": [text_content(json!({
                    "classification_summary": {
                        "total_requested": response.classification_summary.total_requested,
                        "succeeded": response.classification_summary.succeeded,
                        "failed": response.classification_summary.failed,
                        "skipped": response.classification_summary.skipped,
                        "batch_duration_ms": response.classification_summary.batch_duration_ms,
                    },
                    "matched_tx_ids": response.matched_tx_ids,
                    "items": items_json,
                }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_get_schedule_summary(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_get_schedule_summary_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.get_schedule_summary(request) {
        Ok(response) => {
            let schedule_str = match response.schedule {
                ScheduleKindRequest::ScheduleC => "ScheduleC",
                ScheduleKindRequest::ScheduleD => "ScheduleD",
                ScheduleKindRequest::ScheduleE => "ScheduleE",
                ScheduleKindRequest::Fbar => "Fbar",
            };
            let lines = response
                .lines
                .into_iter()
                .map(|l| {
                    json!({
                        "key": l.key,
                        "total": l.total,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "content": [text_content(json!({
                        "year": response.year,
                        "schedule": schedule_str,
                        "total": response.total,
                        "lines": lines,
                    }))],
                "isError": false
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_export_cpa_workbook(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_export_cpa_workbook_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.export_cpa_workbook(request) {
        Ok(response) => json!({
            "content": [text_content(json!({ "sheets_written": response.sheets_written }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

/// Parse FetchQueueRequest from MCP arguments
fn parse_fetch_queue_request(arguments: &Value) -> Result<FetchQueueRequest, ToolError> {
    let item_types = parse_optional_queue_item_types(arguments.get("item_types"))?;
    let statuses = parse_optional_queue_statuses(arguments.get("statuses"))?;
    let updated_after = optional_str(arguments, "updated_after");
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100) as usize;
    let offset = arguments.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;

    Ok(FetchQueueRequest {
        item_types,
        statuses,
        updated_after,
        limit,
        offset,
    })
}

/// Parse optional queue item types array
fn parse_optional_queue_item_types(
    value: Option<&Value>,
) -> Result<Option<Vec<QueueItemType>>, ToolError> {
    match value {
        None => Ok(None),
        Some(v) => {
            let items = v.as_array().ok_or_else(|| {
                ToolError::InvalidInput("item_types must be an array".to_string())
            })?;
            let result = items
                .iter()
                .map(|item| {
                    let s = item.as_str().ok_or_else(|| {
                        ToolError::InvalidInput("item_types must contain strings".to_string())
                    })?;
                    match s {
                        "flag" => Ok(QueueItemType::Flag),
                        "ambiguity" => Ok(QueueItemType::Ambiguity),
                        "blocker" => Ok(QueueItemType::Blocker),
                        "document_issue" => Ok(QueueItemType::DocumentIssue),
                        "manual_change" => Ok(QueueItemType::ManualChange),
                        _ => Err(ToolError::InvalidInput(format!("Unknown item_type: {}", s))),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(result))
        }
    }
}

/// Parse optional queue statuses array
fn parse_optional_queue_statuses(
    value: Option<&Value>,
) -> Result<Option<Vec<QueueStatus>>, ToolError> {
    match value {
        None => Ok(None),
        Some(v) => {
            let items = v
                .as_array()
                .ok_or_else(|| ToolError::InvalidInput("statuses must be an array".to_string()))?;
            let result = items
                .iter()
                .map(|item| {
                    let s = item.as_str().ok_or_else(|| {
                        ToolError::InvalidInput("statuses must contain strings".to_string())
                    })?;
                    match s {
                        "open" => Ok(QueueStatus::Open),
                        "in_progress" => Ok(QueueStatus::InProgress),
                        "resolved" => Ok(QueueStatus::Resolved),
                        "dismissed" => Ok(QueueStatus::Dismissed),
                        _ => Err(ToolError::InvalidInput(format!("Unknown status: {}", s))),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(result))
        }
    }
}

/// Handle fetch_work_queue tool call
#[cfg(feature = "legacy")]
pub fn handle_fetch_queue(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_fetch_queue_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.fetch_work_queue(request) {
        Ok(response) => {
            let items = response
                .items
                .into_iter()
                .map(|item| {
                    json!({
                        "id": item.id,
                        "item_type": item.item_type,
                        "severity": item.severity,
                        "created_at": item.created_at,
                        "status": item.status,
                        "provenance": item.provenance,
                        "related_tx_ids": item.related_tx_ids,
                        "summary": item.summary,
                        "tx_id": item.tx_id,
                        "document_ref": item.document_ref,
                        "metadata": item.metadata,
                    })
                })
                .collect::<Vec<_>>();

            json!({
                "content": [text_content(json!({
                    "items": items,
                    "total_count": response.total_count,
                    "offset": response.offset,
                    "limit": response.limit,
                }))],
            })
        }
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ontology_upsert_entities(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_ontology_upsert_entities_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.ontology_upsert_entities_tool(request) {
        Ok(response) => json!({
            "content": [text_content(json!({ "upserted": response.inserted_count }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

#[cfg(feature = "legacy")]
pub fn handle_ontology_upsert_edges(service: &TurboLedgerService, arguments: &Value) -> Value {
    let request = match parse_ontology_upsert_edges_request(arguments) {
        Ok(request) => request,
        Err(err) => return error_envelope(&err),
    };

    match service.ontology_upsert_edges_tool(request) {
        Ok(response) => json!({
            "content": [text_content(json!({ "upserted": response.inserted_count }))],
            "isError": false
        }),
        Err(err) => error_envelope(&err),
    }
}

fn infer_currency(account_id: &str) -> String {
    let upper = account_id.to_ascii_uppercase();
    if upper.contains("BTC") {
        "BTC".to_string()
    } else {
        "USD".to_string()
    }
}

fn required_str<'a>(obj: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    obj.get(key).and_then(Value::as_str).ok_or_else(|| {
        ToolError::InvalidInput(format!("missing or invalid `{key}` in tool arguments"))
    })
}

fn parse_ontology_path(arguments: &Value) -> Result<PathBuf, ToolError> {
    Ok(PathBuf::from(required_str(arguments, "ontology_path")?))
}

fn parse_get_raw_context_request(arguments: &Value) -> Result<GetRawContextRequest, ToolError> {
    Ok(GetRawContextRequest {
        rkyv_ref: PathBuf::from(required_str(arguments, "rkyv_ref")?),
    })
}

fn parse_document_inventory_request(
    arguments: &Value,
) -> Result<DocumentInventoryRequest, ToolError> {
    let directory = PathBuf::from(required_str(arguments, "directory")?);
    let recursive = arguments
        .get("recursive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let statuses = match arguments.get("statuses") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let raw = item.as_str().ok_or_else(|| {
                    ToolError::InvalidInput(
                        "`statuses` must contain only string status names".to_string(),
                    )
                })?;
                DocumentQueueStatusRequest::parse(raw).ok_or_else(|| {
                    ToolError::InvalidInput(format!(
                        "`statuses` contains unsupported value `{raw}`"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(ToolError::InvalidInput(
                "`statuses` must be an array of status names".to_string(),
            ))
        }
    };
    Ok(DocumentInventoryRequest {
        directory,
        recursive,
        statuses,
    })
}

fn document_status_counts(documents: &[Value]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for document in documents {
        if let Some(status) = document.get("status").and_then(Value::as_str) {
            *counts.entry(status.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

fn parse_ontology_query_path_request(
    arguments: &Value,
) -> Result<OntologyQueryPathRequest, ToolError> {
    let ontology_path = parse_ontology_path(arguments)?;
    let from_entity_id = required_str(arguments, "from_entity_id")?.to_string();
    let max_depth = match arguments.get("max_depth") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            let raw = num.as_u64().ok_or_else(|| {
                ToolError::InvalidInput("`max_depth` must be a non-negative integer".to_string())
            })?;
            Some(usize::try_from(raw).map_err(|_| {
                ToolError::InvalidInput("`max_depth` is too large for this platform".to_string())
            })?)
        }
        _ => {
            return Err(ToolError::InvalidInput(
                "`max_depth` must be null or a non-negative integer".to_string(),
            ))
        }
    };

    Ok(OntologyQueryPathRequest {
        ontology_path,
        from_entity_id,
        max_depth,
    })
}

fn parse_reconciliation_stage_request(
    arguments: &Value,
) -> Result<ReconciliationStageRequest, ToolError> {
    let source_total = required_str(arguments, "source_total")?.to_string();
    let extracted_total = required_str(arguments, "extracted_total")?.to_string();
    let posting_amounts = parse_string_array(arguments.get("posting_amounts"), "posting_amounts")?;
    Ok(ReconciliationStageRequest {
        source_total,
        extracted_total,
        posting_amounts,
    })
}

fn parse_hsm_transition_request(arguments: &Value) -> Result<HsmTransitionRequest, ToolError> {
    let target_state = required_str(arguments, "target_state")?.to_string();
    let target_substate = required_str(arguments, "target_substate")?.to_string();
    Ok(HsmTransitionRequest {
        target_state,
        target_substate,
    })
}

fn parse_hsm_resume_request(arguments: &Value) -> Result<HsmResumeRequest, ToolError> {
    let state_marker = required_str(arguments, "state_marker")?.to_string();
    Ok(HsmResumeRequest { state_marker })
}

fn parse_event_history_filter(arguments: &Value) -> Result<EventHistoryFilter, ToolError> {
    Ok(EventHistoryFilter {
        tx_id: optional_str(arguments, "tx_id"),
        document_ref: optional_str(arguments, "document_ref"),
        time_start: optional_str(arguments, "time_start"),
        time_end: optional_str(arguments, "time_end"),
    })
}

fn parse_replay_lifecycle_request(arguments: &Value) -> Result<ReplayLifecycleRequest, ToolError> {
    Ok(ReplayLifecycleRequest {
        tx_id: optional_str(arguments, "tx_id"),
        document_ref: optional_str(arguments, "document_ref"),
    })
}

fn parse_tax_assist_request(arguments: &Value) -> Result<TaxAssistRequest, ToolError> {
    let ontology_path = PathBuf::from(required_str(arguments, "ontology_path")?);
    let from_entity_id = required_str(arguments, "from_entity_id")?.to_string();
    let max_depth = parse_optional_max_depth(arguments.get("max_depth"))?;
    let reconciliation = parse_nested_reconciliation_request(arguments)?;
    Ok(TaxAssistRequest {
        ontology_path,
        from_entity_id,
        max_depth,
        reconciliation,
    })
}

fn parse_tax_evidence_chain_request(
    arguments: &Value,
) -> Result<TaxEvidenceChainRequest, ToolError> {
    let ontology_path = PathBuf::from(required_str(arguments, "ontology_path")?);
    let from_entity_id = required_str(arguments, "from_entity_id")?.to_string();
    let tx_id = optional_str(arguments, "tx_id");
    let document_ref = optional_str(arguments, "document_ref");
    Ok(TaxEvidenceChainRequest {
        ontology_path,
        from_entity_id,
        tx_id,
        document_ref,
    })
}

fn parse_tax_ambiguity_review_request(
    arguments: &Value,
) -> Result<TaxAmbiguityReviewRequest, ToolError> {
    let ontology_path = PathBuf::from(required_str(arguments, "ontology_path")?);
    let from_entity_id = required_str(arguments, "from_entity_id")?.to_string();
    let max_depth = parse_optional_max_depth(arguments.get("max_depth"))?;
    let reconciliation = parse_nested_reconciliation_request(arguments)?;
    Ok(TaxAmbiguityReviewRequest {
        ontology_path,
        from_entity_id,
        max_depth,
        reconciliation,
    })
}

fn parse_nested_reconciliation_request(
    arguments: &Value,
) -> Result<ReconciliationStageRequest, ToolError> {
    let reconciliation = arguments.get("reconciliation").ok_or_else(|| {
        ToolError::InvalidInput("missing or invalid `reconciliation` in tool arguments".to_string())
    })?;
    parse_reconciliation_stage_request(reconciliation)
}

fn parse_optional_max_depth(value: Option<&Value>) -> Result<Option<usize>, ToolError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => {
            let raw = num.as_u64().ok_or_else(|| {
                ToolError::InvalidInput("`max_depth` must be a non-negative integer".to_string())
            })?;
            let depth = usize::try_from(raw).map_err(|_| {
                ToolError::InvalidInput("`max_depth` is too large for this platform".to_string())
            })?;
            Ok(Some(depth))
        }
        _ => Err(ToolError::InvalidInput(
            "missing or invalid `max_depth` in tool arguments".to_string(),
        )),
    }
}

fn parse_optional_bytes(value: Option<&Value>) -> Result<Option<Vec<u8>>, ToolError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let num = item.as_u64().ok_or_else(|| {
                    ToolError::InvalidInput(
                        "raw_context_bytes must be an array of bytes".to_string(),
                    )
                })?;
                u8::try_from(num).map_err(|_| {
                    ToolError::InvalidInput(
                        "raw_context_bytes values must be in range 0..=255".to_string(),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(ToolError::InvalidInput(
            "raw_context_bytes must be null or an array of bytes".to_string(),
        )),
    }
}

fn parse_rows(value: Option<&Value>, field_name: &str) -> Result<Vec<TransactionInput>, ToolError> {
    let rows = value
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::InvalidInput(format!("missing or invalid `{field_name}`")))?;

    rows.iter()
        .map(|row| {
            Ok(TransactionInput {
                account_id: row
                    .get("account_id")
                    .and_then(Value::as_str)
                    .or_else(|| row.get("account").and_then(Value::as_str))
                    .ok_or_else(|| {
                        ToolError::InvalidInput(
                            "missing or invalid `account_id` in tool arguments".to_string(),
                        )
                    })?
                    .to_string(),
                date: required_str(row, "date")?.to_string(),
                amount: required_str(row, "amount")?.to_string(),
                description: required_str(row, "description")?.to_string(),
                source_ref: required_str(row, "source_ref")?.to_string(),
            })
        })
        .collect()
}

fn optional_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn parse_string_array(value: Option<&Value>, field_name: &str) -> Result<Vec<String>, ToolError> {
    let items = value
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::InvalidInput(format!("missing or invalid `{field_name}`")))?;

    items
        .iter()
        .map(|item| {
            item.as_str().map(ToString::to_string).ok_or_else(|| {
                ToolError::InvalidInput(format!("`{field_name}` must contain strings"))
            })
        })
        .collect()
}

fn parse_classify_ingested_request(
    arguments: &Value,
) -> Result<ClassifyIngestedRequest, ToolError> {
    let rule_file = PathBuf::from(required_str(arguments, "rule_file")?);
    let review_threshold = match arguments.get("review_threshold") {
        Some(Value::String(s)) => s.parse::<f64>().map_err(|_| {
            ToolError::InvalidInput("review_threshold must be a valid f64".to_string())
        })?,
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| {
            ToolError::InvalidInput("review_threshold must be a valid number".to_string())
        })?,
        _ => {
            return Err(ToolError::InvalidInput(
                "missing or invalid `review_threshold` in tool arguments".to_string(),
            ))
        }
    };
    Ok(ClassifyIngestedRequest {
        rule_file,
        review_threshold,
    })
}

fn parse_run_rhai_rule_request(arguments: &Value) -> Result<RunRhaiRuleRequest, ToolError> {
    let rule_file = PathBuf::from(required_str(arguments, "rule_file")?);
    let sample_tx = arguments.get("sample_tx").ok_or_else(|| {
        ToolError::InvalidInput("missing or invalid `sample_tx` in tool arguments".to_string())
    })?;
    Ok(RunRhaiRuleRequest {
        rule_file,
        sample_tx: SampleTxRequest {
            tx_id: required_str(sample_tx, "tx_id")?.to_string(),
            account_id: required_str(sample_tx, "account_id")?.to_string(),
            date: required_str(sample_tx, "date")?.to_string(),
            amount: required_str(sample_tx, "amount")?.to_string(),
            description: required_str(sample_tx, "description")?.to_string(),
        },
    })
}

fn parse_query_flags_request(arguments: &Value) -> Result<QueryFlagsRequest, ToolError> {
    let year = match arguments.get("year") {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| ToolError::InvalidInput("year must be a valid integer".to_string()))?
            as i32,
        _ => {
            return Err(ToolError::InvalidInput(
                "missing or invalid `year` in tool arguments".to_string(),
            ))
        }
    };
    let status = match arguments.get("status").and_then(Value::as_str) {
        Some("open") => FlagStatusRequest::Open,
        Some("resolved") => FlagStatusRequest::Resolved,
        _ => {
            return Err(ToolError::InvalidInput(
                "missing or invalid `status` in tool arguments (must be 'open' or 'resolved')"
                    .to_string(),
            ))
        }
    };
    Ok(QueryFlagsRequest { year, status })
}

fn parse_query_audit_log_request(_arguments: &Value) -> Result<QueryAuditLogRequest, ToolError> {
    Ok(QueryAuditLogRequest)
}

fn parse_classify_transaction_request(
    arguments: &Value,
) -> Result<ClassifyTransactionRequest, ToolError> {
    let tx_id = required_str(arguments, "tx_id")?.to_string();
    let category = required_str(arguments, "category")?.to_string();
    let confidence = required_str(arguments, "confidence")?.to_string();
    let note = optional_str(arguments, "note");
    let actor = required_str(arguments, "actor")?.to_string();
    Ok(ClassifyTransactionRequest {
        tx_id,
        category,
        confidence,
        note,
        actor,
    })
}

fn parse_reconcile_excel_classification_request(
    arguments: &Value,
) -> Result<ReconcileExcelClassificationRequest, ToolError> {
    let tx_id = required_str(arguments, "tx_id")?.to_string();
    let category = required_str(arguments, "category")?.to_string();
    let confidence = required_str(arguments, "confidence")?.to_string();
    let note = optional_str(arguments, "note");
    let actor = required_str(arguments, "actor")?.to_string();
    Ok(ReconcileExcelClassificationRequest {
        tx_id,
        category,
        confidence,
        note,
        actor,
    })
}

fn parse_get_schedule_summary_request(
    arguments: &Value,
) -> Result<GetScheduleSummaryRequest, ToolError> {
    let year = match arguments.get("year") {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| ToolError::InvalidInput("year must be a valid integer".to_string()))?
            as i32,
        _ => {
            return Err(ToolError::InvalidInput(
                "missing or invalid `year` in tool arguments".to_string(),
            ))
        }
    };
    let schedule = match arguments.get("schedule").and_then(Value::as_str) {
        Some("ScheduleC") => ScheduleKindRequest::ScheduleC,
        Some("ScheduleD") => ScheduleKindRequest::ScheduleD,
        Some("ScheduleE") => ScheduleKindRequest::ScheduleE,
        Some("Fbar") => ScheduleKindRequest::Fbar,
        _ => {
            return Err(ToolError::InvalidInput(
                "missing or invalid `schedule` in tool arguments (must be 'ScheduleC', 'ScheduleD', 'ScheduleE', or 'Fbar')".to_string(),
            ))
        }
    };
    Ok(GetScheduleSummaryRequest { year, schedule })
}

fn parse_export_cpa_workbook_request(
    arguments: &Value,
) -> Result<ExportCpaWorkbookRequest, ToolError> {
    let workbook_path = PathBuf::from(required_str(arguments, "workbook_path")?);
    Ok(ExportCpaWorkbookRequest { workbook_path })
}

fn parse_ontology_upsert_entities_request(
    arguments: &Value,
) -> Result<OntologyUpsertEntitiesRequest, ToolError> {
    let ontology_path = parse_ontology_path(arguments)?;
    let entities_json = arguments
        .get("entities")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolError::InvalidInput("missing or invalid `entities` in tool arguments".to_string())
        })?;
    let entities = entities_json
        .iter()
        .map(|e| {
            let kind = parse_ontology_entity_kind(e.get("kind").and_then(Value::as_str))?;
            let mut attrs = std::collections::BTreeMap::new();
            if let Some(id) = e.get("id").and_then(Value::as_str) {
                attrs.insert("id".to_string(), id.to_string());
            }
            if let Some(label) = e.get("label").and_then(Value::as_str) {
                attrs.insert("label".to_string(), label.to_string());
            }
            if let Some(obj) = e.get("properties").and_then(Value::as_object) {
                for (k, v) in obj {
                    let value = v
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string());
                    attrs.insert(k.clone(), value);
                }
            }
            let custom_kind = e
                .get("custom_kind")
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok::<crate::OntologyEntityInput, ToolError>(crate::OntologyEntityInput {
                kind,
                attrs,
                custom_kind,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let schema_store_path = arguments
        .get("schema_store_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    Ok(OntologyUpsertEntitiesRequest {
        ontology_path,
        entities,
        schema_store_path,
    })
}

fn parse_ontology_upsert_edges_request(
    arguments: &Value,
) -> Result<OntologyUpsertEdgesRequest, ToolError> {
    let ontology_path = parse_ontology_path(arguments)?;
    let edges_json = arguments
        .get("edges")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolError::InvalidInput("missing or invalid `edges` in tool arguments".to_string())
        })?;
    let edges = edges_json
        .iter()
        .map(|e| {
            let from = required_str(e, "from_id").map(|s| s.to_string())?;
            let to = required_str(e, "to_id").map(|s| s.to_string())?;
            let relation = required_str(e, "relation").map(|s| s.to_string())?;
            let provenance = e
                .get("provenance")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .map(|(k, v)| (k.clone(), v.to_string()))
                        .collect::<std::collections::BTreeMap<_, _>>()
                })
                .unwrap_or_default();
            Ok::<crate::OntologyEdgeInput, ToolError>(crate::OntologyEdgeInput {
                from,
                to,
                relation,
                provenance,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(OntologyUpsertEdgesRequest {
        ontology_path,
        edges,
    })
}

fn parse_ontology_entity_kind(raw: Option<&str>) -> Result<crate::OntologyEntityKind, ToolError> {
    match raw {
        Some("Document") => Ok(crate::OntologyEntityKind::Document),
        Some("Account") => Ok(crate::OntologyEntityKind::Account),
        Some("Institution") => Ok(crate::OntologyEntityKind::Institution),
        Some("Transaction") => Ok(crate::OntologyEntityKind::Transaction),
        Some("TaxCategory") => Ok(crate::OntologyEntityKind::TaxCategory),
        Some("EvidenceReference") => Ok(crate::OntologyEntityKind::EvidenceReference),
        Some("XeroContact") => Ok(crate::OntologyEntityKind::XeroContact),
        Some("XeroBankAccount") => Ok(crate::OntologyEntityKind::XeroBankAccount),
        Some("XeroInvoice") => Ok(crate::OntologyEntityKind::XeroInvoice),
        Some("WorkflowTag") => Ok(crate::OntologyEntityKind::WorkflowTag),
        _ => Err(ToolError::InvalidInput(
            "missing or invalid `kind` in entity (must be Document, Account, Institution, Transaction, TaxCategory, EvidenceReference, XeroContact, XeroBankAccount, XeroInvoice, or WorkflowTag)".to_string(),
        )),
    }
}

#[cfg(feature = "legacy")]
/// Parse a user-supplied node type string into the typed `arc_kit_au::NodeType`.
///
/// Accepts both canonical snake_case names and the single-char prefixes used in
/// `NodeId` strings so operators can use either form interchangeably.
fn parse_evidence_node_type(s: &str) -> Option<arc_kit_au::NodeType> {
    use arc_kit_au::NodeType;
    Some(match s {
        "source_doc" | "doc" => NodeType::SourceDoc,
        "extracted_row" | "row" => NodeType::ExtractedRow,
        "transaction" | "tx" => NodeType::Transaction,
        "classification" | "cls" => NodeType::Classification,
        "model_proposal" | "prop" => NodeType::ModelProposal,
        "operator_approval" | "approval" => NodeType::OperatorApproval,
        "workbook_row" | "wb" => NodeType::WorkbookRow,
        "validation_issue" | "vi" => NodeType::ValidationIssue,
        "rnd_activity" | "rnd" => NodeType::RndActivity,
        "tax_offset" | "tax" => NodeType::TaxOffset,
        "requirement" | "req" => NodeType::Requirement,
        "decision" | "dec" => NodeType::Decision,
        "cost" => NodeType::Cost,
        _ => return None,
    })
}

#[cfg(feature = "legacy")]
/// Canonical snake_case label for an `arc_kit_au::NodeType` (MCP output surface).
fn evidence_node_type_label(nt: arc_kit_au::NodeType) -> &'static str {
    use arc_kit_au::NodeType;
    match nt {
        NodeType::SourceDoc => "source_doc",
        NodeType::ExtractedRow => "extracted_row",
        NodeType::Transaction => "transaction",
        NodeType::Classification => "classification",
        NodeType::ModelProposal => "model_proposal",
        NodeType::OperatorApproval => "operator_approval",
        NodeType::WorkbookRow => "workbook_row",
        NodeType::ValidationIssue => "validation_issue",
        NodeType::RndActivity => "rnd_activity",
        NodeType::TaxOffset => "tax_offset",
        NodeType::Requirement => "requirement",
        NodeType::Decision => "decision",
        NodeType::Cost => "cost",
        NodeType::Unknown => "unknown",
    }
}

#[cfg(feature = "legacy")]
pub fn handle_evidence_tool(service: &TurboLedgerService, arguments: &Value) -> Value {
    use crate::contract::parse_evidence;

    let request = match parse_evidence(arguments) {
        Ok(r) => r,
        Err(err) => return error_envelope(&err),
    };

    match request {
        EvidenceArgs::ProvenanceGaps => {
            use arc_kit_au::ProvenanceScanner;
            let evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let gaps = evidence.find_missing_provenance();
            let gap_jsons: Vec<_> = gaps
                .iter()
                .map(|g| {
                    json!({
                        "tx_id": g.tx_id,
                        "has_source": g.has_source,
                        "has_classification": g.has_classification,
                        "has_approval": g.has_approval,
                        "has_export": g.has_export,
                        "is_critical": g.is_critical(),
                        "missing": g.missing.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                    })
                })
                .collect();
            json!({
                "content": [text_content(json!({
                    "action": "provenance_gaps",
                    "gaps": gap_jsons,
                    "count": gaps.len(),
                }))],
                "isError": false
            })
        }
        EvidenceArgs::TraceTx { tx_id } => {
            use arc_kit_au::EvidenceTracer;
            let evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            match evidence.trace_transaction(&tx_id) {
                Some(chain) => {
                    use arc_kit_au::ProvenanceBadge;
                    let badge = ProvenanceBadge::from(&chain);
                    json!({
                        "content": [text_content(json!({
                            "action": "trace_tx",
                            "tx_id": tx_id,
                            "provenance_badge": badge.label(),
                            "has_complete_provenance": chain.has_complete_provenance(),
                            "source_count": chain.source_count(),
                            "proposal_count": chain.proposal_count(),
                            "approval_count": chain.approval_count(),
                            "export_count": chain.export_count(),
                            "missing": chain.missing_elements(),
                        }))],
                        "isError": false
                    })
                }
                None => json!({
                    "content": [text_content(json!({
                        "action": "trace_tx",
                        "tx_id": tx_id,
                        "provenance_badge": "not_found",
                        "message": "No evidence chain found for this transaction.",
                    }))],
                    "isError": false
                }),
            }
        }
        EvidenceArgs::Summary => {
            let evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            // Single pass over all nodes to build per-type counts.
            let mut counts: std::collections::HashMap<&'static str, usize> =
                std::collections::HashMap::new();
            for node in evidence.all_nodes() {
                *counts
                    .entry(evidence_node_type_label(node.node_type()))
                    .or_insert(0) += 1;
            }
            let node_counts = json!({
                "source_docs":        counts.get("source_doc").copied().unwrap_or(0),
                "extracted_rows":     counts.get("extracted_row").copied().unwrap_or(0),
                "transactions":       counts.get("transaction").copied().unwrap_or(0),
                "classifications":    counts.get("classification").copied().unwrap_or(0),
                "model_proposals":    counts.get("model_proposal").copied().unwrap_or(0),
                "operator_approvals": counts.get("operator_approval").copied().unwrap_or(0),
                "workbook_rows":      counts.get("workbook_row").copied().unwrap_or(0),
                "validation_issues":  counts.get("validation_issue").copied().unwrap_or(0),
                "requirements":       counts.get("requirement").copied().unwrap_or(0),
                "decisions":          counts.get("decision").copied().unwrap_or(0),
                "costs":              counts.get("cost").copied().unwrap_or(0),
            });
            let wq = evidence.work_queue_summary();
            json!({
                "content": [text_content(json!({
                    "action": "summary",
                    "total_nodes": evidence.node_count(),
                    "total_edges": evidence.edge_count(),
                    "node_counts": node_counts,
                    "work_queue": {
                        "total_transactions":    wq.total_transactions,
                        "ready_to_review":       wq.ready_to_review,
                        "blocked":               wq.blocked,
                        "exported":              wq.exported,
                        "with_validation_issues":wq.with_validation_issues,
                    },
                }))],
                "isError": false
            })
        }
        EvidenceArgs::ListNodes { node_type } => {
            let evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let nodes: Vec<&arc_kit_au::EvidenceNode> = match node_type {
                Some(ref nt) => match parse_evidence_node_type(nt) {
                    Some(parsed) => evidence.nodes_of_type(parsed),
                    None => {
                        return json!({
                            "content": [text_content(json!({
                                "error": format!(
                                    "Unknown node type: {nt}. Valid types: \
                                     source_doc, extracted_row, transaction, classification, \
                                     model_proposal, operator_approval, workbook_row, validation_issue, \
                                     rnd_activity, tax_offset, requirement, decision, cost"
                                ),
                            }))],
                            "isError": true,
                        })
                    }
                },
                None => evidence.all_nodes().iter().collect(),
            };
            let node_summaries: Vec<_> = nodes
                .iter()
                .map(|n| {
                    json!({
                        "node_id":   n.node_id().to_string(),
                        "node_type": evidence_node_type_label(n.node_type()),
                    })
                })
                .collect();
            json!({
                "content": [text_content(json!({
                    "action": "list_nodes",
                    "count":  node_summaries.len(),
                    "nodes":  node_summaries,
                }))],
                "isError": false
            })
        }
        EvidenceArgs::NodeDetail { node_id } => {
            let evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let id = arc_kit_au::NodeId(node_id.clone());
            match evidence.get_node(&id) {
                Some(node) => json!({
                    "content": [text_content(json!({
                        "action":  "node_detail",
                        "node_id": node_id,
                        "node":    node,
                    }))],
                    "isError": false
                }),
                None => json!({
                    "content": [text_content(json!({
                        "action":  "node_detail",
                        "node_id": node_id,
                        "error":   "Node not found in evidence graph",
                    }))],
                    "isError": true,
                }),
            }
        }
        EvidenceArgs::ImportRequirement {
            requirement_id,
            title,
            rationale,
            source,
            status,
            related_decisions,
        } => {
            let mut evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let node = arc_kit_au::node::Requirement {
                requirement_id,
                title,
                rationale,
                source,
                status,
                related_decisions: related_decisions
                    .into_iter()
                    .map(arc_kit_au::NodeId)
                    .collect(),
                imported_at: chrono::Utc::now(),
            };
            let node_id = node.node_id();
            match evidence.add_node(arc_kit_au::EvidenceNode::Requirement(node)) {
                Ok(id) | Err(arc_kit_au::graph::GraphError::DuplicateNode(id)) => json!({
                    "content": [text_content(json!({
                        "action":  "import_requirement",
                        "node_id": id.to_string(),
                    }))],
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [text_content(json!({
                        "action": "import_requirement",
                        "node_id": node_id.to_string(),
                        "error": err.to_string(),
                    }))],
                    "isError": true,
                }),
            }
        }
        EvidenceArgs::RecordDecision {
            decision_id,
            subject,
            rationale,
            decided_by,
            related_requirements,
        } => {
            let mut evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let node = arc_kit_au::node::Decision {
                decision_id,
                subject,
                rationale,
                decided_by,
                decided_at: chrono::Utc::now(),
                related_requirements: related_requirements
                    .into_iter()
                    .map(arc_kit_au::NodeId)
                    .collect(),
            };
            match evidence.add_node(arc_kit_au::EvidenceNode::Decision(node)) {
                Ok(id) | Err(arc_kit_au::graph::GraphError::DuplicateNode(id)) => json!({
                    "content": [text_content(json!({
                        "action":  "record_decision",
                        "node_id": id.to_string(),
                    }))],
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [text_content(json!({
                        "action": "record_decision",
                        "error": err.to_string(),
                    }))],
                    "isError": true,
                }),
            }
        }
        EvidenceArgs::RecordCost {
            cost_id,
            subject,
            amount,
            currency,
            recorded_by,
            related_decision,
        } => {
            let mut evidence = match service.evidence.lock() {
                Ok(e) => e,
                Err(_) => {
                    return error_envelope(&ToolError::Internal(
                        "evidence mutex poisoned".to_string(),
                    ))
                }
            };
            let node = arc_kit_au::node::Cost {
                cost_id,
                subject,
                amount,
                currency,
                recorded_by,
                recorded_at: chrono::Utc::now(),
                related_decision: related_decision.map(arc_kit_au::NodeId),
            };
            match evidence.add_node(arc_kit_au::EvidenceNode::Cost(node)) {
                Ok(id) | Err(arc_kit_au::graph::GraphError::DuplicateNode(id)) => json!({
                    "content": [text_content(json!({
                        "action":  "record_cost",
                        "node_id": id.to_string(),
                    }))],
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [text_content(json!({
                        "action": "record_cost",
                        "error": err.to_string(),
                    }))],
                    "isError": true,
                }),
            }
        }
    }
}

/// Transport-agnostic tool dispatch. Accepts any tool call and routes it to
/// the appropriate handler. Used by both the hand-rolled stdio/HTTP server and
/// the rmcp `ServerHandler` wrapper (`LedgrrHandler`), ensuring identical
/// dispatch semantics regardless of transport.
///
/// Returns the standard `{content:[…], isError:bool}` JSON envelope.
pub fn dispatch_tool(service: &TurboLedgerService, tool_name: &str, arguments: &Value) -> Value {
    // Fire a hook for every tool call so PM/statechart hooks can observe all activity.
    service.fire_tool_event(tool_name, "dispatch", true);
    match tool_name {
        DOCUMENTS_TOOL => handle_documents_tool(service, arguments),
        REVIEW_TOOL => handle_review_tool(service, arguments),
        RECONCILIATION_TOOL => handle_reconciliation_tool(service, arguments),
        WORKFLOW_TOOL => handle_workflow_tool(service, arguments),
        AUDIT_TOOL => handle_audit_tool(service, arguments),
        TAX_TOOL => handle_tax_tool(service, arguments),
        ONTOLOGY_TOOL => handle_ontology_tool(service, arguments),
        XERO_TOOL => handle_xero_tool(service, arguments),
        EVIDENCE_TOOL => handle_evidence_tool(service, arguments),
        FOCUS_TOOL => handle_focus_tool(service, arguments),
        BUDGET_TOOL => handle_budget_tool(arguments),
        GCP_BILLING_TOOL => handle_gcp_billing_tool(arguments),
        "l3dg3rr_list_accounts" => handle_list_accounts(service),
        "l3dg3rr_get_pipeline_status" => {
            #[cfg(feature = "b00t")]
            let docling_ready = b00t_iface::docling::DoclingProcessSurface::new().is_ready();
            #[cfg(not(feature = "b00t"))]
            let docling_ready = false;
            handle_pipeline_status(true, true, docling_ready, Vec::new())
        }
        "proxy_docling_ingest_pdf" => handle_ingest_pdf(service, arguments, None),
        "proxy_rustledger_ingest_statement_rows" => {
            handle_ingest_statement_rows(service, arguments, None)
        }
        "l3dg3rr_get_raw_context" => handle_get_raw_context(service, arguments),
        "l3dg3rr_ontology_query_path" => handle_ontology_query_path(service, arguments),
        "l3dg3rr_ontology_export_snapshot" => handle_ontology_export_snapshot(service, arguments),
        "l3dg3rr_validate_reconciliation" => {
            dispatch_reconciliation(service, "validate", arguments)
        }
        "l3dg3rr_reconcile_postings" => dispatch_reconciliation(service, "reconcile", arguments),
        "l3dg3rr_commit_guarded" => dispatch_reconciliation(service, "commit", arguments),
        "l3dg3rr_hsm_transition" => dispatch_hsm(service, "transition", arguments),
        "l3dg3rr_hsm_status" => dispatch_hsm(service, "status", arguments),
        "l3dg3rr_hsm_resume" => dispatch_hsm(service, "resume", arguments),
        "l3dg3rr_event_history" => handle_event_history(service, arguments),
        "l3dg3rr_event_replay" => handle_event_replay(service, arguments),
        "l3dg3rr_tax_assist" => handle_tax_assist(service, arguments),
        "l3dg3rr_tax_evidence_chain" => handle_tax_evidence_chain(service, arguments),
        "l3dg3rr_tax_ambiguity_review" => handle_tax_ambiguity_review(service, arguments),
        "l3dg3rr_classify_ingested" => handle_classify_ingested(service, arguments),
        "l3dg3rr_query_flags" => handle_query_flags(service, arguments),
        "l3dg3rr_query_audit_log" => handle_query_audit_log(service, arguments),
        "l3dg3rr_classify_transaction" => handle_classify_transaction(service, arguments),
        "l3dg3rr_reconcile_excel_classification" => {
            handle_reconcile_excel_classification(service, arguments)
        }
        "l3dg3rr_get_schedule_summary" => handle_get_schedule_summary(service, arguments),
        "l3dg3rr_export_cpa_workbook" => handle_export_cpa_workbook(service, arguments),
        "l3dg3rr_ontology_upsert_entities" => handle_ontology_upsert_entities(service, arguments),
        "l3dg3rr_ontology_upsert_edges" => handle_ontology_upsert_edges(service, arguments),
        "l3dg3rr_plugin_info" => handle_workflow_tool(
            service,
            &json!({
                "action": "plugin_info",
                "subcommand": arguments.get("subcommand").cloned()
                    .unwrap_or(Value::String("check".to_string()))
            }),
        ),
        _ => {
            #[cfg(feature = "b00t")]
            {
                handle_external_tool(tool_name, arguments)
            }
            #[cfg(not(feature = "b00t"))]
            {
                unknown_tool_result(tool_name)
            }
        }
    }
}
