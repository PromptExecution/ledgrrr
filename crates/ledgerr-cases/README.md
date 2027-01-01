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

## OpenTodo

Each ticket becomes a task in one project of an [OpenTodo](https://github.com/OpenTodoApp/OpenTodo) server, assigned to the recipient.

```toml
[backend]
kind = "opentodo"
base_url = "https://todo.example.com"    # or http on localhost
project = "the project's ID"
token_file = "/run/secrets/opentodo-token"
```

- The gate needs an account of its own: an editor of that project, with a `full` API token. OpenTodo's `agent` tokens cannot assign.
- **Only the recipient and that account may be in the project.** If anyone else is, or the recipient is not, the gate does not start. If that
  changes later, new tickets wait.
- If the server is down, the gate starts and tickets wait.
- A ticket that the recipient deletes moves to OpenTodo's trash. At its expiry the gate purges it there.
- Backups of the OpenTodo server are not purged.

`just cases-opentodo-test` runs the gate against a real server in a container. It needs Docker.

## Vikunja

Each ticket becomes a task in one project of a [Vikunja](https://vikunja.io) server, assigned to
the recipient. Built on the v2 API.

```toml
[backend]
kind = "vikunja"
base_url = "https://tasks.example.com"    # or http on localhost
project = "the project's numeric ID"
token_file = "/run/secrets/vikunja-token"
recipient_username = "the recipient's Vikunja username"
```

- The gate needs an account of its own: an API token (`tk_…`) with an `expires_at` — Vikunja
  requires one — holding the `tasks` group (`read_one`, `read_all`, `create`, `delete`, `deleted`,
  `deleted_delete`, `permanent`), `projects_users`/`projects_teams`/`projects_shares` (`read_all`)
  and `other` (`user`).
- **Only the recipient and that account may be in the project.** No other user, no team, no link
  share. If anyone else is, or the recipient is not, the gate does not start. If that changes
  later, new tickets wait. The recipient needs read & write on the project (Vikunja permission
  `1`): deleting or finishing one's own tickets is part of the flow. The gate account owns the
  project, or is a member with write.
- Vikunja hides members' emails from non-admin viewers, and the gate's account stays a non-admin
  on purpose: the private config names the recipient's email (`recipient`, which the gate stamps)
  and their Vikunja **username** (`recipient_username`). Delivery is proved by the task's assignee
  being exactly that verified member, and re-proved at every read-back.
- **Vikunja has no server-side idempotency** (go-vikunja/vikunja#3391). Every ticket carries a
  marker line `windyux-case-key:<key>` as its first description line; a retried create finds the
  first task by that marker — trash included — and returns its ID. Two genuinely simultaneous
  creates under one key can both file, and **one gate instance can race**: a
  submission and the gate's background retry worker can reach create for the
  same key at the same time. Mitigation is central, in windyux — not a
  Vikunja-specific lock here; a rare duplicate orphan stays in Vikunja as a
  recorded open risk, and no reconciliation engine is built for it. The
  upstream issue stays open; a patch or fork is an option if experience
  justifies it.
- If the server is down, the gate starts and tickets wait.
- A ticket that the recipient deletes moves to Vikunja's trash (kept 30 days). At its expiry the
  gate purges it for good.
- Backups of the Vikunja server are not purged.

`just cases-vikunja-test` runs the gate against a real server in a container. It needs Docker, or
Podman via `CASES_CONTAINER_RUNTIME=podman`.

## The store

The ledger — requests, tickets, case numbers, the append-only event log — lives in a store. Both
stores keep the same rows and answer the same questions; the gate's promises above hold on either.

- **SQLite** (default, development and tests): `--store cases.db` / `LEDGRRR_CASES_STORE`. One
  private file, WAL, purged text does not stay. `--back-up` copies it.
- **Postgres** (the stateless deployment): `--store-uri <url>` / `LEDGRRR_CASES_STORE_URI`, or
  `store_uri = "postgres://…"` in the private config. The gate owns the schema `ledgrrr_gate` in
  the shared database and is reached by its own role, which has no access to anything else.
  `schema.sql` beside this README is the DDL, idempotent, and what IAC applies and grants from;
  the program bootstraps it only when it runs first. The URL holds credentials: give it through
  the environment or the private config, never as a bare argument.
- **Moving a ledger:** `--migrate-store cases.db` (with a Postgres target) copies the SQLite rows
  into Postgres once, keeping their `seq` and re-basing the sequences. Fine while the service
  runs; running it again copies nothing.
- **Tests:** `cargo test -p ledgerr-cases` covers the SQLite path. The Postgres tests need a live
  database and skip unless `LEDGRRR_CASES_TEST_PG_URL` is set.

```bash
ledgrrr-cases --config cases.toml --store-uri "$LEDGRRR_CASES_STORE_URI"
```

## Inspecting the ledger (metadata only)

An operator auditing gate decisions — who handed in what, when, logged/pending/refused + reason,
case numbers, retry attempts — can read the ledger directly. Both stores answer the same
questions. The queries below are **metadata-only**: they never select the `ticket` column,
because "what people wrote is data… it is never logged". `ticket` is tested for existence only,
to derive the status.

### Postgres (the production ledger)

Connect through the store URI. It holds credentials — keep it in the environment
(`LEDGRRR_CASES_STORE_URI`) and never echo it:

```bash
psql "$LEDGRRR_CASES_STORE_URI"
```

Every request, who handed it in, and where it stands:

```sql
SELECT seq, caller, request_id, received_at, expires_on,
       CASE WHEN case_number IS NOT NULL THEN 'logged'
            WHEN ticket IS NOT NULL      THEN 'pending'
            ELSE 'refused' END AS status,
       case_number, attempts, next_at
FROM ledgrrr_gate.request
ORDER BY seq;
```

The decision log, joined to its request:

```sql
SELECT e.seq, e.at, e.request, r.caller, r.request_id, e.what
FROM ledgrrr_gate.event e
JOIN ledgrrr_gate.request r ON r.seq = e.request
ORDER BY e.seq;
```

`what` is `received`, `logged`, `purged`, or a settle reason (`still there`, `was lost, sent
again`, `deleted by a person`). A policy refusal — rate limit, or an expiry in the past — is
refused at the door and leaves no row.

### SQLite (development and tests)

The same queries, without the schema prefix, against the store file:

```bash
sqlite3 cases.db
```

```sql
SELECT seq, caller, request_id, received_at, expires_on,
       CASE WHEN case_number IS NOT NULL THEN 'logged'
            WHEN ticket IS NOT NULL      THEN 'pending'
            ELSE 'refused' END AS status,
       case_number, attempts, next_at
FROM request
ORDER BY seq;

SELECT seq, at, request, what FROM event ORDER BY seq;
```

## Another ticket system

Implement `Backend`: `create`, `read` and `purge`. It needs a create that is safe to repeat under one key.
