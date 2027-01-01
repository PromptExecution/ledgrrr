//! `ledgerr_deploy` — deploy AUTHORIZATION + chain-of-trust recording (Phase 2).
//!
//! This tool is deliberately sparse: it evaluates whether a deploy may be
//! authorized for a given (bearer, domain, witness) triple and records the
//! decision in a hash-chained, append-only ledger. It NEVER executes cloud
//! mutation — no `az`, no deploy command, no provider call. Real cloud
//! mutation stays refused / owner-executed; this surface is the authorization
//! + recording layer the Phase 1 bicep-ops substrate established.
//!
//! # Governance seams
//!
//! - Ring: `ledgerr_deploy` is an Admin-ring capability
//!   (`msft_agent_gov_ledgrrr::capability_bridge::ring_for_offer`,
//!   `rings::admin_action_patterns`, and the `ledgerr-deploy-admin-only`
//!   deny rule in `policy::LEDGERR_POLICY_YAML`). Non-Admin callers are
//!   denied by `LedgrrAgtGateway::check_tool_call` before any policy check.
//! - Domain separation + witness-required: the Phase 1 policy (bicep-ops
//!   §8a/§8b) is enforced here by [`evaluate_deploy_policy`] against the
//!   operator-provisioned [`DeployRegistry`].
//! - Chain of trust: every decision (allowed or denied) appends a
//!   [`DeployRecord`] — actor + peer + seq linkage, blake3 hash chain,
//!   closed enums only. Raw targets/payloads are NEVER recorded.
//!
//! # Actions
//!
//! - `authorize` — evaluate + record a deploy authorization.
//! - `query_ledger` — read the chain-of-trust tail (read-only; not recorded).
//!
//! # Environment configuration (host startup)
//!
//! - `LEDGERR_DEPLOY_DOMAINS` — operator-provisioned domain registry,
//!   `agent_id=domain` comma-separated (domain ∈ {bicep, terraform}).
//!   Mirrors the Phase 1 mate roster. Unset → empty registry → every
//!   `authorize` denies with `unknown_bearer` (fail-closed).
//! - `LEDGERR_DEPLOY_LEDGER` — append-only JSONL path for the ledger
//!   (default `ledgerr-deploy-ledger.jsonl` in the working directory).
//! - `LEDGERR_DEPLOY_ADMIN_AGENTS` — comma-separated agent ids the operator
//!   has ALREADY approved out-of-band (the `promote_to_admin` flow); the
//!   server binary applies registration + promotion at startup. Must be a
//!   subset of the domain registry.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use msft_agent_gov_ledgrrr::LedgrrAgtGateway;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The gateway tool name this module dispatches (re-exported from contract
/// so the handler, the bin gate, and tests all agree on one spelling).
pub const TOOL: &str = crate::contract::DEPLOY_TOOL;

/// Gateway action strings handed to `check_tool_call` (dot-notation actions
/// `ledgerr_deploy.authorize` / `ledgerr_deploy.query_ledger`).
pub const ACTION_AUTHORIZE: &str = "authorize";
pub const ACTION_QUERY_LEDGER: &str = "query_ledger";

// ── Closed domain enum (Phase 1) ────────────────────────────────────────────

/// The closed domain enum Phase 1 established (`"bicep"` / `"terraform"`).
/// Adding a domain here is a deliberate, reviewed change — the enum is the
/// boundary, not free-form strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeployDomain {
    Bicep,
    Terraform,
}

impl DeployDomain {
    pub const ALL: [&'static str; 2] = ["bicep", "terraform"];

    /// Parse a wire value. Exact lowercase match only — the closed enum is
    /// the contract; case-folding would let near-misses slip into the ledger.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bicep" => Some(Self::Bicep),
            "terraform" => Some(Self::Terraform),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bicep => "bicep",
            Self::Terraform => "terraform",
        }
    }
}

// ── Closed decision-reason enum ─────────────────────────────────────────────

