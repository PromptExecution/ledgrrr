# ledgrrr#226 — Runtime Scope-Increase MCP Mechanism — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a new `ledgerr_scope` MCP tool family (`whoami` / `request_increase` actions) to `ledgerr-mcp`, backed by the existing `LedgrrAgtGateway` AGT policy pipeline, so a caller can introspect its own ring/tool-visibility and formally request a ring increase — without inventing a parallel authorization engine.

**Architecture:** `ledgerr_scope` joins `ledgerr_schema`/`ledgerr_manifest` as a "core" tool family (always visible in `tools/list`, ungated by the generic `tools/call` governance gate) so an unregistered/Sandboxed caller can always reach it — the bootstrapping requirement the design doc calls out. `whoami` is a pure read of `LedgrrAgtGateway`'s existing ring-assignment state (new `ring_for_agent` accessor). `request_increase` calls `LedgrrAgtGateway::check_tool_call` against a **new** AGT policy rule (`scope-increase-approval-gate`) — the same Allow/Deny/RequiresApproval pipeline every other governed action uses, not a bespoke gate — and only actually calls `register_agent_at_ring`/`promote_to_admin` on the rare synchronous-Allow path (an already-Admin-ring caller; see Task 4's note). The `initialize` response advertises `capabilities.tools.listChanged: true`.

**Tech Stack:** Rust, `serde_json` hand-rolled JSON-RPC dispatch (`crates/ledgerr-mcp/src/bin/ledgerr-mcp-server.rs`), `schemars` for MCP tool input schemas, `cargo nextest` for tests, black-box subprocess E2E tests (stdio) matching the existing `mcp_caller_identity.rs` pattern.

