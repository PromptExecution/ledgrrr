//! The one call the CLI and the MCP tool share: feed, register, policy and KPIs in, report out.

use chrono::{DateTime, Days, NaiveDate, Utc};
use ledgerr_crypto_audit::{
    audit, read_feed, sha384_hex, AuditReport, Policy, Register, DEFAULT_POLICY,
};
use serde::Serialize;

use crate::kpi::{
    evaluate, totals_by_tag, Inputs, KpiChange, KpiFile, KpiState, KpiStatus, TagTotal,
};
use crate::store::FeedStore;
use crate::SpendError;

#[derive(Debug, Clone, Copy)]
pub struct StatusRequest<'a> {
    pub register: &'a [u8],
    /// Defaults to the audit's built-in policy.
    pub policy: Option<&'a [u8]>,
    pub kpis: Option<&'a [u8]>,
    pub as_of: NaiveDate,
    /// A status from the future would make every later one look backdated, so `as_of` may be at most a
    /// day ahead, for time zones.
    pub now: DateTime<Utc>,
    /// Do not touch the KPI history, for example to try out a register.
    pub dry_run: bool,
    /// Tag name to total by.
    pub group_by: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub audit: AuditReport,
    pub kpis: Vec<KpiStatus>,
    #[serde(skip)]
    pub changes: Vec<KpiChange>,
    pub totals: Vec<TagTotal>,
    /// Stored charges that start after `as_of`. They are in none of the figures.
    pub later_charges: usize,
}

/// Also stores the KPIs in the history. Nothing is stored when any input is bad.
pub fn status(store: &FeedStore, request: &StatusRequest) -> Result<StatusReport, SpendError> {
    let register = Register::load(request.register)?;
    let policy = Policy::load(request.policy.unwrap_or(DEFAULT_POLICY))?;
    let kpis = request.kpis.map(KpiFile::load).transpose()?;
    if request.as_of > request.now.date_naive() + Days::new(1) {
        return Err(SpendError::Refused("as_of is in the future".into()));
    }
    let lock = match kpis.is_some() && !request.dry_run {
        true => Some(store.lock()?),
        false => None,
    };
    let feed = store.feed_bytes()?;
    let mut charges = read_feed(&feed)?;
    let stored = charges.len();
    charges.retain(|c| c.row.charge_period_start.date_naive() <= request.as_of);
    let later_charges = stored - charges.len();
    let audit = audit(&charges, &register, &policy, request.as_of)?;
    let totals = match request.group_by {
        Some(tag) => totals_by_tag(&charges, &audit, tag)?,
        None => Vec::new(),
    };
    let kpis = match &kpis {
        Some(kpis) => {
            let inputs = Inputs {
                register: sha384_hex(request.register),
                policy: audit.policy_sha384.clone(),
                kpis: sha384_hex(request.kpis.unwrap_or_default()),
                feed: sha384_hex(&feed),
            };
            evaluate(&charges, &audit, kpis, &inputs)?
        }
        None => Vec::new(),
    };
    let changes = match &lock {
        Some(lock) => store.track(lock, &kpis)?,
        None => Vec::new(),
    };
    Ok(StatusReport {
        audit,
        kpis,
        changes,
        totals,
        later_charges,
    })
}

fn cell(text: &str) -> String {
    text.replace(['\n', '\r'], " ").replace('|', "\\|")
}

impl StatusReport {
    /// True when the audit is satisfied and no KPI is missed or without data.
    pub fn all_met(&self) -> bool {
        self.audit.satisfied && self.kpis.iter().all(|k| k.status == KpiState::Met)
    }

    /// One page for a CFO. `tag` names the tag that `totals` were grouped by.
    pub fn to_markdown(&self, tag: Option<&str>) -> String {
        let mut out = format!("# Spending status as of {}\n\n", self.audit.as_of);
        if !self.kpis.is_empty() {
            let met = self.kpis.iter().filter(|k| k.status == KpiState::Met);
            out += &format!("**{} of {} KPIs met.**\n\n", met.count(), self.kpis.len());
            out +=
                "| KPI | Status | Value | Target | Charges | Billed |\n|---|---|--:|--:|--:|--:|\n";
            for k in &self.kpis {
                out += &kpi_row(k);
            }
            out.push('\n');
            for (k, note) in self.kpis.iter().filter_map(|k| Some((k, k.note.as_ref()?))) {
                out += &format!("{}: {}.\n\n", cell(&k.id), cell(note));
            }
        }
        if self.later_charges > 0 {
            let (n, day) = (self.later_charges, self.audit.as_of);
            out += &format!("{n} stored charges start after {day} and are left out.\n\n");
        }
        if let Some(tag) = tag.filter(|_| !self.totals.is_empty()) {
            out += &format!("## Billed by `{}`\n\n", cell(tag));
            out += "| Value | Charges | Billed | Compliant | Non-compliant | Not applicable | Unassessed |\n|---|--:|--:|--:|--:|--:|--:|\n";
            for t in &self.totals {
                let value = t.value.as_deref().map_or("(untagged)".into(), cell);
                out += &format!(
                    "| {value} | {} | {} {} |",
                    t.charges,
                    t.billed,
                    cell(&t.currency)
                );
                for verdict in ["compliant", "non_compliant", "not_applicable", "unassessed"] {
                    out += &format!(
                        " {} |",
                        t.by_verdict.get(verdict).copied().unwrap_or_default()
                    );
                }
                out.push('\n');
            }
            out.push('\n');
        }
        for line in self.audit.to_markdown().lines() {
            if line.starts_with('#') {
                out.push('#');
            }
            out += line;
            out.push('\n');
        }
        out
    }
}

fn kpi_row(k: &KpiStatus) -> String {
    let unit = if k.metric == "billed" {
        format!(" {}", k.currency)
    } else {
        "%".into()
    };
    let status = match k.status {
        KpiState::Met => "met",
        KpiState::Missed => "**MISSED**",
        KpiState::NoData => "**NO DATA**",
        KpiState::Error => "**ERROR**",
    };
    format!(
        "| {} ({}) | {status} | {} | {}{unit} | {} | {} {} |\n",
        cell(&k.id),
        k.metric,
        k.value.map_or("n/a".into(), |v| format!("{v}{unit}")),
        k.target,
        k.charges,
        k.billed,
        k.currency
    )
}
