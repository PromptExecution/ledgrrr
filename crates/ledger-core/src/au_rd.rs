//! AU R&D Tax Incentive types and constraint satisfaction.
//!
//! Implements ITAA 1997 Division 355 (R&D Tax Incentive):
//! - s.355-25 / s.355-30: core and supporting R&D activities
//! - s.355-100: entitlement to the tax offset
//! - s.355-205: notional deductions for R&D expenditure
//! - s.355-305: notional deductions for decline in value
//!
//! Each type implements `Satisfies<AuRdEligibility>` from `ufo-types`,
//! producing evidence-bearing `SatisfiesResult` values suitable for
//! ATO self-assessment and audit documentation.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use ufo_types::{
    iso::{Currency, Lei},
    satisfies::{Constraint, Disposition, NodeId, Satisfies, SatisfiesResult},
    stereotype::UfoStereotype,
};

// ─── Constraint markers ────────────────────────────────────────────────────

/// Constraint: ITAA 1997 ss.355-25 and 355-30 activity eligibility.
///
/// Screens for a systematic, hypothesis-driven progression of work and, for
/// core activities, an outcome that cannot be known in advance. A screen over
/// self-declared flags, not a determination; s.355-25(2) exclusions are not tested.
pub struct AuRdEligibility;
impl Constraint for AuRdEligibility {}

/// Constraint: AuRdOffset self-assessment completeness.
pub struct AuRdCompliance;
impl Constraint for AuRdCompliance {}

// ─── Activity ──────────────────────────────────────────────────────────────

/// Type of R&D activity under Division 355.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityType {
    /// Core R&D: hypothesis-driven experiment with technical uncertainty (s.355-25).
    Core,
    /// Supporting R&D: directly supports a Core activity (s.355-30).
    Supporting,
}

/// An R&D activity registered (or eligible to be registered) with AusIndustry.
///
/// UFO stereotype: `Kind` (the activity is an independent sortable entity).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuRdActivity {
    /// ISO 17442 LEI of the R&D entity conducting the activity.
    pub lei: Lei,
    /// Internal unique identifier for this activity.
    pub activity_id: String,
    /// Human-readable description submitted to AusIndustry.
    pub activity_name: String,
    /// Core or Supporting classification.
    pub activity_type: ActivityType,
    /// ANZSIC 2006 industry code of the conducting entity.
    pub anzsic_code: String,
    /// Start of the R&D income year this activity covers.
    pub period_start: NaiveDate,
    /// End of the R&D income year.
    pub period_end: NaiveDate,
    /// Whether the experiment had a documented hypothesis prior to commencement.
    pub has_hypothesis: bool,
    /// Whether the outcome was uncertain at the time of commencement.
    pub has_technical_uncertainty: bool,
    /// Whether a systematic investigative process was followed.
    pub is_systematic: bool,
}

impl AuRdActivity {
    fn evidence_node(&self) -> NodeId {
        let hash = blake3::hash(format!("{}:{}", self.lei, self.activity_id).as_bytes())
            .to_hex()
            .to_string();
        NodeId::new(format!("rnd:{hash}"))
    }
}

impl Satisfies<AuRdEligibility> for AuRdActivity {
    fn satisfies(&self, _constraint: &AuRdEligibility) -> SatisfiesResult {
        let node = self.evidence_node();

        // s.355-25(1): must be systematic + hypothesis-driven
        if !self.is_systematic || !self.has_hypothesis {
            return SatisfiesResult {
                disposition: Disposition::Violated {
                    reason: format!(
                        "Activity '{}' does not satisfy s.355-25(1): \
                         systematic={}, has_hypothesis={}",
                        self.activity_id, self.is_systematic, self.has_hypothesis
                    ),
                },
                confidence: 0.0,
                evidence_nodes: vec![node],
                ufo_category: UfoStereotype::Mode("AuRdActivity".into()),
            };
        }

        // s.355-25(1)(a): outcome not knowable in advance (core only)
        if self.activity_type == ActivityType::Core && !self.has_technical_uncertainty {
            return SatisfiesResult {
                disposition: Disposition::Violated {
                    reason: format!(
                        "Core activity '{}' does not satisfy s.355-25(1)(a): \
                         technical uncertainty not established",
                        self.activity_id
                    ),
                },
                confidence: 0.0,
                evidence_nodes: vec![node],
                ufo_category: UfoStereotype::Mode("AuRdActivity".into()),
            };
        }

        let confidence = match self.activity_type {
            ActivityType::Core => 0.92,
            ActivityType::Supporting => 0.80,
        };

        SatisfiesResult {
            disposition: Disposition::Satisfied,
            confidence,
            evidence_nodes: vec![node],
            ufo_category: UfoStereotype::Relator("AuRdActivity".into()),
        }
    }
}

