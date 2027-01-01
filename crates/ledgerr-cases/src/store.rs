//! The ledger store: two backends, one semantics.
//!
//! SQLite (a file, the default for development and tests) and Postgres (the shared neondb
//! database, the gate's own schema `ledgrrr_gate` and role, for the stateless deployment).
//! Both keep the same rows and answer the same questions: `seq` monotonic, idempotent by
//! (caller, request_id), expiry purges the text but keeps the case number, append-only
//! events. Timestamps and dates are TEXT in the same formats on both, so comparisons stay
//! lexicographic and a migration can copy rows verbatim.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};

use crate::{Answer, Error, Result, Ticket};

// `maybe_sent` counts the calls that may have reached the ticket system. It goes up before the call, so that a crash in between
// is not taken for "never sent".
// `ticket` is null once the ticket is purged. The log holds no text from tickets.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS request (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  caller TEXT NOT NULL,
  request_id TEXT NOT NULL,
  digest TEXT NOT NULL,
  received_at TEXT NOT NULL,
  expires_on TEXT NOT NULL,
  ticket TEXT,
  maybe_sent INTEGER NOT NULL DEFAULT 0 CHECK (maybe_sent >= 0),
  backend_id TEXT,
  case_number TEXT UNIQUE,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_at TEXT,
  UNIQUE (caller, request_id),
  CHECK (case_number IS NULL OR backend_id IS NOT NULL)
);
CREATE TABLE IF NOT EXISTS event (seq INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, request INTEGER NOT NULL, what TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS event_no_update BEFORE UPDATE ON event BEGIN SELECT RAISE(ABORT, 'append-only'); END;
CREATE TRIGGER IF NOT EXISTS event_no_delete BEFORE DELETE ON event BEGIN SELECT RAISE(ABORT, 'append-only'); END;
CREATE TRIGGER IF NOT EXISTS case_number_is_final BEFORE UPDATE OF case_number ON request WHEN OLD.case_number IS NOT NULL
  BEGIN SELECT RAISE(ABORT, 'a case number is final'); END;
";

/// Goes up with every change to `SCHEMA` that an older or newer version cannot read.
const SCHEMA_VERSION: i64 = 1;

/// The Postgres schema and its DDL, checked in beside this crate (`schema.sql`). IAC applies it and grants the
/// gate's own role; the program bootstraps it only when it runs first (development).
const PG_SCHEMA: &str = include_str!("../schema.sql");

const COLUMNS: &str = "seq, caller, request_id, digest, expires_on, ticket, maybe_sent, backend_id, case_number, attempts";

/// The same for every attempt, and different for every caller and request.
pub fn key(caller: &str, request_id: &str) -> String {
    // Neither part can hold a slash.
    blake3::hash(format!("ledgrrr-case/{caller}/{request_id}").as_bytes())
        .to_hex()
        .to_string()
}

pub fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub struct Entry {
    pub seq: i64,
    pub caller: String,
    pub request_id: String,
    pub key: String,
    pub digest: String,
    pub expires_on: NaiveDate,
    pub ticket: Option<Ticket>,
    pub maybe_sent: bool,
    pub backend_id: Option<String>,
    pub case: Option<String>,
    pub attempts: u32,
}

impl Entry {
    /// Rows hold text; a row that no longer parses is corrupt, not empty. One argument per
    /// column, in `COLUMNS` order: a row is what it is, not a shape to bend.
    #[allow(clippy::too_many_arguments)]
    fn of(
        seq: i64,
        caller: String,
        request_id: String,
        digest: String,
        expires_on: String,
        ticket: Option<String>,
        maybe_sent: i64,
        backend_id: Option<String>,
        case: Option<String>,
        attempts: i64,
    ) -> Result<Self> {
        let corrupt = |what: &str| Error::Corrupt(format!("request {seq}: {what}"));
        let Ok(expires_on) = expires_on.parse() else {
            return Err(corrupt("expires_on"));
        };
        let Ok(ticket) = ticket.map(|t| serde_json::from_str(&t)).transpose() else {
            return Err(corrupt("ticket"));
        };
        let attempts = u32::try_from(attempts).map_err(|_| corrupt("attempts"))?;
        Ok(Self {
            seq,
            key: key(&caller, &request_id),
            caller,
            request_id,
            digest,
            expires_on,
            ticket,
            maybe_sent: maybe_sent > 0,
            backend_id,
            case,
            attempts,
        })
    }

    fn read_sqlite(row: &Row) -> rusqlite::Result<Result<Self>> {
        let (seq, caller, request_id): (i64, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let digest: String = row.get(3)?;
        let (expires_on, ticket): (String, Option<String>) = (row.get(4)?, row.get(5)?);
        let maybe_sent: i64 = row.get(6)?;
        let backend_id: Option<String> = row.get(7)?;
        let case: Option<String> = row.get(8)?;
        let attempts: i64 = row.get(9)?;
        Ok(Self::of(
            seq,
            caller,
            request_id,
            digest,
            expires_on,
            ticket,
            maybe_sent,
            backend_id,
            case,
            attempts,
        ))
    }

    pub(crate) fn answer(&self) -> Answer {
        match (&self.case, &self.ticket) {
            (Some(case), _) => Answer::Logged { case: case.clone() },
            (None, Some(_)) => Answer::Pending,
            (None, None) => Answer::refused("it expired before the ticket system confirmed it"),
        }
    }
}

/// What `Store::keep` answered.
pub enum Kept {
    /// The row exists (this request was handed in before, or is new now).
    Seq(i64),
    /// The request_id was used for a different ticket.
    Conflict,
    /// Refused by policy: rate limit, or an expiry in the past.
    Refused(String),
}

/// What `Store::try_issue` answered.
pub enum Issued {
    /// The case number is on the row now.
    Issued,
    /// The row takes no case number any more: it has one, or its ticket was purged.
    Already,
    /// Another row holds this number. Try the next.
    Taken,
}

/// What a new request brings to `Store::keep`. The gate decides the policy (expiry, rate limit); the store
/// decides the order of its checks: an old row answers first, so handing in the same request again is safe
/// even after its expiry date has come.
pub struct Keep<'a> {
    pub caller: &'a str,
    pub request_id: &'a str,
    pub digest: &'a str,
    /// `stamp(now)`, and the ticket's `received_at`.
    pub received_at: &'a str,
    /// `stamp(now - 1 day)`: the start of the rate limit's window.
    pub since: &'a str,
    /// The expiry the caller asked for, if any.
    pub asked_expires_on: Option<NaiveDate>,
    /// The last day the store keeps a ticket: today plus the retention.
    pub last_allowed: NaiveDate,
    /// Today, for the "in the past" check.
    pub today: NaiveDate,
    /// The serialized ticket.
    pub ticket: &'a str,
    pub per_day: u32,
}

/// The ledger operations, with the same semantics on every backend. Calls block; the gate runs them off the
/// runtime's worker threads.
pub trait Store: Send + Sync {
    fn entry(&self, seq: i64) -> Result<Option<Entry>>;
    fn find(&self, caller: &str, request_id: &str) -> Result<Option<Entry>>;
    fn keep(&self, keep: &Keep<'_>) -> Result<Kept>;
    /// Up before a call that may have reached the ticket system, back down when it certainly did not.
    fn bump_maybe_sent(&self, seq: i64, by: i64) -> Result<()>;
    fn set_backend_id(&self, seq: i64, id: &str) -> Result<()>;
    fn try_issue(&self, seq: i64, number: &str, next_at: &str, at: DateTime<Utc>) -> Result<Issued>;
    fn schedule_retry(&self, seq: i64, next_at: &str) -> Result<()>;
    /// Attempts back to zero, no next round, and the reason in the log.
    fn settle(&self, seq: i64, what: &str, at: DateTime<Utc>) -> Result<()>;
    /// The text goes; the case number stays.
    fn purge_local(&self, seq: i64, at: DateTime<Utc>) -> Result<()>;
    /// Rows whose retry is due, or whose expiry has come and which are not purged yet.
    fn due(&self, now: DateTime<Utc>) -> Result<Vec<i64>>;
    /// How many tickets wait for a case number, or are past their last day and not purged yet, and since when the oldest does.
    fn waiting(&self, today: NaiveDate) -> Result<(u32, Option<String>)>;
}

/// SQLite: one file, WAL, full synchronous, one writer at a time.
pub struct SqliteStore {
    db: Mutex<Connection>,
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self> {
        private_file(path)?;
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        // What a caller was told must survive a power cut. Purged text must not stay in the file.
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "secure_delete", "ON")?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(Error::Corrupt(format!(
                "the store has version {version}, this program knows {SCHEMA_VERSION}"
            )));
        }
        db.execute_batch(SCHEMA)?;
        db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self {
            db: Mutex::new(db),
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Store for SqliteStore {
    fn entry(&self, seq: i64) -> Result<Option<Entry>> {
        self.db()
            .query_row(
                &format!("SELECT {COLUMNS} FROM request WHERE seq = ?1"),
                [seq],
                Entry::read_sqlite,
            )
            .optional()?
            .transpose()
    }

    fn find(&self, caller: &str, request_id: &str) -> Result<Option<Entry>> {
        let sql = format!("SELECT {COLUMNS} FROM request WHERE caller = ?1 AND request_id = ?2");
        self.db()
            .query_row(&sql, params![caller, request_id], Entry::read_sqlite)
            .optional()?
            .transpose()
    }

    fn keep(&self, keep: &Keep<'_>) -> Result<Kept> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<(i64, String)> = tx
            .query_row(
                "SELECT seq, digest FROM request WHERE caller = ?1 AND request_id = ?2",
                params![keep.caller, keep.request_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((seq, digest)) = old {
            return Ok(if digest == keep.digest {
                Kept::Seq(seq)
            } else {
                Kept::Conflict
            });
        }
        let expires_on = keep
            .asked_expires_on
            .map_or(keep.last_allowed, |d| d.min(keep.last_allowed));
        if expires_on < keep.today {
            return Ok(Kept::Refused("expires_on is in the past".into()));
        }
        let recent: u32 = tx.query_row(
            "SELECT count(*) FROM request WHERE caller = ?1 AND received_at > ?2",
            params![keep.caller, keep.since],
            |r| r.get(0),
        )?;
        if recent >= keep.per_day {
            return Ok(Kept::Refused("too many tickets in 24 hours".into()));
        }
        tx.execute(
            "INSERT INTO request (caller, request_id, digest, received_at, expires_on, ticket, next_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?4)",
            params![
                keep.caller,
                keep.request_id,
                keep.digest,
                keep.received_at,
                expires_on.to_string(),
                keep.ticket
            ],
        )?;
        let seq = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO event (at, request, what) VALUES (?1, ?2, 'received')",
            params![keep.received_at, seq],
        )?;
        tx.commit()?;
        Ok(Kept::Seq(seq))
    }

    fn bump_maybe_sent(&self, seq: i64, by: i64) -> Result<()> {
        self.db().execute(
            "UPDATE request SET maybe_sent = maybe_sent + ?2 WHERE seq = ?1",
            params![seq, by],
        )?;
        Ok(())
    }

    fn set_backend_id(&self, seq: i64, id: &str) -> Result<()> {
        self.db()
            .execute(
                "UPDATE request SET backend_id = ?2 WHERE seq = ?1",
                params![seq, id],
            )?;
        Ok(())
    }

    fn try_issue(&self, seq: i64, number: &str, next_at: &str, at: DateTime<Utc>) -> Result<Issued> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let taken = tx
            .query_row("SELECT 1 FROM request WHERE case_number = ?1", [number], |_| Ok(()))
            .optional()?
            .is_some();
        if taken {
            return Ok(Issued::Taken);
        }
        let issued = tx.execute(
            "UPDATE request SET case_number = ?2, attempts = 0, next_at = ?3 WHERE seq = ?1 AND case_number IS NULL AND ticket IS NOT NULL",
            params![seq, number, next_at],
        )?;
        if issued == 1 {
            tx.execute(
                "INSERT INTO event (at, request, what) VALUES (?1, ?2, 'logged')",
                params![stamp(at), seq],
            )?;
            tx.commit()?;
            Ok(Issued::Issued)
        } else {
            Ok(Issued::Already)
        }
    }

    fn schedule_retry(&self, seq: i64, next_at: &str) -> Result<()> {
        self.db().execute(
            "UPDATE request SET attempts = attempts + 1, next_at = ?2 WHERE seq = ?1",
            params![seq, next_at],
        )?;
        Ok(())
    }

    fn settle(&self, seq: i64, what: &str, at: DateTime<Utc>) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE request SET attempts = 0, next_at = NULL WHERE seq = ?1",
            [seq],
        )?;
        tx.execute(
            "INSERT INTO event (at, request, what) VALUES (?1, ?2, ?3)",
            params![stamp(at), seq, what],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn purge_local(&self, seq: i64, at: DateTime<Utc>) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE request SET ticket = NULL, next_at = NULL WHERE seq = ?1",
            [seq],
        )?;
        tx.execute(
            "INSERT INTO event (at, request, what) VALUES (?1, ?2, 'purged')",
            params![stamp(at), seq],
        )?;
        tx.commit()?;
        // Otherwise the text stays in the write-ahead log until it is next reused.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    fn due(&self, now: DateTime<Utc>) -> Result<Vec<i64>> {
        let db = self.db();
        let mut statement = db.prepare(
            "SELECT seq FROM request WHERE ticket IS NOT NULL AND (next_at <= ?1 OR (next_at IS NULL AND expires_on < ?2)) ORDER BY seq",
        )?;
        let rows = statement.query_map(
            params![stamp(now), now.date_naive().to_string()],
            |r| r.get::<_, i64>(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn waiting(&self, today: NaiveDate) -> Result<(u32, Option<String>)> {
        let (count, oldest): (u32, Option<String>) = self.db().query_row(
            "SELECT count(*), min(CASE WHEN case_number IS NULL THEN received_at ELSE date(expires_on, '+1 day') || 'T00:00:00Z' END)
             FROM request WHERE ticket IS NOT NULL AND (case_number IS NULL OR expires_on < ?1)",
            [today.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((count, oldest))
    }
}

/// Postgres: the shared neondb database, the gate's own schema and role. One connection, driven from a
/// runtime this store owns, so the gate stays synchronous and the service stays stateless.
pub struct PostgresStore {
    rt: tokio::runtime::Runtime,
    client: Mutex<tokio_postgres::Client>,
}

impl PostgresStore {
    /// Connects and makes sure the schema is there. When IAC has already applied `schema.sql` and granted
    /// the role, this needs nothing but DML; when the program runs first, the role needs CREATE.
    pub fn open(uri: &str) -> Result<Self> {
        let rt = tokio::runtime::Runtime::new()?;
        let tls = tls_connector()?;
        let (client, connection) = rt.block_on(tokio_postgres::connect(uri, tls))?;
        rt.spawn(connection);
        let store = Self {
            rt,
            client: Mutex::new(client),
        };
        store.bootstrap()?;
        Ok(store)
    }

    fn client(&self) -> Result<MutexGuard<'_, tokio_postgres::Client>> {
        Ok(self
            .client
            .lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn bootstrap(&self) -> Result<()> {
        let client = self.client()?;
        let found: Result<Option<String>> = self.rt.block_on(async {
            // `SELECT to_regclass(...)` always returns exactly one row: the value
            // is NULL when the relation is missing. Read it as an Option — a cold
            // database must take the DDL path below, not fail on a NULL column.
            let row = client
                .query_opt("SELECT to_regclass('ledgrrr_gate.request')::text", &[])
                .await?;
            match row {
                Some(row) => Ok(row.try_get::<_, Option<String>>(0)?),
                None => Ok(None),
            }
        });
        if found?.is_some() {
            return Ok(());
        }
        self.rt
            .block_on(client.batch_execute(PG_SCHEMA))
            .map_err(|e| {
                Error::Config(format!(
                    "the postgres schema is missing and could not be created ({e}). \
                     Run crates/ledgerr-cases/schema.sql as an administrator of the database, \
                     or grant this role CREATE on schema ledgrrr_gate."
                ))
            })?;
        Ok(())
    }

}

fn pg_entry(row: &tokio_postgres::Row) -> Result<Entry> {
    Entry::of(
        row.try_get(0)?,
        row.try_get(1)?,
        row.try_get(2)?,
        row.try_get(3)?,
        row.try_get(4)?,
        row.try_get(5)?,
        row.try_get(6)?,
        row.try_get(7)?,
        row.try_get(8)?,
        row.try_get(9)?,
    )
}

impl Store for PostgresStore {
    fn entry(&self, seq: i64) -> Result<Option<Entry>> {
        let client = self.client()?;
        self.rt.block_on(async {
            let row = client
                .query_opt(
                    &format!("SELECT {COLUMNS} FROM ledgrrr_gate.request WHERE seq = $1"),
                    &[&seq],
                )
                .await?;
            match row {
                Some(row) => Ok(Some(pg_entry(&row)?)),
                None => Ok(None),
            }
        })
    }

    fn find(&self, caller: &str, request_id: &str) -> Result<Option<Entry>> {
        let client = self.client()?;
        self.rt.block_on(async {
            let row = client
                .query_opt(
                    &format!(
                        "SELECT {COLUMNS} FROM ledgrrr_gate.request WHERE caller = $1 AND request_id = $2"
                    ),
                    &[&caller, &request_id],
                )
                .await?;
            match row {
                Some(row) => Ok(Some(pg_entry(&row)?)),
                None => Ok(None),
            }
        })
    }

    fn keep(&self, keep: &Keep<'_>) -> Result<Kept> {
        let mut client = self.client()?;
        let kept: Result<Kept> = self.rt.block_on(async {
            let tx = client.build_transaction().start().await?;
            let old = tx
                .query_opt(
                    "SELECT seq, digest FROM ledgrrr_gate.request WHERE caller = $1 AND request_id = $2",
                    &[&keep.caller, &keep.request_id],
                )
                .await?;
            if let Some(row) = old {
                let seq: i64 = row.try_get(0)?;
                let digest: String = row.try_get(1)?;
                return Ok(if digest == keep.digest {
                    Kept::Seq(seq)
                } else {
                    Kept::Conflict
                });
            }
            let expires_on = keep
                .asked_expires_on
                .map_or(keep.last_allowed, |d| d.min(keep.last_allowed));
            if expires_on < keep.today {
                return Ok(Kept::Refused("expires_on is in the past".into()));
            }
            let recent: i64 = tx
                .query_one(
                    "SELECT count(*) FROM ledgrrr_gate.request WHERE caller = $1 AND received_at > $2",
                    &[&keep.caller, &keep.since],
                )
                .await?
                .try_get(0)?;
            if recent >= i64::from(keep.per_day) {
                return Ok(Kept::Refused("too many tickets in 24 hours".into()));
            }
            let expires_on = expires_on.to_string();
            let seq: i64 = tx
                .query_one(
                    "INSERT INTO ledgrrr_gate.request (caller, request_id, digest, received_at, expires_on, ticket, next_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $4) RETURNING seq",
                    &[
                        &keep.caller,
                        &keep.request_id,
                        &keep.digest,
                        &keep.received_at,
                        &expires_on,
                        &keep.ticket,
                    ],
                )
                .await?
                .try_get(0)?;
            tx.execute(
                "INSERT INTO ledgrrr_gate.event (at, request, what) VALUES ($1, $2, 'received')",
                &[&keep.received_at, &seq],
            )
            .await?;
            tx.commit().await?;
            Ok(Kept::Seq(seq))
        });
        kept
    }

    fn bump_maybe_sent(&self, seq: i64, by: i64) -> Result<()> {
        let client = self.client()?;
        self.rt.block_on(async {
            client
                .execute(
                    "UPDATE ledgrrr_gate.request SET maybe_sent = maybe_sent + $2 WHERE seq = $1",
                    &[&seq, &by],
                )
                .await?;
            Ok(())
        })
    }

    fn set_backend_id(&self, seq: i64, id: &str) -> Result<()> {
        let client = self.client()?;
        self.rt.block_on(async {
            client
                .execute(
                    "UPDATE ledgrrr_gate.request SET backend_id = $2 WHERE seq = $1",
                    &[&seq, &id],
                )
                .await?;
            Ok(())
        })
    }

    fn try_issue(
        &self,
        seq: i64,
        number: &str,
        next_at: &str,
        at: DateTime<Utc>,
    ) -> Result<Issued> {
        let mut client = self.client()?;
        let issued: Result<Issued> = self.rt.block_on(async {
            let tx = client.build_transaction().start().await?;
            let taken = tx
                .query_opt(
                    "SELECT 1 FROM ledgrrr_gate.request WHERE case_number = $1",
                    &[&number],
                )
                .await?
                .is_some();
            if taken {
                return Ok(Issued::Taken);
            }
            let changed = tx
                .execute(
                    "UPDATE ledgrrr_gate.request SET case_number = $2, attempts = 0, next_at = $3
                     WHERE seq = $1 AND case_number IS NULL AND ticket IS NOT NULL",
                    &[&seq, &number, &next_at],
                )
                .await?;
            if changed == 0 {
                return Ok(Issued::Already);
            }
            tx.execute(
                "INSERT INTO ledgrrr_gate.event (at, request, what) VALUES ($1, $2, 'logged')",
                &[&stamp(at), &seq],
            )
            .await?;
            tx.commit().await?;
            Ok(Issued::Issued)
        });
        issued
    }

    fn schedule_retry(&self, seq: i64, next_at: &str) -> Result<()> {
        let client = self.client()?;
        let done: Result<()> = self.rt.block_on(async {
            client
                .execute(
                    "UPDATE ledgrrr_gate.request SET attempts = attempts + 1, next_at = $2 WHERE seq = $1",
                    &[&seq, &next_at],
                )
                .await?;
            Ok(())
        });
        done
    }

    fn settle(&self, seq: i64, what: &str, at: DateTime<Utc>) -> Result<()> {
        let mut client = self.client()?;
        let done: Result<()> = self.rt.block_on(async {
            let tx = client.build_transaction().start().await?;
            tx.execute(
                "UPDATE ledgrrr_gate.request SET attempts = 0, next_at = NULL WHERE seq = $1",
                &[&seq],
            )
            .await?;
            tx.execute(
                "INSERT INTO ledgrrr_gate.event (at, request, what) VALUES ($1, $2, $3)",
                &[&stamp(at), &seq, &what],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        });
        done
    }

    fn purge_local(&self, seq: i64, at: DateTime<Utc>) -> Result<()> {
        let mut client = self.client()?;
        let done: Result<()> = self.rt.block_on(async {
            let tx = client.build_transaction().start().await?;
            tx.execute(
                "UPDATE ledgrrr_gate.request SET ticket = NULL, next_at = NULL WHERE seq = $1",
                &[&seq],
            )
            .await?;
            tx.execute(
                "INSERT INTO ledgrrr_gate.event (at, request, what) VALUES ($1, $2, 'purged')",
                &[&stamp(at), &seq],
            )
            .await?;
            tx.commit().await?;
            Ok(())
        });
        done
    }

    fn due(&self, now: DateTime<Utc>) -> Result<Vec<i64>> {
        let client = self.client()?;
        let today = now.date_naive().to_string();
        let stamp = stamp(now);
        self.rt.block_on(async {
            let rows = client
                .query(
                    "SELECT seq FROM ledgrrr_gate.request
                     WHERE ticket IS NOT NULL AND (next_at <= $1 OR (next_at IS NULL AND expires_on < $2))
                     ORDER BY seq",
                    &[&stamp, &today],
                )
                .await?;
            let mut seqs = Vec::new();
            for row in rows {
                seqs.push(row.try_get::<_, i64>(0)?);
            }
            Ok(seqs)
        })
    }

    fn waiting(&self, today: NaiveDate) -> Result<(u32, Option<String>)> {
        let client = self.client()?;
        let today = today.to_string();
        self.rt.block_on(async {
            let row = client
                .query_one(
                    "SELECT count(*), min(CASE WHEN case_number IS NULL THEN received_at
                             ELSE to_char(to_date(expires_on, 'YYYY-MM-DD') + 1, 'YYYY-MM-DD') || 'T00:00:00Z' END)
                     FROM ledgrrr_gate.request
                     WHERE ticket IS NOT NULL AND (case_number IS NULL OR expires_on < $1)",
                    &[&today],
                )
                .await?;
            let count: i64 = row.try_get(0)?;
            let oldest: Option<String> = row.try_get(1)?;
            Ok((
                u32::try_from(count).map_err(|_| Error::Corrupt("waiting count".into()))?,
                oldest,
            ))
        })
    }
}

/// One-shot: copy the SQLite ledger into the Postgres store. Rows keep their `seq`, so a case number
/// already issued keeps its place; sequences are re-based afterwards. Nothing is overwritten: rows that
/// are already there (same primary key or same caller/request_id) are skipped. Fine while the service
/// runs, as with `back_up`. Returns (requests copied, events copied).
type RequestRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
);
type EventRow = (i64, String, i64, String);

pub fn migrate(from: &Path, uri: &str) -> Result<(u64, u64)> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(from, flags)?;
    let requests: Vec<RequestRow> = {
        let mut stmt = src.prepare(
            "SELECT seq, caller, request_id, digest, received_at, expires_on, ticket, maybe_sent, backend_id, case_number, attempts, next_at FROM request ORDER BY seq",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let events: Vec<EventRow> = {
        let mut stmt = src.prepare("SELECT seq, at, request, what FROM event ORDER BY seq")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let dst = PostgresStore::open(uri)?;
    let mut client = dst.client()?;
    dst.rt.block_on(async {
        let tx = client.build_transaction().start().await?;
        let mut copied_requests = 0;
        for (seq, caller, request_id, digest, received_at, expires_on, ticket, maybe_sent, backend_id, case_number, attempts, next_at) in &requests {
            copied_requests += tx
                .execute(
                    "INSERT INTO ledgrrr_gate.request (seq, caller, request_id, digest, received_at, expires_on, ticket, maybe_sent, backend_id, case_number, attempts, next_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) ON CONFLICT DO NOTHING",
                    &[seq, caller, request_id, digest, received_at, expires_on, ticket, maybe_sent, backend_id, case_number, attempts, next_at],
                )
                .await?;
        }
        let mut copied_events = 0;
        for (seq, at, request, what) in &events {
            copied_events += tx
                .execute(
                    "INSERT INTO ledgrrr_gate.event (seq, at, request, what) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                    &[seq, at, request, what],
                )
                .await?;
        }
        // The next number comes after the last one copied, on both tables.
        for table in ["ledgrrr_gate.request", "ledgrrr_gate.event"] {
            // max() always returns one row: NULL when the table is empty. Read
            // it as an Option so an empty ledger needs no re-basing.
            let last: Option<i64> = tx
                .query_opt(&format!("SELECT max(seq) FROM {table}"), &[])
                .await?
                .map(|row| row.try_get::<_, Option<i64>>(0))
                .transpose()?
                .flatten();
            if let Some(last) = last {
                tx.execute(
                    &format!("SELECT setval(pg_get_serial_sequence('{table}', 'seq'), $1)"),
                    &[&last],
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok((copied_requests, copied_events))
    })
}

/// Drops the gate's schema so the next `open` re-bootstraps it. Disaster recovery
/// and gated-test hygiene: a kept database holds earlier runs' state, and `migrate`
/// skips seqs already taken — resetting makes the one-shot migration deterministic.
/// Run the gated suite with `--test-threads=1` after a reset.
pub fn reset_schema(uri: &str) -> Result<()> {
    let store = PostgresStore::open(uri)?;
    let client = store.client()?;
    store
        .rt
        .block_on(async { client.batch_execute("DROP SCHEMA IF EXISTS ledgrrr_gate CASCADE").await })?;
    Ok(())
}

fn tls_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(
        std::sync::Arc::new(rustls::crypto::ring::default_provider()),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| Error::Config(format!("tls: {e}")))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}

/// Tickets hold people's words. SQLite gives its side files the mode of the main one. A file that is there already, for example
/// from a restore, may have a looser mode.
pub(crate) fn private_file(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    drop(file);
    Ok(())
}