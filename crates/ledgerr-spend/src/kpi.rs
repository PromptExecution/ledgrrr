//! KPIs over a judged feed: which charges count, and what share of them must be compliant.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use ledgerr_crypto_audit::audit::ChargeRow;
use ledgerr_crypto_audit::config::parse_toml;
use ledgerr_crypto_audit::feed::Charge;
use ledgerr_crypto_audit::{AuditError, AuditReport, Register, Verdict};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::SpendError;

pub(crate) fn is_currency_code(text: &str) -> bool {
    text.len() == 3 && text.bytes().all(|b| b.is_ascii_uppercase())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileText {
    schema: u32,
    #[serde(default)]
    kpi: Vec<KpiText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KpiText {
    id: String,
    select: BTreeMap<String, String>,
    metric: Metric,
    currency: String,
    #[serde(default)]
    period: Window,
    min: Option<String>,
    max: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Metric {
    CompliantShare,
    AssessedShare,
    Billed,
}

/// Which charges a KPI looks at, by billing period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Window {
    #[default]
    All,
    /// The billing period that the as-of date falls in.
    Month,
}

impl Window {
    fn covers(self, charge: &Charge, as_of: NaiveDate) -> bool {
        let (start, end) = (
            charge.row.billing_period_start,
            charge.row.billing_period_end,
        );
        self == Self::All || (start.date_naive()..end.date_naive()).contains(&as_of)
    }
}

impl Metric {
    fn as_str(self) -> &'static str {
        match self {
            Self::CompliantShare => "compliant_share",
            Self::AssessedShare => "assessed_share",
            Self::Billed => "billed",
        }
    }

    fn counts(self, verdict: Verdict) -> bool {
        match self {
            Self::CompliantShare => {
                matches!(verdict, Verdict::Compliant | Verdict::NotApplicable)
            }
            Self::AssessedShare => verdict != Verdict::Unassessed,
            Self::Billed => true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Target {
    Min(Decimal),
    Max(Decimal),
}

#[derive(Debug, Clone)]
struct Kpi {
    id: String,
    /// A register with one asset, so that `select` cannot drift from the register's `match`.
    select: Register,
    metric: Metric,
    currency: String,
    period: Window,
    target: Target,
}

/// The parsed `kpis.toml`; see the README for the format.
#[derive(Debug, Clone)]
pub struct KpiFile {
    kpis: Vec<Kpi>,
}

impl KpiFile {
    pub fn load(bytes: &[u8]) -> Result<Self, SpendError> {
        let file: FileText = parse_toml(bytes).map_err(SpendError::Kpi)?;
        if file.schema != 1 {
            let why = format!("unsupported schema {}", file.schema);
            return Err(SpendError::Kpi(why));
        }
        if file.kpi.is_empty() {
            return Err(SpendError::Kpi("the file defines no kpi".into()));
        }
        let mut seen = BTreeSet::new();
        let mut kpis = Vec::with_capacity(file.kpi.len());
        for kpi in file.kpi {
            if kpi.id.trim().is_empty() || !seen.insert(kpi.id.clone()) {
                let why = format!("kpi `{}`: empty or duplicate id", kpi.id);
                return Err(SpendError::Kpi(why));
            }
            let id = kpi.id.clone();
            kpis.push(Kpi::parse(kpi).map_err(|e| SpendError::Kpi(format!("kpi `{id}`: {e}")))?);
        }
        Ok(Self { kpis })
    }
}

impl Kpi {
    fn parse(text: KpiText) -> Result<Self, String> {
        if !is_currency_code(&text.currency) {
            return Err("currency must be a three-letter upper-case code".into());
        }
        let decimal = |s: &str| {
            Decimal::from_str_exact(s)
                .map_err(|_| "min and max must be decimal numbers".to_string())
        };
        let target = match (&text.min, &text.max) {
            (Some(min), None) => Target::Min(decimal(min)?),
            (None, Some(max)) => Target::Max(decimal(max)?),
            _ => return Err("needs exactly one of `min` and `max`".into()),
        };
        let (Target::Min(limit) | Target::Max(limit)) = target;
        if text.metric != Metric::Billed && !(Decimal::ZERO..=Decimal::ONE_HUNDRED).contains(&limit)
        {
            return Err("a share is between 0 and 100".into());
        }
        Ok(Self {
            select: selector(text.select)?,
            id: text.id,
            metric: text.metric,
            currency: text.currency,
            period: text.period,
            target,
        })
    }
}

fn selector(select: BTreeMap<String, String>) -> Result<Register, String> {
    #[derive(Serialize)]
    struct Asset {
        id: &'static str,
        product: &'static str,
        not_applicable: &'static str,
        r#match: BTreeMap<String, String>,
    }
    #[derive(Serialize)]
    struct File {
        schema: u32,
        asset: [Asset; 1],
    }
    let register = toml::to_string(&File {
        schema: 1,
        asset: [Asset {
            id: "select",
            product: "kpi",
            not_applicable: "selector",
            r#match: select,
        }],
    })
    .map_err(|e| e.to_string())?;
    Register::load(register.as_bytes()).map_err(|e| match e {
        AuditError::Register(why) => why.replacen("asset `select`: ", "select: ", 1),
        other => other.to_string(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KpiState {
    Met,
    Missed,
    /// Nothing was spent, so there is nothing to judge. Never counts as met.
    NoData,
    /// The KPI cannot be computed; `note` says why. Never counts as met.
    Error,
}

impl KpiState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Met => "met",
            Self::Missed => "missed",
            Self::NoData => "no_data",
            Self::Error => "error",
        }
    }
}

/// SHA-384 of the files a status was decided on, so a "met" can be traced to its register.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    pub register: String,
    pub policy: String,
    pub kpis: String,
    pub feed: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KpiStatus {
    pub id: String,
    pub as_of: NaiveDate,
    pub metric: String,
    pub currency: String,
    /// `None` when nothing was spent. A share is rounded down to 2 decimals for display; `status` was
    /// decided on the exact figure.
    pub value: Option<Decimal>,
    /// For example `>= 100`.
    pub target: String,
    pub status: KpiState,
    /// How many charges the KPI selects.
    pub charges: usize,
    pub billed: Decimal,
    /// Billed cost per verdict; adds up to `billed`.
    pub by_verdict: BTreeMap<String, Decimal>,
    /// Policy id and version.
    pub policy: String,
    pub inputs: Inputs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KpiChange {
    /// `None` for the first status of a KPI.
    pub before: Option<KpiState>,
    pub now: KpiStatus,
}

fn add(total: &mut Decimal, value: Decimal) -> Result<(), SpendError> {
    *total = total.checked_add(value).ok_or(SpendError::Overflow)?;
    Ok(())
}

fn no_verdicts() -> BTreeMap<String, Decimal> {
    Verdict::ALL
        .map(|v| (v.as_str().to_string(), Decimal::ZERO))
        .into()
}

fn judged<'a>(
    charges: &'a [Charge],
    report: &'a AuditReport,
) -> Result<impl Iterator<Item = (&'a Charge, &'a ChargeRow)> + Clone, SpendError> {
    let pairs = charges.iter().zip(&report.charges);
    if charges.len() != report.charges.len() || pairs.clone().any(|(c, r)| c.line != r.line) {
        return Err(SpendError::ReportMismatch);
    }
    Ok(pairs)
}

/// `report.charges` is index-aligned with `charges`.
pub fn evaluate(
    charges: &[Charge],
    report: &AuditReport,
    kpis: &KpiFile,
    inputs: &Inputs,
) -> Result<Vec<KpiStatus>, SpendError> {
    let pairs = judged(charges, report)?;
    kpis.kpis
        .iter()
        .map(|kpi| {
            let selected = pairs
                .clone()
                .filter(|(charge, _)| kpi.period.covers(charge, report.as_of))
                .filter(|(charge, _)| kpi.select.find(|key| charge.lookup(key)).is_some())
                .map(|(_, row)| row);
            kpi.evaluate(selected, report, inputs)
        })
        .collect()
}

impl Kpi {
    fn evaluate<'a>(
        &self,
        rows: impl Iterator<Item = &'a ChargeRow> + Clone,
        report: &AuditReport,
        inputs: &Inputs,
    ) -> Result<KpiStatus, SpendError> {
        let mut result = KpiStatus {
            id: self.id.clone(),
            as_of: report.as_of,
            metric: self.metric.as_str().into(),
            currency: self.currency.clone(),
            value: None,
            target: match self.target {
                Target::Min(min) => format!(">= {min}"),
                Target::Max(max) => format!("<= {max}"),
            },
            status: KpiState::NoData,
            charges: rows.clone().count(),
            billed: Decimal::ZERO,
            by_verdict: no_verdicts(),
            policy: format!("{} {}", report.policy_id, report.policy_version),
            inputs: inputs.clone(),
            note: None,
        };
        let foreign: BTreeSet<&str> = rows
            .clone()
            .map(|r| r.currency.as_str())
            .filter(|c| *c != self.currency)
            .collect();
        if !foreign.is_empty() {
            // Only this KPI is unusable, so the others and the audit are still reported.
            result.status = KpiState::Error;
            result.note = Some(format!(
                "is in {} but selects charges in {}; add BillingCurrency to its `select` and give the \
                 other currencies a kpi of their own",
                self.currency,
                foreign.into_iter().collect::<Vec<_>>().join(", ")
            ));
            return Ok(result);
        }
        let (mut gross, mut good, mut bad) = (Decimal::ZERO, Decimal::ZERO, 0);
        for row in rows {
            add(&mut result.billed, row.billed)?;
            let verdict = result.by_verdict.entry(row.verdict.as_str().into());
            add(verdict.or_default(), row.billed)?;
            let size = row.gross();
            add(&mut gross, size)?;
            if self.metric.counts(row.verdict) {
                add(&mut good, size)?;
            } else if !row.billed.is_sign_negative() {
                bad += 1;
            }
        }
        let exact = match self.metric {
            Metric::Billed => (result.charges > 0).then_some(result.billed),
            _ => good
                .checked_div(gross)
                .and_then(|share| share.checked_mul(Decimal::ONE_HUNDRED)),
        };
        let mut met = exact.map(|v| match self.target {
            Target::Min(min) => v >= min,
            Target::Max(max) => v <= max,
        });
        // "All of it" includes what cost nothing or too little to show in a share of cost.
        let wants_all = matches!(self.target, Target::Min(min) if min == Decimal::ONE_HUNDRED);
        if self.metric != Metric::Billed && wants_all && bad > 0 && met == Some(true) {
            met = Some(false);
            result.note = Some(format!(
                "{bad} charges that cost next to nothing do not qualify"
            ));
        }
        result.value = match self.metric {
            Metric::Billed => exact,
            _ => exact.map(|v| {
                v.round_dp_with_strategy(2, RoundingStrategy::ToZero)
                    .normalize()
            }),
        };
        result.status = match met {
            Some(true) => KpiState::Met,
            Some(false) => KpiState::Missed,
            None => KpiState::NoData,
        };
        Ok(result)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TagTotal {
    /// `None` for charges without the tag.
    pub value: Option<String>,
    pub currency: String,
    pub charges: usize,
    pub billed: Decimal,
    pub effective: Decimal,
    /// Billed cost per verdict; adds up to `billed`.
    pub by_verdict: BTreeMap<String, Decimal>,
}

/// Totals per tag value and currency, untagged charges last under `None`, so they add up to the bill.
pub fn totals_by_tag(
    charges: &[Charge],
    report: &AuditReport,
    tag: &str,
) -> Result<Vec<TagTotal>, SpendError> {
    let key = format!("tag:{tag}");
    let mut totals: BTreeMap<(bool, Option<String>, &str), TagTotal> = BTreeMap::new();
    for (charge, row) in judged(charges, report)? {
        let value = charge.lookup(&key);
        let total = totals
            .entry((value.is_none(), value.clone(), &row.currency))
            .or_insert_with(|| TagTotal {
                value,
                currency: row.currency.clone(),
                charges: 0,
                billed: Decimal::ZERO,
                effective: Decimal::ZERO,
                by_verdict: no_verdicts(),
            });
        total.charges += 1;
        add(&mut total.billed, row.billed)?;
        add(&mut total.effective, row.effective)?;
        let verdict = row.verdict.as_str().into();
        add(total.by_verdict.entry(verdict).or_default(), row.billed)?;
    }
    Ok(totals.into_values().collect())
}