// ─── Expenditure ──────────────────────────────────────────────────────────

/// Category of R&D expenditure (ITAA 1997 ss.355-205 and 355-305).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpenditureCategory {
    /// Contractor/consultant fees.
    Contractor,
    /// Salary & wages for R&D staff.
    Salary,
    /// Feedstock (materials consumed in the R&D process).
    Feedstock,
    /// Decline in value of R&D equipment.
    DeclineInValue,
    /// Other expenditure directly incurred on R&D activities.
    Other,
}

impl ExpenditureCategory {
    /// Whether this category is directly eligible without further apportionment.
    pub fn is_directly_eligible(self) -> bool {
        !matches!(self, ExpenditureCategory::Other)
    }

    /// ITAA 1997 section reference for this expenditure type.
    pub fn section_ref(self) -> &'static str {
        match self {
            ExpenditureCategory::Contractor
            | ExpenditureCategory::Salary
            | ExpenditureCategory::Feedstock => "s.355-205",
            ExpenditureCategory::DeclineInValue => "s.355-305",
            ExpenditureCategory::Other => "s.355-205 (apportionment required)",
        }
    }
}

/// A single R&D expenditure item.
///
/// UFO stereotype: `Event` (a discrete financial transaction).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuRdExpenditure {
    /// Entity making the expenditure.
    pub lei: Lei,
    /// Transaction identifier from the ledger.
    pub tx_id: String,
    /// Expenditure category under s.355-305.
    pub category: ExpenditureCategory,
    /// Amount of the expenditure.
    pub amount: Decimal,
    /// Currency of the transaction.
    pub currency: Currency,
    /// Date the expenditure was incurred.
    pub date: NaiveDate,
    /// Link to the AuRdActivity this expenditure relates to.
    pub activity_id: String,
}

impl AuRdExpenditure {
    fn evidence_node(&self) -> NodeId {
        let hash = blake3::hash(format!("{}:{}", self.lei, self.tx_id).as_bytes())
            .to_hex()
            .to_string();
        NodeId::new(format!("tx:{hash}"))
    }
}

impl Satisfies<AuRdEligibility> for AuRdExpenditure {
    fn satisfies(&self, _constraint: &AuRdEligibility) -> SatisfiesResult {
        let node = self.evidence_node();

        if self.amount <= Decimal::ZERO {
            return SatisfiesResult {
                disposition: Disposition::Violated {
                    reason: format!(
                        "Expenditure {} has non-positive amount: {}",
                        self.tx_id, self.amount
                    ),
                },
                confidence: 0.0,
                evidence_nodes: vec![node],
                ufo_category: UfoStereotype::Mode("AuRdExpenditure".into()),
            };
        }

        let confidence = if self.category.is_directly_eligible() {
            0.95
        } else {
            0.60
        };

        SatisfiesResult {
            disposition: Disposition::Satisfied,
            confidence,
            evidence_nodes: vec![node],
            ufo_category: UfoStereotype::Relator("AuRdExpenditure".into()),
        }
    }
}

// ─── Offset ────────────────────────────────────────────────────────────────

/// First and last income years (named by the June they end in) whose rates are
/// encoded. Reform announced for 1 July 2028 was not law at authoring time.
pub const SUPPORTED_INCOME_YEARS: std::ops::RangeInclusive<u16> = 2022..=2028;

/// Minimum notional deductions for anything other than RSP and CRC amounts.
pub fn minimum_notional_deductions() -> Decimal {
    Decimal::new(20_000, 0)
}