**Spec:** `docs/progressive-tool-scoping-design.md` §4.2/§6 (issue #226, itself a sub-issue of #222). Depends on #224 (per-request caller identity) and #225 (`check_tool_call` wired into `tools/call` dispatch) — **both already merged** (PR #233, commit `95df756`) even though their GitHub issues are still open; this plan does not touch that code, only builds on it.

## Repo / Worktree Context

This plan targets **`PromptExecution/ledgrrr`** (vendored at `~/.dotfiles/vendor/ledgrrr`), a separate git repo/cargo workspace from `_b00t_`. **The vendored checkout's default worktree is 24 commits behind `origin/main` and has unrelated uncommitted local changes (in-progress GCP-billing work) — do not build on it.**

A clean worktree already exists for this plan:

```
/home/brianh/.b00t/vendor/ledgrrr-wt-scope-increase   branch: feat/226-scope-increase-mcp   (based on origin/main @ 3e9e3f4)
```

All tasks below operate inside that worktree. Do not touch `~/.dotfiles/vendor/ledgrrr`'s default checkout.

## Global Constraints

- Every new/changed `.rs` file must pass `cargo fmt --check` (workspace uses `rustfmt`; PR #239 normalized the whole tree — don't reintroduce drift).
- `cargo clippy -p ledgerr-mcp -p msft-agent-gov-ledgrrr --all-targets --features http-transport -- -D warnings` must be clean.
- Default features already include `legacy` (`ledgerr-mcp`'s `default = [..., "legacy"]`) — plain `cargo test -p ledgerr-mcp` covers the stdio dispatch path used here. `http-transport` is additive/opt-in; this plan does not change HTTP-transport behavior (that's #227/#228's territory) but must not break it either.
- `LedgrrAgtGateway::register_agent` **must never** be called unconditionally on every request — it unconditionally resets the agent to `Ring::Standard`, clobbering any prior promotion. Do not add a new call site for it in this plan; reuse `check_tool_call`'s existing "Sandboxed → deny, call register_agent first" behavior as the bootstrap gate instead (see Task 4).
- Do not attempt to implement the `notifications/tools/list_changed` **push**. Finding from research (recorded in Task 6): the code path that actually changes an agent's ring (`register_agent_at_ring`/`promote_to_admin`, called from an operator-approval flow) runs in a **different binary/process** than the one holding the MCP stdio pipe open (`ledgerr-desktop-agent` vs `ledgerr-mcp-server`), with no existing IPC between them. Building that bridge is new infrastructure, not in scope for #226. Only `capabilities.tools.listChanged: true` (the advertisement) is implemented here — document this gap explicitly (Task 6) rather than faking a demo-only code path.

---

### Task 1: `LedgrrAgtGateway::ring_for_agent` accessor

**Files:**
- Modify: `crates/msft-agent-gov-ledgrrr/src/lib.rs` (add method near `trust_score_for_agent`, ~line 973)
- Test: `crates/msft-agent-gov-ledgrrr/src/lib.rs` (inline `#[cfg(test)] mod tests`, or the crate's existing test module if `lib.rs` has one — check for `mod tests` before adding a new one)

**Interfaces:**
- Produces: `pub fn ring_for_agent(&self, agent_id: &str) -> Ring` on `LedgrrAgtGateway` — returns the agent's currently assigned ring, or `Ring::Sandboxed` if unregistered. Later tasks (mcp_adapter's `handle_scope_tool`) call this directly.

- [ ] **Step 1: Write the failing test**

Check first whether `crates/msft-agent-gov-ledgrrr/src/lib.rs` already has a `#[cfg(test)] mod tests { ... }` block (it almost certainly does — the crate doc-comment mentions "30+ tests"). Add this test inside that existing module (do not create a second one):

```rust
#[test]
fn ring_for_agent_reports_sandboxed_for_unknown_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    assert_eq!(gw.ring_for_agent("never-seen-agent"), Ring::Sandboxed);
}

#[test]
fn ring_for_agent_reports_assigned_ring_after_registration() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("fresh-agent");
    assert_eq!(gw.ring_for_agent("fresh-agent"), Ring::Standard);

    gw.register_agent_at_ring("fresh-agent", Ring::Restricted).unwrap();
    assert_eq!(gw.ring_for_agent("fresh-agent"), Ring::Restricted);

    gw.promote_to_admin("fresh-agent").unwrap();
    assert_eq!(gw.ring_for_agent("fresh-agent"), Ring::Admin);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cd /home/brianh/.b00t/vendor/ledgrrr-wt-scope-increase && cargo test -p msft-agent-gov-ledgrrr ring_for_agent --no-fail-fast`
Expected: FAIL with `error[E0599]: no method named 'ring_for_agent' found`

- [ ] **Step 3: Write minimal implementation**

Add next to `trust_score_for_agent` (or any other small public accessor) in `crates/msft-agent-gov-ledgrrr/src/lib.rs`:

```rust
    /// Returns `agent_id`'s currently assigned execution ring, or
    /// `Ring::Sandboxed` if it has never been registered. Used by
    /// `ledgerr-mcp`'s `ledgerr_scope.whoami` action (issue #226) — same
    /// lookup `check_tool_call_with_tx` already performs internally.
    pub fn ring_for_agent(&self, agent_id: &str) -> Ring {
        self.rings
            .read()
            .unwrap()
            .get_ring(agent_id)
            .unwrap_or(Ring::Sandboxed)
    }
```

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p msft-agent-gov-ledgrrr ring_for_agent --no-fail-fast`
Expected: PASS (2 tests)

- [ ] **Step 5: Commit**

```bash
cd /home/brianh/.b00t/vendor/ledgrrr-wt-scope-increase
git add crates/msft-agent-gov-ledgrrr/src/lib.rs
git commit -m "feat(msft-agent-gov-ledgrrr): add LedgrrAgtGateway::ring_for_agent accessor

Needed by the ledgerr_scope.whoami action (issue #226) to report a
caller's current ring without duplicating check_tool_call's internal
lookup."
```

---

### Task 2: New `scope-increase-approval-gate` policy rule + `ledgerr_scope` core-group membership

**Files:**
- Modify: `crates/msft-agent-gov-ledgrrr/src/policy.rs` (add a rule to `LEDGERR_POLICY_YAML`)
- Modify: `crates/msft-agent-gov-ledgrrr/src/rings.rs` (add `"ledgerr_scope"` to `CORE_TOOL_FAMILIES`)
- Test: `crates/msft-agent-gov-ledgrrr/src/lib.rs` (policy behavior, via `check_tool_call`) and `crates/msft-agent-gov-ledgrrr/src/rings.rs` (existing `#[cfg(test)] mod tests` block — confirmed present, since `rings.rs` already has unit tests per the design doc's "Unit tests for all of the above" note)

**Interfaces:**
- Consumes: `LedgrrAgtGateway::check_tool_call(&self, agent_id: &str, tool: &str, action: &str) -> ToolCallDecision` (existing), `rings::CORE_TOOL_FAMILIES: &[&str]` (existing, being extended).
- Produces: `rings::CORE_TOOL_FAMILIES` now includes `"ledgerr_scope"`. `LEDGERR_POLICY_YAML` now has a rule matching `ledgerr_scope.request_increase*` that returns `PolicyDecision::RequiresApproval(..)` for any registered, non-Admin caller. Later tasks (`mcp_adapter::handle_scope_tool`) depend on this rule existing — without it, an unmatched action falls through to the policy engine's default `PolicyDecision::Allow` (verified in `vendor/agentmesh-b00t/src/policy.rs::evaluate`), which would silently auto-grant every scope-increase request. This rule is the entire safety mechanism.

- [ ] **Step 1: Write the failing tests**

In `crates/msft-agent-gov-ledgrrr/src/lib.rs`'s existing test module:

```rust
#[test]
fn scope_request_increase_requires_approval_for_standard_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("standard-agent"); // Ring::Standard by default

    let decision = gw.check_tool_call("standard-agent", "ledgerr_scope", "request_increase");
    assert!(!decision.allowed);
    assert!(matches!(decision.policy, PolicyDecision::RequiresApproval(_)));
}

#[test]
fn scope_request_increase_denied_for_unregistered_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();

    let decision = gw.check_tool_call("never-seen", "ledgerr_scope", "request_increase");
    assert!(!decision.allowed);
    assert!(matches!(decision.policy, PolicyDecision::Deny(_)));
    assert_eq!(decision.ring, Ring::Sandboxed);
}

#[test]
fn scope_request_increase_allowed_for_admin_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("admin-agent");
    gw.promote_to_admin("admin-agent").unwrap();

    let decision = gw.check_tool_call("admin-agent", "ledgerr_scope", "request_increase");
    assert!(decision.allowed, "Admin ring bypasses the policy gate: {decision:?}");
    assert!(matches!(decision.policy, PolicyDecision::Allow));
}
```

In `crates/msft-agent-gov-ledgrrr/src/rings.rs`'s existing test module:

```rust
#[test]
fn ledgerr_scope_is_a_core_tool_family() {
    assert!(CORE_TOOL_FAMILIES.contains(&"ledgerr_scope"));
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p msft-agent-gov-ledgrrr scope_request_increase --no-fail-fast`
Expected: `scope_request_increase_requires_approval_for_standard_agent` and `scope_request_increase_denied_for_unregistered_agent` FAIL (both currently get `PolicyDecision::Allow` from the default-Allow fallthrough, or the unregistered case's assertion on `decision.ring == Ring::Sandboxed` combined with `Deny` — this one already passes today since Sandboxed-deny doesn't depend on the new rule; keep it as a regression guard). The Admin test passes today already (Admin bypass predates this change) — keep it as a locked-in regression guard, not a new behavior.

Run: `cargo test -p msft-agent-gov-ledgrrr ledgerr_scope_is_a_core_tool_family --no-fail-fast`
Expected: FAIL — `"ledgerr_scope"` not yet in `CORE_TOOL_FAMILIES`.

- [ ] **Step 3: Write minimal implementation**

In `crates/msft-agent-gov-ledgrrr/src/policy.rs`, add a new rule to `LEDGERR_POLICY_YAML` (insert after `commit-approval-gate`, before `ingest-rate-limit`, keeping priority order documented in the doc-comment above the const):

```rust
  - name: scope-increase-approval-gate
    type: approval
    priority: 85
    actions:
      - "ledgerr_scope.request_increase*"
    min_approvals: 1

```

Update the doc-comment above `LEDGERR_POLICY_YAML` (currently listing 5 numbered rules) to insert this as item 2, renumbering the rest:

```rust
/// Rules evaluated in priority order (highest first):
/// 1. Block shell/system access (priority 100)
/// 2. Require approval for commit/reverse operations (priority 90)
/// 3. Require approval for scope-increase requests (priority 85, issue #226)
/// 4. Rate-limit ingest operations to 120/min (priority 80)
/// 5. Rate-limit Xero to 30/min (priority 75)
/// 6. Allow all read + safe write operations (priority 50)
```

In `crates/msft-agent-gov-ledgrrr/src/rings.rs`, change:

```rust
pub const CORE_TOOL_FAMILIES: &[&str] = &["ledgerr_schema", "ledgerr_manifest"];
```

to:

```rust
pub const CORE_TOOL_FAMILIES: &[&str] = &["ledgerr_schema", "ledgerr_manifest", "ledgerr_scope"];
```

Update its doc-comment (currently says "Both are read-only...") to reflect three members, e.g. change "Both are" → "All three are" and add one clause noting `ledgerr_scope` must be core so a Sandboxed/unregistered caller can reach `whoami`/`request_increase` at all (the "bootstrapping snag" from the design doc §4.1).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p msft-agent-gov-ledgrrr scope_request_increase ledgerr_scope_is_a_core_tool_family --no-fail-fast`
Expected: PASS (4 tests)

Run the full crate suite to confirm no regression (the design doc flagged 30+ existing tests here):

Run: `cargo test -p msft-agent-gov-ledgrrr --no-fail-fast`
Expected: PASS, all tests

- [ ] **Step 5: Commit**

```bash
git add crates/msft-agent-gov-ledgrrr/src/policy.rs crates/msft-agent-gov-ledgrrr/src/rings.rs
git commit -m "feat(msft-agent-gov-ledgrrr): scope-increase-approval-gate policy rule + ledgerr_scope core family

ledgerr_scope.request_increase now requires approval by default via the
same LEDGERR_POLICY_YAML pipeline every other governed action uses,
rather than falling through to the policy engine's default-Allow (which
would otherwise silently auto-grant every scope increase). ledgerr_scope
joins ledgerr_schema/ledgerr_manifest as a core tool family so an
unregistered/Sandboxed caller can always reach it (issue #226)."
```

---

### Task 3: `ledgerr_scope` tool contract (`contract.rs`)

**Files:**
- Modify: `crates/ledgerr-mcp/src/contract.rs`
- Test: `crates/ledgerr-mcp/src/contract.rs` (inline test module — check for existing `#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `parse_args<T>(arguments: &Value) -> Result<T, ToolError>` (existing generic helper), `ToolError` (existing, from `crate::lib.rs`).
- Produces: `pub const SCOPE_TOOL: &str = "ledgerr_scope";`, `pub enum ScopeArgs { Whoami, RequestIncrease { ring: String } }`, `pub fn parse_scope(arguments: &Value) -> Result<ScopeArgs, ToolError>`. `SCOPE_TOOL` is added to `BUILTIN_TOOL_NAMES` and `tool_input_schema`'s match in `mcp_adapter.rs` (Task 4 — that file imports `SCOPE_TOOL` from here). `ScopeArgs` is what `mcp_adapter::handle_scope_tool` (Task 4) matches on.

- [ ] **Step 1: Write the failing test**

Add near the other `parse_*` round-trip tests in `contract.rs`'s test module (mirror whatever pattern `FocusArgs`/`EvidenceArgs` tests already use — likely a `serde_json::json!` in, `parse_x` call, `assert_eq!` on the parsed variant):

```rust
#[test]
fn parse_scope_whoami() {
    let parsed = parse_scope(&json!({ "action": "whoami" })).unwrap();
    assert_eq!(parsed, ScopeArgs::Whoami);
}

#[test]
fn parse_scope_request_increase() {
    let parsed = parse_scope(&json!({ "action": "request_increase", "ring": "restricted" })).unwrap();
    assert_eq!(
        parsed,
        ScopeArgs::RequestIncrease { ring: "restricted".to_string() }
    );
}

#[test]
fn parse_scope_rejects_unknown_action() {
    let err = parse_scope(&json!({ "action": "not_a_real_action" })).unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)));
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledgerr-mcp parse_scope --no-fail-fast`
Expected: FAIL with `cannot find function 'parse_scope'` / `cannot find type 'ScopeArgs'`

- [ ] **Step 3: Write minimal implementation**

Add the tool name constant next to the others (after `GCP_BILLING_TOOL`, ~line 41):

```rust
pub const SCOPE_TOOL: &str = "ledgerr_scope";
```

Add the args enum + parser next to `FocusArgs`/`parse_focus` (same `#[serde(tag = "action", deny_unknown_fields)]` pattern used by every other `*Args` enum in this file):

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", deny_unknown_fields)]
pub enum ScopeArgs {
    /// Report the calling agent's own ring assignment and tool-family
    /// visibility. Always callable — `ledgerr_scope` is a core tool
    /// family (`rings::CORE_TOOL_FAMILIES`), reachable even by an
    /// unregistered (Sandboxed) caller.
    #[serde(rename = "whoami")]
    Whoami,
    /// Ask the AGT policy pipeline to move the calling agent to a
    /// different ring. `ring` is one of "admin" | "standard" |
    /// "restricted" | "sandboxed" (case-insensitive, matches
    /// `rings::ring_from_env_str`). Almost always returns a
    /// pending-approval result — see `handle_scope_tool`.
    #[serde(rename = "request_increase")]
    RequestIncrease { ring: String },
}

pub fn parse_scope(arguments: &Value) -> Result<ScopeArgs, ToolError> {
    parse_args(arguments)
}
```

Add `SCOPE_TOOL` to `BUILTIN_TOOL_NAMES` — this constant lives in `mcp_adapter.rs`, not here (Task 4 handles that edit); this task only adds the constant + enum + parser to `contract.rs`. Also add the `tool_input_schema` match arm here (it's defined in `contract.rs`, not `mcp_adapter.rs` — confirmed at `contract.rs:1075`):

```rust
        SCOPE_TOOL => root_schema_to_value(schema_for!(ScopeArgs)),
```

(Insert this line in `tool_input_schema`'s `match name { ... }`, e.g. right after the `GCP_BILLING_TOOL` arm.)

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p ledgerr-mcp parse_scope --no-fail-fast`
Expected: PASS (3 tests)

- [ ] **Step 5: Commit**

```bash
git add crates/ledgerr-mcp/src/contract.rs
git commit -m "feat(ledgerr-mcp): ledgerr_scope tool contract (whoami / request_increase)

Adds SCOPE_TOOL, ScopeArgs, parse_scope, and its input schema, mirroring
the existing *Args pattern. No dispatch wiring yet — that's the next
commit."
```

---

### Task 4: `handle_scope_tool` (`mcp_adapter.rs`)

**Files:**
- Modify: `crates/ledgerr-mcp/src/mcp_adapter.rs`
- Test: `crates/ledgerr-mcp/src/mcp_adapter.rs` (inline test module — this file will need `msft_agent_gov_ledgrrr::LedgrrAgtGateway` as a dev-time-constructible dependency; it's already a normal (non-dev) dependency per `Cargo.toml`, so tests can just call `LedgrrAgtGateway::new(...)` directly, same as `msft-agent-gov-ledgrrr`'s own tests do)

**Interfaces:**
- Consumes: `msft_agent_gov_ledgrrr::LedgrrAgtGateway::{check_tool_call, ring_for_agent, register_agent_at_ring, promote_to_admin}` (Task 1/2 + pre-existing), `msft_agent_gov_ledgrrr::rings::{ring_from_env_str, ring_visible_tool_families, CORE_TOOL_FAMILIES}` (pre-existing), `msft_agent_gov_ledgrrr::Ring`, `contract::{SCOPE_TOOL, ScopeArgs, parse_scope}` (Task 3), `text_content`/`error_envelope`/`governance_denied_result` (pre-existing, same file).
- Produces: `pub fn handle_scope_tool(gw: &msft_agent_gov_ledgrrr::LedgrrAgtGateway, agent_id: Option<&str>, arguments: &Value) -> Value`. Task 5's `ledgerr-mcp-server.rs` dispatch arm calls this exact signature.

- [ ] **Step 1: Write the failing tests**

Add to `mcp_adapter.rs`'s test module:

```rust
use msft_agent_gov_ledgrrr::{LedgrrAgtGateway, Ring};

#[test]
fn scope_whoami_reports_sandboxed_for_unregistered_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    let result = handle_scope_tool(&gw, Some("brand-new-agent"), &json!({ "action": "whoami" }));

    assert_eq!(result["isError"], json!(false));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["agent_id"], json!("brand-new-agent"));
    assert_eq!(payload["ring"], json!("Sandboxed"));
    assert_eq!(payload["core_families"], json!(["ledgerr_schema", "ledgerr_manifest", "ledgerr_scope"]));
}

#[test]
fn scope_whoami_with_no_identity_configured() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    let result = handle_scope_tool(&gw, None, &json!({ "action": "whoami" }));

    assert_eq!(result["isError"], json!(false));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["agent_id"], json!(null));
    assert_eq!(payload["ring"], json!(null));
}

#[test]
fn scope_whoami_reports_registered_ring_and_families() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("known-agent");

    let result = handle_scope_tool(&gw, Some("known-agent"), &json!({ "action": "whoami" }));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["ring"], json!("Standard"));
    let granted = payload["granted_families"].as_array().unwrap();
    assert!(granted.iter().any(|f| f == "ledgerr_documents"));
}

#[test]
fn scope_request_increase_pending_for_registered_standard_agent() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("standard-agent");

    let result = handle_scope_tool(
        &gw,
        Some("standard-agent"),
        &json!({ "action": "request_increase", "ring": "restricted" }),
    );

    assert_eq!(result["isError"], json!(false), "pending approval is not a client error: {result:?}");
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["status"], json!("pending_approval"));

    // Ring must NOT have changed.
    assert_eq!(gw.ring_for_agent("standard-agent"), Ring::Standard);
}

#[test]
fn scope_request_increase_denied_without_registration() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();

    let result = handle_scope_tool(
        &gw,
        Some("never-registered"),
        &json!({ "action": "request_increase", "ring": "standard" }),
    );

    assert_eq!(result["isError"], json!(true));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["error_type"], json!("GovernanceDenied"));
}

#[test]
fn scope_request_increase_denied_without_identity() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();

    let result = handle_scope_tool(
        &gw,
        None,
        &json!({ "action": "request_increase", "ring": "standard" }),
    );

    assert_eq!(result["isError"], json!(true));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["error_type"], json!("InvalidInput"));
}

#[test]
fn scope_request_increase_rejects_unknown_ring_name() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("standard-agent");

    let result = handle_scope_tool(
        &gw,
        Some("standard-agent"),
        &json!({ "action": "request_increase", "ring": "not-a-ring" }),
    );

    assert_eq!(result["isError"], json!(true));
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["error_type"], json!("InvalidInput"));
}

#[test]
fn scope_request_increase_granted_immediately_for_admin_caller() {
    let gw = LedgrrAgtGateway::new("test-gateway").unwrap();
    gw.register_agent("admin-agent");
    gw.promote_to_admin("admin-agent").unwrap();

    let result = handle_scope_tool(
        &gw,
        Some("admin-agent"),
        &json!({ "action": "request_increase", "ring": "restricted" }),
    );

    assert_eq!(result["isError"], json!(false), "{result:?}");
    let payload: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["status"], json!("granted"));
    assert_eq!(gw.ring_for_agent("admin-agent"), Ring::Restricted);
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p ledgerr-mcp scope_ --no-fail-fast`
Expected: FAIL with `cannot find function 'handle_scope_tool'`

- [ ] **Step 3: Write minimal implementation**

Add to `mcp_adapter.rs`, near `handle_focus_tool` (small, self-contained handlers live together in this file):

```rust
pub use crate::contract::SCOPE_TOOL;

pub fn handle_scope_tool(
    gw: &msft_agent_gov_ledgrrr::LedgrrAgtGateway,
    agent_id: Option<&str>,
    arguments: &Value,
) -> Value {
    let request = match crate::contract::parse_scope(arguments) {
        Ok(r) => r,
        Err(err) => return error_envelope(&err),
    };

    match request {
        crate::contract::ScopeArgs::Whoami => handle_scope_whoami(gw, agent_id),
        crate::contract::ScopeArgs::RequestIncrease { ring } => {
            handle_scope_request_increase(gw, agent_id, &ring)
        }
    }
}

/// `ledgerr_scope.whoami` — always succeeds. `agent_id: None` (no identity
/// configured on this transport) reports a fully-null identity rather than
/// erroring, since there's nothing invalid about the *request* — the
/// transport just hasn't been given anyone to introspect.
fn handle_scope_whoami(gw: &msft_agent_gov_ledgrrr::LedgrrAgtGateway, agent_id: Option<&str>) -> Value {
    use msft_agent_gov_ledgrrr::rings;

    let (ring, granted_families) = match agent_id {
        Some(id) => {
            let ring = gw.ring_for_agent(id);
            let granted: Vec<String> = rings::ring_visible_tool_families(ring).into_iter().collect();
            (Some(ring), granted)
        }
        None => (None, Vec::new()),
    };

    let payload = json!({
        "agent_id": agent_id,
        "ring": ring.map(|r| format!("{r:?}")),
        "granted_families": granted_families,
        "core_families": rings::CORE_TOOL_FAMILIES,
    });
    json!({ "content": [text_content(payload)], "isError": false })
}

/// `ledgerr_scope.request_increase` — routes through
/// `LedgrrAgtGateway::check_tool_call` against the
/// `scope-increase-approval-gate` policy rule (issue #226), not a bespoke
/// scope-increase engine. Three outcomes:
/// - No `agent_id` configured on this transport: `InvalidInput` error —
///   nothing to check_tool_call against.
/// - `decision.allowed == false`: almost always `RequiresApproval` (the
///   expected, safe default for a registered caller) — reported as a
///   non-error "pending_approval" status, since asking is not a mistake.
///   `Deny` (e.g. an unregistered/Sandboxed caller) is reported as a real
///   `GovernanceDenied` error.
/// - `decision.allowed == true`: only reachable today via
///   `check_tool_call`'s existing Admin-ring bypass (an already-Admin
///   caller). Actually performs the ring change and reports "granted".
fn handle_scope_request_increase(
    gw: &msft_agent_gov_ledgrrr::LedgrrAgtGateway,
    agent_id: Option<&str>,
    ring_str: &str,
) -> Value {
    use msft_agent_gov_ledgrrr::rings;

    let Some(agent_id) = agent_id else {
        return error_envelope(&crate::ToolError::InvalidInput(
            "no caller identity configured — set LEDGERR_MCP_AGENT_ID (stdio) or X-Agent-Id (HTTP) before requesting a scope increase".to_string(),
        ));
    };

    let Some(target_ring) = rings::ring_from_env_str(ring_str) else {
        return error_envelope(&crate::ToolError::InvalidInput(format!(
            "unknown ring '{ring_str}' — expected admin|standard|restricted|sandboxed"
        )));
    };

    let decision = gw.check_tool_call(agent_id, crate::contract::SCOPE_TOOL, "request_increase");

    if !decision.allowed {
        if let msft_agent_gov_ledgrrr::PolicyDecision::RequiresApproval(reason) = &decision.policy {
            let payload = json!({
                "status": "pending_approval",
                "requested_ring": ring_str,
                "current_ring": format!("{:?}", decision.ring),
                "reason": reason,
            });
            return json!({ "content": [text_content(payload)], "isError": false });
        }
        let reason = decision
            .reason
            .unwrap_or_else(|| format!("{:?}", decision.policy));
        return governance_denied_result(crate::contract::SCOPE_TOOL, &reason);
    }

    let outcome = if target_ring == msft_agent_gov_ledgrrr::Ring::Admin {
        gw.promote_to_admin(agent_id).map(|_| msft_agent_gov_ledgrrr::Ring::Admin)
    } else {
        gw.register_agent_at_ring(agent_id, target_ring)
    };

    match outcome {
        Ok(assigned_ring) => {
            let payload = json!({ "status": "granted", "ring": format!("{assigned_ring:?}") });
            json!({ "content": [text_content(payload)], "isError": false })
        }
        Err(e) => error_envelope(&crate::ToolError::Internal(e.to_string())),
    }
}
```

**Required first edit before the rest of this step compiles:** `msft_agent_gov_ledgrrr::PolicyDecision` is used above but is confirmed NOT in that crate's public re-export list — `crates/msft-agent-gov-ledgrrr/src/lib.rs` currently has:

```rust
pub use agentmesh::{
    ClientError, GovernanceResult, LifecycleManager, LifecycleState, Ring, TrustScore, TrustTier,
};
```

`PolicyDecision` is missing (confirmed via `git grep` against `origin/main` — it's used internally via a plain `use agentmesh::{..., PolicyDecision, ...}`, not re-exported). Change this line to:

```rust
pub use agentmesh::{
    ClientError, GovernanceResult, LifecycleManager, LifecycleState, PolicyDecision, Ring,
    TrustScore, TrustTier,
};
```

Do this before writing `handle_scope_request_increase`'s `match decision.policy` line — without it, `ledgerr-mcp` won't compile against `msft_agent_gov_ledgrrr::PolicyDecision`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p ledgerr-mcp scope_ --no-fail-fast`
Expected: PASS (8 tests)

- [ ] **Step 5: Commit**

```bash
git add crates/ledgerr-mcp/src/mcp_adapter.rs crates/msft-agent-gov-ledgrrr/src/lib.rs
git commit -m "feat(ledgerr-mcp): handle_scope_tool — whoami + request_increase (issue #226)

request_increase routes through LedgrrAgtGateway::check_tool_call against
the new scope-increase-approval-gate rule. Registered non-Admin callers
get an honest 'pending_approval' status (not an error); unregistered
callers get GovernanceDenied; an already-Admin caller's request is
granted synchronously via the existing Admin-ring bypass."
```

---

### Task 5: Wire `ledgerr_scope` into `tools/call` dispatch + advertise `listChanged`

**Files:**
- Modify: `crates/ledgerr-mcp/src/mcp_adapter.rs` (add `SCOPE_TOOL` to `BUILTIN_TOOL_NAMES` and `builtin_tool_description`)
- Modify: `crates/ledgerr-mcp/src/bin/ledgerr-mcp-server.rs` (dispatch arm + `initialize` response)
- Test: `crates/ledgerr-mcp/tests/mcp_scope_increase.rs` (new file, black-box stdio E2E, mirrors `mcp_caller_identity.rs`'s `McpStdioClient` pattern — copy that ~35-line struct into this new file rather than refactoring it into `tests/common.rs`; this matches the existing per-file convention the doc-comment in `mcp_caller_identity.rs` describes ("Matches the layering established by `tool_visibility_ring_filter.rs`"))

**Interfaces:**
- Consumes: `mcp_adapter::{SCOPE_TOOL, handle_scope_tool}` (Tasks 3/4), `global_gateway()` (pre-existing in `ledgerr-mcp-server.rs`).
- Produces: `ledgerr_scope` is dispatchable over stdio; `initialize`'s response now has `"capabilities": {"tools": {"listChanged": true}}`.

- [ ] **Step 1: Write the failing test**

Create `crates/ledgerr-mcp/tests/mcp_scope_increase.rs`:

```rust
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
        Self { child, stdin, stdout, next_id: 1 }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&payload).unwrap()).expect("write request");
        self.stdin.flush().expect("flush request");

        let mut response = String::new();
        self.stdout.read_line(&mut response).expect("read response line");
        serde_json::from_str::<Value>(response.trim()).expect("parse response json")
    }

    fn send_notification_initialized(&mut self) {
        let payload = json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} });
        writeln!(self.stdin, "{}", serde_json::to_string(&payload).unwrap()).expect("write notification");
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
    assert!(initialize.get("result").is_some(), "initialize must succeed");
    client.send_notification_initialized();
    initialize
}

