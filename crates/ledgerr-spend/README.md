# ledgerr-spend

Turns provider billing exports and our own usage records into one [FOCUS](https://focus.finops.org)
feed, judges it with [`ledgerr-crypto-audit`](../ledgerr-crypto-audit), and tracks KPIs over it by tag.

```bash
ledgrrr-billing import --format azure-csv part-1.csv part-2.csv   # or: --format focus-jsonl
ledgrrr-billing record record.json
ledgrrr-billing status --register register.toml --kpis kpis.toml --as-of 2026-12-27 \
    --group-by product --require-met    # exit 2 unless every KPI is met and the audit satisfied; 1 on error
ledgrrr-billing history --id ledgrrr-pqc
```

Everything lives in one directory: `--dir`, else `LEDGRRR_AUDIT_DIR`, else `~/.local/share/ledgrrr/audit`.
It holds `feed.jsonl` (provider rows), `records.jsonl` (our products' rows) and `kpi-history.jsonl`,
readable by their owner only.
Billing exports can contain account names and email addresses: do not commit them.

## Importing

`azure-csv` is the FOCUS export of Microsoft Cost Management, versions 1.0, 1.0r2 and 1.2-preview,
uncompressed. `focus-jsonl` is one FOCUS row per line, by the audit's feed rules.

An import replaces the stored rows of every provider, billing account and billing month it contains.
Importing the same month again therefore never counts it twice, and a corrected month takes over.
**Pass all files of an export in one command**, and export at billing-account scope: a month is
replaced as a whole. An import is refused when a stored month would end up with fewer rows, or without
a service or sub-account it had, as happens with a forgotten file or another subscription's export.
`--allow-loss` accepts it, for a month the provider really corrected downwards. Two parts of one
export that hold the same services cannot be told apart this way.

An export without rows, as on the first day of a month, is refused and changes nothing. The same file
twice, and our own usage records, are refused as well.

A row that cannot be read stops the import and names its line. A row without a service name gets
Microsoft's `x_SkuMeterSubcategory`, or `(no service name)`.

## Usage records

```json
{
  "record_id": "example-0001",
  "billing_account_id": "example-product",
  "provider": "Example Product",
  "service_name": "Example Inference",
  "billed_cost": "1.50",
  "currency": "AUD",
  "period_start": "2026-12-03T00:00:00Z",
  "period_end": "2026-12-03T01:00:00Z",
  "tags": { "kpi": "ledgrrr" }
}
```

Optional: `sku_id`, `effective_cost`, `quantity`, `unit`, `charge_category`, `decision_id`. Amounts are
strings. Storing the same record again changes nothing; the same `record_id` with other content is an
error. Correct a record with a new one of category `Credit`, `Adjustment` or `Correction`, the only
ones that may be negative. Records cannot be deleted, so a start in the future or a cost beyond 10^12
is refused.

## KPIs

```toml
schema = 1

[[kpi]]
id = "ledgrrr-pqc"
select = { "tag:kpi" = "^ledgrrr$" }  # same keys and patterns as `match` in the audit's register
metric = "compliant_share"
currency = "AUD"
min = "100"                           # or max; exactly one
period = "month"                      # the billing month of --as-of; all stored months when absent
```

| Metric | Value |
|---|---|
| `compliant_share` | percent of cost judged compliant or not applicable |
| `assessed_share` | percent of cost with any verdict but unassessed |
| `billed` | sum of billed cost |

A charge counts at the larger of its billed and effective cost. Credits count in no share, so they
neither cancel the charge they offset nor add to the compliant side. With `min = "100"`, a charge that
cost next to nothing must qualify too. A KPI over nothing spent is `no_data`. One that selects charges in
another currency is `error`; add `BillingCurrency = "^AUD$"` to its `select`. Neither counts as met.

Tag names ignore case, as in Azure; an exact spelling wins. Charges that start after `--as-of` are left
out and their number is reported.

The history gains a line only when a KPI's status or value changes, with the SHA-384 of the register,
policy, KPI file and feed it was decided on. A status as of an earlier day than a KPI's last entry is
shown but not stored, one from the future is refused, and `--dry-run` stores nothing. The command line
and the MCP server share the history: whichever sees a change first reports it, and the other does not.
