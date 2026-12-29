//! Tickets from the moment they are handed in until they are purged.
//!
//! The rule everything here serves: a case number exists only if the ticket was read back from the ticket system and was the
//! same as what was sent.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, Days, Duration, NaiveDate, SecondsFormat, Utc};
use rand::Rng;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::{Backend, BackendError, Error, Result, Submission, Ticket};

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

/// How long after a case number is issued the ticket is looked up once more. A ticket system can lose what it confirmed
/// moments before a power cut.
const RECHECK_AFTER: Duration = Duration::minutes(5);
const FIRST_RETRY_SECONDS: i64 = 5;
const LAST_RETRY_SECONDS: i64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// New tickets one caller may hand in within 24 hours.
    pub per_day: u32,
    /// Longest time a ticket is kept, here and in the ticket system.
    pub keep_days: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_day: 50,
            keep_days: 90,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Answer {
    /// The ticket system has it.
    Logged {
        case: String,
    },
    /// Kept here. It is not certain that the ticket system has it, so there is no case number yet.
    Pending,
    Refused {
        reason: String,
    },
}

impl Answer {
    fn refused(reason: impl Into<String>) -> Self {
        Self::Refused {
            reason: reason.into(),
        }
    }
}

pub struct Gate {
    db: Mutex<Connection>,
    backend: Box<dyn Backend>,
    recipient: String,
    limits: Limits,
}

struct Entry {
    seq: i64,
    key: String,
    digest: String,
    expires_on: NaiveDate,
    ticket: Option<Ticket>,
    maybe_sent: bool,
    backend_id: Option<String>,
    case: Option<String>,
    attempts: u32,
}

const COLUMNS: &str = "seq, caller, request_id, digest, expires_on, ticket, maybe_sent, backend_id, case_number, attempts";