/// Every reason a `ledgerr_deploy.authorize` decision can carry. Closed set:
/// the ledger records this code, never free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployDecisionReason {
    /// In-domain bearer, peer witness present and in-domain. ALLOWED.
    WitnessedInDomain,
    /// Bearer is not in the operator-provisioned domain registry.
    UnknownBearer,
    /// Bearer's provisioned domain ≠ requested domain (Phase 1 §8a —
    /// domain separation).
    BearerDomainMismatch,
    /// No witness supplied (Phase 1 §8b — witness required).
    WitnessRequired,
    /// Supplied witness is not in the domain registry.
    UnknownWitness,
    /// Supplied witness is provisioned in a different domain.
    WitnessDomainMismatch,
    /// Bearer supplied itself as witness — a peer must be another agent.
    SelfWitness,
    /// Deploy target missing or empty (presence-checked, never recorded).
    TargetMissing,
    /// Caller identity (X-Agent-Id / LEDGERR_MCP_AGENT_ID) ≠ actor field —
    /// anti-spoofing guard.
    IdentityMismatch,
    /// `LedgrrAgtGateway::check_tool_call` denied the bearer (ring/policy/
    /// lifecycle). Details stay at the gateway layer; the ledger records the
    /// closed code only.
    GatewayDenied,
    /// `query_ledger` called without a caller identity.
    NoIdentity,
}

impl DeployDecisionReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::WitnessedInDomain => "witnessed_in_domain",
            Self::UnknownBearer => "unknown_bearer",
            Self::BearerDomainMismatch => "bearer_domain_mismatch",
            Self::WitnessRequired => "witness_required",
            Self::UnknownWitness => "unknown_witness",
            Self::WitnessDomainMismatch => "witness_domain_mismatch",
            Self::SelfWitness => "self_witness",
            Self::TargetMissing => "target_missing",
            Self::IdentityMismatch => "identity_mismatch",
            Self::GatewayDenied => "gateway_denied",
            Self::NoIdentity => "no_identity",
        }
    }

    pub fn is_allowed(self) -> bool {
        matches!(self, Self::WitnessedInDomain)
    }
}

// ── Domain registry (operator-provisioned) ──────────────────────────────────

/// agent_id → domain, provisioned by the operator at host startup. Mirrors
/// the Phase 1 mate roster: each mate is an agent-id-shaped id with a domain
/// attribute.
#[derive(Debug, Clone, Default)]
pub struct DeployRegistry {
    domains: HashMap<String, DeployDomain>,
}

impl DeployRegistry {
    /// Parse `LEDGERR_DEPLOY_DOMAINS` (`agent_id=domain,...`).
    ///
    /// Unset → empty registry (fail-closed: every authorize then denies with
    /// `unknown_bearer`). Malformed entries, unknown domains, duplicate ids,
    /// or empty ids → `Err` (host must not start on bad config).
    pub fn from_env() -> Result<Self, String> {
        let raw = match std::env::var("LEDGERR_DEPLOY_DOMAINS") {
            Ok(v) => v,
            Err(_) => return Ok(Self::default()),
        };
        let mut domains = HashMap::new();
        for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (id, domain) = entry
                .split_once('=')
                .ok_or_else(|| format!("LEDGERR_DEPLOY_DOMAINS entry '{entry}' missing '='"))?;
            let id = id.trim();
            let domain = domain.trim();
            if id.is_empty() {
                return Err(format!("LEDGERR_DEPLOY_DOMAINS entry '{entry}' has empty agent_id"));
            }
            let parsed = DeployDomain::parse(domain).ok_or_else(|| {
                format!(
                    "LEDGERR_DEPLOY_DOMAINS entry '{entry}': domain '{domain}' not in closed enum {:?}",
                    DeployDomain::ALL
                )
            })?;
            if domains.insert(id.to_string(), parsed).is_some() {
                return Err(format!("LEDGERR_DEPLOY_DOMAINS: duplicate agent_id '{id}'"));
            }
        }
        Ok(Self { domains })
    }

    pub fn domain_of(&self, agent_id: &str) -> Option<DeployDomain> {
        self.domains.get(agent_id).copied()
    }

    pub fn contains(&self, agent_id: &str) -> bool {
        self.domains.contains_key(agent_id)
    }

    /// Stable (sorted) list of provisioned agent ids — used by the server
    /// binary's startup registration bootstrap.
    pub fn agent_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.domains.keys().cloned().collect();
        ids.sort();
        ids
    }
}

