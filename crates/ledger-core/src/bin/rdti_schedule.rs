//! `rdti_schedule <dir>`: read expenses.csv, timesheets.csv, activities.json and
//! config.json from `<dir>` and print the RDTI schedule as JSON.

use std::{fs, path::PathBuf};

use anyhow::Context;
use ledger_core::au_rdti_schedule::{build_schedule, ScheduleInputs};

fn main() -> anyhow::Result<()> {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: rdti_schedule <input-dir>")?,
    );
    let read = |name: &str| {
        let path = dir.join(name);
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    let schedule = build_schedule(&ScheduleInputs {
        expenses_csv: &read("expenses.csv")?,
        timesheets_csv: &read("timesheets.csv")?,
        activities_json: &read("activities.json")?,
        config_json: &read("config.json")?,
    })?;
    println!("{}", serde_json::to_string_pretty(&schedule)?);
    Ok(())
}
