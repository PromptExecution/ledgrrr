//! The audit directory: the provider feed, our own usage records and the KPI history.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveTime, SecondsFormat, Utc};
use ledgerr_crypto_audit::feed::Charge;
use ledgerr_crypto_audit::{read_feed, AuditError};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::kpi::{is_currency_code, KpiChange, KpiState, KpiStatus};
use crate::SpendError;

const FEED: &str = "feed.jsonl";
const RECORDS: &str = "records.jsonl";
const HISTORY: &str = "kpi-history.jsonl";
const LOCK: &str = ".spend.lock";

/// No real charge comes near it, and sums of what is below cannot overflow.
const MAX_COST: Decimal = Decimal::from_parts(0xd4a5_1000, 0xe8, 0, false, 0); // 10^12

fn plausible(cost: Decimal) -> Result<(), String> {
    if cost.abs() > MAX_COST {
        return Err(format!("a cost beyond {MAX_COST} is refused as a mistake"));
    }
    Ok(())
}

/// Keys sorted at every level, whichever map type serde_json was built with.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let map: BTreeMap<String, Value> = map.into_iter().collect();
            Value::Object(map.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

fn canonical(text: &str) -> Result<String, serde_json::Error> {
    serde_json::to_string(&sorted(serde_json::from_str(text)?))
}

/// Checks one row by the audit's own feed rules.
pub(crate) fn canonical_line(text: &str) -> Result<String, String> {
    read_feed(text.as_bytes()).map_err(|e| match e {
        AuditError::Feed { reason, .. } => reason,
        other => other.to_string(),
    })?;
    canonical(text).map_err(|e| e.to_string())
}

/// Rows that are FOCUS JSON already, one per line.
pub fn read_focus_jsonl(bytes: &[u8]) -> Result<Vec<String>, SpendError> {
    read_feed(bytes).map_err(|e| match e {
        AuditError::Feed { line, reason } => SpendError::Row { line, reason },
        other => other.into(),
    })?;
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| Ok(canonical(line)?))
        .collect()
}

