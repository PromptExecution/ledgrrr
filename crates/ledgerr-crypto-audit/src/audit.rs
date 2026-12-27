//! Verdicts and the report.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Serialize;

use crate::algorithm::Quantum;
use crate::config::{Asset, DeadlineRef, Declared, Policy, Register};
use crate::feed::Charge;
use crate::AuditError;

/// Tag a provider resource may carry. On a bill it is a claim, never an input to the verdict.
pub const STATUS_TAG: &str = "pqc-status";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Compliant,
    NonCompliant,
    NotApplicable,
    Unassessed,
}

impl Verdict {
    pub const ALL: [Self; 4] = [
        Self::Compliant,
        Self::NonCompliant,
        Self::NotApplicable,
        Self::Unassessed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compliant => "compliant",
            Self::NonCompliant => "non_compliant",
            Self::NotApplicable => "not_applicable",
            Self::Unassessed => "unassessed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    AlgorithmApproved,
    QuantumVulnerable,
    AlgorithmNotApproved,
    UnknownAlgorithm,
    EvidenceStale,
    EvidenceAfterAsOf,
    DeclaredNotApplicable,
    NoMatchingAsset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: ReasonCode,
    pub detail: String,
}

/// Verdict of one register asset; every charge the asset matches inherits it.
#[derive(Debug, Clone, Serialize)]
pub struct Assessment {
    pub verdict: Verdict,
    pub reasons: Vec<Reason>,
    pub deadline: Option<DeadlineRef>,
}

pub fn assess(asset: &Asset, policy: &Policy, as_of: NaiveDate) -> Assessment {
    let uses = match &asset.declared {
        Declared::Uses(uses) => uses,
        Declared::NotApplicable(why) => {
            let code = ReasonCode::DeclaredNotApplicable;
            return Assessment {
                verdict: Verdict::NotApplicable,
                reasons: vec![Reason {
                    code,
                    detail: why.clone(),
                }],
                deadline: None,
            };
        }
    };
    let (mut reasons, mut failed, mut unproven) = (Vec::new(), false, false);
    for used in uses {
        let mut add = |code, what: String| {
            let detail = format!("{}: {what}", used.purpose);
            reasons.push(Reason { code, detail });
        };
        let name = &used.algorithm.name;
        let code = match used.algorithm.quantum() {
            Quantum::Unknown => ReasonCode::UnknownAlgorithm,
            Quantum::Vulnerable => ReasonCode::QuantumVulnerable,
            _ if policy.approved.contains(&used.algorithm) => ReasonCode::AlgorithmApproved,
            _ => ReasonCode::AlgorithmNotApproved,
        };
        unproven |= code == ReasonCode::UnknownAlgorithm;
        failed |= matches!(
            code,
            ReasonCode::QuantumVulnerable | ReasonCode::AlgorithmNotApproved
        );
        add(code, name.clone());
        let age = (as_of - used.checked).num_days();
        if age < 0 {
            unproven = true;
            add(
                ReasonCode::EvidenceAfterAsOf,
                format!("{name} checked {}", used.checked),
            );
        } else if age > i64::from(policy.max_evidence_age_days) {
            unproven = true;
            add(
                ReasonCode::EvidenceStale,
                format!("{name} checked {age} days ago"),
            );
        }
    }
    Assessment {
        verdict: match (failed, unproven) {
            (true, _) => Verdict::NonCompliant,
            (false, true) => Verdict::Unassessed,
            (false, false) => Verdict::Compliant,
        },
        reasons,
        deadline: uses
            .iter()
            .filter_map(|u| policy.deadline_for(&u.algorithm))
            .min(),
    }
}

/// Billed cost of a group of charges in one currency.
#[derive(Debug, Clone, Serialize)]
pub struct CurrencySummary {
    pub currency: String,
    pub charges: usize,
    pub billed: Decimal,
    pub by_verdict: BTreeMap<Verdict, Decimal>,
    /// Share of absolute billed cost with a verdict other than `unassessed`, rounded down.
    /// `None` when nothing was billed.
    pub coverage_percent: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AssetRow {
    pub id: String,
    pub product: String,
    #[serde(flatten)]
    pub assessment: Assessment,
    pub charges: usize,
    pub tag_conflicts: usize,
    pub billed: BTreeMap<String, Decimal>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnassessedService {
    pub provider: String,
    pub service: String,
    pub currency: String,
    pub charges: usize,
    pub billed: Decimal,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChargeRow {
    pub line: usize,
    pub provider: String,
    pub service: String,
    pub currency: String,
    pub billed: Decimal,
    /// `None` when no register asset matches.
    pub asset: Option<String>,
    pub verdict: Verdict,
    /// The provider's `pqc-status` tag, kept only when it disagrees with `verdict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_conflict: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditReport {
    pub engine: String,
    pub as_of: NaiveDate,
    pub policy_id: String,
    pub policy_version: String,
    pub headline: String,
    /// True only when there are charges and every one is compliant or not applicable.
    pub satisfied: bool,
    pub currencies: Vec<CurrencySummary>,
    pub assets: Vec<AssetRow>,
    pub unassessed_services: Vec<UnassessedService>,
    pub charges: Vec<ChargeRow>,
}

fn add(total: &mut Decimal, value: Decimal) -> Result<(), AuditError> {
    *total = total.checked_add(value).ok_or(AuditError::Overflow)?;
    Ok(())
}

pub fn audit(
    charges: &[Charge],
    register: &Register,
    policy: &Policy,
    as_of: NaiveDate,
) -> Result<AuditReport, AuditError> {
    let mut assets: Vec<AssetRow> = register
        .assets
        .iter()
        .map(|asset| AssetRow {
            id: asset.id.clone(),
            product: asset.product.clone(),
            assessment: assess(asset, policy, as_of),
            charges: 0,
            tag_conflicts: 0,
            billed: BTreeMap::new(),
        })
        .collect();
    let mut rows = Vec::with_capacity(charges.len());
    let mut unassessed: BTreeMap<(String, String, String), (usize, Decimal)> = BTreeMap::new();

    for charge in charges {
        let (row, billed) = (&charge.row, charge.row.billed_cost);
        let currency = row.billing_currency.clone();
        let mut asset = register
            .find(|key| charge.lookup(key))
            .and_then(|i| assets.get_mut(i));
        let verdict = asset
            .as_ref()
            .map_or(Verdict::Unassessed, |a| a.assessment.verdict);
        // Azure treats tag names as case-insensitive.
        let mut claims: Vec<&String> = row
            .tags
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(STATUS_TAG))
            .map(|(_, value)| value)
            .filter(|v| v.to_ascii_lowercase().replace('-', "_") != verdict.as_str())
            .collect();
        claims.sort();
        let tag_conflict = claims.first().map(|v| (*v).clone());
        if let Some(asset) = asset.as_mut() {
            asset.charges += 1;
            asset.tag_conflicts += usize::from(tag_conflict.is_some());
            add(asset.billed.entry(currency.clone()).or_default(), billed)?;
        }
        if verdict == Verdict::Unassessed {
            let key = (
                row.service_provider_name.clone(),
                row.service_name.clone(),
                currency.clone(),
            );
            let entry = unassessed.entry(key).or_default();
            entry.0 += 1;
            add(&mut entry.1, billed)?;
        }
        rows.push(ChargeRow {
            line: charge.line,
            provider: row.service_provider_name.clone(),
            service: row.service_name.clone(),
            currency,
            billed,
            asset: asset.map(|a| a.id.clone()),
            verdict,
            tag_conflict,
        });
    }

    let mut unassessed_services: Vec<_> = unassessed
        .into_iter()
        .map(
            |((provider, service, currency), (charges, billed))| UnassessedService {
                provider,
                service,
                currency,
                charges,
                billed,
            },
        )
        .collect();
    // Stable sort: grouped by currency, dearest first, ties stay in name order.
    unassessed_services.sort_by(|a, b| {
        a.currency
            .cmp(&b.currency)
            .then(b.billed.abs().cmp(&a.billed.abs()))
    });

    Ok(AuditReport {
        engine: format!("ledgrrr-crypto-audit {}", env!("CARGO_PKG_VERSION")),
        as_of,
        policy_id: policy.id.clone(),
        policy_version: policy.version.clone(),
        headline: headline(&rows, policy, as_of),
        satisfied: !rows.is_empty() && rows.iter().all(|r| satisfies(r.verdict)),
        currencies: summarize(&rows)?,
        assets,
        unassessed_services,
        charges: rows,
    })
}

fn satisfies(verdict: Verdict) -> bool {
    matches!(verdict, Verdict::Compliant | Verdict::NotApplicable)
}

fn summarize(rows: &[ChargeRow]) -> Result<Vec<CurrencySummary>, AuditError> {
    // Per currency: summary, absolute billed, absolute billed that is assessed.
    let mut all: BTreeMap<&str, (CurrencySummary, Decimal, Decimal)> = BTreeMap::new();
    for row in rows {
        let (summary, absolute, assessed) = all.entry(&row.currency).or_insert_with(|| {
            let empty = CurrencySummary {
                currency: row.currency.clone(),
                charges: 0,
                billed: Decimal::ZERO,
                by_verdict: Verdict::ALL.map(|v| (v, Decimal::ZERO)).into(),
                coverage_percent: None,
            };
            (empty, Decimal::ZERO, Decimal::ZERO)
        });
        summary.charges += 1;
        add(&mut summary.billed, row.billed)?;
        add(
            summary.by_verdict.entry(row.verdict).or_default(),
            row.billed,
        )?;
        add(absolute, row.billed.abs())?;
        if row.verdict != Verdict::Unassessed {
            add(assessed, row.billed.abs())?;
        }
    }
    Ok(all
        .into_values()
        .map(|(mut summary, absolute, assessed)| {
            // Rounded down, so 99.999 % never reads as fully covered.
            summary.coverage_percent = assessed
                .checked_div(absolute)
                .and_then(|share| share.checked_mul(Decimal::ONE_HUNDRED))
                .map(|p| {
                    p.round_dp_with_strategy(2, RoundingStrategy::ToZero)
                        .normalize()
                });
            summary
        })
        .collect())
}

fn headline(rows: &[ChargeRow], policy: &Policy, as_of: NaiveDate) -> String {
    let count = |v: Verdict| rows.iter().filter(|r| r.verdict == v).count();
    let (total, bad, open) = (
        rows.len(),
        count(Verdict::NonCompliant),
        count(Verdict::Unassessed),
    );
    let verdict = if total == 0 {
        "There are no charges in this feed, so there is no spending to judge".to_string()
    } else if bad > 0 {
        format!("This spending is NOT compliant: {bad} of {total} charges use cryptography the policy does not approve, and {open} could not be assessed")
    } else if open > 0 {
        format!("This spending is NOT PROVEN compliant: {open} of {total} charges could not be assessed")
    } else {
        format!("This spending is compliant: all {total} charges are compliant or not applicable")
    };
    format!(
        "{verdict} (policy {} {}, as of {as_of}).",
        policy.id, policy.version
    )
}

/// Portable resource tags per asset, for applying in the cloud or on a product.
pub fn tags(
    register: &Register,
    policy: &Policy,
    as_of: NaiveDate,
) -> BTreeMap<String, BTreeMap<&'static str, String>> {
    register
        .assets
        .iter()
        .map(|asset| {
            let checked = match &asset.declared {
                Declared::Uses(uses) => uses.iter().map(|u| u.checked).min().unwrap_or(as_of),
                Declared::NotApplicable(_) => as_of,
            };
            let status = assess(asset, policy, as_of).verdict.as_str();
            let tags = [
                (STATUS_TAG, tag_value(status)),
                (
                    "pqc-policy",
                    tag_value(&format!("{}_{}", policy.id, policy.version)),
                ),
                ("pqc-checked", tag_value(&checked.to_string())),
            ];
            (asset.id.clone(), tags.into())
        })
        .collect()
}

/// The intersection of Azure, AWS and GCP rules: `[a-z0-9_-]`, at most 63 characters.
fn tag_value(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect()
}

impl AuditReport {
    /// One page for a CFO.
    pub fn to_markdown(&self) -> String {
        // Service names come from the provider; keep them from breaking the table.
        let cell = |s: &str| s.replace(['\n', '\r'], " ").replace('|', "\\|");
        let mut out = format!(
            "# Post-quantum spending audit\n\n**{}**\n\n",
            cell(&self.headline)
        );
        out += "| Currency | Billed | Compliant | Non-compliant | Not applicable | Unassessed | Coverage |\n|---|--:|--:|--:|--:|--:|--:|\n";
        for c in &self.currencies {
            out += &format!("| {} | {} |", cell(&c.currency), c.billed);
            for amount in c.by_verdict.values() {
                out += &format!(" {amount} |");
            }
            let coverage = c.coverage_percent.map_or("n/a".into(), |p| format!("{p}%"));
            out += &format!(" {coverage} |\n");
        }
        out += "\n## Assets\n\n| Asset | Product | Verdict | Billed | Why | First deadline |\n|---|---|---|--:|---|---|\n";
        for a in &self.assets {
            let billed: Vec<_> = a.billed.iter().map(|(c, v)| format!("{v} {c}")).collect();
            let why: Vec<_> = a
                .assessment
                .reasons
                .iter()
                .map(|r| r.detail.as_str())
                .collect();
            let deadline = a.assessment.deadline.as_ref();
            out += &format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                cell(&a.id),
                cell(&a.product),
                a.assessment.verdict.as_str(),
                cell(&billed.join(", ")),
                cell(&why.join("; ")),
                cell(&deadline.map_or(String::new(), |d| format!(
                    "{} ({})",
                    d.last_day, d.authority
                ))),
            );
        }
        if !self.unassessed_services.is_empty() {
            out += "\n## Not assessed, by cost\n\n| Service | Provider | Charges | Billed |\n|---|---|--:|--:|\n";
            for s in &self.unassessed_services {
                let (service, provider) = (cell(&s.service), cell(&s.provider));
                let currency = cell(&s.currency);
                out += &format!(
                    "| {service} | {provider} | {} | {} {currency} |\n",
                    s.charges, s.billed
                );
            }
        }
        let conflicts = self
            .charges
            .iter()
            .filter(|c| c.tag_conflict.is_some())
            .count();
        if conflicts > 0 {
            out += &format!("\n{conflicts} charges carry a `{STATUS_TAG}` tag that disagrees with this audit; the audit's verdict stands.\n");
        }
        out
    }
}
