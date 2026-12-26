---
phase: quick-261227-rdt
plan: "01"
type: execute
files_modified:
  - crates/ledger-core/src/au_rd.rs
  - crates/ledger-core/src/au_rdti_schedule.rs
  - crates/ledger-core/src/bin/rdti_schedule.rs
  - crates/ledger-core/tests/rdti_schedule.rs
  - crates/ledger-core/tests/fixtures/rdti/
  - crates/ledgerr-mcp/src/{au_rd,contract,mcp_adapter}.rs
  - skills/ledgerr-rdti/SKILL.md
  - Justfile
---
Written by hand: GSD commands were not available in the authoring session.

## Objective
Correct the Div 355 offset rates and produce a reconcilable RDTI schedule from annotated expense and timesheet exports.

## Tasks
1. Tests first: rates by entitlement and intensity tier, $20k threshold, $150m cap, unsupported years, reconciliation.
2. Implement; MCP actions take `income_year` as input.
3. Skill, `just rdti-schedule`, synthetic fixtures.