// ── Chain-of-trust ledger ───────────────────────────────────────────────────

/// One chain-of-trust record. Low-cardinality only: actor/peer are agent ids
/// (identifiers, not payloads), domain/decision/reason are closed enums, and
/// the deploy target is NEVER recorded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeployRecord {
    pub seq: u64,
    /// Unix seconds at record time.
    pub ts: u64,
    /// Bearer agent_id (the actor).
    pub actor: String,
    /// Witness agent_id as supplied, if any (the peer).
    pub peer: Option<String>,
    /// Requested domain (closed enum string).
    pub domain: String,
    /// "allowed" | "denied".
    pub decision: String,
    /// Closed [`DeployDecisionReason`] code.
    pub reason: String,
    /// Blake3 hex of the previous record (genesis constant for seq 1).
    pub prev_hash: String,
    /// Blake3 hex of `prev_hash || canonical payload of this record`.
    pub hash: String,
}

impl DeployRecord {
    /// Canonical serialized payload used for hashing (all fields except
    /// `hash`). Field order is fixed by the `json!` construction, so the
    /// digest is deterministic.
    fn canonical_payload(&self) -> String {
        json!({
            "seq": self.seq,
            "ts": self.ts,
            "actor": self.actor,
            "peer": self.peer,
            "domain": self.domain,
            "decision": self.decision,
            "reason": self.reason,
            "prev_hash": self.prev_hash,
        })
        .to_string()
    }

    fn compute_hash(&self) -> String {
        let mut input = Vec::with_capacity(self.prev_hash.len() + 64);
        input.extend_from_slice(self.prev_hash.as_bytes());
        input.extend_from_slice(self.canonical_payload().as_bytes());
        blake3::hash(&input).to_hex().to_string()
    }
}

/// Append-only, hash-chained decision ledger. In-memory chain is the source
/// of truth; every record is also written through to a JSONL file (best
/// effort — persistence failures are logged, they never fail an otherwise
/// decided authorization).
#[derive(Debug)]
pub struct DeployLedger {
    records: Mutex<Vec<DeployRecord>>,
    path: Option<PathBuf>,
}

impl DeployLedger {
    /// Genesis `prev_hash` for the first record: 64 zeros.
    pub const GENESIS_HASH: &'static str = "0000000000000000000000000000000000000000000000000000000000000000";

    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            path,
        }
    }

    /// Append a decision record. Returns the recorded entry.
    pub fn record(
        &self,
        actor: &str,
        peer: Option<&str>,
        domain: &str,
        decision: &str,
        reason: &str,
    ) -> DeployRecord {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let seq = records.len() as u64 + 1;
        let prev_hash = records
            .last()
            .map(|r| r.hash.clone())
            .unwrap_or_else(|| Self::GENESIS_HASH.to_string());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut record = DeployRecord {
            seq,
            ts,
            actor: actor.to_string(),
            peer: peer.map(str::to_string),
            domain: domain.to_string(),
            decision: decision.to_string(),
            reason: reason.to_string(),
            prev_hash,
            hash: String::new(),
        };
        record.hash = record.compute_hash();
        records.push(record.clone());
        drop(records);

        if let Some(path) = &self.path {
            if let Err(e) = append_record_to_file(path, &record) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "ledgerr_deploy: ledger write-through failed (in-memory chain unaffected)"
                );
            }
        }
        record
    }

    /// Most recent `n` records, oldest-first within the window.
    pub fn tail(&self, n: usize) -> Vec<DeployRecord> {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let start = records.len().saturating_sub(n);
        records[start..].to_vec()
    }

    pub fn len(&self) -> usize {
        self.records
            .lock()
            .map(|r| r.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-verify the whole hash chain (genesis linkage + per-record digests).
    pub fn verify_chain(&self) -> bool {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let mut prev_hash = Self::GENESIS_HASH.to_string();
        for (i, record) in records.iter().enumerate() {
            if record.seq != i as u64 + 1 || record.prev_hash != prev_hash {
                return false;
            }
            if record.compute_hash() != record.hash {
                return false;
            }
            prev_hash = record.hash.clone();
        }
        true
    }
}

fn append_record_to_file(path: &Path, record: &DeployRecord) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_string(record).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("serialize ledger record: {e}"))
    })?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.flush()
}

