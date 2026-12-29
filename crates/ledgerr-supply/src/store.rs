//! `supply.jsonl`: one record per line, in the order it was submitted.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use chrono::NaiveDate;
use serde::Serialize;

use crate::record::Record;
use crate::SupplyError;

const SUPPLY: &str = "supply.jsonl";
const LOCK: &str = ".supply.lock";

/// The same content always has the same id, so submitting it twice stores it once.
fn id_of(record: &Record) -> Result<String, SupplyError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ledgerr-supply/1\n");
    hasher.update(serde_json::to_string(record)?.as_bytes());
    Ok(hasher.finalize().to_hex().chars().take(32).collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Submitted {
    pub added: usize,
    pub unchanged: usize,
}

/// Every record that holds, oldest submission first.
#[derive(Debug, Clone, Default)]
pub struct Records {
    /// By id, for looking up what a retraction names.
    all: BTreeMap<String, Record>,
    order: Vec<String>,
    retracted: BTreeSet<String>,
    parts: BTreeSet<String>,
}

impl Records {
    /// Retractions excluded, and what they withdrew.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Record)> {
        self.order
            .iter()
            .filter(|id| !self.retracted.contains(*id))
            .filter_map(|id| self.all.get(id).map(|r| (id.as_str(), r)))
            .filter(|(_, r)| !matches!(r, Record::Retract { .. }))
    }

    /// True if it was new.
    fn add(&mut self, record: Record) -> Result<bool, String> {
        let id = id_of(&record).map_err(|e| e.to_string())?;
        if self.retracted.contains(&id) {
            return Err(format!(
                "this very record ({id}) was retracted; look again and give it today's date"
            ));
        }
        if self.all.contains_key(&id) {
            return Ok(false);
        }
        match &record {
            Record::Part { part, .. } => {
                self.parts.insert(part.clone());
            }
            Record::Retract { id: target, .. } => {
                match self.all.get(target) {
                    None => return Err(format!("no record {target} to retract")),
                    Some(Record::Retract { .. }) => {
                        return Err(
                            "a retraction cannot be retracted; submit the record anew".into()
                        )
                    }
                    Some(Record::Part { .. }) => {
                        return Err(
                            "a part's file stays open; submit the part again to change its text"
                                .into(),
                        )
                    }
                    Some(_) => {}
                }
                self.retracted.insert(target.clone());
            }
            other => {
                // Else our shelf and theirs would pass for one.
                if let Some(new) = other.place() {
                    let clash = self
                        .iter()
                        .filter_map(|(id, r)| r.place().map(|p| (id, p)))
                        .find(|(_, p)| p.same_site(new) && p.held_by != new.held_by);
                    if let Some((id, p)) = clash {
                        return Err(format!(
                            "site {:?} is held by {} in record {id}, by {} here: give each its own \
                             `site`, or write `held_by` alike",
                            new.site.as_deref().unwrap_or_default(),
                            p.holder(),
                            new.holder()
                        ));
                    }
                }
                if let Record::Alias {
                    part, system, item, ..
                } = other
                {
                    let taken = self.iter().find_map(|(id, r)| match r {
                        Record::Alias {
                            part: p,
                            system: s,
                            item: i,
                            ..
                        } if s == system && i == item && p != part => Some((id, p)),
                        _ => None,
                    });
                    if let Some((id, p)) = taken {
                        return Err(format!(
                            "{item:?} of {system} is matched to {p:?} already; retract {id} first"
                        ));
                    }
                }
                // Catches a misspelt key, which would otherwise start a file of its own.
                if let Some(part) = other.part().filter(|p| !self.parts.contains(*p)) {
                    return Err(format!(
                        "no file is open for {part:?}; submit a `part` record first"
                    ));
                }
            }
        }
        self.order.push(id.clone());
        self.all.insert(id, record);
        Ok(true)
    }

    /// `today` checks the records too; stored ones were checked when they came in.
    fn read(
        &mut self,
        file: &str,
        text: &str,
        today: Option<NaiveDate>,
    ) -> Result<Submitted, SupplyError> {
        let mut done = Submitted {
            added: 0,
            unchanged: 0,
        };
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let added = serde_json::from_str::<Record>(line)
                .map_err(|e| e.to_string())
                .and_then(|r| today.map_or(Ok(()), |t| r.check(t)).map(|()| r))
                .and_then(|r| self.add(r))
                .map_err(|reason| SupplyError::Line {
                    file: file.into(),
                    line: i + 1,
                    reason,
                })?;
            *(if added {
                &mut done.added
            } else {
                &mut done.unchanged
            }) += 1;
        }
        Ok(done)
    }
}

#[derive(Debug, Clone)]
pub struct SupplyStore {
    dir: PathBuf,
}

impl SupplyStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn records(&self) -> Result<Records, SupplyError> {
        let mut records = Records::default();
        let text = match fs::read_to_string(self.dir.join(SUPPLY)) {
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            other => other.map_err(self.io(SUPPLY))?,
        };
        records.read(SUPPLY, &text, None)?;
        Ok(records)
    }

    /// Files are (name, JSON lines). Stores all of their records, or none if one is wrong.
    pub fn submit(
        &self,
        files: &[(String, String)],
        today: NaiveDate,
    ) -> Result<Submitted, SupplyError> {
        fs::create_dir_all(&self.dir).map_err(self.io(""))?;
        // Held until dropped; the operating system releases it if the process dies.
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK))
            .map_err(self.io(LOCK))?;
        lock.lock().map_err(self.io(LOCK))?;

        let mut records = self.records()?;
        let mut total = Submitted {
            added: 0,
            unchanged: 0,
        };
        for (name, text) in files {
            let done = records.read(name, text, Some(today))?;
            total.added += done.added;
            total.unchanged += done.unchanged;
        }
        if total.added + total.unchanged == 0 {
            return Err(SupplyError::Empty);
        }
        if total.added > 0 {
            let mut text = String::new();
            for record in records.order.iter().filter_map(|id| records.all.get(id)) {
                text += &serde_json::to_string(record)?;
                text.push('\n');
            }
            tempfile::NamedTempFile::new_in(&self.dir)
                .and_then(|mut file| {
                    file.write_all(text.as_bytes())?;
                    file.as_file().sync_all()?;
                    file.persist(self.dir.join(SUPPLY))?;
                    #[cfg(unix)]
                    File::open(&self.dir)?.sync_all()?;
                    Ok(())
                })
                .map_err(self.io(SUPPLY))?;
        }
        Ok(total)
    }

    fn io(&self, name: &str) -> impl Fn(std::io::Error) -> SupplyError {
        let path = self.dir.join(name);
        move |source| SupplyError::Io {
            path: path.clone(),
            source,
        }
    }
}
