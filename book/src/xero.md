# Xero Integration

Xero is a supervised accounting integration, not a raw credential surface for models. Agents should interact through `ledgerr_xero` actions and supervised worker processes while l3dg3rr owns credentials, approvals, audit, and process supervision.

## Capability Boundary

The current MCP family is `ledgerr_xero`. It exposes catalog and linkage operations:

- authorization URL generation and code exchange
- contacts, accounts, bank accounts, and invoice fetches
- contact search
- local entity linking
- catalog synchronization

```rhai
fn xero_auth() -> supervised_token_store
fn supervised_token_store() -> fetch_catalog
fn fetch_catalog() -> link_entities
fn link_entities() -> reconciliation_candidates
fn reconciliation_candidates() -> operator_review
```

## Credential Model

Long-lived secrets should be mediated by the host credential abstraction, with Windows Credential Manager as the first practical backend. `.env` is acceptable for local bootstrap and tests, but it is not the target long-term secret model.

## Reconciliation Use

Xero data should enrich local evidence rather than replace local-first records:

- local statements and workbook remain primary for tax preparation
- Xero contacts/accounts provide counterparties and entity hints
- reconciliation gates compare extracted totals, local postings, and remote accounting facts
- link decisions should be audit-visible and reversible where practical

## Command Line Tool (`ledgerr-xero`)

A small read-only CLI for the operator. Endpoints are always the production
Xero addresses and cannot be changed by environment or option, so the client
secret is never sent anywhere else.

**`ledgerr-xero login`** prints a sign-in address; open it in a browser,
approve, then paste the full callback address the browser returns to. The
redirect address is `http://localhost:8080/xero/callback` (the port comes
from `XERO_REDIRECT_PORT`, default 8080). On success the tool reports the
day the sign-in lapses: a sign-in that is never used lapses 60 days after
it was created.

**`ledgerr-xero charges --since YYYY-MM-DD [--contact TEXT]`** walks month
by month from `--since` to today (UTC) and lists each charge with date,
kind (bank transaction or bill), amount and currency, and reconciled
yes / no / unknown / not paid. `--contact` matches the contact name,
reference or a line description, ignoring case; it defaults to `Xero`, and
`--contact ""` shows every charge whatever the supplier. A month without
charges prints `YYYY-MM not found`. "Not found" is not proof that nothing
was charged: a bank line nobody has coded yet is not visible to this API,
and the tool always closes with that caveat.

**Settings** come from the environment; a missing value is reported as
missing, never filled in: `XERO_CLIENT_ID` and `XERO_CLIENT_SECRET`
(required, your Xero app), `XERO_TOKEN_FILE` (required, where the sign-in
tokens are saved), `XERO_SCOPES` (optional, space- or comma-separated),
`XERO_REDIRECT_PORT` (optional, default 8080). The six default scopes are
`accounting.contacts.read`, `accounting.settings.read`,
`accounting.invoices.read`, `accounting.payments.read`,
`accounting.banktransactions.read` and `offline_access` (the refresh
token). `accounting.transactions.read` is deprecated and new Xero apps
cannot be granted it, so it is not in the set.

## Related Chapters

- [MCP Surface](./mcp-surface.md)
- [Reconciliation & Ledger Operations](./ledger-ops.md)
- [Workbook & Audit](./workbook-audit.md)
