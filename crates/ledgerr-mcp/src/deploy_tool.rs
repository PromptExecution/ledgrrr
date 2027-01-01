//! `ledgerr_deploy` — deploy AUTHORIZATION + chain-of-trust recording +
//! gated self-execution (Phase 2 → sprint 2).
//!
//! The tool evaluates whether a deploy may be authorized for a given
//! (bearer, domain, witness) triple and records the decision in a
//! hash-chained, append-only ledger. Sprint 2 (b00t tasks #2/#5) adds the
//! `execute` action: under an explicit owner grant it runs an
//! OPERATOR-PROVISIONED plan (argv fixed at host startup, never supplied by
//! callers) for a target that already holds a recorded ALLOWED authorization
//! — the blessing (domain + peer witness) and the owner grant are both
//! required, and the outcome is recorded in the same chain. There is still
//! no free-form command surface and no provider SDK call: execution is a
//! configured argv under governance — the first step of the self-executing
//! goal, not an open shell.
//!
//! The durable ledger store is Postgres (owner direction: Neon; schema
//! `ledgerr_deploy`, see `deploy-ledger.schema.sql`) when
//! `LEDGERR_DEPLOY_PG_URL` is set, else the JSONL file (development). Both
//! backends re-load the stored chain at startup, so `seq` and `prev_hash`
//! continue across restarts — the hash chain stays valid across restarts,
//! and a stored chain that fails verification refuses to boot.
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
//! - `execute` — run an operator-provisioned plan for an authorized target
//!   (owner grant + recorded ALLOWED authorization + blessing all required;
//!   outcome recorded in the chain).
//!
//! # Environment configuration (host startup)
//!
//! - `LEDGERR_DEPLOY_DOMAINS` — operator-provisioned domain registry,
//!   `agent_id=domain` comma-separated (domain ∈ {bicep, terraform}).
//!   Mirrors the Phase 1 mate roster. Unset → empty registry → every
//!   `authorize` denies with `unknown_bearer` (fail-closed).
//! - `LEDGERR_DEPLOY_LEDGER` — append-only JSONL path for the ledger
//!   (default `ledgerr-deploy-ledger.jsonl` in the working directory). The
//!   stored chain is re-loaded at startup (continuity across restarts); a
//!   corrupt or broken chain refuses to boot (fail-closed).
//! - `LEDGERR_DEPLOY_PG_URL` — Postgres connection URL for the durable
//!   ledger store (b00t task #2 — owner direction: Neon/Postgres). Set →
//!   the chain lives in schema `ledgerr_deploy` (see
//!   `deploy-ledger.schema.sql`) and is re-loaded at startup. Unset → the
//!   JSONL backend above.
//! - `LEDGERR_DEPLOY_ADMIN_AGENTS` — comma-separated agent ids the operator
//!   has ALREADY approved out-of-band (the `promote_to_admin` flow); the
//!   server binary applies registration + promotion at startup. Must be a
//!   subset of the domain registry.
//! - `LEDGERR_DEPLOY_PLANS` — operator-provisioned execution plans,
//!   `target=/abs/prog;arg;arg,...` comma-separated (b00t task #5). The
//!   `execute` action runs these argvs verbatim (no shell); callers never
//!   supply commands, and the program must be an absolute path (no PATH
//!   resolution → no PATH-hijack surface). Unset → empty → every `execute`
//!   denies with `plan_missing` (fail-closed).
//! - `LEDGERR_DEPLOY_EXECUTE` — the owner grant for self-execution (b00t
//!   task #5). Must be exactly `true` to enable the `execute` action;
//!   unset/anything else → every `execute` denies with
//!   `execute_not_granted` (fail-closed).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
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
/// Sprint 2 (b00t task #5): gated self-execution of operator-provisioned plans.
pub const ACTION_EXECUTE: &str = "execute";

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
    /// Owner grant absent: `LEDGERR_DEPLOY_EXECUTE` is not exactly "true".
    /// The `execute` action is disabled fail-closed.
    ExecuteNotGranted,
    /// No recorded ALLOWED `authorize` for this (actor, domain) to execute
    /// against — the blessing must be granted AND recorded before the
    /// surface may run anything.
    AuthorizationRequired,
    /// Target has no operator-provisioned plan (`LEDGERR_DEPLOY_PLANS`).
    PlanMissing,
    /// Plan executed under owner grant + recorded authorization + peer
    /// witness; the plan exited 0.
    Executed,
    /// Plan was run but exited non-zero or failed to spawn (stdout/stderr
    /// are never recorded — low-cardinality ledger only; details go to
    /// logs, not the chain).
    ExecutionFailed,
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
            Self::ExecuteNotGranted => "execute_not_granted",
            Self::AuthorizationRequired => "authorization_required",
            Self::PlanMissing => "plan_missing",
            Self::Executed => "executed",
            Self::ExecutionFailed => "execution_failed",
        }
    }

    pub fn is_allowed(self) -> bool {
        matches!(self, Self::WitnessedInDomain | Self::Executed)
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

// ── Execution plans (operator-provisioned, sprint 2) ───────────────────────

/// target → argv (program + arguments), provisioned by the operator at host
/// startup via `LEDGERR_DEPLOY_PLANS` (`target=/abs/prog;arg;arg,...`).
///
/// The wire only ever supplies a `target` KEY: commands are never supplied
/// by callers (the plan map is closed at startup, like the domain
/// registry), and the program must be an absolute path — no PATH resolution
/// means no PATH-hijack surface.
#[derive(Debug, Clone, Default)]
pub struct DeployPlans {
    plans: HashMap<String, Vec<String>>,
}

impl DeployPlans {
    /// Parse `LEDGERR_DEPLOY_PLANS`. Unset → empty (fail-closed: every
    /// `execute` then denies with `plan_missing`). Malformed entries, empty
    /// argv, non-absolute program, oversized argv, duplicate targets →
    /// `Err` (host must not start on bad config).
    pub fn from_env() -> Result<Self, String> {
        let raw = match std::env::var("LEDGERR_DEPLOY_PLANS") {
            Ok(v) => v,
            Err(_) => return Ok(Self::default()),
        };
        let mut plans = HashMap::new();
        for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (target, argv_raw) = entry
                .split_once('=')
                .ok_or_else(|| format!("LEDGERR_DEPLOY_PLANS entry '{entry}' missing '='"))?;
            let target = target.trim();
            if target.is_empty() {
                return Err(format!("LEDGERR_DEPLOY_PLANS entry '{entry}' has empty target"));
            }
            let argv: Vec<String> = argv_raw
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            match argv.first() {
                None => {
                    return Err(format!("LEDGERR_DEPLOY_PLANS entry '{entry}' has empty argv"))
                }
                Some(prog) if !prog.starts_with('/') => {
                    return Err(format!(
                        "LEDGERR_DEPLOY_PLANS entry '{entry}': program '{prog}' must be an absolute path"
                    ))
                }
                Some(_) => {}
            }
            if argv.len() > 16 {
                return Err(format!(
                    "LEDGERR_DEPLOY_PLANS entry '{entry}': argv longer than 16 elements"
                ));
            }
            if plans.insert(target.to_string(), argv).is_some() {
                return Err(format!("LEDGERR_DEPLOY_PLANS: duplicate target '{target}'"));
            }
        }
        Ok(Self { plans })
    }

    pub fn plan_of(&self, target: &str) -> Option<&[String]> {
        self.plans.get(target).map(Vec::as_slice)
    }

    /// Stable (sorted) list of provisioned targets.
    pub fn targets(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.plans.keys().cloned().collect();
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
    /// "allowed" | "denied" | "failed" (sprint 2 execution outcome: the run
    /// was authorized and ran, but exited non-zero).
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

/// Durable backend for the chain-of-trust ledger (b00t task #2 — owner
/// direction: Neon/Postgres; JSONL remains the development/test backend).
/// Both backends answer the same question — "what is the chain so far?" —
/// and the ledger re-loads from the backend at startup so `seq` and
/// `prev_hash` continue across restarts (hash chain valid across restarts).
enum LedgerBackend {
    /// In-memory only (tests; `DeployLedger::new(None)`).
    Memory,
    /// Append-only JSONL file (development).
    Jsonl(PathBuf),
    /// Postgres (Neon in production), schema `ledgerr_deploy`. Boxed: the
    /// store owns a tokio runtime + connection (large variant).
    Postgres(Box<PgLedgerStore>),
}

impl std::fmt::Debug for LedgerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory => f.write_str("Memory"),
            Self::Jsonl(p) => write!(f, "Jsonl({})", p.display()),
            Self::Postgres(_) => f.write_str("Postgres(ledgerr_deploy)"),
        }
    }
}

