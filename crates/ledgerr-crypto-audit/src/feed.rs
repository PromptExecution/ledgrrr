//! JSONL FOCUS feed, mapped by the existing `ledgerr_gcp_billing::map_row_to_focus`.

use std::collections::HashSet;
use std::fmt;

use ledgerr_focus::CostAndUsageRow;
use ledgerr_gcp_billing::map_row_to_focus;
use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::AuditError;

pub struct Charge {
    /// 1-based line in the feed.
    pub line: usize,
    pub row: CostAndUsageRow,
    /// The same text appeared on an earlier line. Counted all the same, but reported.
    pub repeated: bool,
    raw: Value,
}

impl Charge {
    /// `tag:name` reads a tag, anything else a FOCUS column. They never stand in for each other: whoever
    /// can tag a resource must not be able to supply a column the bill left out.
    pub fn lookup(&self, key: &str) -> Option<String> {
        if let Some(tag) = key.strip_prefix("tag:") {
            return self.row.tags.get(tag).cloned();
        }
        match self.raw.get(key)? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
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
    let mut seen = HashSet::new();
    text.lines()
        .enumerate()
        .map(|(i, line)| {
            read_line(i + 1, line, !seen.insert(line)).map_err(|reason| AuditError::Feed {
                line: i + 1,
                reason,
            })
        })
        .collect()
}

fn read_line(line: usize, text: &str, repeated: bool) -> Result<Charge, String> {
    let raw: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    serde_json::from_str::<UniqueKeys>(text).map_err(|e| e.to_string())?;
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
    // `usd` and `USD` would be totalled apart.
    if raw["BillingCurrency"]
        .as_str()
        .is_some_and(|c| c != c.to_uppercase())
    {
        return Err("BillingCurrency must be upper case".into());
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
    Ok(Charge {
        line,
        row,
        repeated,
        raw,
    })
}

/// Accepts any JSON in which no object repeats a key. `Value` silently keeps the last one, so a line
/// could show one cost to a reader and another to the audit.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueKeys)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self, A::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self, A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = entries.next_key::<String>()? {
            if seen.contains(&key) {
                return Err(A::Error::custom(format!("key `{key}` appears twice")));
            }
            seen.insert(key);
            entries.next_value::<Self>()?;
        }
        Ok(self)
    }
}