/// Aggregated turnover at or above which the offset is non-refundable.
pub fn refundable_turnover_limit() -> Decimal {
    Decimal::new(20_000_000, 0)
}

fn expenditure_cap() -> Decimal {
    Decimal::new(150_000_000, 0)
}

/// Errors from offset calculation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuRdError {
    #[error("income year {0} is not supported (rates encoded for 2022 to 2028)")]
    UnsupportedIncomeYear(u16),
    #[error("{0} must not be negative")]
    Negative(&'static str),
    #[error("total expenses must be positive to compute R&D intensity")]
    NoTotalExpenses,
    #[error("amount out of range")]
    Overflow,
}

/// Start and end dates of a standard (1 July to 30 June) income year.
pub fn income_year_bounds(income_year: u16) -> Result<(NaiveDate, NaiveDate), AuRdError> {
    let err = AuRdError::UnsupportedIncomeYear(income_year);
    if !SUPPORTED_INCOME_YEARS.contains(&income_year) {
        return Err(err);
    }
    let year = i32::from(income_year);
    match (
        NaiveDate::from_ymd_opt(year - 1, 7, 1),
        NaiveDate::from_ymd_opt(year, 6, 30),
    ) {
        (Some(start), Some(end)) => Ok((start, end)),
        _ => Err(err),
    }
}

/// Company tax rate that applies to the entity. An input, never inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanyTaxRate {
    BaseRateEntity,
    Standard,
}

impl CompanyTaxRate {
    pub fn rate(self) -> Decimal {
        match self {
            CompanyTaxRate::BaseRateEntity => Decimal::new(25, 2),
            CompanyTaxRate::Standard => Decimal::new(30, 2),
        }
    }
}

/// Which offset the entity is entitled to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entitlement {
    /// Aggregated turnover under $20m and no exempt-entity control.
    Refundable,
    /// Otherwise; the premium depends on R&D intensity.
    NonRefundable { total_expenses: Decimal },
}

/// Inputs to [`AuRdOffset::calculate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OffsetInputs {
    pub income_year: u16,
    pub company_tax_rate: CompanyTaxRate,
    pub entitlement: Entitlement,
    /// Total notional deductions (schedule label Z).
    pub notional_deductions: Decimal,
    /// The part of the total that is RSP expenditure or CRC contributions.
    pub rsp_crc: Decimal,
}

/// A slice of notional deductions and the rate applied to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetTier {
    pub amount: Decimal,
    pub rate: Decimal,
    pub offset: Decimal,
}

/// AU R&D Tax Incentive offset (s.355-100).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuRdOffset {
    pub income_year: u16,
    /// Total notional deductions.
    pub total_eligible: Decimal,
    /// Deductions that attract the offset after the $20,000 threshold.
    pub claimable: Decimal,
    pub tiers: Vec<OffsetTier>,
    pub estimated_offset: Decimal,
    /// Offset less the ordinary deduction forgone at the company tax rate.
    pub effective_benefit: Decimal,
    pub is_refundable: bool,
    /// Notional deductions over total expenses; non-refundable only.
    pub rd_intensity: Option<Decimal>,
}

