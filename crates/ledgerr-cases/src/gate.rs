//! Tickets from the moment they are handed in until they are purged.
//!
//! The rule everything serves: a case number exists only if the ticket was read back from the ticket system and was the
//! same as what was sent.

use std::path::Path;

use chrono::{DateTime, Days, Duration, Utc};
use rand::Rng;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::store::{self, Entry, Issued, Kept, Keep, SqliteStore, Store};
use crate::{Backend, BackendError, Error, Result, Submission, Ticket};

// `maybe_sent` counts the calls that may have reached the ticket system. It goes up before the call, so that a crash in between
// is not taken for "never sent".
// `ticket` is null once the ticket is purged. The log holds no text from tickets.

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
    pub(crate) fn refused(reason: impl Into<String>) -> Self {
        Self::Refused {
            reason: reason.into(),
        }
    }
}

pub struct Gate {
    store: Box<dyn Store>,
    backend: Box<dyn Backend>,
    recipient: String,
    limits: Limits,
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

impl Gate {
    /// `recipient` gets every ticket. The store is a SQLite file.
    pub fn open(
        path: &Path,
        backend: Box<dyn Backend>,
        recipient: &str,
        limits: Limits,
    ) -> Result<Self> {
        Self::open_store(
            Box::new(SqliteStore::open(path)?),
            backend,
            recipient,
            limits,
        )
    }

    /// Any store: SQLite for development, Postgres for the stateless deployment.
    pub fn open_store(
        store: Box<dyn Store>,
        backend: Box<dyn Backend>,
        recipient: &str,
        limits: Limits,
    ) -> Result<Self> {
        Ok(Self {
            store,
            backend,
            recipient: recipient.to_owned(),
            limits,
        })
    }

    fn entry(&self, seq: i64) -> Result<Entry> {
        self.store
            .entry(seq)?
            .ok_or_else(|| Error::Corrupt(format!("request {seq} vanished")))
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
        let entry = self.store.find(caller, request_id)?;
        Ok(entry.map_or_else(
            || Answer::refused("no such request"),
            |e| e.answer(),
        ))
    }

    /// How many tickets wait for a case number, or are past their last day and not purged yet, and since when the oldest does.
    pub fn waiting(&self, now: DateTime<Utc>) -> Result<(u32, Option<DateTime<Utc>>)> {
        let (count, oldest) = self.store.waiting(now.date_naive())?;
        let oldest = oldest
            .map(|at| at.parse())
            .transpose()
            .map_err(|_| Error::Corrupt("received_at".into()))?;
        Ok((count, oldest))
    }

    /// Does what is due: tries again, looks again, purges. One failing ticket does not hold up the others.
    pub fn tick(&self, now: DateTime<Utc>) -> Result<()> {
        for seq in self.store.due(now)? {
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
        let expires_on = s.expires_on.map_or(last, |d| d.min(last));
        let ticket = Ticket::new(caller, s, expires_on, &self.recipient);
        let ticket = serde_json::to_string(&ticket).map_err(|e| Error::Corrupt(e.to_string()))?;
        match self.store.keep(&Keep {
            caller,
            request_id: &s.request_id,
            digest: &digest,
            received_at: &store::stamp(now),
            since: &store::stamp(now - Duration::days(1)),
            asked_expires_on: s.expires_on,
            last_allowed: last,
            today,
            ticket: &ticket,
            per_day: self.limits.per_day,
        })? {
            Kept::Seq(seq) => Ok(Ok(seq)),
            Kept::Conflict => Ok(Err("this request_id was used for a different ticket".into())),
            Kept::Refused(why) => Ok(Err(why)),
        }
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
        let sent = |by: i64| self.store.bump_maybe_sent(entry.seq, by);
        sent(1)?;
        match self.backend.create(&entry.key, ticket) {
            Ok(id) => {
                self.store.set_backend_id(entry.seq, &id)?;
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
        let mut number = case_number();
        loop {
            match self.store.try_issue(
                seq,
                &number,
                &store::stamp(now + RECHECK_AFTER),
                now,
            )? {
                Issued::Issued | Issued::Already => return Ok(()),
                Issued::Taken => number = case_number(),
            }
        }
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
        self.store
            .schedule_retry(entry.seq, &store::stamp(now + Duration::seconds(seconds)))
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
        self.store.settle(seq, what, now)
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
                return self
                    .retry(&entry, &format!("expired but not purged yet: {e}"), now);
            }
            Err(Step::Store(e)) => return Err(e),
        }
        self.store.purge_local(entry.seq, now)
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

impl From<Error> for Step {
    fn from(e: Error) -> Self {
        Self::Store(e)
    }
}

/// A consistent copy of the store, also while the service runs. Never overwrites. SQLite only.
pub fn back_up(store: &Path, to: &Path) -> Result<()> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let from = Connection::open_with_flags(store, flags)?;
    from.busy_timeout(std::time::Duration::from_secs(5))?;
    if to.exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
    }
    crate::store::private_file(to)?;
    from.backup(rusqlite::DatabaseName::Main, to, None)?;
    let intact: String =
        Connection::open(to)?.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if intact != "ok" {
        return Err(Error::Corrupt("the copy is not intact".into()));
    }
    Ok(())
}