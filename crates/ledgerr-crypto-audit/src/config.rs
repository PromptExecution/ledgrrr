//! The two files people write: the register (what cryptography we use, where) and the policy (what is approved).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::algorithm::{Algorithm, Quantum};
use crate::AuditError;

pub const DEFAULT_POLICY: &[u8] = include_bytes!("../policy/default.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterFile {
    schema: u32,
    #[serde(default)]
    asset: Vec<AssetFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetFile {
    id: String,
    product: String,
    #[serde(rename = "match")]
    matches: BTreeMap<String, String>,
    #[serde(default, rename = "use")]
    uses: Vec<CryptoUse>,
    not_applicable: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CryptoUse {
    pub purpose: String,
    pub algorithm: Algorithm,
    /// Link to what was looked at.
    pub evidence: String,
    pub checked: NaiveDate,
}

#[derive(Debug, Clone)]
pub enum Declared {
    Uses(Vec<CryptoUse>),
    NotApplicable(String),
}

#[derive(Debug, Clone)]
pub struct Asset {
    pub id: String,
    pub product: String,
    pub declared: Declared,
    matches: Vec<(String, Regex)>,
}

#[derive(Debug, Clone)]
pub struct Register {
    pub assets: Vec<Asset>,
}

impl Register {
    pub fn load(bytes: &[u8]) -> Result<Self, AuditError> {
        let bad = |why: String| AuditError::Register(why);
        let file: RegisterFile = parse_toml(bytes).map_err(bad)?;
        if file.schema != 1 {
            return Err(bad(format!("unsupported schema {}", file.schema)));
        }
        let mut seen = BTreeSet::new();
        let mut assets = Vec::with_capacity(file.asset.len());
        for asset in file.asset {
            let bad = |why: &str| AuditError::Register(format!("asset `{}`: {why}", asset.id));
            if asset.id.trim().is_empty() || !seen.insert(asset.id.clone()) {
                return Err(bad("empty or duplicate id"));
            }
            if asset.matches.is_empty() {
                return Err(bad("`match` is empty and would claim every charge"));
            }
            let declared = match (asset.uses.is_empty(), asset.not_applicable) {
                (false, None) => Declared::Uses(asset.uses),
                (true, Some(why)) if !why.trim().is_empty() => Declared::NotApplicable(why),
                _ => {
                    return Err(bad(
                        "needs either `use` entries or a `not_applicable` reason",
                    ))
                }
            };
            if let Declared::Uses(uses) = &declared {
                if uses.iter().any(|u| u.evidence.trim().is_empty()) {
                    return Err(bad("a use has no evidence"));
                }
            }
            let mut matches = Vec::with_capacity(asset.matches.len());
            for (key, pattern) in asset.matches {
                let regex = Regex::new(&pattern)
                    .map_err(|e| AuditError::Register(format!("asset `{}`: {e}", asset.id)))?;
                if regex.is_match("") {
                    let why = format!("asset `{}`: `{key}` pattern matches empty text", asset.id);
                    return Err(AuditError::Register(why));
                }
                matches.push((key, regex));
            }
            assets.push(Asset {
                id: asset.id,
                product: asset.product,
                declared,
                matches,
            });
        }
        Ok(Self { assets })
    }

    /// First asset whose patterns all match. A missing column or tag never matches, so a mistyped key
    /// leaves the charge unassessed.
    pub fn find(&self, lookup: impl Fn(&str) -> Option<String>) -> Option<usize> {
        self.assets.iter().position(|a| {
            a.matches
                .iter()
                .all(|(key, re)| lookup(key).is_some_and(|text| re.is_match(&text)))
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub id: String,
    pub version: String,
    pub approved: Vec<Algorithm>,
    pub max_evidence_age_days: u32,
    #[serde(default, rename = "deadline")]
    pub deadlines: Vec<Deadline>,
    /// Of the file's exact bytes. Two policies can share an id and version, but not this.
    #[serde(skip)]
    pub sha384: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deadline {
    pub authority: String,
    pub algorithms: Vec<Algorithm>,
    pub last_day: NaiveDate,
    pub source: String,
}

/// The deadline that bites first for an asset.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct DeadlineRef {
    pub last_day: NaiveDate,
    pub authority: String,
    pub algorithm: String,
    pub source: String,
}

impl Policy {
    pub fn load(bytes: &[u8]) -> Result<Self, AuditError> {
        let mut policy: Self = parse_toml(bytes).map_err(AuditError::Policy)?;
        if policy.id.trim().is_empty() || policy.version.trim().is_empty() {
            return Err(AuditError::Policy("id and version are required".into()));
        }
        if let Some(a) = policy
            .approved
            .iter()
            .find(|a| matches!(a.quantum(), Quantum::Vulnerable | Quantum::Unknown))
        {
            let why = "is quantum-vulnerable or unknown and cannot be approved";
            return Err(AuditError::Policy(format!("`{}` {why}", a.name)));
        }
        let mut families = policy.deadlines.iter().flat_map(|d| &d.algorithms);
        if let Some(a) = families.find(|a| a.quantum() == Quantum::Unknown) {
            return Err(AuditError::Policy(format!(
                "deadline names unknown `{}`",
                a.name
            )));
        }
        policy.sha384 = crate::sha384_hex(bytes);
        Ok(policy)
    }

    pub fn deadline_for(&self, algorithm: &Algorithm) -> Option<DeadlineRef> {
        self.deadlines
            .iter()
            .filter(|d| d.algorithms.iter().any(|a| a.family == algorithm.family))
            .map(|d| DeadlineRef {
                last_day: d.last_day,
                authority: d.authority.clone(),
                algorithm: algorithm.name.clone(),
                source: d.source.clone(),
            })
            .min()
    }
}

/// Errors carry the parser's message but never the offending source text: over MCP the path is chosen
/// by the caller, and echoing the line would turn this into a file reader.
fn parse_toml<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    toml::from_str(text).map_err(|e| {
        let at = e.span().map_or(0, |s| s.start);
        let line = 1 + bytes.iter().take(at).filter(|b| **b == b'\n').count();
        format!("line {line}: {}", e.message())
    })
}