/// Append-only, hash-chained decision ledger. The in-memory chain is the source
/// of truth; every record is also written through to the durable backend
/// (best effort — persistence failures are logged loudly, they never fail an
/// otherwise decided authorization). At startup the stored chain is re-loaded
/// ([`DeployLedger::open_jsonl`] / [`DeployLedger::open_postgres`]), so the
/// chain continues across restarts and a stored chain that fails verification
/// refuses to boot (fail-closed chain of trust).
#[derive(Debug)]
pub struct DeployLedger {
    records: Mutex<Vec<DeployRecord>>,
    backend: LedgerBackend,
}

impl DeployLedger {
    /// Genesis `prev_hash` for the first record: 64 zeros.
    pub const GENESIS_HASH: &'static str = "0000000000000000000000000000000000000000000000000000000000000000";

    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            backend: match path {
                Some(path) => LedgerBackend::Jsonl(path),
                None => LedgerBackend::Memory,
            },
        }
    }

    /// Open the JSONL backend, re-loading any existing chain (b00t task #2:
    /// the hash chain must stay valid across restarts). A missing file →
    /// empty chain (genesis). A malformed line or a stored chain that fails
    /// verification → `Err` (fail-closed: a corrupted chain of trust refuses
    /// to boot).
    pub fn open_jsonl(path: PathBuf) -> Result<Self, String> {
        let mut records = Vec::new();
        if path.exists() {
            let content = std::fs::read_to_string(&path)
                .map_err(|e| format!("read ledger {}: {e}", path.display()))?;
            for (i, line) in content.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let record: DeployRecord = serde_json::from_str(line).map_err(|e| {
                    format!(
                        "ledger {} line {}: malformed record: {e}",
                        path.display(),
                        i + 1
                    )
                })?;
                records.push(record);
            }
        }
        let ledger = Self {
            records: Mutex::new(records),
            backend: LedgerBackend::Jsonl(path.clone()),
        };
        if !ledger.verify_chain() {
            return Err(format!(
                "ledger {}: stored chain fails verification — refusing to boot on a broken chain of trust",
                path.display()
            ));
        }
        Ok(ledger)
    }

    /// Open the Postgres backend (b00t task #2 — owner direction:
    /// Neon/Postgres), connecting + idempotent DDL bootstrap + re-loading
    /// the stored chain. A stored chain that fails verification → `Err`
    /// (fail-closed).
    pub fn open_postgres(url: &str) -> Result<Self, String> {
        let store = PgLedgerStore::open(url)?;
        let records = store.load()?;
        let ledger = Self {
            records: Mutex::new(records),
            backend: LedgerBackend::Postgres(Box::new(store)),
        };
        if !ledger.verify_chain() {
            return Err(
                "ledgerr_deploy: stored Postgres chain fails verification — refusing to boot on a broken chain of trust".to_string(),
            );
        }
        Ok(ledger)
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

        match &self.backend {
            LedgerBackend::Memory => {}
            LedgerBackend::Jsonl(path) => {
                if let Err(e) = append_record_to_file(path, &record) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "ledgerr_deploy: ledger write-through failed (in-memory chain unaffected)"
                    );
                }
            }
            LedgerBackend::Postgres(store) => {
                if let Err(e) = store.append(&record) {
                    // Loud, not silent: the durable store is the system of
                    // record. A failed append leaves the record in memory
                    // only — on the next restart the store is authoritative
                    // and the chain would show a gap, so this must page
                    // someone (same trust model as the JSONL path: the
                    // in-memory chain is the source of truth; store failures
                    // are logged, they never fail an otherwise decided
                    // authorization).
                    tracing::error!(
                        error = %e,
                        seq = record.seq,
                        "ledgerr_deploy: POSTGRES ledger append failed — durable chain has a gap until reconciled"
                    );
                }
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

    /// The record at `seq` (1-based), if any — used by `execute` to bind a
    /// run to a recorded ALLOWED authorization (b00t task #5).
    pub fn find_by_seq(&self, seq: u64) -> Option<DeployRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|r| r.seq == seq)
            .cloned()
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