impl AuRdOffset {
    pub fn calculate(inputs: &OffsetInputs) -> Result<Self, AuRdError> {
        income_year_bounds(inputs.income_year)?;
        let total = inputs.notional_deductions;
        if total < Decimal::ZERO {
            return Err(AuRdError::Negative("notional deductions"));
        }
        if inputs.rsp_crc < Decimal::ZERO {
            return Err(AuRdError::Negative("RSP and CRC amount"));
        }
        let claimable = if total >= minimum_notional_deductions() {
            total
        } else {
            inputs.rsp_crc.min(total)
        };
        let company = inputs.company_tax_rate.rate();
        let capped = claimable.min(expenditure_cap());
        // (amount, premium over the company rate)
        let (mut slices, rd_intensity) = match inputs.entitlement {
            Entitlement::Refundable => (vec![(capped, Decimal::new(185, 3))], None),
            Entitlement::NonRefundable { total_expenses } => {
                if total_expenses <= Decimal::ZERO {
                    return Err(AuRdError::NoTotalExpenses);
                }
                let two_percent = total_expenses
                    .checked_mul(Decimal::new(2, 2))
                    .ok_or(AuRdError::Overflow)?;
                let low = capped.min(two_percent);
                let intensity = total
                    .checked_div(total_expenses)
                    .ok_or(AuRdError::Overflow)?;
                (
                    vec![
                        (low, Decimal::new(85, 3)),
                        (capped - low, Decimal::new(165, 3)),
                    ],
                    Some(intensity.round_dp(6).normalize()),
                )
            }
        };
        slices.push((claimable - capped, Decimal::ZERO));

        let mut tiers = Vec::new();
        let mut estimated_offset = Decimal::ZERO;
        for (amount, premium) in slices.into_iter().filter(|(a, _)| *a > Decimal::ZERO) {
            let rate = company + premium;
            let offset = amount
                .checked_mul(rate)
                .ok_or(AuRdError::Overflow)?
                .round_dp(2);
            estimated_offset += offset;
            tiers.push(OffsetTier {
                amount,
                rate,
                offset,
            });
        }
        let forgone = claimable
            .checked_mul(company)
            .ok_or(AuRdError::Overflow)?
            .round_dp(2);
        Ok(Self {
            income_year: inputs.income_year,
            total_eligible: total,
            claimable,
            tiers,
            estimated_offset,
            effective_benefit: estimated_offset - forgone,
            is_refundable: inputs.entitlement == Entitlement::Refundable,
            rd_intensity,
        })
    }
}

