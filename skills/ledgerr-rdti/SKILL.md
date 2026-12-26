---
name: ledgerr-rdti
description: Use this skill to prepare an Australian R&D Tax Incentive (RDTI) registration and tax schedule from ledger exports and timesheets - apportioning expenses, reconciling to the ledger, estimating the offset and handing figures to the accountant.
---

# ledgerr-rdti

Produces working papers. It does not register, lodge or decide eligibility; a person does, with the accountant.

**This repository is public. Never commit real inputs or outputs.** Keep them in a private directory.

## Procedure

1. **Describe activities** in `activities.json`: one entry per core activity and per supporting activity (`supports` names its core). Write the hypothesis, experiment, observations and conclusions down as the work happens [B1].
2. **Record time** in `timesheets.csv`, including non-R&D time (`non_rd`), so shares have a denominator [A2].
3. **Export expenses** from the ledger and annotate each line into `expenses.csv`. Keep every line of the exported accounts, claimed or not.
4. **Set `config.json`**, taking `control_total` from the ledger report itself, not from the CSV.
5. **Run** `just rdti-schedule <dir> > schedule.json`. Fix every error; none are warnings.
6. **Register** the activities with the Department (AusIndustry) at incentives.business.gov.au within 10 months of the income year end; 30 April for a June year end. Late applications need an extension request [B2].
7. **Hand over** `schedule.json` to the accountant, who completes the R&D tax incentive schedule and lodges it with the company tax return [A3]. The schedule needs the registration number.

## Inputs

See `crates/ledger-core/tests/fixtures/rdti/` for a synthetic example of all four files.

| `expenses.csv` column | Values |
|---|---|
| `line_id`, `date`, `description` | unique id; `YYYY-MM-DD` |
| `amount_ex_gst` | GST-exclusive where GST credits are claimed; credits negative |
| `kind` | `rsp`, `contractor`, `salary`, `other`, `feedstock`, `decline_in_value`, `crc` |
| `basis` | `direct`, `percent` (needs `percent`, `note`), `hours` (needs `person`), `excluded` (needs `note`) |
| `activity_id` | for `direct` and `percent` |
| `paid_to_associate`, `paid_date` | associates include people and entities related to the company; confirm with the accountant |
| `note` | evidence for the apportionment or the reason for exclusion |

`timesheets.csv`: `date,person,category,hours`; `category` is an `activity_id` or `non_rd`.

`config.json`: `income_year` (year the June ends), `base_rate_entity`, `aggregated_turnover` (including connected entities and affiliates), `exempt_entity_controlled`, `total_expenses`, `control_total`.

## Method

- **Reconciliation:** each line has `included + excluded = amount`; the lines must sum to `control_total` or the run fails.
- **Hours basis:** one R&D share per person over the whole income year. Run it only when the year's timesheets are complete; part-year runs are estimates.
- **Associates:** counted only when paid, and reported at Part A item 6 [A2][A4]. Unpaid amounts appear as `associate_unpaid`.
- **Threshold:** below $20,000 of notional deductions only RSP and CRC amounts attract the offset [B1][A3].
- **Offset** [A1]: refundable (turnover under $20m, no exempt-entity control) is the company rate plus 18.5 points. Otherwise company rate plus 8.5 points up to 2% R&D intensity and 16.5 above. Above $150m, the company rate only.
- **Company rate:** 25% for a base rate entity, else 30% [A4]. Supplied, not inferred.

One review query for the lines:

```sh
jq -r '.lines[] | [.line_id,.date,.kind,.amount,.included,.excluded,.schedule_item,([.activities[].activity_id]|join("+")),.reason] | @csv' schedule.json
```

## Limits

- Out of scope: a Xero export adapter. Expense lines are annotated by hand; an adapter needs a sample of the organisation's own Account Transactions export to build and test against.
- Income years 2022 to 2028 only; standard 30 June year ends only.
- Changes announced for 1 July 2028 (including ending offsets for supporting activities) were not law when written [A5].
- The eligibility screen checks self-declared flags. It does not test the s.355-25(2) exclusions; check them, including software built for internal administration.
- Not computed: feedstock, recoupment and balancing adjustments (Part B), associate carry-forward (Part C), foreign-owned columns, overseas findings, expenditure not at risk (s.355-405), decline in value itself (supply the figure).
- Schedule item numbers and labels were read from the 2023-24 and 2024-25 schedules [A3][A4]. Check them against the schedule for the year being lodged [A6].

## Sources (read 27 December 2026)

- [A1] ATO, Rates of R&D tax incentive offset: https://www.ato.gov.au/businesses-and-organisations/income-deductions-and-concessions/incentives-and-concessions/research-and-development-tax-incentive/r-d-tax-incentive-rates-and-entitlements/rates-of-r-d-tax-incentive-offset
- [A2] ATO, Expenditure you can claim: https://www.ato.gov.au/businesses-and-organisations/income-deductions-and-concessions/incentives-and-concessions/research-and-development-tax-incentive/amounts-you-can-claim/expenditure-you-can-claim
- [A3] ATO, R&D tax incentive schedule (2024-25): https://www.ato.gov.au/api/public/content/0-3aecc6a6-76b2-4302-b00c-a2d8e6443fb2
- [A4] ATO, R&D tax incentive schedule (2023-24): https://www.ato.gov.au/api/public/content/0-6e6766dc-0ba0-48fe-87f1-c542fd8a5a36
- [A5] ATO, Better targeting the R&D tax incentive: https://www.ato.gov.au/about-ato/new-legislation/in-detail/businesses/tax-reform-better-targeting-the-research-and-development-tax-incentive
- [A6] ATO, Schedule instructions 2026: https://www.ato.gov.au/forms-and-instructions/research-and-development-tax-incentive-schedule-2026-instructions/instructions-to-complete-the-rd-tax-incentive-schedule-2026
- [B1] business.gov.au, Eligibility: https://business.gov.au/grants-and-programs/research-and-development-tax-incentive/check-if-you-are-eligible-for-the-randd-tax-incentive
- [B2] business.gov.au, Apply to register: https://business.gov.au/grants-and-programs/research-and-development-tax-incentive/apply-to-register-with-the-randd-tax-incentive
- [L1] ITAA 1997 Div 355 (section headings confirmed): https://www.legislation.gov.au/C2004A05138/2026-08-27/2026-08-27/text/original/epub/OEBPS/document_7/document_7.html
