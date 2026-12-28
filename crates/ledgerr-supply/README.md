# ledgerr-supply

What we know about buying a part: do we own it, what does it cost, how many must we take, who sells it, how many are there, how
long does it take. Every number carries its source. What nobody found out is `unknown`, never missing and never zero.

```bash
export LEDGRRR_SUPPLY_DIR=supply        # else ~/.local/share/ledgrrr/supply
ledgrrr-supply submit research.jsonl    # stores all of its records, or none
ledgrrr-supply report                   # a table; add --json for everything, with the evidence
ledgrrr-supply report ACME:P-1          # one part; a part nobody opened a file for is unknown throughout
ledgrrr-supply gaps                     # what still has to be found out: part, question
```

## Words

| | Means |
|---|---|
| **inventory** | we own it |
| **stock** | a supplier has it: it can be ordered |
| **MOQ** | the smallest quantity a supplier sells: stated, or where its prices start |
| `known` | read off a supplier's page, quoted by it, or counted by us |
| `stale` | the same, but older than `--max-age-days` (90) |
| `estimate` | reasoned; its note says how. Used only where nothing better is on file |
| `unknown` | nobody knows yet. `looked_in` says where somebody already looked in vain |

**Is it a commodity?** `suppliers.supply` says:

| | Means |
|---|---|
| `commodity` | several suppliers, and several makers or a confirmed substitute that somebody has |
| `one_maker` | several suppliers of a part that names its maker |
| `one_supplier` | one found lately, and a recent `not_found` names another `supplier` that does not sell it. Look at its `stock`: that is all there is |
| `undecided` | one found and nobody looked at another lately, or no second maker of a `SPEC:` part on file. It stays in `gaps` |

- `found` counts every supplier found so far, however long ago; `stale` names those nobody has looked at lately. If the verdict needs
  them, it is stale too.
- Shops of one `supplier_group` count once. Naming the group in one offer is enough.
- A substitute with basis `estimate` is listed under `unconfirmed_substitutes` and does not change the verdict.

## Submitting research

One JSON object per line. Amounts are strings. Anybody may open a file and submit; `by` says who. Leave out what you do not know.

```json
{"record":"part","part":"ACME:P-1","description":"2-way plug","unit":"each","on":"2026-01-10","by":"agent-7"}
{"record":"offer","part":"ACME:P-1","supplier":"Shop A","currency":"AUD","tax_included":false,"price_breaks":[{"min_qty":1,"price":"0.16"},{"min_qty":1000,"price":"0.07"}],"moq":1,"stock":5000,"lead_time":{"min_days":112,"max_days":112,"from":"factory"},"basis":"listing","source":"https://shop-a.example/p-1","on":"2026-01-10","by":"agent-7"}
{"record":"inventory","part":"ACME:P-1","quantity":"40","basis":"count","source":"shelf 3","on":"2026-01-10","by":"owner"}
{"record":"substitute","part":"ACME:P-1","substitute":"OTHER:Q-1","basis":"estimate","source":"https://other.example/q-1","note":"same drawing; not tried together","on":"2026-01-10","by":"agent-7"}
{"record":"not_found","part":"ACME:P-1","field":"suppliers","supplier":"Shop B","looked_in":"its web shop","on":"2026-01-10","by":"agent-7"}
{"record":"retract","id":"<id from the evidence>","reason":"read the wrong row","on":"2026-01-11","by":"agent-7"}
```

- **Part key:** `<maker>:<maker's part number>`, or `SPEC:<specification>` when any maker's will do.
- `basis` is `listing`, `quote`, `count` (ours, on the shelf) or `estimate`, which needs a `note`.
- A supplier that gives a price range for one quantity: `{"min_qty":1000,"price":"0.20","price_max":"0.30"}`.
- `pack_size` is how many units one item sold holds: `4` for a pack of four, `30.48` for a 100 ft spool of a part measured in `m`.
  `min_qty`, `moq` and `stock` are in items; the answers are in units.
- The newest offer of a supplier for a product takes the place of its older ones, whole: a price or stock that it leaves out becomes
  unknown, so repeat what still holds. Nothing is deleted.
- `not_found` for `suppliers` says that a shop does not sell it. Name the shop in `supplier`, spelt as in its offers; a search at large,
  without one, is remembered but proves nothing. If it is newer than an offer of that shop, the offer no longer counts.
- `maker` of a part that names its maker is that same name, or left out. Another maker's part is a substitute.
- Prices stay in their currency. A range that mixes prices with and without tax says so.

## Not in it

- **Supplier accounts, past orders, pending deliveries.** They need an ERP system; every answer lists them under `not_tracked`.
- **Supplier qualification.** A listing says that somebody sells it, not that they are any good.
- **Who is asking.** `by` is a note, not a proof.
- **MCP.** Only the command line, so far.

Real records name suppliers and prices we were quoted. Keep them out of public repositories.