fn call_scope(client: &mut McpStdioClient, arguments: Value) -> Value {
    client.request("tools/call", json!({ "name": "ledgerr_scope", "arguments": arguments }))
}

fn payload_of(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"].as_str().expect("text content");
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
    let mut client = McpStdioClient::spawn("scope-whoami-registered", Some("registered-scope-agent"));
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
    let mut client = McpStdioClient::spawn("scope-increase-unregistered", Some("unregistered-scope-agent"));
    initialize_stdio(&mut client);

    let response = call_scope(&mut client, json!({ "action": "request_increase", "ring": "standard" }));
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

    let response = call_scope(&mut client, json!({ "action": "request_increase", "ring": "restricted" }));
    assert_eq!(response["result"]["isError"], json!(false));
    let payload = payload_of(&response);
    assert_eq!(payload["status"], json!("pending_approval"));

    // Ring must be unchanged.
    let whoami = payload_of(&call_scope(&mut client, json!({ "action": "whoami" })));
    assert_eq!(whoami["ring"], json!("Standard"));
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ledgerr-mcp --test mcp_scope_increase --no-fail-fast`
Expected: FAIL — `unknown tool: ledgerr_scope` errors (dispatch not wired yet), and the `initialize` capabilities assertion fails (`listChanged` not yet advertised).

- [ ] **Step 3: Write minimal implementation**

In `crates/ledgerr-mcp/src/mcp_adapter.rs`, add `SCOPE_TOOL` to `BUILTIN_TOOL_NAMES` (after `GCP_BILLING_TOOL`):

```rust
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
];
```

Add a description arm in `builtin_tool_description`:

```rust
        SCOPE_TOOL => "Self-service ring introspection (whoami) and scope-increase requests, governed by AGT policy",