// ── DeployState (registry + ledger), env-constructed ────────────────────────

/// Host-level deploy surface state: the provisioned domain registry plus the
/// chain-of-trust ledger. Built once at startup from the environment.
#[derive(Debug)]
pub struct DeployState {
    pub registry: DeployRegistry,
    pub ledger: DeployLedger,
}

impl DeployState {
    pub fn from_env() -> Result<Self, String> {
        let registry = DeployRegistry::from_env()?;
        let path = std::env::var("LEDGERR_DEPLOY_LEDGER")
            .ok()
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from("ledgerr-deploy-ledger.jsonl")));
        Ok(Self {
            registry,
            ledger: DeployLedger::new(path),
        })
    }
}

// ── Policy evaluation (pure — unit-testable without a gateway) ──────────────

/// Evaluate the Phase 1 deploy policy (domain separation + witness required)
/// for a parsed authorize request. Pure function of the registry + request;
/// the caller is responsible for the gateway ring gate and the anti-spoofing
/// identity check before consulting this.
pub fn evaluate_deploy_policy(
    registry: &DeployRegistry,
    bearer: &str,
    domain: DeployDomain,
    target: &str,
    witness: Option<&str>,
) -> DeployDecisionReason {
    // Domain separation (Phase 1 §8a): the bearer must be provisioned in the
    // requested domain.
    match registry.domain_of(bearer) {
        None => return DeployDecisionReason::UnknownBearer,
        Some(provisioned) if provisioned != domain => {
            return DeployDecisionReason::BearerDomainMismatch
        }
        Some(_) => {}
    }
    // Witness required (Phase 1 §8b): a peer witness, in-domain, and a
    // different agent than the bearer.
    let Some(witness) = witness else {
        return DeployDecisionReason::WitnessRequired;
    };
    if witness == bearer {
        return DeployDecisionReason::SelfWitness;
    }
    match registry.domain_of(witness) {
        None => return DeployDecisionReason::UnknownWitness,
        Some(witness_domain) if witness_domain != domain => {
            return DeployDecisionReason::WitnessDomainMismatch
        }
        Some(_) => {}
    }
    if target.is_empty() {
        return DeployDecisionReason::TargetMissing;
    }
    DeployDecisionReason::WitnessedInDomain
}

// ── Dispatch ────────────────────────────────────────────────────────────────

fn text_content(payload: Value) -> Value {
    json!({ "type": "text", "text": payload.to_string() })
}

fn error_envelope(message: &str) -> Value {
    json!({
        "content": [text_content(json!({
            "isError": true,
            "error_type": "InvalidInput",
            "message": message
        }))],
        "isError": true
    })
}

fn decision_envelope(record: &DeployRecord, reason: DeployDecisionReason) -> Value {
    let allowed = reason.is_allowed();
    let payload = json!({
        "isError": !allowed,
        "error_type": if allowed { Value::Null } else { json!("DeployPolicyDenied") },
        "authorized": allowed,
        "decision": record.decision,
        "reason": record.reason,
        "domain": record.domain,
        "actor": record.actor,
        "peer": record.peer,
        "seq": record.seq,
        "hash": record.hash,
        "note": "authorization + record only — no cloud mutation is executed by this surface",
    });
    json!({
        "content": [text_content(payload)],
        "isError": !allowed,
    })
}