// ── Postgres durable store (b00t task #2) ──────────────────────────────────

/// The deploy ledger's DDL, checked in beside this crate (IAC applies it in
/// production; the program bootstraps only when it runs first — dev), same
/// pattern as ledgerr-cases' `schema.sql`.
const PG_DEPLOY_SCHEMA: &str = include_str!("../deploy-ledger.schema.sql");

/// Postgres backend for the deploy ledger: the shared neondb database, the
/// ledger's own schema `ledgerr_deploy` and role. Mirrors ledgerr-cases'
/// `PostgresStore` exactly: the store owns its tokio runtime, the gate stays
/// synchronous, TLS is rustls (no OpenSSL in the container).
pub struct PgLedgerStore {
    rt: tokio::runtime::Runtime,
    client: Mutex<tokio_postgres::Client>,
}

impl PgLedgerStore {
    /// Connect + make sure the schema is there (idempotent DDL). When IAC
    /// has already applied `deploy-ledger.schema.sql` and granted the role,
    /// this needs nothing but DML; when the program runs first (dev), the
    /// role needs CREATE.
    pub fn open(uri: &str) -> Result<Self, String> {
        let rt =
            tokio::runtime::Runtime::new().map_err(|e| format!("ledger runtime: {e}"))?;
        let tls = tls_connector().map_err(|e| format!("ledger tls: {e}"))?;
        let (client, connection) = rt
            .block_on(tokio_postgres::connect(uri, tls))
            .map_err(|e| format!("ledger connect: {e}"))?;
        rt.spawn(connection);
        let store = Self {
            rt,
            client: Mutex::new(client),
        };
        store.bootstrap()?;
        Ok(store)
    }