```

In `crates/ledgerr-mcp/src/bin/ledgerr-mcp-server.rs`, change the `initialize` arm's capabilities:

```rust
                "capabilities": {
                    "tools": { "listChanged": true }
                },
```

Add a dispatch arm in the `tools/call` match, next to `mcp_adapter::GCP_BILLING_TOOL`'s arm — **deliberately NOT gated by `authorize_tool_call`'s `AGT_GATED_TOOL_FAMILIES` check** (it isn't in that list, matching `ledgerr_schema`/`ledgerr_manifest`'s precedent — `handle_scope_request_increase` does its own internal `check_tool_call`):

```rust
                mcp_adapter::SCOPE_TOOL => {
                    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                    mcp_adapter::handle_scope_tool(global_gateway(), agent_id, &arguments)
                }
```

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p ledgerr-mcp --test mcp_scope_increase --no-fail-fast`
Expected: PASS (5 tests)

Then run the full crate suite to catch any regression in the existing tool-catalog contract test (`doc_01_mcp_boundary_tool_catalog_exposes_reduced_top_level_surface` in `mcp_adapter_contract.rs` asserts an exact count/list of the 13 builtin tools — it will need updating to 14, including `ledgerr_scope`):

Run: `cargo test -p ledgerr-mcp --no-fail-fast`
Expected: one likely failure in `mcp_adapter_contract.rs` asserting tool count/names — if so, update that test's expected list/count to include `ledgerr_scope` (this is an expected, correct update, not a regression to work around).

