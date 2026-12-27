//! The audit as an arc-kit-au graph: Cost -> Decision -> Requirement.

use arc_kit_au::node::{Cost, Decision, Requirement};
use arc_kit_au::{EdgeType, EvidenceGraph, EvidenceNode};
use chrono::{NaiveTime, Utc};

use crate::audit::{AuditReport, Verdict};
use crate::{sha384_hex, AuditError};

pub fn build(
    report: &AuditReport,
    feed: &[u8],
    policy: &[u8],
) -> Result<EvidenceGraph, AuditError> {
    let failed = |e: arc_kit_au::graph::GraphError| AuditError::Evidence(e.to_string());
    let engine = report.engine.clone();
    // The as-of date, not the clock: the same inputs must give the same graph.
    let at = report
        .as_of
        .and_time(NaiveTime::MIN)
        .and_local_timezone(Utc)
        .single();
    let at = at.ok_or_else(|| AuditError::Evidence("as-of date out of range".into()))?;
    let mut graph = EvidenceGraph::new();

    let requirement = graph
        .add_node(EvidenceNode::Requirement(Requirement {
            requirement_id: format!("{}@{}", report.policy_id, report.policy_version),
            title: "Spending uses only approved post-quantum cryptography".into(),
            rationale: None,
            source: Some(format!("sha384:{}", sha384_hex(policy))),
            status: "active".into(),
            related_decisions: vec![],
            imported_at: at,
        }))
        .map_err(failed)?;

    let mut decisions = std::collections::BTreeMap::new();
    for asset in &report.assets {
        let verdict = asset.assessment.verdict;
        // "Not assessed" is the absence of a decision, so its costs stay visibly unlinked.
        let edge = match verdict {
            Verdict::Compliant => EdgeType::SatisfiesConstraint,
            Verdict::NonCompliant => EdgeType::ValidatedAs, // "has a validation issue"
            Verdict::NotApplicable => EdgeType::RegisteredUnder,
            Verdict::Unassessed => continue,
        };
        let id = graph
            .add_node(EvidenceNode::Decision(Decision {
                decision_id: format!("pqc:{}:{}", asset.id, verdict.as_str()),
                subject: asset.id.clone(),
                rationale: serde_json::to_string(&asset.assessment)?,
                decided_by: engine.clone(),
                decided_at: at,
                related_requirements: vec![requirement.clone()],
            }))
            .map_err(failed)?;
        graph
            .add_edge(id.clone(), requirement.clone(), edge)
            .map_err(failed)?;
        decisions.insert(asset.id.as_str(), id);
    }

    let feed_hash = sha384_hex(feed);
    for charge in &report.charges {
        let decision = charge.asset.as_deref().and_then(|a| decisions.get(a));
        let cost = graph
            .add_node(EvidenceNode::Cost(Cost {
                cost_id: format!("focus:{feed_hash}:{}", charge.line),
                subject: format!("{} / {}", charge.provider, charge.service),
                amount: charge.billed.to_string(),
                currency: charge.currency.clone(),
                recorded_by: engine.clone(),
                recorded_at: at,
                related_decision: decision.cloned(),
            }))
            .map_err(failed)?;
        if let Some(decision) = decision {
            graph
                .add_edge(cost, decision.clone(), EdgeType::ClassifiedAs)
                .map_err(failed)?;
        }
    }
    Ok(graph)
}