    fn client(&self) -> Result<MutexGuard<'_, tokio_postgres::Client>, String> {
        Ok(self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    fn bootstrap(&self) -> Result<(), String> {
        let client = self.client()?;
        let found: Result<Option<String>, tokio_postgres::Error> = self.rt.block_on(async {
            // `SELECT to_regclass(...)` always returns exactly one row: the value
            // is NULL when the relation is missing. Read it as an Option — a cold
            // database must take the DDL path below, not fail on a NULL column.
            // (tokio-postgres 0.7.19's `Row::get` PANICS on a failed read;
            // `try_get` is the fallible accessor — same pattern as
            // ledgerr-cases' PostgresStore.)
            let row = client
                .query_opt("SELECT to_regclass('ledgerr_deploy.record')::text", &[])
                .await?;
            match row {
                Some(row) => Ok(row.try_get::<_, Option<String>>(0)?),
                None => Ok(None),
            }
        });
        if found.map_err(|e| format!("ledger schema probe: {e}"))?.is_some() {
            return Ok(()); // IAC (or an earlier boot) already applied the DDL.
        }
        self.rt
            .block_on(client.batch_execute(PG_DEPLOY_SCHEMA))
            .map_err(|e| format!("ledger bootstrap DDL: {e}"))
    }

    /// Re-load the stored chain (oldest first). The ledger verifies the
    /// chain after load and refuses to boot on a broken one.
    pub fn load(&self) -> Result<Vec<DeployRecord>, String> {
        let client = self.client()?;
        let rows = self
            .rt
            .block_on(client.query(
                "SELECT seq, ts, actor, peer, domain, decision, reason, prev_hash, hash \
                 FROM ledgerr_deploy.record ORDER BY seq",
                &[],
            ))
            .map_err(|e| format!("ledger load: {e}"))?;
        rows.iter()
            .map(pg_record)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("ledger load row: {e}"))
    }

    /// Append one record (durable). Failures are returned, not swallowed —
    /// the caller logs them loudly (the in-memory chain stays the source of
    /// truth; see the write-through note in [`DeployLedger::record`]).
    pub fn append(&self, record: &DeployRecord) -> Result<(), String> {
        let client = self.client()?;
        let seq = record.seq as i64;
        let ts = record.ts as i64;
        self.rt
            .block_on(client.execute(
                "INSERT INTO ledgerr_deploy.record \
                 (seq, ts, actor, peer, domain, decision, reason, prev_hash, hash) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &seq,
                    &ts,
                    &record.actor,
                    &record.peer,
                    &record.domain,
                    &record.decision,
                    &record.reason,
                    &record.prev_hash,
                    &record.hash,
                ],
            ))
            .map(|_| ())
            .map_err(|e| format!("ledger append: {e}"))
    }
}