- [ ] **Step 5: Commit**

```bash
git add crates/ledgerr-mcp/src/mcp_adapter.rs crates/ledgerr-mcp/src/bin/ledgerr-mcp-server.rs crates/ledgerr-mcp/tests/mcp_scope_increase.rs
# also stage mcp_adapter_contract.rs if Step 4 required updating it
git commit -m "feat(ledgerr-mcp): wire ledgerr_scope into tools/call dispatch + advertise listChanged

ledgerr_scope joins the core (ungated) dispatch group alongside
ledgerr_schema/ledgerr_manifest. initialize now advertises
capabilities.tools.listChanged: true. E2E stdio coverage in
tests/mcp_scope_increase.rs."
```

---

### Task 6: Design-doc update — document what shipped vs. deferred

**Files:**
- Modify: `docs/progressive-tool-scoping-design.md`

**Interfaces:** None (documentation only).

- [ ] **Step 1: N/A (docs task, no test)**

- [ ] **Step 2: N/A**

- [ ] **Step 3: Update the doc**

In `docs/progressive-tool-scoping-design.md`, under `## 6. Sub-issue breakdown`, update item 3 (`#226`) to reflect what actually shipped. Replace:

```
3. [`#226`](https://github.com/PromptExecution/ledgrrr/issues/226) —
   **Scope-increase MCP mechanism** (§4.2) — new `ledgerr_scope` tool
   family (or extension of `ledgerr_schema`) with `whoami` /
   `request_increase` actions, backed by a new AGT policy rule (not a
   parallel engine), plus `listChanged: true` + `notifications/tools/list_changed`
   after a successful increase. Depends on #224 and #225.
