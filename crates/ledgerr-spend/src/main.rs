use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use ledgerr_spend::{
    audit_dir, read_azure_csv, read_export, read_focus_jsonl, status, FeedStore, RecordOutcome,
    StatusRequest, UsageRecord,
};

/// What did we spend, on whose behalf, and was it compliant?
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Where the feed, the records and the KPI history live. Default: ~/.local/share/ledgrrr/audit
    #[arg(long, global = true, env = "LEDGRRR_AUDIT_DIR")]
    dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// Microsoft Cost Management FOCUS export.
    AzureCsv,
    /// One FOCUS row per line.
    FocusJsonl,
}

#[derive(Subcommand)]
enum Command {
    /// Store an export, replacing the billing months it covers.
    Import {
        #[arg(long)]
        format: Format,
        /// Accept that a stored month loses charges. Refused otherwise.
        #[arg(long)]
        allow_loss: bool,
        /// Every file of the export: a month spread over two imports keeps only the second.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Store one priced usage record of our own product (JSON).
    Record { file: PathBuf },
    /// Judge the stored spending and track the KPIs.
    Status {
        #[arg(long)]
        register: PathBuf,
        /// Defaults to the built-in ASD ISM target policy.
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long)]
        kpis: Option<PathBuf>,
        #[arg(long)]
        as_of: NaiveDate,
        /// Also total by this tag.
        #[arg(long, value_name = "TAG")]
        group_by: Option<String>,
        #[arg(long)]
        json: bool,
        /// Do not store the KPIs in the history, for example to try out a register.
        #[arg(long)]
        dry_run: bool,
        /// Exit 2 unless every KPI is met and the audit is satisfied.
        #[arg(long)]
        require_met: bool,
    },
    /// Every recorded change of a KPI, oldest first.
    History {
        #[arg(long)]
        id: Option<String>,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()).into())
}

fn main() -> ExitCode {
    // clap exits 2 on bad usage; here 2 means "not met", so errors are 1.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    run(cli).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

fn run(cli: Cli) -> Result<ExitCode> {
    let store = FeedStore::new(audit_dir(cli.dir.as_deref()));
    match cli.command {
        Command::Import {
            format,
            allow_loss,
            files,
        } => {
            let files = files
                .iter()
                .map(|file| Ok((file.display().to_string(), read(file)?)))
                .collect::<Result<Vec<_>>>()?;
            let reader = match format {
                Format::AzureCsv => read_azure_csv,
                Format::FocusJsonl => read_focus_jsonl,
            };
            let summary = store.import(&read_export(&files, reader)?, allow_loss)?;
            println!(
                "{} rows: {} in new billing periods, {} in replaced ones",
                summary.rows, summary.added, summary.replaced
            );
            for p in &summary.periods {
                let money = |totals: &std::collections::BTreeMap<_, _>| {
                    let totals: Vec<String> =
                        totals.iter().map(|(c, v)| format!("{v} {c}")).collect();
                    if totals.is_empty() {
                        "nothing".into()
                    } else {
                        totals.join(", ")
                    }
                };
                println!(
                    "{} {} from {}: {} rows, {} (before: {} rows, {})",
                    p.provider,
                    p.billing_account,
                    p.billing_period_start,
                    p.rows_after,
                    money(&p.billed_after),
                    p.rows_before,
                    money(&p.billed_before),
                );
            }
        }
        Command::Record { file } => {
            let record: UsageRecord = serde_json::from_slice(&read(&file)?)
                .map_err(|e| format!("{}: {e}", file.display()))?;
            let outcome = match store.record(&record, Utc::now())? {
                RecordOutcome::Added => "added",
                RecordOutcome::Unchanged => "unchanged",
            };
            println!("{}: {outcome}", record.record_id);
        }
        Command::Status {
            register,
            policy,
            kpis,
            as_of,
            group_by,
            json,
            dry_run,
            require_met,
        } => {
            let policy = policy.as_deref().map(read).transpose()?;
            let kpis = kpis.as_deref().map(read).transpose()?;
            let report = status(
                &store,
                &StatusRequest {
                    register: &read(&register)?,
                    policy: policy.as_deref(),
                    kpis: kpis.as_deref(),
                    as_of,
                    now: Utc::now(),
                    dry_run,
                    group_by: group_by.as_deref(),
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.to_markdown(group_by.as_deref()));
            }
            if require_met && !report.all_met() {
                return Ok(ExitCode::from(2));
            }
        }
        Command::History { id } => {
            println!(
                "| As of | KPI | Status | Value | Target | Billed |\n|---|---|---|--:|--:|--:|"
            );
            for k in store.history(id.as_deref())? {
                println!(
                    "| {} | {} | {} | {} | {} | {} {} |",
                    k.as_of,
                    k.id,
                    k.status.as_str(),
                    k.value.map_or("n/a".into(), |v| v.to_string()),
                    k.target,
                    k.billed,
                    k.currency
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