impl Satisfies<AuRdCompliance> for AuRdOffset {
    fn satisfies(&self, _constraint: &AuRdCompliance) -> SatisfiesResult {
        if self.claimable <= Decimal::ZERO {
            return SatisfiesResult::violated("No claimable notional deductions");
        }
        if self.estimated_offset != self.tiers.iter().map(|t| t.offset).sum::<Decimal>() {
            return SatisfiesResult::violated("estimated_offset inconsistent with its tiers");
        }
        SatisfiesResult::satisfied(0.98, vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;

    fn test_lei() -> Lei {
        Lei::new("HWUPKR0MPOU8FGXBT394").unwrap_or_else(|_| {
            // Fallback: construct without validation for testing purposes
            Lei::new("HWUPKR0MPOU8FGXBT394").expect("test lei")
        })
    }

    fn core_activity() -> AuRdActivity {
        AuRdActivity {
            lei: test_lei(),
            activity_id: "ACT-001".to_string(),
            activity_name: "ML inference cost optimisation experiments".to_string(),
            activity_type: ActivityType::Core,
            anzsic_code: "7000".to_string(),
            period_start: NaiveDate::from_ymd_opt(2024, 7, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2025, 6, 30).unwrap(),
            has_hypothesis: true,
            has_technical_uncertainty: true,
            is_systematic: true,
        }
    }

    #[test]
    fn core_activity_satisfies_eligibility() {
        let activity = core_activity();
        let result = activity.satisfies(&AuRdEligibility);
        assert!(
            result.disposition.is_satisfied(),
            "Expected satisfied: {:?}",
            result.disposition
        );
        assert!(result.confidence >= 0.9);
    }

    #[test]
    fn core_activity_no_uncertainty_violated() {
        let mut activity = core_activity();
        activity.has_technical_uncertainty = false;
        let result = activity.satisfies(&AuRdEligibility);
        assert!(!result.disposition.is_satisfied());
        assert!(matches!(result.disposition, Disposition::Violated { .. }));
    }

    #[test]
    fn supporting_activity_no_uncertainty_ok() {
        let mut activity = core_activity();
        activity.activity_type = ActivityType::Supporting;
        activity.has_technical_uncertainty = false;
        let result = activity.satisfies(&AuRdEligibility);
        // Supporting activities don't require technical uncertainty
        assert!(result.disposition.is_satisfied());
    }

    #[test]
    fn expenditure_contractor_eligible() {
        let exp = AuRdExpenditure {
            lei: test_lei(),
            tx_id: "TX-001".to_string(),
            category: ExpenditureCategory::Contractor,
            amount: dec!(120_000),
            currency: Currency::Aud,
            date: NaiveDate::from_ymd_opt(2024, 10, 15).unwrap(),
            activity_id: "ACT-001".to_string(),
        };
        let result = exp.satisfies(&AuRdEligibility);
        assert!(result.disposition.is_satisfied());
        assert!(result.confidence >= 0.9);
    }

    fn inputs(z: Decimal, entitlement: Entitlement) -> OffsetInputs {
        OffsetInputs {
            income_year: 2027,
            company_tax_rate: CompanyTaxRate::BaseRateEntity,
            entitlement,
            notional_deductions: z,
            rsp_crc: Decimal::ZERO,
        }
    }

    fn calc(i: OffsetInputs) -> AuRdOffset {
        AuRdOffset::calculate(&i).expect("valid inputs")
    }

    #[test]
    fn refundable_is_tax_rate_plus_18_5() {
        let base = calc(inputs(dec!(200_000), Entitlement::Refundable));
        assert_eq!(base.estimated_offset, dec!(87_000)); // 43.5%
        assert_eq!(base.effective_benefit, dec!(37_000));
        assert!(base.satisfies(&AuRdCompliance).disposition.is_satisfied());
        let mut i = inputs(dec!(200_000), Entitlement::Refundable);
        i.company_tax_rate = CompanyTaxRate::Standard;
        assert_eq!(calc(i).estimated_offset, dec!(97_000)); // 48.5%
    }

    #[test]
    fn non_refundable_splits_at_two_percent_intensity() {
        // V = 10m, so 2% = 200k at 33.5% and the remaining 100k at 41.5%.
        let o = calc(inputs(
            dec!(300_000),
            Entitlement::NonRefundable {
                total_expenses: dec!(10_000_000),
            },
        ));
        assert_eq!(o.estimated_offset, dec!(67_000) + dec!(41_500));
        assert_eq!(o.rd_intensity, Some(dec!(0.03)));
    }

    #[test]
    fn excess_over_150m_gets_company_rate_only() {
        let o = calc(inputs(dec!(160_000_000), Entitlement::Refundable));
        assert_eq!(o.estimated_offset, dec!(65_250_000) + dec!(2_500_000));
    }

    #[test]
    fn below_20k_only_rsp_and_crc_count() {
        let mut i = inputs(dec!(19_999.99), Entitlement::Refundable);
        assert_eq!(calc(i.clone()).estimated_offset, Decimal::ZERO);
        i.rsp_crc = dec!(1_000);
        assert_eq!(calc(i).estimated_offset, dec!(435));
        assert_eq!(
            calc(inputs(dec!(20_000), Entitlement::Refundable)).estimated_offset,
            dec!(8_700)
        );
    }

    #[test]
    fn unsupported_years_and_bad_amounts_are_errors() {
        for year in [2021, 2029] {
            let mut i = inputs(dec!(50_000), Entitlement::Refundable);
            i.income_year = year;
            assert_eq!(
                AuRdOffset::calculate(&i).unwrap_err(),
                AuRdError::UnsupportedIncomeYear(year)
            );
        }
        assert!(AuRdOffset::calculate(&inputs(dec!(-1), Entitlement::Refundable)).is_err());
        assert!(AuRdOffset::calculate(&inputs(
            dec!(50_000),
            Entitlement::NonRefundable {
                total_expenses: Decimal::ZERO
            }
        ))
        .is_err());
    }

    #[test]
    fn income_year_runs_july_to_june() {
        let (start, end) = income_year_bounds(2027).expect("supported");
        assert_eq!(start.to_string(), "2026-07-01");
        assert_eq!(end.to_string(), "2027-06-30");
    }

    #[test]
    fn expenditure_section_refs() {
        assert_eq!(ExpenditureCategory::Salary.section_ref(), "s.355-205");
        assert!(ExpenditureCategory::Contractor.is_directly_eligible());
        assert!(!ExpenditureCategory::Other.is_directly_eligible());
        assert_eq!(
            ExpenditureCategory::DeclineInValue.section_ref(),
            "s.355-305"
        );
    }
}
