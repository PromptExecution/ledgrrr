//! Grants, as an append-only list of events in SQLite. The current state is always folded from the events.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::mandate::{is_name, Mandate, Mandates};
use crate::{Error, Result};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tenant (one INTEGER PRIMARY KEY CHECK (one = 1), name TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS event (seq INTEGER PRIMARY KEY AUTOINCREMENT, at TEXT NOT NULL, body TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS event_no_update BEFORE UPDATE ON event BEGIN SELECT RAISE(ABORT, 'append-only'); END;
CREATE TRIGGER IF NOT EXISTS event_no_delete BEFORE DELETE ON event BEGIN SELECT RAISE(ABORT, 'append-only'); END;
";

/// One holder, one project, one key. Someone who works for two projects holds two grants, so that each bill is right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: String,
    pub project: String,
    /// An agent, session, person or service.
    pub holder: String,
    /// `sha256:<hex>` of the holder's key. The key itself never comes here.
    pub key_hash: String,
    pub models: Vec<String>,
    pub usd_per_day: Decimal,
    pub reason: String,
    pub issued_by: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub project: String,
    pub holder: String,
    pub key_hash: String,
    /// Empty: all models of the mandate.
    pub models: Vec<String>,
    pub usd_per_day: Decimal,
    pub lifetime: Duration,
    pub reason: String,
    pub issued_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Issued {
        grant: Grant,
    },
    Renewed {
        id: String,
        expires_at: DateTime<Utc>,
        by: String,
    },
    Revoked {
        id: String,
        by: String,
        reason: String,
    },
}

/// Everything an enforcement point needs, and may believe until `valid_until`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub schema: u32,
    pub tenant: String,
    /// Number of the newest event in it.
    pub seq: i64,
    pub generated_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    pub grants: Vec<SnapshotGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotGrant {
    pub id: String,
    /// `project@holder`: what the enforcement point logs, and what the bill is split by.
    pub name: String,
    pub key_hash: String,
    pub models: Vec<String>,
    pub usd_per_day: Decimal,
    /// Never later than the snapshot's `valid_until`.
    pub valid_until: DateTime<Utc>,
}

pub struct Registry {
    db: Connection,
    mandates: Mandates,
}

#[derive(Default)]
struct State {
    seq: i64,
    /// By id. `expires_at` is the moment it really ended, also when revoked.
    grants: BTreeMap<String, Grant>,
}

impl State {
    fn read(db: &Connection) -> Result<Self> {
        let mut state = Self::default();
        let mut statement = db.prepare("SELECT seq, at, body FROM event ORDER BY seq")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (seq, at, body): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let corrupt = |why: String| Error::Corrupt(format!("event {seq}: {why}"));
            let at: DateTime<Utc> = at.parse().map_err(|e| corrupt(format!("{e}")))?;
            state.seq = seq;
            match serde_json::from_str(&body).map_err(|e| corrupt(e.to_string()))? {
                Event::Issued { grant } => {
                    state.grants.insert(grant.id.clone(), grant);
                }
                Event::Renewed { id, expires_at, .. } => {
                    state
                        .grants
                        .get_mut(&id)
                        .ok_or_else(|| corrupt(format!("unknown grant {id}")))?
                        .expires_at = expires_at;
                }
                Event::Revoked { id, .. } => {
                    let grant = state
                        .grants
                        .get_mut(&id)
                        .ok_or_else(|| corrupt(format!("unknown grant {id}")))?;
                    grant.expires_at = grant.expires_at.min(at);
                }
            }
        }
        Ok(state)
    }

    fn active(&self, now: DateTime<Utc>) -> impl Iterator<Item = &Grant> {
        self.grants
            .values()
            .filter(move |g| g.issued_at <= now && now < g.expires_at)
    }

    /// What the project's grants could spend on `day` at most. One that ended during the day still counts whole:
    /// otherwise a row of short grants could spend the daily ceiling many times over.
    fn committed(&self, project: &str, day: NaiveDate, except: Option<&str>) -> Decimal {
        self.grants
            .values()
            .filter(|g| g.project == project && Some(g.id.as_str()) != except)
            .filter(|g| g.issued_at.date_naive() <= day && day <= last_day(g.expires_at))
            .map(|g| g.usd_per_day)
            .sum()
    }

    fn fits(&self, mandate: &Mandate, grant: &Grant, from: DateTime<Utc>) -> Result<()> {
        let mut day = from.date_naive();
        while day <= last_day(grant.expires_at) {
            let left = mandate.usd_per_day - self.committed(&grant.project, day, Some(&grant.id));
            if grant.usd_per_day > left {
                return Err(Error::Refused(format!(
                    "US${} a day asked, US${left} of `{}` left on {day}",
                    grant.usd_per_day, grant.project
                )));
            }
            day = day
                .succ_opt()
                .ok_or_else(|| Error::Refused("date out of range".into()))?;
        }
        Ok(())
    }
}

