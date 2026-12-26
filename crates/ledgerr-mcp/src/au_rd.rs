//! Thin MCP handlers for AU R&D Tax Incentive (gh#516).
//!
//! Each function is a deserialize-call-serialize wrapper.
//! Domain logic lives entirely in ledger-core::au_rd.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{json, Value};

use ledger_core::au_rd::{
    income_year_bounds, ActivityType, AuRdActivity, AuRdCompliance, AuRdEligibility,
    AuRdExpenditure, AuRdOffset, CompanyTaxRate, Entitlement, ExpenditureCategory, OffsetInputs,
};
use ufo_types::{iso::Lei, satisfies::Satisfies};

#[allow(clippy::too_many_arguments)] // mirrors the flat MCP arguments
pub fn handle_au_rd_check_eligibility(
    lei: &str,
    income_year: u16,
    activity_id: &str,
    activity_name: &str,
    has_hypothesis: bool,
    has_technical_uncertainty: bool,
    is_systematic: bool,
    is_core: bool,
) -> Value {
    let lei = match Lei::new(lei) {
        Ok(l) => l,
        Err(e) => return json!({ "error": e.to_string() }),
    };
    let (period_start, period_end) = match income_year_bounds(income_year) {
        Ok(bounds) => bounds,
        Err(e) => return json!({ "error": e.to_string() }),
    };
    let activity = AuRdActivity {
        lei,
        activity_id: activity_id.to_string(),
        activity_name: activity_name.to_string(),
        activity_type: if is_core {
            ActivityType::Core
        } else {
            ActivityType::Supporting
        },
        anzsic_code: String::new(),
        period_start,
        period_end,
        has_hypothesis,
        has_technical_uncertainty,
        is_systematic,
    };
    json!(activity.satisfies(&AuRdEligibility))
}

pub fn handle_au_rd_classify_expenditure(
    lei: &str,
    tx_id: &str,
    category: &str,
    amount_aud: &str,
    date: &str,
) -> Value {
    let date = match NaiveDate::parse_from_str(date, "%Y-%m-%d") {
        Ok(d) => d,
        Err(e) => return json!({ "error": format!("invalid date: {e}") }),
    };
    let lei = match Lei::new(lei) {
        Ok(l) => l,
        Err(e) => return json!({ "error": e.to_string() }),
    };
    let cat = match category {
        "contractor" => ExpenditureCategory::Contractor,
        "salary" => ExpenditureCategory::Salary,
        "feedstock" => ExpenditureCategory::Feedstock,
        "decline_in_value" => ExpenditureCategory::DeclineInValue,
        _ => ExpenditureCategory::Other,
    };
    let amount = match Decimal::from_str_exact(amount_aud) {
        Ok(a) => a,
        Err(e) => return json!({ "error": format!("invalid amount: {e}") }),
    };
    let exp = AuRdExpenditure {
        lei,
        tx_id: tx_id.to_string(),
        category: cat,
        amount,
        currency: ufo_types::iso::Currency::Aud,
        date,
        activity_id: String::new(),
    };
    json!({
        "result": exp.satisfies(&AuRdEligibility),
        "section_ref": cat.section_ref(),
        "directly_eligible": cat.is_directly_eligible(),
    })
}

pub fn handle_au_rd_calculate_offset(
    _lei: &str,
    income_year: u16,
    total_eligible_aud: &str,
    base_rate_entity: bool,
    is_refundable: bool,
    total_expenses_aud: Option<&str>,
    rsp_crc_aud: Option<&str>,
) -> Value {
    let amount = |field: &str, text: &str| {
        Decimal::from_str_exact(text)
            .map_err(|e| json!({ "error": format!("invalid {field}: {e}") }))
    };
    let inputs = || -> Result<OffsetInputs, Value> {
        let entitlement = if is_refundable {
            Entitlement::Refundable
        } else {
            let text = total_expenses_aud.ok_or_else(
                || json!({ "error": "total_expenses_aud is required when not refundable" }),
            )?;
            Entitlement::NonRefundable {
                total_expenses: amount("total_expenses_aud", text)?,
            }
        };
        Ok(OffsetInputs {
            income_year,
            company_tax_rate: if base_rate_entity {
                CompanyTaxRate::BaseRateEntity
            } else {
                CompanyTaxRate::Standard
            },
            entitlement,
            notional_deductions: amount("total_eligible_aud", total_eligible_aud)?,
            rsp_crc: amount("rsp_crc_aud", rsp_crc_aud.unwrap_or("0"))?,
        })
    };
    let inputs = match inputs() {
        Ok(i) => i,
        Err(e) => return e,
    };
    match AuRdOffset::calculate(&inputs) {
        Ok(offset) => {
            let compliance = offset.satisfies(&AuRdCompliance);
            json!({ "offset": offset, "compliance": compliance })
        }
        Err(e) => json!({ "error": e.to_string() }),
    }
}
