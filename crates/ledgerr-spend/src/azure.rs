//! Microsoft Cost Management FOCUS exports (CSV; schema versions 1.0, 1.0r2 and 1.2-preview).

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::store::canonical_line;
use crate::SpendError;

/// Stands in when Microsoft names no service at all, so that the cost still shows up.
pub const NO_SERVICE_NAME: &str = "(no service name)";

const REQUIRED: [&str; 13] = [
    "BilledCost",
    "BillingAccountId",
    "BillingCurrency",
    "BillingPeriodEnd",
    "BillingPeriodStart",
    "ChargeCategory",
    "ChargeFrequency",
    "ChargePeriodEnd",
    "ChargePeriodStart",
    "EffectiveCost",
    "ServiceName",
    "SkuId",
    "Tags",
];
const DATES: [&str; 4] = [
    "BillingPeriodEnd",
    "BillingPeriodStart",
    "ChargePeriodEnd",
    "ChargePeriodStart",
];
/// Every column the FOCUS mapper reads as a number.
const DECIMALS: [&str; 9] = [
    "BilledCost",
    "CommitmentDiscountQuantity",
    "ConsumedQuantity",
    "ContractedCost",
    "ContractedUnitPrice",
    "EffectiveCost",
    "ListCost",
    "ListUnitPrice",
    "PricingQuantity",
];

/// One canonical FOCUS JSON line per CSV row. A bad row is an error, never skipped.
pub fn read_azure_csv(bytes: &[u8]) -> Result<Vec<String>, SpendError> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut reader = csv::Reader::from_reader(bytes);
    let header = reader
        .headers()
        .map_err(|_| SpendError::Header("not readable as UTF-8 CSV".into()))?
        .clone();
    check_header(&header)?;

    let mut lines = LineCounter {
        bytes,
        at: 0,
        line: 1,
    };
    let mut out = Vec::new();
    for record in reader.records() {
        let position = match &record {
            Ok(record) => record.position(),
            Err(e) => e.position(),
        };
        let line = lines.line_at(position.map_or(0, csv::Position::byte));
        let bad = |reason: String| SpendError::Row { line, reason };
        let record = record.map_err(|e| {
            bad(match e.kind() {
                csv::ErrorKind::UnequalLengths {
                    expected_len, len, ..
                } => format!("has {len} cells, the header has {expected_len}"),
                csv::ErrorKind::Utf8 { .. } => "not UTF-8".into(),
                _ => e.to_string(),
            })
        })?;
        let cells: BTreeMap<&str, &str> = header.iter().zip(record.iter()).collect();
        out.push(map_row(&cells).map_err(bad)?);
    }
    Ok(out)
}

/// The csv crate counts a CRLF file's records from the line before, so count newlines instead.
struct LineCounter<'a> {
    bytes: &'a [u8],
    at: usize,
    line: usize,
}

impl LineCounter<'_> {
    fn line_at(&mut self, byte: u64) -> usize {
        let target = usize::try_from(byte).unwrap_or(usize::MAX);
        let rest = self.bytes.get(self.at..).unwrap_or_default();
        for b in rest {
            if self.at >= target && !matches!(b, b'\r' | b'\n') {
                break;
            }
            self.line += usize::from(*b == b'\n');
            self.at += 1;
        }
        self.line
    }
}

fn check_header(header: &csv::StringRecord) -> Result<(), SpendError> {
    let mut seen = BTreeSet::new();
    for (i, name) in header.iter().enumerate() {
        if name.trim().is_empty() {
            return Err(SpendError::Header(format!("column {} has no name", i + 1)));
        }
        if !seen.insert(name) {
            return Err(SpendError::Header(format!(
                "column {} repeats an earlier name",
                i + 1
            )));
        }
    }
    let mut missing: Vec<&str> = REQUIRED.into_iter().filter(|c| !seen.contains(c)).collect();
    if !seen.contains("ProviderName") && !seen.contains("ServiceProviderName") {
        missing.push("ProviderName");
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(SpendError::Header(format!(
        "not a Microsoft FOCUS export, missing {}",
        missing.join(", ")
    )))
}

fn map_row(cells: &BTreeMap<&str, &str>) -> Result<String, String> {
    let filled = |column: &str| cells.get(column).copied().filter(|v| !v.trim().is_empty());
    let mut row: Map<String, Value> = cells
        .iter()
        .filter(|(column, value)| **column != "Tags" && !value.trim().is_empty())
        .map(|(column, value)| ((*column).into(), (*value).into()))
        .collect();
    let mut set = |column: &str, value: String| row.insert(column.into(), value.into());

    if let Some(provider) = filled("ServiceProviderName").or(filled("ProviderName")) {
        set("ServiceProviderName", provider.into());
    }
    // Reservations, credits and rounding have no ServiceName; Microsoft says to use the subcategory.
    let service = filled("ServiceName").or(filled("x_SkuMeterSubcategory"));
    set("ServiceName", service.unwrap_or(NO_SERVICE_NAME).into());
    set("SkuId", filled("SkuId").unwrap_or_default().into());
    for column in DATES {
        if let Some(text) = filled(column) {
            let date = parse_date(text).ok_or(format!("{column} is not a UTC date and time"))?;
            set(column, date.to_rfc3339_opts(SecondsFormat::AutoSi, true));
        }
    }
    for column in DECIMALS {
        if let Some(text) = filled(column) {
            let number = parse_decimal(text).ok_or(format!("{column} is not a decimal number"))?;
            set(column, number.to_string());
        }
    }

    let tags = tags_object(filled("Tags").unwrap_or_default().trim())?;
    // Spliced in as text, so that the feed check below still sees a key that appears twice.
    let row = serde_json::to_string(&row).map_err(|e| e.to_string())?;
    let row = row.strip_suffix('}').unwrap_or(&row);
    canonical_line(&format!("{row},\"Tags\":{tags}}}"))
}

fn tags_object(cell: &str) -> Result<String, String> {
    // Older exports leave out the braces.
    let text = if cell.starts_with('{') {
        cell.to_string()
    } else {
        format!("{{{cell}}}")
    };
    serde_json::from_str::<Map<String, Value>>(&text)
        .map_err(|_| "Tags is not a JSON object".to_string())?;
    Ok(text)
}

/// Schema 1.0 writes `2024-01-01T00:00Z`, without seconds.
fn parse_date(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|d| d.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%MZ").map(|d| d.and_utc()))
        .ok()
}

fn parse_decimal(text: &str) -> Option<Decimal> {
    let text = text.trim();
    let Some((digits, exponent)) = text.split_once(['e', 'E']) else {
        return Decimal::from_str(text).ok();
    };
    if let Ok(exact) = Decimal::from_scientific(text) {
        return Some(exact);
    }
    // Floating-point residue such as 1.2345678901234567E-15 has more than the 28 decimals that fit: round it.
    let shift: u32 = exponent.strip_prefix('-')?.parse().ok()?;
    let mut value = Decimal::from_str(digits).ok()?;
    for step in [shift.min(28), shift.saturating_sub(28).min(28)] {
        value = value.checked_mul(Decimal::try_new(1, step).ok()?)?;
    }
    Some(value)
}