/// Reads every file of one export, given as (name, content). The same file twice would count its charges
/// twice, so it is refused.
pub fn read_export(
    files: &[(String, Vec<u8>)],
    read: fn(&[u8]) -> Result<Vec<String>, SpendError>,
) -> Result<Vec<String>, SpendError> {
    let mut lines = Vec::new();
    for (i, (name, bytes)) in files.iter().enumerate() {
        let refused = |why: String| SpendError::Refused(format!("{name}: {why}"));
        let rows = read(bytes).map_err(|e| refused(e.to_string()))?;
        let twin = files.iter().take(i).find(|(_, other)| other == bytes);
        if let Some((twin, _)) = twin.filter(|_| !rows.is_empty()) {
            return Err(refused(format!("has the same content as {twin}")));
        }
        lines.extend(rows);
    }
    Ok(lines)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
    /// `added + replaced`.
    pub rows: usize,
    /// Rows of billing periods that were not stored before.
    pub added: usize,
    /// Rows of billing periods that were, and whose stored rows they replace.
    pub replaced: usize,
    pub periods: Vec<PeriodChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodChange {
    pub provider: String,
    pub billing_account: String,
    pub billing_period_start: String,
    pub rows_before: usize,
    pub rows_after: usize,
    /// By currency.
    pub billed_before: BTreeMap<String, Decimal>,
    pub billed_after: BTreeMap<String, Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordOutcome {
    Added,
    Unchanged,
}

/// One priced usage record from our own product. Amounts are strings: a JSON number loses precision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// A misspelt optional field would otherwise change the amount without a word.
#[serde(deny_unknown_fields)]
pub struct UsageRecord {
    pub record_id: String,
    pub billing_account_id: String,
    pub provider: String,
    pub service_name: String,
    #[serde(default)]
    pub sku_id: Option<String>,
    /// Negative only for a `Credit`, `Adjustment` or `Correction`.
    #[serde(with = "rust_decimal::serde::str")]
    pub billed_cost: Decimal,
    /// Defaults to `billed_cost`.
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub effective_cost: Option<Decimal>,
    /// ISO 4217.
    pub currency: String,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub quantity: Option<Decimal>,
    #[serde(default)]
    pub unit: Option<String>,
    /// RFC 3339. The billing period is the UTC month this falls in.
    pub period_start: String,
    pub period_end: String,
    /// FOCUS spelling, `Usage` by default. `Correction` is stored as FOCUS has it: usage of class Correction.
    #[serde(default)]
    pub charge_category: Option<String>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    /// Stored as `x_DecisionId`.
    #[serde(default)]
    pub decision_id: Option<String>,
}

fn utc(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

impl UsageRecord {
    fn to_line(&self, now: DateTime<Utc>) -> Result<String, SpendError> {
        self.build(now).map_err(|reason| SpendError::Record {
            id: self.record_id.clone(),
            reason,
        })
    }

    fn build(&self, now: DateTime<Utc>) -> Result<String, String> {
        for (name, value) in [
            ("record_id", &self.record_id),
            ("billing_account_id", &self.billing_account_id),
            ("provider", &self.provider),
            ("service_name", &self.service_name),
        ] {
            if value.trim().is_empty() {
                return Err(format!("{name} is empty"));
            }
        }
        if !is_currency_code(&self.currency) {
            return Err("currency must be a three-letter upper-case code".into());
        }
        let date = |name: &str, text: &str| {
            DateTime::parse_from_rfc3339(text)
                .map(|d| d.with_timezone(&Utc))
                .map_err(|_| format!("{name} is not an RFC 3339 date and time"))
        };
        let start = date("period_start", &self.period_start)?;
        let end = date("period_end", &self.period_end)?;
        if end <= start {
            return Err("period_end must be after period_start".into());
        }
        // Records cannot be deleted, so a slip here would stay.
        if start > now + Days::new(1) {
            return Err("period_start is in the future".into());
        }
        let (month, next) = start
            .date_naive()
            .with_day(1)
            .and_then(|first| Some((first, first.checked_add_months(Months::new(1))?)))
            .ok_or("period_start is out of range")?;
        let midnight = |day: NaiveDate| utc(day.and_time(NaiveTime::MIN).and_utc());

        let named = self.charge_category.as_deref().unwrap_or("Usage");
        let effective = self.effective_cost.unwrap_or(self.billed_cost);
        plausible(self.billed_cost)?;
        plausible(effective)?;
        let negative = self.billed_cost < Decimal::ZERO || effective < Decimal::ZERO;
        if negative && !matches!(named, "Credit" | "Adjustment" | "Correction") {
            return Err(format!("a {named} charge cannot be negative"));
        }
        let (category, class) = match named {
            "Correction" => ("Usage", Some("Correction")),
            other => (other, None),
        };
        // Normalised, so that a retry that writes 1.50 as 1.5 is still the same record.
        let amount = |d: Decimal| d.normalize().to_string();
        let mut row = Map::from_iter([
            ("BilledCost".into(), json!(amount(self.billed_cost))),
            ("BillingAccountId".into(), json!(self.billing_account_id)),
            ("BillingCurrency".into(), json!(self.currency)),
            ("BillingPeriodEnd".into(), json!(midnight(next))),
            ("BillingPeriodStart".into(), json!(midnight(month))),
            ("ChargeCategory".into(), json!(category)),
            (
                "ChargeFrequency".into(),
                json!(if category == "Usage" {
                    "Usage-Based"
                } else {
                    "One-Time"
                }),
            ),
            ("ChargePeriodEnd".into(), json!(utc(end))),
            ("ChargePeriodStart".into(), json!(utc(start))),
            ("EffectiveCost".into(), json!(amount(effective))),
            ("ServiceName".into(), json!(self.service_name)),
            ("ServiceProviderName".into(), json!(self.provider)),
            (
                "SkuId".into(),
                json!(self.sku_id.as_deref().unwrap_or_default()),
            ),
            ("Tags".into(), json!(self.tags)),
            ("x_RecordId".into(), json!(self.record_id)),
        ]);
        for (column, value) in [
            ("ChargeClass", class.map(String::from)),
            ("ConsumedQuantity", self.quantity.map(amount)),
            ("ConsumedUnit", self.unit.clone()),
            ("x_DecisionId", self.decision_id.clone()),
        ] {
            if let Some(value) = value {
                row.insert(column.into(), value.into());
            }
        }
        canonical_line(&Value::Object(row).to_string())
    }
}

/// Provider, billing account, billing period start. Azure account ids are paths that ignore case.
type Period = (String, String, DateTime<Utc>);

fn period_of(charge: &Charge) -> Period {
    let fold = |text: &str| text.trim().to_lowercase();
    (
        fold(&charge.row.service_provider_name),
        fold(&charge.row.billing_account_id),
        month_of(charge.row.billing_period_start),
    )
}

/// Exports are per calendar month, but some rows (Azure Marketplace) carry their own period inside it.
fn month_of(start: DateTime<Utc>) -> DateTime<Utc> {
    let day = start.date_naive();
    day.with_day(1)
        .unwrap_or(day)
        .and_time(NaiveTime::MIN)
        .and_utc()
}

/// Output reaches logs and agents, which need to tell accounts apart but not to know them.
fn masked(account: &str) -> String {
    let tail: Vec<char> = account.chars().rev().take(4).collect();
    format!("...{}", tail.into_iter().rev().collect::<String>())
}

#[derive(Default)]
struct PeriodRows {
    lines: Vec<String>,
    /// Sub-account and service of every charge.
    sources: BTreeSet<(String, String)>,
    billed: BTreeMap<String, Decimal>,
}

fn by_period(charges: &[Charge], text: &str) -> Result<BTreeMap<Period, PeriodRows>, SpendError> {
    let mut periods: BTreeMap<Period, PeriodRows> = BTreeMap::new();
    for (charge, line) in charges.iter().zip(text.lines()) {
        let rows = periods.entry(period_of(charge)).or_default();
        rows.lines.push(line.to_string());
        let account = charge.lookup("SubAccountId").unwrap_or_default();
        rows.sources
            .insert((account.to_lowercase(), charge.row.service_name.clone()));
        let total = rows
            .billed
            .entry(charge.row.billing_currency.clone())
            .or_default();
        *total = total
            .checked_add(charge.row.billed_cost)
            .ok_or(SpendError::Overflow)?;
    }
    Ok(periods)
}

/// What a stored month would lose. A real correction seldom drops charges; a forgotten file, another
/// subscription's export or a stray row of an earlier month does.
fn losses(before: &PeriodRows, after: &PeriodRows) -> Option<String> {
    if after.lines.len() < before.lines.len() {
        return Some(format!(
            "it has {} rows and {} are stored",
            after.lines.len(),
            before.lines.len()
        ));
    }
    let (account, service) = before.sources.difference(&after.sources).next()?;
    let account = match account.as_str() {
        "" => String::new(),
        account => format!(" of sub-account {account}"),
    };
    Some(format!("it has no charge for {service}{account}"))
}

#[derive(Debug, Clone)]
pub struct FeedStore {
    dir: PathBuf,
}

impl FeedStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Replaces every stored row of each (ServiceProviderName, BillingAccountId, month of BillingPeriodStart)
    /// present in `lines`. Providers re-export a whole month, so a month is a unit. All files of one
    /// export must come in one call. Refuses an empty import, and one that would lose charges of a
    /// stored month unless `allow_loss`.
    pub fn import(&self, lines: &[String], allow_loss: bool) -> Result<ImportSummary, SpendError> {
        if lines.is_empty() {
            return Err(SpendError::EmptyImport);
        }
        let text = read_focus_jsonl(lines.join("\n").as_bytes())?.join("\n");
        let charges = read_feed(text.as_bytes())?;
        for charge in &charges {
            let checked = plausible(charge.row.billed_cost)
                .and_then(|()| plausible(charge.row.effective_cost));
            let own = charge.lookup("x_RecordId").map(|_| {
                "is one of our own usage records, which are counted already (x_RecordId)".into()
            });
            if let Some(reason) = checked.err().or(own) {
                let line = charge.line;
                return Err(SpendError::Row { line, reason });
            }
        }
        let incoming = by_period(&charges, &text)?;

        let _lock = self.lock()?;
        let stored = self.read(FEED)?;
        let charges = read_feed(stored.as_bytes()).map_err(|e| match e {
            AuditError::Feed { line, reason } => SpendError::Stored {
                file: FEED,
                line,
                reason,
            },
            other => other.into(),
        })?;
        let mut periods = by_period(&charges, &stored)?;
        let mut summary = ImportSummary {
            rows: 0,
            added: 0,
            replaced: 0,
            periods: Vec::with_capacity(incoming.len()),
        };
        for (key, mut rows) in incoming {
            // Same rows in another order must give the same file, which is what gets signed.
            rows.lines.sort();
            let after = (rows.lines.len(), rows.billed.clone());
            let before = periods.remove(&key);
            let rows = periods.entry(key.clone()).insert_entry(rows).into_mut();
            summary.rows += after.0;
            *(if before.is_some() {
                &mut summary.replaced
            } else {
                &mut summary.added
            }) += after.0;
            let before = before.unwrap_or_default();
            if let Some(loss) = losses(&before, rows).filter(|_| !allow_loss) {
                return Err(SpendError::Refused(format!(
                    "{} {} from {}: the import would lose stored charges: {loss}. Import every file of the \
                     export together, or allow the loss if the provider really dropped them",
                    key.0,
                    masked(&key.1),
                    utc(key.2)
                )));
            }
            summary.periods.push(PeriodChange {
                provider: key.0,
                billing_account: masked(&key.1),
                billing_period_start: utc(key.2),
                rows_before: before.lines.len(),
                rows_after: after.0,
                billed_before: before.billed,
                billed_after: after.1,
            });
        }
        self.write(FEED, periods.values().flat_map(|p| &p.lines))?;
        Ok(summary)
    }

    /// Upserts by `record_id`. Same id and content is unchanged; same id with other content is an error,
    /// because a priced record is corrected by a new one, not rewritten.
    pub fn record(
        &self,
        record: &UsageRecord,
        now: DateTime<Utc>,
    ) -> Result<RecordOutcome, SpendError> {
        let line = record.to_line(now)?;
        let _lock = self.lock()?;
        let stored = self.read(RECORDS)?;
        for (i, old) in stored.lines().enumerate() {
            let row: Value = serde_json::from_str(old).map_err(|e| SpendError::Stored {
                file: RECORDS,
                line: i + 1,
                reason: e.to_string(),
            })?;
            if row.get("x_RecordId").and_then(Value::as_str) != Some(record.record_id.as_str()) {
                continue;
            }
            if canonical(old)? == line {
                return Ok(RecordOutcome::Unchanged);
            }
            return Err(SpendError::Record {
                id: record.record_id.clone(),
                reason:
                    "already stored with other content; correct it with a new record of category \
                         Credit, Adjustment or Correction"
                        .into(),
            });
        }
        self.write(RECORDS, stored.lines().chain([line.as_str()]))?;
        Ok(RecordOutcome::Added)
    }

    /// Provider rows, then our own. Missing files are empty.
    pub fn feed_bytes(&self) -> Result<Vec<u8>, SpendError> {
        let mut feed = self.read(FEED)?;
        if !feed.is_empty() && !feed.ends_with('\n') {
            feed.push('\n');
        }
        feed += &self.read(RECORDS)?;
        Ok(feed.into_bytes())
    }

    /// Appends the KPIs whose status or value changed since their last entry, and returns those whose
    /// status changed. A status as of a day before the last entry is history already told: it is
    /// neither stored nor reported. The caller holds the lock since before it read the feed; otherwise
    /// a slow status could be stored after a newer one.
    pub(crate) fn track(
        &self,
        _lock: &File,
        kpis: &[KpiStatus],
    ) -> Result<Vec<KpiChange>, SpendError> {
        let mut history = self.history(None)?;
        let stored = history.len();
        let mut changes = Vec::new();
        for now in kpis {
            let last = history.iter().rev().find(|h| h.id == now.id);
            if last.is_some_and(|l| {
                now.as_of < l.as_of || (l.status == now.status && l.value == now.value)
            }) {
                continue;
            }
            let before: Option<KpiState> = last.map(|l| l.status);
            if before != Some(now.status) {
                changes.push(KpiChange {
                    before,
                    now: now.clone(),
                });
            }
            history.push(now.clone());
        }
        if history.len() > stored {
            let lines = history
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;
            self.write(HISTORY, &lines)?;
        }
        Ok(changes)
    }

    /// Oldest first.
    pub fn history(&self, id: Option<&str>) -> Result<Vec<KpiStatus>, SpendError> {
        let mut history = Vec::new();
        for (i, line) in self.read(HISTORY)?.lines().enumerate() {
            let entry: KpiStatus = serde_json::from_str(line).map_err(|e| SpendError::Stored {
                file: HISTORY,
                line: i + 1,
                reason: e.to_string(),
            })?;
            if id.is_none_or(|id| id == entry.id) {
                history.push(entry);
            }
        }
        Ok(history)
    }

    fn io(&self, name: &str) -> impl Fn(std::io::Error) -> SpendError {
        let path = self.dir.join(name);
        move |source| SpendError::Io {
            path: path.clone(),
            source,
        }
    }

    /// Held until dropped; the operating system releases it if the process dies.
    pub(crate) fn lock(&self) -> Result<File, SpendError> {
        fs::create_dir_all(&self.dir).map_err(self.io(""))?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK))
            .map_err(self.io(LOCK))?;
        file.lock().map_err(self.io(LOCK))?;
        Ok(file)
    }

    fn read(&self, name: &str) -> Result<String, SpendError> {
        match fs::read_to_string(self.dir.join(name)) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
            other => other.map_err(self.io(name)),
        }
    }

    /// Only while holding the lock. Exports name people, so the file is readable by its owner alone; a
    /// fresh random name cannot be a link that somebody left there.
    fn write<S: AsRef<str>>(
        &self,
        name: &str,
        lines: impl IntoIterator<Item = S>,
    ) -> Result<(), SpendError> {
        let mut text = String::new();
        for line in lines {
            text += line.as_ref();
            text.push('\n');
        }
        tempfile::NamedTempFile::new_in(&self.dir)
            .and_then(|mut file| {
                file.write_all(text.as_bytes())?;
                file.as_file().sync_all()?;
                file.persist(self.dir.join(name))?;
                // Makes the new name survive a power cut.
                #[cfg(unix)]
                File::open(&self.dir)?.sync_all()?;
                Ok(())
            })
            .map_err(self.io(name))
    }
}
