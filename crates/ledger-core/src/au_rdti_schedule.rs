//! Transform annotated expense and timesheet exports into a reconcilable
//! R&D Tax Incentive schedule. Method and limits: `skills/ledgerr-rdti/SKILL.md`.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Months, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use ufo_types::{iso::Lei, satisfies::Satisfies};

use crate::au_rd::{
    income_year_bounds, minimum_notional_deductions, refundable_turnover_limit, ActivityType,
    AuRdActivity, AuRdEligibility, AuRdError, AuRdOffset, CompanyTaxRate, Entitlement,
    OffsetInputs,
};

/// Timesheet category for time that is not R&D.
pub const NON_RD: &str = "non_rd";

/// Raw file contents; the caller does the I/O.
pub struct ScheduleInputs<'a> {
    pub expenses_csv: &'a str,
    pub timesheets_csv: &'a str,
    pub activities_json: &'a str,
    pub config_json: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("{file}: {reason}")]
    Parse { file: &'static str, reason: String },
    #[error("line {line_id}: {reason}")]
    Line { line_id: String, reason: String },
    #[error("activity {activity_id}: {reason}")]
    Activity { activity_id: String, reason: String },
    #[error("expense lines total {lines} but the control total is {control}")]
    ControlTotal { lines: Decimal, control: Decimal },
    #[error(transparent)]
    Offset(#[from] AuRdError),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    income_year: u16,
    base_rate_entity: bool,
    aggregated_turnover: Decimal,
    exempt_entity_controlled: bool,
    /// Accounting total expenses; used for non-refundable intensity.
    total_expenses: Decimal,
    /// Total of the exported accounts, taken from the ledger report itself.
    control_total: Decimal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityRow {
    activity_id: String,
    name: String,
    #[serde(rename = "type")]
    activity_type: ActivityType,
    /// Core activity that a supporting activity serves.
    supports: Option<String>,
    has_hypothesis: bool,
    has_technical_uncertainty: bool,
    is_systematic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Rsp,
    Contractor,
    Salary,
    Other,
    Feedstock,
    DeclineInValue,
    Crc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// Wholly on one activity.
    Direct,
    /// A stated percentage on one activity, supported by a note.
    Percent,
    /// The person's R&D share of recorded hours for the income year.
    Hours,
    /// Not claimed; the note says why.
    Excluded,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpenseRow {
    line_id: String,
    date: NaiveDate,
    description: String,
    /// GST-exclusive; credits are negative.
    amount_ex_gst: Decimal,
    kind: Kind,
    basis: Basis,
    percent: Option<Decimal>,
    activity_id: Option<String>,
    person: Option<String>,
    paid_to_associate: bool,
    paid_date: Option<NaiveDate>,
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TimeRow {
    date: NaiveDate,
    person: String,
    category: String,
    hours: Decimal,
}

#[derive(Debug, Serialize)]
pub struct ActivityAmount {
    pub activity_id: String,
    pub amount: Decimal,
}

#[derive(Debug, Serialize)]
pub struct ScheduleLine {
    pub line_id: String,
    pub date: NaiveDate,
    pub description: String,
    pub kind: Kind,
    pub basis: Basis,
    pub amount: Decimal,
    pub included: Decimal,
    pub excluded: Decimal,
    pub activities: Vec<ActivityAmount>,
    /// Part A item number, when any amount is included.
    pub schedule_item: Option<u8>,
    /// How the figure was derived, or why it was left out.
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Reconciliation {
    pub control_total: Decimal,
    pub included: Decimal,
    pub excluded: Decimal,
}

#[derive(Debug, Serialize)]
pub struct Schedule {
    pub income_year: u16,
    pub registration_due: NaiveDate,
    pub lines: Vec<ScheduleLine>,
    pub reconciliation: Reconciliation,
    /// Included amounts by R&D schedule Part A item number.
    pub part_a: BTreeMap<u8, Decimal>,
    pub activity_totals: BTreeMap<String, Decimal>,
    pub total_notional_deductions: Decimal,
    pub threshold_met: bool,
    /// R&D amounts incurred to associates and unpaid at year end (not claimed).
    pub associate_unpaid: Decimal,
    pub company_tax_rate: Decimal,
    pub aggregated_turnover: Decimal,
    pub total_expenses: Decimal,
    pub offset: AuRdOffset,
}

#[derive(Default)]
struct Hours {
    total: Decimal,
    by_activity: BTreeMap<String, Decimal>,
}

fn parse_csv<T: serde::de::DeserializeOwned>(
    file: &'static str,
    text: &str,
) -> Result<Vec<T>, ScheduleError> {
    csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes())
        .deserialize()
        .collect::<Result<_, _>>()
        .map_err(|e| ScheduleError::Parse {
            file,
            reason: e.to_string(),
        })
}

fn parse_json<T: serde::de::DeserializeOwned>(
    file: &'static str,
    text: &str,
) -> Result<T, ScheduleError> {
    serde_json::from_str(text).map_err(|e| ScheduleError::Parse {
        file,
        reason: e.to_string(),
    })
}

fn cents(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

fn load_activities(text: &str) -> Result<HashSet<String>, ScheduleError> {
    let rows: Vec<ActivityRow> = parse_json("activities", text)?;
    let cores: HashSet<&str> = rows
        .iter()
        .filter(|r| r.activity_type == ActivityType::Core)
        .map(|r| r.activity_id.as_str())
        .collect();
    let mut ids = HashSet::new();
    for row in &rows {
        let fail = |reason: String| ScheduleError::Activity {
            activity_id: row.activity_id.clone(),
            reason,
        };
        if row.activity_id == NON_RD || !ids.insert(row.activity_id.clone()) {
            return Err(fail("duplicate or reserved id".into()));
        }
        if row.activity_type == ActivityType::Supporting
            && !row.supports.as_deref().is_some_and(|s| cores.contains(s))
        {
            return Err(fail("`supports` must name a core activity".into()));
        }
        // The eligibility screen only needs a well-formed LEI for evidence ids.
        let lei = Lei::new("HWUPKR0MPOU8FGXBT394").map_err(|e| fail(e.to_string()))?;
        let activity = AuRdActivity {
            lei,
            activity_id: row.activity_id.clone(),
            activity_name: row.name.clone(),
            activity_type: row.activity_type,
            anzsic_code: String::new(),
            period_start: NaiveDate::MIN,
            period_end: NaiveDate::MAX,
            has_hypothesis: row.has_hypothesis,
            has_technical_uncertainty: row.has_technical_uncertainty,
            is_systematic: row.is_systematic,
        };
        let result = activity.satisfies(&AuRdEligibility);
        if !result.disposition.is_satisfied() {
            return Err(fail(format!("fails the eligibility screen: {result:?}")));
        }
    }
    Ok(ids)
}

fn load_hours(
    text: &str,
    activities: &HashSet<String>,
    period: (NaiveDate, NaiveDate),
) -> Result<HashMap<String, Hours>, ScheduleError> {
    let mut people: HashMap<String, Hours> = HashMap::new();
    for row in parse_csv::<TimeRow>("timesheets", text)? {
        let bad = |reason: &str| ScheduleError::Parse {
            file: "timesheets",
            reason: format!("{} {}: {reason}", row.person, row.date),
        };
        if row.date < period.0 || row.date > period.1 {
            return Err(bad("outside the income year"));
        }
        if row.hours < Decimal::ZERO {
            return Err(bad("negative hours"));
        }
        if row.category != NON_RD && !activities.contains(&row.category) {
            return Err(bad("unknown activity"));
        }
        let person = people.entry(row.person.clone()).or_default();
        person.total += row.hours;
        if row.category != NON_RD {
            *person.by_activity.entry(row.category).or_default() += row.hours;
        }
    }
    Ok(people)
}

/// Included amount per activity, plus how it was derived.
fn apportion(
    row: &ExpenseRow,
    activities: &HashSet<String>,
    hours: &HashMap<String, Hours>,
) -> Result<(Vec<ActivityAmount>, String), String> {
    let note = row.note.as_deref().unwrap_or_default();
    let one = |amount: Decimal| -> Result<Vec<ActivityAmount>, String> {
        let id = row
            .activity_id
            .as_deref()
            .ok_or("activity_id is required")?;
        if !activities.contains(id) {
            return Err(format!("unknown activity {id}"));
        }
        Ok(vec![ActivityAmount {
            activity_id: id.to_string(),
            amount,
        }])
    };
    match row.basis {
        Basis::Excluded if note.is_empty() => Err("an exclusion needs a note".into()),
        Basis::Excluded => Ok((Vec::new(), note.to_string())),
        Basis::Direct => Ok((one(row.amount_ex_gst)?, "wholly R&D".to_string())),
        Basis::Percent => {
            let pct = row.percent.ok_or("percent is required")?;
            if pct < Decimal::ZERO || pct > Decimal::ONE_HUNDRED || note.is_empty() {
                return Err("percent must be 0 to 100 and supported by a note".into());
            }
            let amount = row
                .amount_ex_gst
                .checked_mul(pct)
                .ok_or("amount out of range")?
                / Decimal::ONE_HUNDRED;
            Ok((one(cents(amount))?, format!("{pct}% R&D: {note}")))
        }
        Basis::Hours => {
            let name = row.person.as_deref().ok_or("person is required")?;
            let person = hours
                .get(name)
                .filter(|h| h.total > Decimal::ZERO)
                .ok_or_else(|| format!("no timesheet hours for {name}"))?;
            let rd: Decimal = person.by_activity.values().copied().sum();
            let share = |h: Decimal| {
                row.amount_ex_gst
                    .checked_mul(h)
                    .map(|v| cents(v / person.total))
                    .ok_or("amount out of range")
            };
            let mut remaining = share(rd)?;
            let mut split = Vec::new();
            let mut parts = person.by_activity.iter().peekable();
            while let Some((id, h)) = parts.next() {
                // The last activity takes the rounding remainder.
                let amount = if parts.peek().is_some() {
                    share(*h)?
                } else {
                    remaining
                };
                remaining -= amount;
                split.push(ActivityAmount {
                    activity_id: id.clone(),
                    amount,
                });
            }
            Ok((split, format!("{rd} of {} recorded hours", person.total)))
        }
    }
}

fn schedule_item(row: &ExpenseRow) -> u8 {
    match row.kind {
        Kind::Rsp => 1,
        Kind::DeclineInValue => 7,
        Kind::Crc => 9,
        // Items 2 to 5 exclude associates; those amounts go to item 6 when paid.
        _ if row.paid_to_associate => 6,
        Kind::Contractor => 2,
        Kind::Salary => 3,
        Kind::Other => 4,
        Kind::Feedstock => 5,
    }
}

pub fn build_schedule(inputs: &ScheduleInputs<'_>) -> Result<Schedule, ScheduleError> {
    let config: Config = parse_json("config", inputs.config_json)?;
    let period = income_year_bounds(config.income_year)?;
    let in_year = |d: NaiveDate| d >= period.0 && d <= period.1;
    let activities = load_activities(inputs.activities_json)?;
    let hours = load_hours(inputs.timesheets_csv, &activities, period)?;

    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    let mut part_a: BTreeMap<u8, Decimal> = BTreeMap::new();
    let mut activity_totals: BTreeMap<String, Decimal> = BTreeMap::new();
    let (mut total, mut included, mut rsp_crc, mut unpaid) =
        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);

    for row in parse_csv::<ExpenseRow>("expenses", inputs.expenses_csv)? {
        let fail = |reason: String| ScheduleError::Line {
            line_id: row.line_id.clone(),
            reason,
        };
        if !seen.insert(row.line_id.clone()) {
            return Err(fail("duplicate line_id".into()));
        }
        // Associate amounts count when paid, so an earlier year can be claimed now.
        let paid_now = row.paid_to_associate && row.paid_date.is_some_and(in_year);
        let carried_in = paid_now && row.date < period.0 && row.basis != Basis::Hours;
        if !in_year(row.date) && !carried_in {
            return Err(fail("dated outside the income year".into()));
        }

        let (mut split, mut reason) = apportion(&row, &activities, &hours).map_err(fail)?;
        let mut amount_in: Decimal = split.iter().map(|a| a.amount).sum();
        if row.paid_to_associate && !paid_now && row.basis != Basis::Excluded {
            unpaid += amount_in;
            reason = format!("unpaid to associate at year end; {reason}");
            split.clear();
            amount_in = Decimal::ZERO;
        }

        let item = (!split.is_empty()).then(|| schedule_item(&row));
        if let Some(item) = item {
            *part_a.entry(item).or_default() += amount_in;
            if matches!(row.kind, Kind::Rsp | Kind::Crc) {
                rsp_crc += amount_in;
            }
        }
        for a in &split {
            *activity_totals.entry(a.activity_id.clone()).or_default() += a.amount;
        }
        total += row.amount_ex_gst;
        included += amount_in;
        lines.push(ScheduleLine {
            line_id: row.line_id,
            date: row.date,
            description: row.description,
            kind: row.kind,
            basis: row.basis,
            amount: row.amount_ex_gst,
            included: amount_in,
            excluded: row.amount_ex_gst - amount_in,
            activities: split,
            schedule_item: item,
            reason,
        });
    }

    if total != config.control_total {
        return Err(ScheduleError::ControlTotal {
            lines: total,
            control: config.control_total,
        });
    }

    let company_tax_rate = if config.base_rate_entity {
        CompanyTaxRate::BaseRateEntity
    } else {
        CompanyTaxRate::Standard
    };
    let refundable = config.aggregated_turnover < refundable_turnover_limit()
        && !config.exempt_entity_controlled;
    let offset = AuRdOffset::calculate(&OffsetInputs {
        income_year: config.income_year,
        company_tax_rate,
        entitlement: if refundable {
            Entitlement::Refundable
        } else {
            Entitlement::NonRefundable {
                total_expenses: config.total_expenses,
            }
        },
        notional_deductions: included,
        rsp_crc,
    })?;
    // Ten months after 30 June. Extensions are by application.
    let registration_due = period
        .1
        .checked_add_months(Months::new(10))
        .ok_or(AuRdError::Overflow)?;

    Ok(Schedule {
        income_year: config.income_year,
        registration_due,
        lines,
        reconciliation: Reconciliation {
            control_total: config.control_total,
            included,
            excluded: config.control_total - included,
        },
        part_a,
        activity_totals,
        total_notional_deductions: included,
        threshold_met: included >= minimum_notional_deductions(),
        associate_unpaid: unpaid,
        company_tax_rate: company_tax_rate.rate(),
        aggregated_turnover: config.aggregated_turnover,
        total_expenses: config.total_expenses,
        offset,
    })
}
