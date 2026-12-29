# ledgerr-cases

The gate between agents and a ticket system. An agent hands in a ticket and gets a case number, but only once the ticket was read back
from the ticket system and matched what was sent. Agents never hold the ticket system's token and cannot choose who gets the ticket.

| Tool (MCP, at `/mcp`) | Input | Answer |
|---|---|---|
| `case_submit` | `request_id`, `kind` (`bug` or `referral`), `title`, `body`, optional `product`, `reporter_authenticated`, `expires_on` | below |
| `case_status` | `request_id` | below |

| `status` | Means |
|---|---|
| `logged` | The ticket system has it. `case` holds the number, such as `CASE-7K3M-92QX`. |
| `pending` | It is kept here and will be tried again. There is no case number yet. |
| `refused` | It was not taken, or it expired before it was confirmed. `reason` says why. |

- **The same `request_id` is the same case.** Handing it in again is safe, and is how to try again. With different content it is refused.
- **A lost reply is `pending`.** The same key goes to the ticket system each time, so no second ticket appears.
- **Each ticket is looked up once more** five minutes after its case number, and sent again if the ticket system lost it. One that a person
  deleted stays deleted.
- **Tickets expire,** after 90 days unless set otherwise. The text is purged there and here. The case number stays.
- **What people wrote is data.** It reaches the ticket in a code block, so its links and images are plain text. It is never logged.
- **Callers see only their own requests.** Who is calling comes from the token.

## Run

```toml
# cases.toml names a person and is private data. Keep it out of public repositories.
schema = 1
recipient = "owner@example.com"   # gets every ticket
allowed_hosts = []                # names clients use for this service, besides localhost

[limits]                          # optional, these are the defaults
per_day = 50                      # new tickets per caller in 24 hours
keep_days = 90

[backend]
kind = "none"                     # tickets wait here; nobody gets a case number

[[caller]]
name = "windyux"
token_hash = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
```

```bash
printf %s "$token" | sha256sum    # for token_hash
ledgrrr-cases --config cases.toml --store cases.db
```

There is no TLS. Listen on loopback, or on a private network that encrypts.

- **Health:** `GET /healthz` needs no token. It answers 503 once a ticket has waited 15 minutes for the ticket system, or for being purged after its last day.
- **Backup:** `ledgrrr-cases --store cases.db --back-up copy.db` makes a checked copy while the service runs. It holds people's words, also
  those purged since, so delete old copies.
- **Restore:** put the copy in the store's place. Requests made after the copy are unknown, so callers hand them in again.
- **New token for a caller:** change `token_hash` and restart. Its requests stay, because they belong to the name.
- **Image:** `podman build -f crates/ledgerr-cases/Containerfile -t ledgrrr-cases .` from the repository root.

## Another ticket system

Implement `Backend`: `create`, `read` and `purge`. It needs a create that is safe to repeat under one key.