/// Parse + validate the `authorize` arguments. `Err(message)` means malformed
/// input (no ledger record — a governance decision was never reached).
fn parse_authorize_args(arguments: &Value) -> Result<AuthorizeRequest, String> {
    let actor = arguments
        .get("actor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ledgerr_deploy.authorize: 'actor' (agent_id) is required".to_string())?;
    let domain_raw = arguments
        .get("domain")
        .and_then(Value::as_str)
        .ok_or_else(|| "ledgerr_deploy.authorize: 'domain' is required".to_string())?;
    let domain = DeployDomain::parse(domain_raw).ok_or_else(|| {
        format!(
            "ledgerr_deploy.authorize: domain '{domain_raw}' not in closed enum {:?}",
            DeployDomain::ALL
        )
    })?;
    let target = arguments
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let witness = arguments
        .get("witness")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Ok(AuthorizeRequest {
        // Wire field is `actor` (NOT `bearer`): the MCP response scanner's
        // `key_hint` heuristic classifies any key containing "bearer" as a
        // BearerToken credential → `block_on_suspicious_payload` would deny
        // every authorize request. `actor` matches the ledger record shape
        // (actor + peer) and is scanner-inert.
        bearer: actor.to_string(),
        domain,
        target,
        witness: witness.map(str::to_string),
    })
}

struct AuthorizeRequest {
    bearer: String,
    domain: DeployDomain,
    target: String,
    witness: Option<String>,
}

/// Dispatch `ledgerr_deploy`.
///
/// - `caller`: the transport caller identity (`X-Agent-Id` header over HTTP,
///   `LEDGERR_MCP_AGENT_ID` over stdio), if configured.
/// - `gw`: the process gateway — `check_tool_call` gates the bearer's ring.
/// - `state`: the deploy registry + ledger.
pub fn dispatch(
    caller: Option<&str>,
    arguments: &Value,
    gw: &LedgrrAgtGateway,
    state: &DeployState,
) -> Value {
    let action = arguments.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        ACTION_AUTHORIZE => dispatch_authorize(caller, arguments, gw, state),
        ACTION_QUERY_LEDGER => dispatch_query_ledger(caller, arguments, gw, state),
        other => error_envelope(&format!(
            "ledgerr_deploy: unknown action '{other}'; valid: authorize, query_ledger"
        )),
    }
}

fn dispatch_authorize(
    caller: Option<&str>,
    arguments: &Value,
    gw: &LedgrrAgtGateway,
    state: &DeployState,
) -> Value {
    let req = match parse_authorize_args(arguments) {
        Ok(req) => req,
        Err(message) => return error_envelope(&message),
    };

    // Anti-spoofing: when the transport carries a caller identity, it must
    // BE the bearer — an agent may not authorize a deploy as another agent.
    if let Some(caller) = caller {
        if caller != req.bearer {
            let record = state.ledger.record(
                &req.bearer,
                req.witness.as_deref(),
                req.domain.as_str(),
                "denied",
                DeployDecisionReason::IdentityMismatch.code(),
            );
            return decision_envelope(&record, DeployDecisionReason::IdentityMismatch);
        }
    }

    // Gateway ring/policy gate on the bearer: `ledgerr_deploy` is an
    // Admin-ring capability — Standard/Restricted/Sandboxed bearers are
    // denied here (YAML `ledgerr-deploy-admin-only` rule / Sandboxed
    // short-circuit), Admin bypasses.
    let gate = gw.check_tool_call(&req.bearer, TOOL, ACTION_AUTHORIZE);
    if !gate.allowed {
        let record = state.ledger.record(
            &req.bearer,
            req.witness.as_deref(),
            req.domain.as_str(),
            "denied",
            DeployDecisionReason::GatewayDenied.code(),
        );
        return decision_envelope(&record, DeployDecisionReason::GatewayDenied);
    }

    // Phase 1 policy: domain separation + witness required.
    let reason = evaluate_deploy_policy(
        &state.registry,
        &req.bearer,
        req.domain,
        &req.target,
        req.witness.as_deref(),
    );
    let decision = if reason.is_allowed() {
        "allowed"
    } else {
        "denied"
    };
    let record = state.ledger.record(
        &req.bearer,
        req.witness.as_deref(),
        req.domain.as_str(),
        decision,
        reason.code(),
    );
    decision_envelope(&record, reason)
}

