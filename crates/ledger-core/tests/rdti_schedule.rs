//! Behaviour of the RDTI schedule transform over synthetic fixtures.
use ledger_core::au_rdti_schedule::{build_schedule, ScheduleError, ScheduleInputs};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const EXPENSES: &str = include_str!("fixtures/rdti/expenses.csv");
const TIMESHEETS: &str = include_str!("fixtures/rdti/timesheets.csv");
const ACTIVITIES: &str = include_str!("fixtures/rdti/activities.json");
const CONFIG: &str = include_str!("fixtures/rdti/config.json");

fn inputs() -> ScheduleInputs<'static> {
    ScheduleInputs {
        expenses_csv: EXPENSES,
        timesheets_csv: TIMESHEETS,
        activities_json: ACTIVITIES,
        config_json: CONFIG,
    }
}

#[test]
fn reconciles_line_by_line_and_in_total() {
    let s = build_schedule(&inputs()).expect("fixtures are valid");
    for line in &s.lines {
        assert_eq!(
            line.included + line.excluded,
            line.amount,
            "{}",
            line.line_id
        );
        let split: Decimal = line.activities.iter().map(|a| a.amount).sum();
        assert_eq!(split, line.included, "{}", line.line_id);
    }
    assert_eq!(s.reconciliation.control_total, dec!(36700));
    assert_eq!(
        s.reconciliation.included + s.reconciliation.excluded,
        s.reconciliation.control_total
    );
}

#[test]
fn maps_to_schedule_items() {
    let s = build_schedule(&inputs()).expect("fixtures are valid");
    let item = |n: u8| s.part_a.get(&n).copied().unwrap_or_default();
    assert_eq!(item(2), dec!(8000)); // contractor
    assert_eq!(item(3), dec!(5000)); // staff-a: 60 of 120 hours
    assert_eq!(item(4), dec!(4500)); // cloud less credit
    assert_eq!(item(6), dec!(2000)); // associate, paid: 30 of 90 hours
    assert_eq!(item(7), dec!(2400)); // 80% of decline in value
    assert_eq!(s.total_notional_deductions, dec!(21900));
    assert_eq!(s.offset.estimated_offset, dec!(9526.50));
    assert!(s.threshold_met);
    assert_eq!(s.associate_unpaid, dec!(4000));
    assert_eq!(s.registration_due.to_string(), "2028-04-30");
}

fn error_with(expenses: &str) -> ScheduleError {
    let mut i = inputs();
    let owned: &'static str = Box::leak(expenses.to_owned().into_boxed_str());
    i.expenses_csv = owned;
    build_schedule(&i).expect_err("should be rejected")
}

#[test]
fn rejects_data_that_would_not_reconcile() {
    let missing_line = EXPENSES
        .lines()
        .filter(|l| !l.starts_with("E5"))
        .collect::<Vec<_>>();
    assert!(matches!(
        error_with(&missing_line.join("\n")),
        ScheduleError::ControlTotal { .. }
    ));
    assert!(matches!(
        error_with(&EXPENSES.replace("E5,", "E4,")),
        ScheduleError::Line { .. }
    ));
    for (from, to) in [
        ("direct,,SUP-1", "direct,,NOPE"),      // unknown activity
        ("2026-10-02", "2026-06-30"),           // outside the income year
        ("percent,80", "percent,120"),          // impossible percentage
        ("internal administration", ""),        // exclusion without a reason
        ("hours,,,staff-a", "hours,,,staff-z"), // no timesheet
    ] {
        assert!(
            matches!(
                error_with(&EXPENSES.replace(from, to)),
                ScheduleError::Line { .. }
            ),
            "{from} -> {to}"
        );
    }
}