impl Entry {
    fn read(row: &Row) -> rusqlite::Result<Result<Self>> {
        let (seq, caller, request_id): (i64, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let (expires_on, ticket): (String, Option<String>) = (row.get(4)?, row.get(5)?);
        let corrupt = |what: &str| Error::Corrupt(format!("request {seq}: {what}"));
        let Ok(expires_on) = expires_on.parse() else {
            return Ok(Err(corrupt("expires_on")));
        };
        let Ok(ticket) = ticket.map(|t| serde_json::from_str(&t)).transpose() else {
            return Ok(Err(corrupt("ticket")));
        };
        Ok(Ok(Self {
            seq,
            key: key(&caller, &request_id),
            digest: row.get(3)?,
            expires_on,
            ticket,
            maybe_sent: row.get::<_, i64>(6)? > 0,
            backend_id: row.get(7)?,
            case: row.get(8)?,
            attempts: row.get(9)?,
        }))
    }

    fn answer(&self) -> Answer {
        match (&self.case, &self.ticket) {
            (Some(case), _) => Answer::Logged { case: case.clone() },
            (None, Some(_)) => Answer::Pending,
            (None, None) => Answer::refused("it expired before the ticket system confirmed it"),
        }
    }
}

/// The same for every attempt, and different for every caller and request.
fn key(caller: &str, request_id: &str) -> String {
    // Neither part can hold a slash.
    blake3::hash(format!("ledgrrr-case/{caller}/{request_id}").as_bytes())
        .to_hex()
        .to_string()
}

/// `CASE-7K3M-92QX`: 40 random bits, so that it tells nobody how many cases there are.
fn case_number() -> String {
    const DIGITS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut rng = rand::rng();
    let mut part = || {
        (0..4)
            .map(|_| char::from(DIGITS[rng.random_range(0..32)]))
            .collect::<String>()
    };
    format!("CASE-{}-{}", part(), part())
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn log(db: &Connection, seq: i64, what: &str, now: DateTime<Utc>) -> Result<()> {
    tracing::info!(request = seq, what);
    db.execute(
        "INSERT INTO event (at, request, what) VALUES (?1, ?2, ?3)",
        params![stamp(now), seq, what],
    )?;
    Ok(())
}

impl Gate {
    /// `recipient` gets every ticket.
    pub fn open(
        path: &Path,
        backend: Box<dyn Backend>,
        recipient: &str,
        limits: Limits,
    ) -> Result<Self> {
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
            backend,
            recipient: recipient.to_owned(),
            limits,
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps the ticket, then tries to log it at once. Handing in the same request again is safe, and tries again.
    pub fn submit(
        &self,
        caller: &str,
        submission: Submission,
        now: DateTime<Utc>,
    ) -> Result<Answer> {
        let submission = match submission.checked() {
            Ok(s) => s,
            Err(why) => return Ok(Answer::refused(why)),
        };
        let seq = match self.keep(caller, &submission, now)? {
            Ok(seq) => seq,
            Err(why) => return Ok(Answer::refused(why)),
        };
        let entry = self.entry(seq)?;
        if entry.answer() == Answer::Pending {
            self.attempt(entry, now)?;
        }
        Ok(self.entry(seq)?.answer())
    }

    pub fn status(&self, caller: &str, request_id: &str) -> Result<Answer> {
        let entry = find(&self.db(), caller, request_id)?;
        Ok(entry.map_or_else(|| Answer::refused("no such request"), |e| e.answer()))
    }

    /// How many tickets wait for a case number, or are past their last day and not purged yet, and since when the oldest does.
    pub fn waiting(&self, now: DateTime<Utc>) -> Result<(u32, Option<DateTime<Utc>>)> {
        let (count, oldest): (u32, Option<String>) = self.db().query_row(
            "SELECT count(*), min(CASE WHEN case_number IS NULL THEN received_at ELSE date(expires_on, '+1 day') || 'T00:00:00Z' END)
             FROM request WHERE ticket IS NOT NULL AND (case_number IS NULL OR expires_on < ?1)",
            [now.date_naive().to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let oldest = oldest
            .map(|at| at.parse())
            .transpose()
            .map_err(|_| Error::Corrupt("received_at".into()))?;
        Ok((count, oldest))
    }

    /// Does what is due: tries again, looks again, purges. One failing ticket does not hold up the others.
    pub fn tick(&self, now: DateTime<Utc>) -> Result<()> {
        let due = {
            let db = self.db();
            let mut statement =
                db.prepare("SELECT seq FROM request WHERE ticket IS NOT NULL AND (next_at <= ?1 OR (next_at IS NULL AND expires_on < ?2)) ORDER BY seq")?;
            let rows = statement
                .query_map(params![stamp(now), now.date_naive().to_string()], |r| {
                    r.get::<_, i64>(0)
                })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for seq in due {
            let one = self.entry(seq).and_then(|entry| {
                if entry.expires_on < now.date_naive() {
                    self.expire(entry, now)
                } else if entry.case.is_some() {
                    self.recheck(entry, now)
                } else {
                    self.attempt(entry, now)
                }
            });
            if let Err(error) = one {
                tracing::error!(request = seq, %error, "left for the next round");
            }
        }
        Ok(())
    }

    fn keep(
        &self,
        caller: &str,
        s: &Submission,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<i64, String>> {
        let today = now.date_naive();
        let last = today
            .checked_add_days(Days::new(self.limits.keep_days.into()))
            .unwrap_or(today);
        let digest =
            blake3::hash(&serde_json::to_vec(s).map_err(|e| Error::Corrupt(e.to_string()))?)
                .to_hex()
                .to_string();
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(old) = find(&tx, caller, &s.request_id)? {
            return Ok(if old.digest == digest {
                Ok(old.seq)
            } else {
                Err("this request_id was used for a different ticket".into())
            });
        }
        let expires_on = s.expires_on.map_or(last, |d| d.min(last));
        if expires_on < today {
            return Ok(Err("expires_on is in the past".into()));
        }
        let recent: u32 = tx.query_row(
            "SELECT count(*) FROM request WHERE caller = ?1 AND received_at > ?2",
            params![caller, stamp(now - Duration::days(1))],
            |r| r.get(0),
        )?;
        if recent >= self.limits.per_day {
            return Ok(Err("too many tickets in 24 hours".into()));
        }
        let ticket = Ticket::new(caller, s, expires_on, &self.recipient);
        let ticket = serde_json::to_string(&ticket).map_err(|e| Error::Corrupt(e.to_string()))?;
        tx.execute(
            "INSERT INTO request (caller, request_id, digest, received_at, expires_on, ticket, next_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?4)",
            params![caller, s.request_id, digest, stamp(now), expires_on.to_string(), ticket],
        )?;
        let seq = tx.last_insert_rowid();
        log(&tx, seq, "received", now)?;
        tx.commit()?;
        Ok(Ok(seq))
    }

    fn entry(&self, seq: i64) -> Result<Entry> {
        self.db().query_row(
            &format!("SELECT {COLUMNS} FROM request WHERE seq = ?1"),
            [seq],
            Entry::read,
        )?
    }

    /// Creates the ticket if that is not known to have happened, reads it back, and only then issues a case number.
    /// Two attempts at once are harmless: the key stops a second ticket, and the first case number stays.
    fn attempt(&self, entry: Entry, now: DateTime<Utc>) -> Result<()> {
        let Some(ticket) = &entry.ticket else {
            return Ok(());
        };
        match self.log_and_read(&entry, ticket) {
            Ok(Some(found)) if found == *ticket => self.issue(entry.seq, now),
            Ok(found) => {
                let what = if found.is_some() {
                    "read back different"
                } else {
                    "not there when read back"
                };
                self.retry(&entry, what, now)
            }
            Err(Step::Backend(e)) => self.retry(&entry, &e.to_string(), now),
            Err(Step::Store(e)) => Err(e),
        }
    }

    fn log_and_read(
        &self,
        entry: &Entry,
        ticket: &Ticket,
    ) -> std::result::Result<Option<Ticket>, Step> {
        let id = self.create(entry, ticket)?;
        Ok(self.backend.read(&id)?)
    }

    fn create(&self, entry: &Entry, ticket: &Ticket) -> std::result::Result<String, Step> {
        let sent = |by: i64| {
            self.db().execute(
                "UPDATE request SET maybe_sent = maybe_sent + ?2 WHERE seq = ?1",
                params![entry.seq, by],
            )
        };
        sent(1)?;
        match self.backend.create(&entry.key, ticket) {
            Ok(id) => {
                self.db().execute(
                    "UPDATE request SET backend_id = ?2 WHERE seq = ?1",
                    params![entry.seq, id],
                )?;
                Ok(id)
            }
            Err(e) => {
                if matches!(e, BackendError::NotSent(_)) {
                    sent(-1)?;
                }
                Err(e.into())
            }
        }
    }

    fn issue(&self, seq: i64, now: DateTime<Utc>) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut number = case_number();
        while tx
            .query_row(
                "SELECT 1 FROM request WHERE case_number = ?1",
                [&number],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            number = case_number();
        }
        let issued = tx.execute(
            "UPDATE request SET case_number = ?2, attempts = 0, next_at = ?3 WHERE seq = ?1 AND case_number IS NULL AND ticket IS NOT NULL",
            params![seq, number, stamp(now + RECHECK_AFTER)],
        )?;
        if issued == 1 {
            log(&tx, seq, "logged", now)?;
        }
        Ok(tx.commit()?)
    }

    fn retry(&self, entry: &Entry, why: &str, now: DateTime<Utc>) -> Result<()> {
        let seconds = FIRST_RETRY_SECONDS
            .saturating_mul(1 << entry.attempts.min(10))
            .min(LAST_RETRY_SECONDS);
        tracing::warn!(
            request = entry.seq,
            attempts = entry.attempts + 1,
            why,
            "will try again"
        );
        self.db().execute(
            "UPDATE request SET attempts = attempts + 1, next_at = ?2 WHERE seq = ?1",
            params![entry.seq, stamp(now + Duration::seconds(seconds))],
        )?;
        Ok(())
    }

    /// Once, minutes after the case number: is the ticket still there? If not, it is sent again under the same key. That
    /// brings back a lost ticket, but not one that a person has deleted.
    fn recheck(&self, entry: Entry, now: DateTime<Utc>) -> Result<()> {
        let (Some(id), Some(ticket)) = (&entry.backend_id, &entry.ticket) else {
            return Err(Error::Corrupt(format!(
                "request {}: a case without a ticket",
                entry.seq
            )));
        };
        let again = match self.backend.read(id) {
            Ok(Some(_)) => return self.settled(entry.seq, "still there", now), // a person may have edited it by now
            Ok(None) => self.log_and_read(&entry, ticket),
            Err(e) => Err(e.into()),
        };
        match again {
            Ok(Some(_)) => self.settled(entry.seq, "was lost, sent again", now),
            Ok(None) | Err(Step::Backend(BackendError::Refused(_))) => {
                self.settled(entry.seq, "deleted by a person", now)
            }
            Err(Step::Backend(e)) => self.retry(&entry, &e.to_string(), now),
            Err(Step::Store(e)) => Err(e),
        }
    }

    fn settled(&self, seq: i64, what: &str, now: DateTime<Utc>) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE request SET attempts = 0, next_at = NULL WHERE seq = ?1",
            [seq],
        )?;
        log(&tx, seq, what, now)?;
        Ok(tx.commit()?)
    }

    /// Purges it there, then here. The case number stays, without the text.
    fn expire(&self, entry: Entry, now: DateTime<Utc>) -> Result<()> {
        let Some(ticket) = &entry.ticket else {
            return Ok(());
        };
        let id = match &entry.backend_id {
            Some(id) => Ok(Some(id.clone())),
            // A lost reply may have left a ticket there. The key finds its ID.
            None if entry.maybe_sent => self.create(&entry, ticket).map(Some),
            None => Ok(None),
        };
        let purged = id.and_then(|id| match id {
            Some(id) => Ok(self.backend.purge(&id)?),
            None => Ok(()),
        });
        match purged {
            Ok(()) => {}
            Err(Step::Backend(e)) => {
                return self.retry(&entry, &format!("expired but not purged yet: {e}"), now);
            }
            Err(Step::Store(e)) => return Err(e),
        }
        let mut db = self.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE request SET ticket = NULL, next_at = NULL WHERE seq = ?1",
            [entry.seq],
        )?;
        log(&tx, entry.seq, "purged", now)?;
        tx.commit()?;
        // Otherwise the text stays in the write-ahead log until it is next reused.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

/// Which side failed. The ticket system may be away for hours; our own store may not.
enum Step {
    Backend(BackendError),
    Store(Error),
}

impl From<BackendError> for Step {
    fn from(e: BackendError) -> Self {
        Self::Backend(e)
    }
}

impl From<rusqlite::Error> for Step {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

fn find(db: &Connection, caller: &str, request_id: &str) -> Result<Option<Entry>> {
    let sql = format!("SELECT {COLUMNS} FROM request WHERE caller = ?1 AND request_id = ?2");
    db.query_row(&sql, params![caller, request_id], Entry::read)
        .optional()?
        .transpose()
}

/// A consistent copy of the store, also while the service runs. Never overwrites.
pub fn back_up(store: &Path, to: &Path) -> Result<()> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let from = Connection::open_with_flags(store, flags)?;
    from.busy_timeout(std::time::Duration::from_secs(5))?;
    if to.exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
    }
    private_file(to)?;
    from.backup(rusqlite::DatabaseName::Main, to, None)?;
    let intact: String =
        Connection::open(to)?.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if intact != "ok" {
        return Err(Error::Corrupt("the copy is not intact".into()));
    }
    Ok(())
}

/// Tickets hold people's words. SQLite gives its side files the mode of the main one. A file that is there already, for example
/// from a restore, may have a looser mode.
fn private_file(path: &Path) -> Result<()> {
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
