//! What a person approved. Kept as a reviewed file, so its history is the approval record.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::{Error, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    tenant: String,
    #[serde(default)]
    mandate: Vec<Mandate>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mandate {
    pub project: String,
    pub reason: String,
    pub approved_by: String,
    /// The last day (UTC) on which grants work.
    pub valid_until: NaiveDate,
    /// Exact names, or a name with one `*` at its end.
    pub models: Vec<String>,
    /// For all grants of the project together.
    pub usd_per_day: Decimal,
    /// Who may hold a grant; same patterns as `models`.
    pub holders: Vec<String>,
    /// The longest life of one grant or renewal.
    pub max_hours: u32,
}

#[derive(Debug, Clone)]
pub struct Mandates {
    pub tenant: String,
    mandates: Vec<Mandate>,
}

/// Lower case letters, digits, `.`, `_` and `-`, starting with a letter or digit. No `@`: it joins project and holder.
pub(crate) fn is_name(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

fn is_pattern(s: &str) -> bool {
    let stem = s.strip_suffix('*').unwrap_or(s);
    !s.is_empty() && s == s.trim() && !stem.contains('*')
}

/// Does `outer` cover everything that `inner` covers?
pub(crate) fn covers(outer: &str, inner: &str) -> bool {
    match outer.strip_suffix('*') {
        Some(stem) => inner.starts_with(stem),
        None => outer == inner,
    }
}

impl Mandate {
    pub(crate) fn ends(&self) -> DateTime<Utc> {
        self.valid_until
            .succ_opt()
            .unwrap_or(NaiveDate::MAX)
            .and_time(NaiveTime::MIN)
            .and_utc()
    }

    pub(crate) fn allows_model(&self, model: &str) -> bool {
        self.models.iter().any(|m| covers(m, model))
    }

    pub(crate) fn allows_holder(&self, holder: &str) -> bool {
        self.holders.iter().any(|h| covers(h, holder))
    }

    fn check(&self) -> std::result::Result<(), &'static str> {
        if !is_name(&self.project) {
            return Err("bad project name");
        }
        if self.reason.trim().is_empty() || self.approved_by.trim().is_empty() {
            return Err("needs a reason and who approved it");
        }
        if self.models.is_empty() || !self.models.iter().all(|m| is_pattern(m)) {
            return Err("needs models: names, with at most one `*`, at the end");
        }
        if self.holders.is_empty() || !self.holders.iter().all(|h| is_pattern(h)) {
            return Err("needs holders: names, with at most one `*`, at the end");
        }
        if self.usd_per_day <= Decimal::ZERO {
            return Err("usd_per_day must be above zero");
        }
        if self.max_hours == 0 {
            return Err("max_hours must be above zero");
        }
        Ok(())
    }
}

impl Mandates {
    pub fn load(text: &str) -> Result<Self> {
        let file: File = toml::from_str(text).map_err(|e| Error::Mandates(e.to_string()))?;
        if file.schema != 1 {
            return Err(Error::Mandates(format!(
                "unsupported schema {}",
                file.schema
            )));
        }
        if !is_name(&file.tenant) {
            return Err(Error::Mandates("bad tenant name".into()));
        }
        let mut seen = BTreeSet::new();
        for m in &file.mandate {
            m.check()
                .map_err(|why| Error::Mandates(format!("project `{}`: {why}", m.project)))?;
            if !seen.insert(m.project.as_str()) {
                return Err(Error::Mandates(format!(
                    "project `{}` is listed twice",
                    m.project
                )));
            }
        }
        Ok(Self {
            tenant: file.tenant,
            mandates: file.mandate,
        })
    }

    /// The project's mandate, if it is still in force.
    pub fn get(&self, project: &str, now: DateTime<Utc>) -> Option<&Mandate> {
        self.mandates
            .iter()
            .find(|m| m.project == project && now < m.ends())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_covers_names_and_narrower_wildcards() {
        for (outer, inner, want) in [
            ("a/*", "a/b", true),
            ("a/*", "a/b*", true),
            ("a/b", "a/*", false),
            ("a/b", "a/b", true),
            ("*", "x", true),
        ] {
            assert_eq!(covers(outer, inner), want, "{outer} {inner}");
        }
    }
}
