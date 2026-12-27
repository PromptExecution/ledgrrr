# ledgerr-spend-authority

The registry of who may spend money on what, for how long and up to what limit. It decides and remembers. Something else
enforces, for example a model gateway, from a short-lived copy.

| | Mandate | Grant | Snapshot |
|---|---|---|---|
| Says | a project may spend | one holder may spend for one project | what to enforce now |
| Made by | a person, in a reviewed TOML file | the registry, at once, within the mandate | the registry |
| Lasts | to a date | minutes to days, never without an end | minutes |
| Limits | models, holders, US dollars a day, longest grant | the same or less | the same |

- **Short-lived agents** ask for a grant when they start. It ends by itself; revoking it earlier is a courtesy.
- **An agent in several projects** holds one grant and one key per project, so that every charge has one project.
- **The daily ceiling holds for the project.** Every grant that was active on a UTC day counts whole for that day, also after it
  ended. Otherwise ten short grants could each spend the full amount. Leave room in the ceiling for replacing a lost key.
- **A mandate that is cut or has ended** takes effect in the next snapshot. If the grants no longer fit, the oldest stay.
- **Nothing is deleted.** Grants are an append-only log of `issued`, `renewed` and `revoked`. An unreadable log gives an error, not an
  empty or a stale snapshot.
- **No secrets.** The holder makes its own key; only the SHA-256 comes here.
- **One file per tenant.** A registry refuses mandates of another tenant.

## Use

```toml
# mandates.toml: names, limits and reasons are private data. Keep the file out of public repositories.
schema = 1
tenant = "example"

[[mandate]]
project = "shop"
reason = "answers customers"
approved_by = "owner"
valid_until = "2030-01-31"      # last day, UTC
models = ["paid/large", "paid/small-*"]
usd_per_day = "10"
holders = ["mailer", "ci-*"]
max_hours = 48
```

```bash
export LEDGRRR_SPEND_REGISTRY=spend.db LEDGRRR_SPEND_MANDATES=mandates.toml
ledgrrr-spend issue shop ci-42 --key-hash "sha256:$hash" --minutes 30 --usd-per-day 1 --reason "release notes" --by ci
ledgrrr-spend renew g1 --minutes 30 --by ci
ledgrrr-spend revoke g1 --reason "done" --by ci
ledgrrr-spend list
ledgrrr-spend events --after 0
ledgrrr-spend snapshot --follow    # one line of JSON on every change, and at least every 5 minutes
```

## For whoever enforces

Take each snapshot whole: remove what is not in it. Refuse a grant after its `valid_until`, by your own clock, even if no newer
snapshot came. Then a registry that is down stops spending within `--ttl-minutes`, and nothing else has to notice.

## Not in it

- **Who is asking.** `--by` is a note, not a proof. Whoever can run the command or write the file can issue grants within the mandates.
  It is not offered over MCP for that reason, until callers there are authenticated.
- **What was spent.** The enforcement point counts that. The registry only knows what could be spent.