/// Row → record mapping for the PG backend — same shape as ledgerr-cases'
/// `pg_entry`: `try_get` (fallible) everywhere, because tokio-postgres
/// 0.7.19's `Row::get` PANICS on a failed read. `peer` is nullable.
fn pg_record(row: &tokio_postgres::Row) -> Result<DeployRecord, tokio_postgres::Error> {
    Ok(DeployRecord {
        seq: row.try_get::<_, i64>(0)?.max(0) as u64,
        ts: row.try_get::<_, i64>(1)?.max(0) as u64,
        actor: row.try_get(2)?,
        peer: row.try_get(3)?,
        domain: row.try_get(4)?,
        decision: row.try_get(5)?,
        reason: row.try_get(6)?,
        prev_hash: row.try_get(7)?,
        hash: row.try_get(8)?,
    })
}

/// rustls connector (webpki roots, ring provider) — same shape as
/// ledgerr-cases' `tls_connector`: Neon requires TLS, the container has no
/// OpenSSL.
fn tls_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("tls: {e}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}

// ── DeployState (registry + ledger), env-constructed ────────────────────────

/// Host-level deploy surface state: the provisioned domain registry, the
/// execution plans, the owner grant for self-execution, and the
/// chain-of-trust ledger. Built once at startup from the environment.
#[derive(Debug)]
pub struct DeployState {
    pub registry: DeployRegistry,
    pub plans: DeployPlans,
    /// Owner grant for self-execution (`LEDGERR_DEPLOY_EXECUTE == "true"`).
    pub execute_granted: bool,
    pub ledger: DeployLedger,
}

impl DeployState {
    pub fn from_env() -> Result<Self, String> {
        let registry = DeployRegistry::from_env()?;
        let plans = DeployPlans::from_env()?;
        let execute_granted = match std::env::var("LEDGERR_DEPLOY_EXECUTE") {
            Ok(v) => match v.trim() {
                "true" => true,
                "false" => false,
                other => {
                    return Err(format!(
                        "LEDGERR_DEPLOY_EXECUTE must be 'true' or 'false', got '{other}'"
                    ))
                }
            },
            Err(_) => false,
        };
        let ledger = match std::env::var("LEDGERR_DEPLOY_PG_URL") {
            Ok(url) if !url.trim().is_empty() => DeployLedger::open_postgres(url.trim())?,
            _ => {
                let path = std::env::var("LEDGERR_DEPLOY_LEDGER")
                    .ok()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("ledgerr-deploy-ledger.jsonl"));
                DeployLedger::open_jsonl(path)?
            }
        };
        Ok(Self {
            registry,
            plans,
            execute_granted,
            ledger,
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
        "note": match reason {
            DeployDecisionReason::Executed => "plan executed under owner grant + recorded authorization + peer witness; stdout/stderr are never recorded",
            DeployDecisionReason::ExecutionFailed => "plan ran but exited non-zero (or failed to spawn); stdout/stderr are never recorded",
            _ => "authorization recorded in the chain-of-trust ledger; cloud mutation happens only via owner-granted execute of operator-provisioned plans",
        },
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
        ACTION_EXECUTE => dispatch_execute(caller, arguments, gw, state),
        other => error_envelope(&format!(
            "ledgerr_deploy: unknown action '{other}'; valid: authorize, query_ledger, execute"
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

// ── execute (sprint 2 — gated self-execution, b00t task #5) ────────────────

/// Parse + validate the `execute` arguments. `Err(message)` = malformed
/// input (no ledger record — a governance decision was never reached).
fn parse_execute_args(arguments: &Value) -> Result<ExecuteRequest, String> {
    // actor/domain/target/witness share the authorize shape.
    let auth = parse_authorize_args(arguments)?;
    let authorization_seq = arguments
        .get("authorization_seq")
        .and_then(Value::as_u64)
        .filter(|s| *s >= 1)
        .ok_or_else(|| {
            "ledgerr_deploy.execute: 'authorization_seq' (the recorded ALLOWED authorize seq this run binds to) is required".to_string()
        })?;
    Ok(ExecuteRequest {
        auth,
        authorization_seq,
    })
}

struct ExecuteRequest {
    auth: AuthorizeRequest,
    authorization_seq: u64,
}

/// The execute prelude, pure (unit-testable): owner grant → blessing →
/// recorded authorization → plan presence, in that order. The first failing
/// check wins; every outcome is a closed reason code for the ledger.
///
/// `None` = every gate passed (run the plan); `Some(reason)` = deny with
/// that closed code (recorded in the chain).
// The eight arguments are the eight gate inputs (grant, registry, plans,
// bearer, domain, target, witness, authorization) — a pure function of
// them; a context struct would add indirection, not clarity.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_execute(
    execute_granted: bool,
    registry: &DeployRegistry,
    plans: &DeployPlans,
    bearer: &str,
    domain: DeployDomain,
    target: &str,
    witness: Option<&str>,
    authorization: Option<&DeployRecord>,
) -> Option<DeployDecisionReason> {
    // Owner grant first: the outermost, cheapest, fail-closed switch.
    if !execute_granted {
        return Some(DeployDecisionReason::ExecuteNotGranted);
    }
    // The blessing: same Phase 1 policy as authorize (domain separation +
    // peer witness) — execution never bypasses it.
    let bless = evaluate_deploy_policy(registry, bearer, domain, target, witness);
    if !bless.is_allowed() {
        return Some(bless);
    }
    // The recorded authorization: the run binds to an ALLOWED `authorize`
    // for the SAME actor + domain — the blessing must be granted AND in the
    // chain before the surface may run anything.
    match authorization {
        Some(record)
            if record.decision == "allowed"
                && record.actor == bearer
                && record.domain == domain.as_str() => {}
        _ => return Some(DeployDecisionReason::AuthorizationRequired),
    }
    // The plan: operator-provisioned, closed at startup.
    if plans.plan_of(target).is_none() {
        return Some(DeployDecisionReason::PlanMissing);
    }
    None
}

fn execute_envelope(
    record: &DeployRecord,
    reason: DeployDecisionReason,
    exit_code: Option<i32>,
) -> Value {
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
        "exit_code": exit_code,
        "note": match reason {
            DeployDecisionReason::Executed => "plan executed under owner grant + recorded authorization + peer witness; stdout/stderr are never recorded",
            DeployDecisionReason::ExecutionFailed => "plan ran but exited non-zero (or failed to spawn); stdout/stderr are never recorded",
            _ => "execution denied; nothing was run",
        },
    });
    json!({
        "content": [text_content(payload)],
        "isError": !allowed,
    })
}

fn dispatch_execute(
    caller: Option<&str>,
    arguments: &Value,
    gw: &LedgrrAgtGateway,
    state: &DeployState,
) -> Value {
    let req = match parse_execute_args(arguments) {
        Ok(req) => req,
        Err(message) => return error_envelope(&message),
    };

    // Anti-spoofing (same as authorize): caller identity must BE the bearer.
    if let Some(caller) = caller {
        if caller != req.auth.bearer {
            let record = state.ledger.record(
                &req.auth.bearer,
                req.auth.witness.as_deref(),
                req.auth.domain.as_str(),
                "denied",
                DeployDecisionReason::IdentityMismatch.code(),
            );
            return decision_envelope(&record, DeployDecisionReason::IdentityMismatch);
        }
    }

    // Gateway ring/policy gate: `ledgerr_deploy.execute` is Admin-ring like
    // the rest of the family (YAML `ledgerr_deploy.*` deny rule).
    let gate = gw.check_tool_call(&req.auth.bearer, TOOL, ACTION_EXECUTE);
    if !gate.allowed {
        let record = state.ledger.record(
            &req.auth.bearer,
            req.auth.witness.as_deref(),
            req.auth.domain.as_str(),
            "denied",
            DeployDecisionReason::GatewayDenied.code(),
        );
        return decision_envelope(&record, DeployDecisionReason::GatewayDenied);
    }

    // The recorded authorization this run binds to.
    let authorization = state.ledger.find_by_seq(req.authorization_seq);

    // Pure gate evaluation: owner grant → blessing → authorization → plan.
    if let Some(reason) = evaluate_execute(
        state.execute_granted,
        &state.registry,
        &state.plans,
        &req.auth.bearer,
        req.auth.domain,
        &req.auth.target,
        req.auth.witness.as_deref(),
        authorization.as_ref(),
    ) {
        let decision = if reason.is_allowed() { "allowed" } else { "denied" };
        let record = state.ledger.record(
            &req.auth.bearer,
            req.auth.witness.as_deref(),
            req.auth.domain.as_str(),
            decision,
            reason.code(),
        );
        return decision_envelope(&record, reason);
    }

    // All gates passed: run the operator-provisioned plan. argv comes from
    // the startup-provisioned registry — never from the wire — absolute
    // program path, no shell.
    let argv = state
        .plans
        .plan_of(&req.auth.target)
        .expect("plan presence checked above");
    let (prog, args) = argv.split_first().expect("argv non-empty by construction");
    let exit = std::process::Command::new(prog).args(args).output();

    match exit {
        Ok(out) if out.status.success() => {
            let record = state.ledger.record(
                &req.auth.bearer,
                req.auth.witness.as_deref(),
                req.auth.domain.as_str(),
                "allowed",
                DeployDecisionReason::Executed.code(),
            );
            execute_envelope(&record, DeployDecisionReason::Executed, out.status.code())
        }
        Ok(out) => {
            // Non-zero exit: the run was authorized and ran, but failed.
            // stdout/stderr are NEVER recorded (they may hold secrets) —
            // the chain carries the closed code only.
            let record = state.ledger.record(
                &req.auth.bearer,
                req.auth.witness.as_deref(),
                req.auth.domain.as_str(),
                "failed",
                DeployDecisionReason::ExecutionFailed.code(),
            );
            execute_envelope(&record, DeployDecisionReason::ExecutionFailed, out.status.code())
        }
        Err(e) => {
            tracing::error!(error = %e, "ledgerr_deploy: execute plan failed to spawn");
            let record = state.ledger.record(
                &req.auth.bearer,
                req.auth.witness.as_deref(),
                req.auth.domain.as_str(),
                "failed",
                DeployDecisionReason::ExecutionFailed.code(),
            );
            execute_envelope(&record, DeployDecisionReason::ExecutionFailed, None)
        }
    }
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

    // ── sprint 2: execution plans (b00t task #5) ──

    fn plans_with(pairs: &[(&str, Vec<String>)]) -> DeployPlans {
        let mut m = HashMap::new();
        for (t, argv) in pairs {
            m.insert((*t).to_string(), argv.clone());
        }
        DeployPlans { plans: m }
    }

    #[test]
    fn plans_from_env_parses_and_rejects() {
        // Valid roster.
        std::env::set_var("LEDGERR_DEPLOY_PLANS", "rg-demo=/bin/echo;deploy;rg-demo");
        let plans = DeployPlans::from_env().expect("valid plans must parse");
        let plan = plans.plan_of("rg-demo").expect("plan present");
        assert_eq!(plan[0], "/bin/echo");
        assert_eq!(plan[1], "deploy");
        assert_eq!(plan[2], "rg-demo");
        assert_eq!(plans.targets(), vec!["rg-demo"]);

        // Relative program → Err (absolute path required, no PATH hijack).
        std::env::set_var("LEDGERR_DEPLOY_PLANS", "rg-demo=echo;deploy");
        assert!(DeployPlans::from_env().is_err());

        // Missing '=' → Err.
        std::env::set_var("LEDGERR_DEPLOY_PLANS", "rg-demo");
        assert!(DeployPlans::from_env().is_err());

        // Empty argv → Err.
        std::env::set_var("LEDGERR_DEPLOY_PLANS", "rg-demo=");
        assert!(DeployPlans::from_env().is_err());

        // Duplicate target → Err.
        std::env::set_var("LEDGERR_DEPLOY_PLANS", "rg-demo=/bin/echo,rg-demo=/bin/true");
        assert!(DeployPlans::from_env().is_err());

        // Unset → empty, fail-closed.
        std::env::remove_var("LEDGERR_DEPLOY_PLANS");
        assert!(DeployPlans::from_env().unwrap().targets().is_empty());
    }

    #[test]
    fn execute_reason_codes_are_stable() {
        assert_eq!(DeployDecisionReason::Executed.code(), "executed");
        assert_eq!(DeployDecisionReason::ExecutionFailed.code(), "execution_failed");
        assert_eq!(
            DeployDecisionReason::ExecuteNotGranted.code(),
            "execute_not_granted"
        );
        assert_eq!(
            DeployDecisionReason::AuthorizationRequired.code(),
            "authorization_required"
        );
        assert_eq!(DeployDecisionReason::PlanMissing.code(), "plan_missing");
        assert!(DeployDecisionReason::Executed.is_allowed());
        assert!(!DeployDecisionReason::ExecutionFailed.is_allowed());
        assert!(!DeployDecisionReason::ExecuteNotGranted.is_allowed());
    }

    #[test]
    fn evaluate_execute_gate_order_and_codes() {
        let reg = registry(&[("bicep-ops-mate", "bicep"), ("peer-witness-mate", "bicep")]);
        let plans = plans_with(&[("rg-demo", vec!["/bin/echo".to_string()])]);
        let allowed_record = DeployRecord {
            seq: 7,
            ts: 1,
            actor: "bicep-ops-mate".to_string(),
            peer: Some("peer-witness-mate".to_string()),
            domain: "bicep".to_string(),
            decision: "allowed".to_string(),
            reason: "witnessed_in_domain".to_string(),
            prev_hash: DeployLedger::GENESIS_HASH.to_string(),
            hash: "abc".to_string(),
        };

        // No owner grant → execute_not_granted (checked first, fail-closed).
        assert_eq!(
            evaluate_execute(
                false,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                Some(&allowed_record)
            ),
            Some(DeployDecisionReason::ExecuteNotGranted)
        );

        // Grant + blessing fails (no witness) → witness_required.
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                None,
                Some(&allowed_record)
            ),
            Some(DeployDecisionReason::WitnessRequired)
        );

        // Grant + blessing OK, but no recorded authorization →
        // authorization_required.
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                None
            ),
            Some(DeployDecisionReason::AuthorizationRequired)
        );

        // Authorization references a DENIED record → authorization_required.
        let denied_record =
            DeployRecord { decision: "denied".to_string(), ..allowed_record.clone() };
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                Some(&denied_record)
            ),
            Some(DeployDecisionReason::AuthorizationRequired)
        );

        // Authorization for a DIFFERENT actor → authorization_required.
        let other_actor =
            DeployRecord { actor: "terraform-mate".to_string(), ..allowed_record.clone() };
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                Some(&other_actor)
            ),
            Some(DeployDecisionReason::AuthorizationRequired)
        );

        // All gates pass → None (run the plan).
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                Some(&allowed_record)
            ),
            None
        );

        // No plan for the target → plan_missing.
        let empty_plans = plans_with(&[]);
        assert_eq!(
            evaluate_execute(
                true,
                &reg,
                &empty_plans,
                "bicep-ops-mate",
                DeployDomain::Bicep,
                "rg-demo",
                Some("peer-witness-mate"),
                Some(&allowed_record)
            ),
            Some(DeployDecisionReason::PlanMissing)
        );
    }

    // ── sprint 2: durable ledger reload (b00t task #2) ──

    #[test]
    fn ledger_reloads_and_continues_chain_jsonl() {
        // b00t task #2: hash chain valid across restarts — a reopened
        // ledger continues seq + prev_hash from the stored chain.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ledger.jsonl");
        {
            let ledger = DeployLedger::new(Some(path.clone()));
            ledger.record("bicep-ops-mate", None, "bicep", "denied", "witness_required");
            ledger.record(
                "bicep-ops-mate",
                Some("peer-witness-mate"),
                "bicep",
                "allowed",
                "witnessed_in_domain",
            );
            // drop → "restart"
        }
        let ledger = DeployLedger::open_jsonl(path.clone()).expect("reopen must succeed");
        assert_eq!(ledger.len(), 2, "stored chain must reload");
        let last_hash = ledger.tail(1)[0].hash.clone();
        let r3 = ledger.record(
            "bicep-ops-mate",
            Some("peer-witness-mate"),
            "bicep",
            "allowed",
            "witnessed_in_domain",
        );
        assert_eq!(r3.seq, 3, "seq must continue across restart");
        assert_eq!(r3.prev_hash, last_hash, "prev_hash must continue the chain");
        assert!(ledger.verify_chain());
        // The write-through appended the new record to the same file.
        let lines = std::fs::read_to_string(path).unwrap();
        assert_eq!(lines.lines().count(), 3);
    }

    #[test]
    fn ledger_open_jsonl_rejects_malformed_and_tampered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ledger.jsonl");

        // Malformed line → Err (fail-closed boot).
        std::fs::write(&path, "{\"not\": \"a record\"}\n").expect("write");
        assert!(DeployLedger::open_jsonl(path.clone()).is_err());

        // Tampered chain (valid JSON, broken linkage) → Err.
        {
            let ledger = DeployLedger::new(Some(path.clone()));
            ledger.record("a", None, "bicep", "denied", "witness_required");
            ledger.record("a", None, "bicep", "denied", "witness_required");
        }
        let content = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
        let mut first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        first["reason"] = serde_json::Value::String("tampered".to_string());
        lines[0] = serde_json::to_string(&first).unwrap();
        std::fs::write(&path, lines.join("\n") + "\n").expect("rewrite");
        assert!(
            DeployLedger::open_jsonl(path).is_err(),
            "tampered chain must refuse to boot"
        );
    }
}
