use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::{Duration, Utc};
use clap::{Args, Parser, Subcommand};
use ledgerr_spend_authority::{Mandates, Registry, Request, Snapshot};
use rust_decimal::Decimal;

/// Who may spend money on what, until when, up to how much.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// SQLite file with the grants of one tenant; made on first use.
    #[arg(long, env = "LEDGRRR_SPEND_REGISTRY")]
    registry: PathBuf,
    /// TOML file with what people approved.
    #[arg(long, env = "LEDGRRR_SPEND_MANDATES")]
    mandates: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct By {
    /// Who asks for this change; written to the log.
    #[arg(long, env = "USER")]
    by: String,
}

#[derive(Subcommand)]
enum Command {
    /// Give one holder access for one project. Prints the grant.
    Issue {
        project: String,
        holder: String,
        #[arg(long)]
        key_hash: String,
        #[arg(long)]
        minutes: u32,
        #[arg(long)]
        usd_per_day: Decimal,
        /// Repeat for several. Default: all models of the mandate.
        #[arg(long = "model")]
        models: Vec<String>,
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        by: By,
    },
    /// Let an active grant run for this long from now.
    Renew {
        id: String,
        #[arg(long)]
        minutes: u32,
        #[command(flatten)]
        by: By,
    },
    /// End a grant now.
    Revoke {
        id: String,
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        by: By,
    },
    /// Active grants, one JSON object per line.
    List,
    /// The log: every issue, renewal and revocation, one JSON object per line.
    Events {
        #[arg(long, default_value_t = 0)]
        after: i64,
    },
    /// What to enforce now, as one line of JSON that is valid for `--ttl-minutes`.
    Snapshot {
        #[arg(long, default_value_t = 15)]
        ttl_minutes: u32,
        /// Keep running: a new line within a second of any change, and at least every third of the lifetime.
        #[arg(long)]
        follow: bool,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn mandates(path: &PathBuf) -> Result<Mandates> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Mandates::load(&text)?)
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(value)?)?;
    Ok(out.flush()?)
}

fn run(cli: Cli) -> Result<()> {
    let mut registry = Registry::open(&cli.registry, mandates(&cli.mandates)?)?;
    let minutes = |n: u32| Duration::minutes(n.into());
    match cli.command {
        Command::Issue {
            project,
            holder,
            key_hash,
            minutes: life,
            usd_per_day,
            models,
            reason,
            by,
        } => {
            let request = Request {
                project,
                holder,
                key_hash,
                models,
                usd_per_day,
                lifetime: minutes(life),
                reason,
                issued_by: by.by,
            };
            print(&registry.issue(request, Utc::now())?)
        }
        Command::Renew {
            id,
            minutes: life,
            by,
        } => print(&registry.renew(&id, minutes(life), &by.by, Utc::now())?),
        Command::Revoke { id, reason, by } => {
            Ok(registry.revoke(&id, &by.by, &reason, Utc::now())?)
        }
        Command::List => registry.active(Utc::now())?.iter().try_for_each(print),
        Command::Events { after } => {
            registry
                .events(after)?
                .into_iter()
                .try_for_each(|(seq, at, event)| {
                    print(&serde_json::json!({"seq": seq, "at": at, "event": event}))
                })
        }
        Command::Snapshot {
            ttl_minutes,
            follow,
        } => {
            let ttl = minutes(ttl_minutes);
            let mut last: Option<Snapshot> = None;
            loop {
                // Read again each time: a mandate that was cut must reach the gateway too. Unreadable ends the stream, and
                // the gateway's copy then runs out.
                registry.set_mandates(mandates(&cli.mandates)?)?;
                let now = Utc::now();
                let next = registry.snapshot(ttl, now)?;
                let due = last.as_ref().is_none_or(|l| {
                    !l.same_access(&next) || l.seq != next.seq || now >= l.generated_at + ttl / 3
                });
                if due {
                    print(&next)?;
                    last = Some(next);
                }
                if !follow {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
}