```

with:

```
3. [`#226`](https://github.com/PromptExecution/ledgrrr/issues/226) —
   **Scope-increase MCP mechanism** (§4.2) — **shipped**: new `ledgerr_scope`
   core tool family with `whoami` / `request_increase` actions, backed by a
   new `scope-increase-approval-gate` AGT policy rule (not a parallel
   engine); `initialize` advertises `capabilities.tools.listChanged: true`.
   **Not shipped**: the actual `notifications/tools/list_changed` *push*.
   Reason, found during implementation: the code path that actually
   changes an agent's ring (`register_agent_at_ring`/`promote_to_admin`,
   called from an operator-approval flow) runs in a different
   binary/process (`ledgerr-desktop-agent`) than the one holding the MCP
   stdio pipe open (`ledgerr-mcp-server`) — there is no existing IPC
   between them to signal "push a notification now." Building that bridge
   is new infrastructure, out of scope for this issue; `request_increase`
   instead returns an honest `pending_approval` status inline, and an HTTP
   or stdio caller can poll `whoami` afterward. The one case that *is*
   synchronous — an already-Admin-ring caller, via `check_tool_call`'s
   existing Admin bypass — does perform the ring change immediately and
   could theoretically push a notification since it's in-process, but a
   single-caller self-promotion edge case did not seem worth a bespoke
   notification path; revisit if that turns out to matter in practice.
   **If this bridge is built later**: this is a cross-process pub/sub
   problem (one event, "agent X's ring changed", fanned out to whichever
   `ledgerr-mcp-server` stdio process holds that agent's connection, if
   any) — not a data-shape/query problem, so GraphQL (subscriptions over
   WebSocket/SSE) is a poor fit and would force a persistent-connection
   server/client onto `ledgerr-mcp-server`, which is deliberately kept
   synchronous with no persistent runtime (see its own doc comment on why
   it skipped the `rmcp` SDK). The b00t hive's own NATS mesh work in
   flight (`b00t-comms`/`NatsMeshNode`, `elasticdotventures/_b00t_` PR
   #1310) already exists for exactly this class of cross-process event
   broadcast and would be reuse, not new infra — prefer it over inventing
   a GraphQL layer if/when this gets built.
```

- [ ] **Step 4: N/A**

- [ ] **Step 5: Commit**

```bash
git add docs/progressive-tool-scoping-design.md
git commit -m "docs: update progressive-tool-scoping-design.md #226 status

Records what shipped (ledgerr_scope tool, approval-gated request_increase,
listChanged advertisement) vs. deferred (list_changed push — blocked on
cross-process IPC between ledgerr-mcp-server and ledgerr-desktop-agent
that doesn't exist yet)."
```

---

### Task 7: Full verification + PR

**Files:** None (verification only).

- [ ] **Step 1: Full workspace check**

Run: `cd /home/brianh/.b00t/vendor/ledgrrr-wt-scope-increase && cargo fmt --check`
Expected: no output (clean)

Run: `cargo clippy -p ledgerr-mcp -p msft-agent-gov-ledgrrr --all-targets --features http-transport -- -D warnings`
Expected: no warnings

Run: `cargo test -p ledgerr-mcp -p msft-agent-gov-ledgrrr --no-fail-fast`
Expected: PASS, all tests (existing + the ~17 new tests from Tasks 1/2/4/5)

Run: `cargo test -p ledgerr-mcp --features http-transport --no-fail-fast`
Expected: PASS — confirms this change doesn't break the HTTP-transport build/tests, even though it's not part of default CI features today.

- [ ] **Step 2: Push and open the PR**

```bash
git push -u origin feat/226-scope-increase-mcp
gh pr create --repo PromptExecution/ledgrrr \
  --title "feat(ledgerr-mcp): runtime scope-increase MCP mechanism (issue #226)" \
  --body "$(cat <<'EOF'
## Summary
- New `ledgerr_scope` core tool family: `whoami` (ring/family introspection) and `request_increase` (governance-gated ring-change request).
- New `scope-increase-approval-gate` AGT policy rule — `request_increase` goes through the same `LedgrrAgtGateway::check_tool_call` pipeline as every other governed action, not a parallel engine.
- `initialize` now advertises `capabilities.tools.listChanged: true`.
- **Not included**: the `notifications/tools/list_changed` push itself — see `docs/progressive-tool-scoping-design.md`'s updated §6 for why (cross-process IPC gap between `ledgerr-mcp-server` and `ledgerr-desktop-agent` that doesn't exist yet).

Closes #226 (with the list_changed-push caveat documented above and in the design doc — flag if that caveat means it should stay open instead).

## Test plan
- [x] `cargo test -p msft-agent-gov-ledgrrr` — new ring_for_agent + policy-gate unit tests, full suite green
- [x] `cargo test -p ledgerr-mcp` — new contract/adapter unit tests + new `tests/mcp_scope_increase.rs` E2E stdio suite, full suite green
- [x] `cargo test -p ledgerr-mcp --features http-transport` — confirms no regression on the additive HTTP transport
- [x] `cargo clippy --all-targets --features http-transport -- -D warnings` clean
EOF
)"
```

## Self-Review Notes (completed during plan authoring, not a re-review task)

- **Spec coverage:** §4.2 items 1 (new tool + actions) and 3-partial (listChanged advertisement) are covered by Tasks 3-5. Item 2 (policy-pipeline routing) is Task 2/4. Item 4 (the real §4.2 precondition, "tools/call must also start enforcing per-request") was already done by #225 before this plan started — verified via `git grep`, not assumed. The `notifications/tools/list_changed` push half of item 3 is explicitly and honestly not implemented (Task 6 documents why) rather than faked.
- **Placeholder scan:** no TBD/TODO — every step has real, compiling-shaped Rust matching verified signatures (`ToolCallDecision`, `PolicyDecision`, `Ring`, `AgtError`, `ring_from_env_str`, etc. all confirmed to exist with these exact names via `git grep`/`git show` against `origin/main`, not guessed).
- **Type consistency:** `handle_scope_tool(gw: &LedgrrAgtGateway, agent_id: Option<&str>, arguments: &Value) -> Value` is the one signature used consistently across Task 4's tests, Task 4's implementation, and Task 5's dispatch call site.