/// A grant that ends at midnight does not touch the day that begins then.
fn last_day(expires_at: DateTime<Utc>) -> NaiveDate {
    (expires_at - Duration::nanoseconds(1)).date_naive()
}

fn append(tx: &Transaction<'_>, now: DateTime<Utc>, event: &Event) -> Result<()> {
    let body = serde_json::to_string(event).map_err(|e| Error::Corrupt(e.to_string()))?;
    tx.execute(
        "INSERT INTO event (at, body) VALUES (?1, ?2)",
        params![now.to_rfc3339_opts(SecondsFormat::Nanos, true), body],
    )?;
    Ok(())
}

impl Registry {
    /// One file holds one tenant, so nobody's grants can end up in somebody else's snapshot.
    pub fn open(path: &Path, mandates: Mandates) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.execute_batch(SCHEMA)?;
        db.execute(
            "INSERT OR IGNORE INTO tenant (one, name) VALUES (1, ?1)",
            [&mandates.tenant],
        )?;
        let found: String = db.query_row("SELECT name FROM tenant", [], |r| r.get(0))?;
        if found != mandates.tenant {
            return Err(Error::Tenant {
                found,
                given: mandates.tenant,
            });
        }
        Ok(Self { db, mandates })
    }

    /// Use the mandates as they are now, for a process that runs for long.
    pub fn set_mandates(&mut self, mandates: Mandates) -> Result<()> {
        if mandates.tenant != self.mandates.tenant {
            return Err(Error::Tenant {
                found: self.mandates.tenant.clone(),
                given: mandates.tenant,
            });
        }
        self.mandates = mandates;
        Ok(())
    }

    fn mandate(&self, project: &str, now: DateTime<Utc>) -> Result<Mandate> {
        self.mandates
            .get(project, now)
            .cloned()
            .ok_or_else(|| Error::Refused(format!("no mandate in force for `{project}`")))
    }

    pub fn issue(&mut self, request: Request, now: DateTime<Utc>) -> Result<Grant> {
        let refuse = |why: String| Err(Error::Refused(why));
        let mandate = self.mandate(&request.project, now)?;
        if !is_name(&request.holder) {
            return refuse(format!("bad holder name `{}`", request.holder));
        }
        if !mandate.allows_holder(&request.holder) {
            return refuse(format!(
                "`{}` may not hold a grant for `{}`",
                request.holder, request.project
            ));
        }
        if request.reason.trim().is_empty() || request.issued_by.trim().is_empty() {
            return refuse("needs a reason and who issues it".into());
        }
        let hex = request.key_hash.strip_prefix("sha256:").unwrap_or_default();
        if hex.len() != 64
            || !hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            return refuse("key_hash must be `sha256:` and 64 lower case hex digits".into());
        }
        if request.usd_per_day <= Decimal::ZERO {
            return refuse("the daily limit must be above zero".into());
        }
        let models = if request.models.is_empty() {
            mandate.models.clone()
        } else {
            request.models
        };
        if let Some(model) = models
            .iter()
            .find(|m| !mandate.allows_model(m) || m.trim_end_matches('*').contains('*'))
        {
            return refuse(format!(
                "model `{model}` is not in the mandate of `{}`",
                request.project
            ));
        }
        let expires_at = Self::expiry(&mandate, request.lifetime, now)?;

        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = State::read(&tx)?;
        if state
            .grants
            .values()
            .any(|g| g.key_hash == request.key_hash)
        {
            return refuse("this key was used before; make a new one".into());
        }
        if state
            .active(now)
            .any(|g| g.project == request.project && g.holder == request.holder)
        {
            return refuse(format!(
                "`{}@{}` already has a grant; renew or revoke it",
                request.project, request.holder
            ));
        }
        let grant = Grant {
            id: format!("g{}", state.seq + 1),
            project: request.project,
            holder: request.holder,
            key_hash: request.key_hash,
            models,
            usd_per_day: request.usd_per_day,
            reason: request.reason,
            issued_by: request.issued_by,
            issued_at: now,
            expires_at,
        };
        state.fits(&mandate, &grant, now)?;
        append(
            &tx,
            now,
            &Event::Issued {
                grant: grant.clone(),
            },
        )?;
        tx.commit()?;
        Ok(grant)
    }

    fn expiry(mandate: &Mandate, lifetime: Duration, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
        if lifetime <= Duration::zero() || lifetime > Duration::hours(mandate.max_hours.into()) {
            return Err(Error::Refused(format!(
                "a grant for `{}` lasts at most {} hours",
                mandate.project, mandate.max_hours
            )));
        }
        Ok((now + lifetime).min(mandate.ends()))
    }

    /// Extend an active grant from now on. Its key and what it has used today stay.
    pub fn renew(
        &mut self,
        id: &str,
        lifetime: Duration,
        by: &str,
        now: DateTime<Utc>,
    ) -> Result<Grant> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = State::read(&tx)?;
        let mut grant = state
            .active(now)
            .find(|g| g.id == id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.into()))?;
        let mandate = self.mandates.get(&grant.project, now).ok_or_else(|| {
            Error::Refused(format!("no mandate in force for `{}`", grant.project))
        })?;
        if !mandate.allows_holder(&grant.holder)
            || !grant.models.iter().all(|m| mandate.allows_model(m))
        {
            return Err(Error::Refused(
                "the mandate has changed; ask for a new grant".into(),
            ));
        }
        grant.expires_at = Self::expiry(mandate, lifetime, now)?;
        state.fits(mandate, &grant, now)?;
        append(
            &tx,
            now,
            &Event::Renewed {
                id: id.into(),
                expires_at: grant.expires_at,
                by: by.into(),
            },
        )?;
        tx.commit()?;
        Ok(grant)
    }

    pub fn revoke(&mut self, id: &str, by: &str, reason: &str, now: DateTime<Utc>) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !State::read(&tx)?.active(now).any(|g| g.id == id) {
            return Err(Error::NotFound(id.into()));
        }
        append(
            &tx,
            now,
            &Event::Revoked {
                id: id.into(),
                by: by.into(),
                reason: reason.into(),
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Active grants, in the order they were issued.
    pub fn active(&self, now: DateTime<Utc>) -> Result<Vec<Grant>> {
        let mut grants: Vec<Grant> = State::read(&self.db)?.active(now).cloned().collect();
        grants.sort_by_key(|g| g.issued_at);
        Ok(grants)
    }

    /// Events after `seq`, oldest first.
    pub fn events(&self, after: i64) -> Result<Vec<(i64, DateTime<Utc>, Event)>> {
        let mut statement = self
            .db
            .prepare("SELECT seq, at, body FROM event WHERE seq > ?1 ORDER BY seq")?;
        let mut rows = statement.query([after])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let (seq, at, body): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let at = at
                .parse()
                .map_err(|e| Error::Corrupt(format!("event {seq}: {e}")))?;
            out.push((
                seq,
                at,
                serde_json::from_str(&body)
                    .map_err(|e| Error::Corrupt(format!("event {seq}: {e}")))?,
            ));
        }
        Ok(out)
    }

    /// The grants to enforce now. Each is checked against the mandates as they are today, so a mandate that was cut or
    /// has ended takes effect here at once. If a lower ceiling no longer fits all of them, the oldest keep theirs.
    pub fn snapshot(&self, ttl: Duration, now: DateTime<Utc>) -> Result<Snapshot> {
        let state = State::read(&self.db)?;
        let valid_until = now + ttl;
        let mut active: Vec<&Grant> = state.active(now).collect();
        active.sort_by_key(|g| g.issued_at);
        let mut spent: BTreeMap<&str, Decimal> = BTreeMap::new();
        let mut grants = Vec::new();
        for g in active {
            let Some(mandate) = self.mandates.get(&g.project, now) else {
                continue;
            };
            let models: Vec<String> = g
                .models
                .iter()
                .filter(|m| mandate.allows_model(m))
                .cloned()
                .collect();
            let total = spent.entry(&g.project).or_default();
            if models.is_empty()
                || !mandate.allows_holder(&g.holder)
                || *total + g.usd_per_day > mandate.usd_per_day
            {
                continue;
            }
            *total += g.usd_per_day;
            grants.push(SnapshotGrant {
                id: g.id.clone(),
                name: format!("{}@{}", g.project, g.holder),
                key_hash: g.key_hash.clone(),
                models,
                usd_per_day: g.usd_per_day,
                valid_until: valid_until.min(g.expires_at).min(mandate.ends()),
            });
        }
        Ok(Snapshot {
            schema: 1,
            tenant: self.mandates.tenant.clone(),
            seq: state.seq,
            generated_at: now,
            valid_until,
            grants,
        })
    }
}

impl Snapshot {
    /// Would an enforcement point do anything differently with `other`, apart from believing it for longer?
    pub fn same_access(&self, other: &Self) -> bool {
        let key = |s: &Self| -> Vec<_> {
            s.grants
                .iter()
                .map(|g| (g.id.clone(), g.models.clone(), g.usd_per_day))
                .collect()
        };
        self.tenant == other.tenant && key(self) == key(other)
    }
}
