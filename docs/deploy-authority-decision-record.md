# Deploy authority — decision record (sprint 2)

Owner rulings of 2027-01-01 on the four open items from the Phase 2
`ledgerr_deploy` merge (ledgrrr#297 / infrastructure#576), and what sprint 2
(b00t tasks #2–#5) implemented for each. Tracked as b00t tasks in the
infrastructure scope; this record is the durable decision document.

## 1. Ledger storage (b00t task #2) — DECIDED: Postgres (Neon)

**Ruling:** the chain-of-trust ledger belongs in a durable store — an
S3/R2 bucket, or Neon/Postgres (the latter optionally with a foreign data
wrapper to the bucket).

**Implemented:** `ledgerr_deploy` gains a second ledger backend, mirroring
ledgerr-cases' `PostgresStore` pattern exactly ("two backends, one
semantics"):

- `LEDGERR_DEPLOY_PG_URL` set → the chain lives in schema `ledgerr_deploy`
  (DDL: `crates/ledgerr-mcp/deploy-ledger.schema.sql` — idempotent,
  append-only triggers, own schema + own role, IAC applies it in production;
  the program bootstraps only when it runs first, dev-style).
- Unset → the JSONL file (development/tests), unchanged semantics.
- **Both backends re-load the stored chain at startup**, so `seq` and
  `prev_hash` continue across restarts — the acceptance criterion "hash
  chain remains valid across restarts" — and a stored chain that fails
  verification **refuses to boot** (fail-closed chain of trust). A
  malformed JSONL line or a tampered chain is a boot error, not a warning.
- Write-through keeps the Phase 2 trust model: the in-memory chain is the
  source of truth; store failures are logged loudly (Postgres failures at
  `error` level — "durable chain has a gap until reconciled"), they never
  fail an otherwise decided authorization. Operational answer for a failing
  store: the gateway is unhealthy until reconciled; the store is the system
  of record.
- Neon production rollout: IAC applies the schema + grants the
  `ledgerr_deploy` role (grants documented in the schema file header), the
  host sets `LEDGERR_DEPLOY_PG_URL` to the Neon URL. The Neon credential
  (`back0ffice-neon-db-password`, GCP project `small-wildflower-42529776`)
  is not reachable from the build hosts (verified: PERMISSION_DENIED for
  both available identities) — that hand-off is an owner/IAC step, not a
  code step.

**Store choice:** Postgres/Neon chosen over S3/R2 for the primary store:
the ledger is a relational, transactional, queryable chain (ordered `seq`,
point lookups by seq for execute-binding), and the cases gate already runs
this exact pattern against the shared neondb. An FDW to an S3/R2 bucket can
be added later for archive/export without changing the record shape (the
columns mirror the JSONL serde shape verbatim, so a one-shot migration or
FDW mapping is trivial).

## 2. Witness ring floor (b00t task #3) — DECIDED: Standard accepted for now

**Ruling:** witness ring requirement TBD; Standard-ring witnesses (in-domain
peers) are accepted for now. Recorded as a task note; revisit when the
deploy-authority model matures (e.g. require Admin-ring witnesses). No code
change: `evaluate_deploy_policy` already enforces in-domain peer witness,
which is the accepted floor.

## 3. Token issuance (b00t task #4) — GAP DOCUMENTED + GATED

**The gap (pre-sprint 2):** `POST /session` issued a session token to ANY
presented `agent_id` with no operator credential. The anti-spoof binding
links token→header, not token→operator-approval: anyone who could reach the
port could mint a token for any agent, including Admin-ring ones. Acceptable
LAN-bound; not acceptable for wider exposure.

**Implemented:** issuance is gated behind an operator credential:

- `LEDGERR_MCP_ISSUE_TOKEN` (read once at startup) — the operator
  credential. `POST /session` now requires
  `Authorization: Bearer <LEDGERR_MCP_ISSUE_TOKEN>` (constant-time compare,
  `http_transport::operator_bearer_matches`).
- **Unset → issuance DISABLED, fail-closed**: every `/session` request gets
  `{"error": ..., "code": 403}`; no token is ever issued. The server logs a
  warning at startup. This is the secure default — a deployment that forgot
  the credential gets a disabled token fountain, not an open one.
- The gateway's internal `issue_session` (used by tests and the stdio path)
  is unchanged; the gate lives at the HTTP route layer
  (`http_transport::gated_issue_session`), so the wire surface is where the
  exposure was.

**Remaining (subsequent sprint, tracked):** rotate/audit issuance; bind
issued tokens to an operator *approval event* (not just a shared
credential) if the surface is ever exposed beyond LAN.

## 4. Self-execution (b00t task #5) — GOAL; first gated step implemented

**Ruling:** ultimately this surface should self-execute the deploy — that is
the goal. Sprint 2 implements the first governed step, not an open shell:

- New action `ledgerr_deploy.execute` (Admin-ring like the rest of the
  family, `ledgerr_deploy.*` policy rule).
- **Owner grant:** `LEDGERR_DEPLOY_EXECUTE` must be exactly `true`. Unset or
  anything else → every execute denies `execute_not_granted` (fail-closed).
  The grant is the operator's explicit opt-in at host startup — the
  "explicit owner grant" the Phase 1/2 requirements demanded for `create`
  mode.
- **The blessing is not bypassed:** execute re-runs `evaluate_deploy_policy`
  (domain separation + peer witness) AND binds to a recorded ALLOWED
  `authorize` (`authorization_seq` must reference a chain record that is
  allowed, same actor, same domain — `authorization_required` otherwise).
- **Plans are operator-provisioned, closed at startup:**
  `LEDGERR_DEPLOY_PLANS` = `target=/abs/prog;arg;arg,...`. The wire only
  ever supplies a `target` key — commands are never supplied by callers —
  and the program must be an absolute path (no PATH resolution → no
  PATH-hijack surface). No plan → `plan_missing` (fail-closed).
- **Execution:** `std::process::Command` with the provisioned argv (no
  shell). Outcome recorded in the same hash chain: `executed` (decision
  `allowed`) or `execution_failed` (decision `failed`, non-zero exit or
  spawn failure). stdout/stderr are NEVER recorded or returned (they may
  hold secrets) — the chain carries closed codes only; details go to logs.
- Gate order (first failure wins, each recorded): owner grant → blessing →
  recorded authorization → plan presence.

**What this is not:** real cloud mutation still requires the operator to
provision a real plan (e.g. an `az`/`terraform` argv with credentials on the
authorized machine) and set the owner grant. The surface executes governed
argv; it does not call provider SDKs, and `create`-class mutations stay
behind the explicit owner grant by construction.

## Chain of trust — unchanged invariants

Every decision (allowed, denied, executed, failed) appends a blake3
hash-chained record: actor + peer + seq linkage, closed enums only, raw
targets/payloads never recorded. `query_ledger` re-verifies the whole chain
(`chain_valid`). The verification, the genesis linkage, and the
refuse-to-boot-on-broken-chain rule are the invariants sprint 2 preserved
while adding the durable backend and the execute surface.