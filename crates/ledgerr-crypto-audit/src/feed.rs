//! JSONL FOCUS feed, mapped by the existing `ledgerr_gcp_billing::map_row_to_focus`.

use ledgerr_focus::CostAndUsageRow;
use ledgerr_gcp_billing::map_row_to_focus;
use serde_json::Value;

use crate::AuditError;

pub struct Charge {
    /// 1-based line in the feed.
    pub line: usize,
    pub row: CostAndUsageRow,
    raw: Value,
}

impl Charge {
    /// A FOCUS column if the row has it, else a tag, else empty.
    pub fn lookup(&self, key: &str) -> String {
        match self.raw.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) => String::new(),
            Some(other) => other.to_string(),
            None => self.row.tags.get(key).cloned().unwrap_or_default(),
        }
    }
}

pub fn read_feed(bytes: &[u8]) -> Result<Vec<Charge>, AuditError> {
    let text = std::str::from_utf8(bytes).map_err(|e| AuditError::Feed {
        line: 1 + bytes
            .iter()
            .take(e.valid_up_to())
            .filter(|b| **b == b'\n')
            .count(),
        reason: "not UTF-8".into(),
    })?;
    text.lines()
        .enumerate()
        .map(|(i, line)| {
            read_line(i + 1, line).map_err(|reason| AuditError::Feed {
                line: i + 1,
                reason,
            })
        })
        .collect()
}

fn read_line(line: usize, text: &str) -> Result<Charge, String> {
    let raw: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    // The mapper fills in "Google Cloud" for a missing provider; in a multi-cloud feed that would be a lie.
    for column in ["ServiceProviderName", "BillingCurrency"] {
        if raw
            .get(column)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(format!("{column} is missing"));
        }
    }
    for column in ["BilledCost", "EffectiveCost"] {
        if raw.get(column).is_some_and(Value::is_number) {
            return Err(format!(
                "{column} must be a string, a JSON number loses precision"
            ));
        }
    }
    if raw
        .get("Tags")
        .is_some_and(|t| !t.is_object() && !t.is_null())
    {
        return Err("Tags must be a JSON object".into());
    }
    let row = map_row_to_focus(&raw).map_err(|e| e.to_string())?;
    Ok(Charge { line, row, raw })
}