fn dispatch_query_ledger(
    caller: Option<&str>,
    arguments: &Value,
    gw: &LedgrrAgtGateway,
    state: &DeployState,
) -> Value {
    let Some(caller) = caller else {
        return json!({
            "content": [text_content(json!({
                "isError": true,
                "error_type": "DeployPolicyDenied",
                "decision": "denied",
                "reason": DeployDecisionReason::NoIdentity.code(),
                "message": "ledgerr_deploy.query_ledger requires a caller identity (X-Agent-Id / LEDGERR_MCP_AGENT_ID)"
            }))],
            "isError": true,
        });
    };

    // Read-surface ring gate: same Admin-only family rules as authorize
    // (Standard/Restricted callers are denied by the same YAML rule).
    let gate = gw.check_tool_call(caller, TOOL, ACTION_QUERY_LEDGER);
    if !gate.allowed {
        return json!({
            "content": [text_content(json!({
                "isError": true,
                "error_type": "DeployPolicyDenied",
                "decision": "denied",
                "reason": DeployDecisionReason::GatewayDenied.code(),
                "message": format!("gateway denied query_ledger: {}", gate.reason.as_deref().unwrap_or("no reason"))
            }))],
            "isError": true,
        });
    }

    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let records = state.ledger.tail(limit);
    json!({
        "content": [text_content(json!({
            "isError": false,
            "entries": records.len(),
            "total": state.ledger.len(),
            "chain_valid": state.ledger.verify_chain(),
            "records": records,
        }))],
        "isError": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(pairs: &[(&str, &str)]) -> DeployRegistry {
        let mut domains = HashMap::new();
        for (id, domain) in pairs {
            domains.insert((*id).to_string(), DeployDomain::parse(domain).unwrap());
        }
        DeployRegistry { domains }
    }

    // ── domain enum ──

    #[test]
    fn domain_parse_is_exact_and_closed() {
        assert_eq!(DeployDomain::parse("bicep"), Some(DeployDomain::Bicep));
        assert_eq!(DeployDomain::parse("terraform"), Some(DeployDomain::Terraform));
        assert_eq!(DeployDomain::parse("Bicep"), None);
        assert_eq!(DeployDomain::parse("github"), None);
        assert_eq!(DeployDomain::parse(""), None);
    }

    // ── registry parsing ──

    #[test]
    fn registry_from_env_parses_and_rejects() {
        // Valid roster.
        std::env::set_var("LEDGERR_DEPLOY_DOMAINS", "bicep-ops-mate=bicep, terraform-mate = terraform ");
        let reg = DeployRegistry::from_env().expect("valid roster must parse");
        assert_eq!(reg.domain_of("bicep-ops-mate"), Some(DeployDomain::Bicep));
        assert_eq!(reg.domain_of("terraform-mate"), Some(DeployDomain::Terraform));
        assert_eq!(reg.agent_ids(), vec!["bicep-ops-mate", "terraform-mate"]);

        // Unknown domain → Err.
        std::env::set_var("LEDGERR_DEPLOY_DOMAINS", "mate=github");
        assert!(DeployRegistry::from_env().is_err());

        // Missing '=' → Err.
        std::env::set_var("LEDGERR_DEPLOY_DOMAINS", "bicep-ops-mate");
        assert!(DeployRegistry::from_env().is_err());

        // Duplicate id → Err.
        std::env::set_var(
            "LEDGERR_DEPLOY_DOMAINS",
            "a=bicep,a=terraform",
        );
        assert!(DeployRegistry::from_env().is_err());

        std::env::remove_var("LEDGERR_DEPLOY_DOMAINS");
    }

    // ── policy matrix (Phase 1 §8a/§8b semantics) ──

    #[test]
    fn policy_allows_in_domain_witnessed_deploy() {
        let reg = registry(&[("bicep-ops-mate", "bicep"), ("peer-witness-mate", "bicep")]);
        let reason = evaluate_deploy_policy(
            &reg,
            "bicep-ops-mate",
            DeployDomain::Bicep,
            "rg-bicep-ops",
            Some("peer-witness-mate"),
        );
        assert_eq!(reason, DeployDecisionReason::WitnessedInDomain);
        assert!(reason.is_allowed());
    }

    #[test]
    fn policy_denies_out_of_domain_bearer() {
        // Phase 1 §8a mirror: terraform-mate cannot deploy in bicep.
        let reg = registry(&[("bicep-ops-mate", "bicep"), ("terraform-mate", "terraform")]);
        let reason = evaluate_deploy_policy(
            &reg,
            "terraform-mate",
            DeployDomain::Bicep,
            "rg-bicep-ops",
            Some("peer-witness-mate"),
        );
        assert_eq!(reason, DeployDecisionReason::BearerDomainMismatch);
    }

    #[test]
    fn policy_denies_missing_witness() {
        // Phase 1 §8b mirror.
        let reg = registry(&[("bicep-ops-mate", "bicep")]);
        let reason = evaluate_deploy_policy(&reg, "bicep-ops-mate", DeployDomain::Bicep, "rg-x", None);
        assert_eq!(reason, DeployDecisionReason::WitnessRequired);
    }

    #[test]
    fn policy_denies_self_witness() {
        let reg = registry(&[("bicep-ops-mate", "bicep")]);
        let reason = evaluate_deploy_policy(
            &reg,
            "bicep-ops-mate",
            DeployDomain::Bicep,
            "rg-x",
            Some("bicep-ops-mate"),
        );
        assert_eq!(reason, DeployDecisionReason::SelfWitness);
    }

    #[test]
    fn policy_denies_out_of_domain_witness() {
        let reg = registry(&[("bicep-ops-mate", "bicep"), ("terraform-mate", "terraform")]);
        let reason = evaluate_deploy_policy(
            &reg,
            "bicep-ops-mate",
            DeployDomain::Bicep,
            "rg-x",
            Some("terraform-mate"),
        );
        assert_eq!(reason, DeployDecisionReason::WitnessDomainMismatch);
    }

    #[test]
    fn policy_denies_unknown_bearer_and_empty_target() {
        let reg = registry(&[("bicep-ops-mate", "bicep"), ("peer-witness-mate", "bicep")]);
        assert_eq!(
            evaluate_deploy_policy(&reg, "stranger-mate", DeployDomain::Bicep, "rg-x", Some("peer-witness-mate")),
            DeployDecisionReason::UnknownBearer
        );
        assert_eq!(
            evaluate_deploy_policy(&reg, "bicep-ops-mate", DeployDomain::Bicep, "", Some("peer-witness-mate")),
            DeployDecisionReason::TargetMissing
        );
    }

    // ── ledger chain ──

    #[test]
    fn ledger_chains_hashes_and_verifies() {
        let ledger = DeployLedger::new(None);
        assert!(ledger.verify_chain(), "empty chain verifies");

        let r1 = ledger.record("bicep-ops-mate", None, "bicep", "denied", "witness_required");
        assert_eq!(r1.seq, 1);
        assert_eq!(r1.prev_hash, DeployLedger::GENESIS_HASH);
        assert!(!r1.hash.is_empty());

        let r2 = ledger.record(
            "bicep-ops-mate",
            Some("peer-witness-mate"),
            "bicep",
            "allowed",
            "witnessed_in_domain",
        );
        assert_eq!(r2.seq, 2);
        assert_eq!(r2.prev_hash, r1.hash, "seq linkage: prev_hash must chain");
        assert!(ledger.verify_chain());

        // Tamper with a record → chain must fail verification.
        ledger.records.lock().unwrap()[0].reason = "tampered".to_string();
        assert!(!ledger.verify_chain(), "tampered chain must not verify");
    }

    #[test]
    fn ledger_tail_returns_recent_window() {
        let ledger = DeployLedger::new(None);
        for _ in 0..5 {
            ledger.record("a", None, "bicep", "denied", "witness_required");
        }
        let tail = ledger.tail(3);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0].seq, 3);
        assert_eq!(tail[2].seq, 5);
    }
}
