use std::path::PathBuf;
use std::process::ExitCode;

use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use ledgerr_supply::answer::{parts, LeadAt, PriceRange, StockAt, Supply, Tax};
#[cfg(feature = "inventory")]
use ledgerr_supply::inventory::unmatched;
use ledgerr_supply::inventory::Inventory;
use ledgerr_supply::record::{LeadFrom, Place};
use ledgerr_supply::{answer, supply_dir, Answer, Known, State, SupplyStore};

/// Do we have it, what does it cost, who sells it, and how sure are we?
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Where the records live. Default: ~/.local/share/ledgrrr/supply
    #[arg(long, global = true, env = "LEDGRRR_SUPPLY_DIR")]
    dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct Ask {
    /// Part keys. Default: every part that has a file.
    parts: Vec<String>,
    /// Default: today, UTC.
    #[arg(long)]
    as_of: Option<NaiveDate>,
    /// Older research counts as stale.
    #[arg(long, default_value_t = 90)]
    max_age_days: u32,
}

#[derive(Subcommand)]
enum Command {
    /// Store research: JSON lines, all or nothing.
    Submit {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// What is known, as a table.
    Report {
        #[command(flatten)]
        ask: Ask,
        /// Everything, with the evidence.
        #[arg(long)]
        json: bool,
    },
    /// What is not known: one line per part and question, tab separated.
    Gaps {
        #[command(flatten)]
        ask: Ask,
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

fn cell<T>(known: &Known<T>, show: impl Fn(&T) -> String) -> String {
    let mark = match known.state {
        State::Known => "",
        State::Stale => " (stale)",
        State::Estimate => " (estimate)",
        State::Unknown => "",
    };
    known
        .value
        .as_ref()
        .map_or("unknown".into(), |v| show(v) + mark)
        .replace('|', "/")
}

fn price(ranges: &[PriceRange]) -> String {
    let show = |r: &PriceRange| {
        let tax = match r.tax {
            Tax::Included => " incl. tax",
            Tax::Mixed => " tax mixed",
            Tax::Excluded | Tax::Unknown => "",
        };
        if r.low == r.high {
            format!("{} {}{tax}", r.currency, r.low)
        } else {
            format!("{} {} - {}{tax}", r.currency, r.low, r.high)
        }
    };
    ranges.iter().map(show).collect::<Vec<_>>().join("; ")
}

fn seller(supplier: &str, maker_part: Option<&str>) -> String {
    maker_part.map_or_else(|| supplier.into(), |p| format!("{supplier} ({p})"))
}

fn stock(all: &[StockAt]) -> String {
    let show = |s: &StockAt| {
        let who = seller(&s.supplier, s.maker_part.as_deref());
        format!("{who} {}", s.quantity)
    };
    all.iter().map(show).collect::<Vec<_>>().join("; ")
}

fn lead(all: &[LeadAt]) -> String {
    let show = |l: &LeadAt| {
        let t = &l.lead_time;
        let days = if t.min_days == t.max_days {
            t.min_days.to_string()
        } else {
            format!("{}-{}", t.min_days, t.max_days)
        };
        let from = match t.from {
            LeadFrom::Stock => "from stock",
            LeadFrom::Factory => "from the factory",
        };
        let who = seller(&l.supplier, l.maker_part.as_deref());
        format!("{who} {days} days {from}")
    };
    all.iter().map(show).collect::<Vec<_>>().join("; ")
}

fn place(p: &Place) -> String {
    let path = [&p.site, &p.zone, &p.bin];
    let path: Vec<&str> = path.into_iter().filter_map(|x| x.as_deref()).collect();
    let by = p.held_by.as_deref();
    path.join("/") + &by.map_or_else(String::new, |by| format!(" at {by}"))
}

fn owned(i: &Inventory, unit: &str) -> String {
    let least = if i.at_least { "at least " } else { "" };
    let places = i.places.iter().filter(|p| p.place.site.is_some());
    let places: Vec<String> = places
        .map(|p| format!("{} {}", place(&p.place), p.quantity))
        .collect();
    let mut text = format!("{least}{} {unit}", i.quantity);
    if !places.is_empty() {
        text += &format!(": {}", places.join("; "));
    }
    text += &i
        .last_verified
        .map_or(", not verified".into(), |on| format!(", verified {on}"));
    if !i.differences.is_empty() {
        text += ", sources differ";
    }
    if !i.replaced_counts.is_empty() {
        text += ", not what was counted";
    }
    text
}

fn row(a: &Answer) -> String {
    let unit = a.unit.as_deref().unwrap_or_default();
    format!(
        "| {} | {} | {} | {} | {} | {} | {} |",
        a.part.replace('|', "/"),
        cell(&a.inventory, |i| owned(i, unit)),
        cell(&a.price, |p| price(p)),
        cell(&a.moq, |m| format!("{m} {unit}")),
        cell(&a.suppliers, |s| {
            let kind = match s.supply {
                Supply::Commodity => "commodity",
                Supply::OneMaker => "one maker",
                Supply::OneSupplier => "one supplier",
                Supply::Undecided => "undecided",
            };
            format!("{} found, {kind}", s.found)
        }),
        cell(&a.stock, |s| stock(s)),
        cell(&a.lead_time, |l| lead(l)),
    )
}

fn ask(store: &SupplyStore, ask: Ask) -> Result<Vec<Answer>> {
    let records = store.records()?;
    let as_of = ask.as_of.unwrap_or_else(|| Utc::now().date_naive());
    let keys = if ask.parts.is_empty() {
        parts(&records)
    } else {
        ask.parts
    };
    Ok(keys
        .iter()
        .map(|part| answer(&records, part, as_of, ask.max_age_days))
        .collect::<std::result::Result<_, _>>()?)
}

fn run(cli: Cli) -> Result<()> {
    let store = SupplyStore::new(supply_dir(cli.dir.as_deref()));
    match cli.command {
        Command::Submit { files } => {
            let files = files
                .iter()
                .map(|f| {
                    let name = f.display().to_string();
                    let text = std::fs::read_to_string(f).map_err(|e| format!("{name}: {e}"))?;
                    Ok((name, text))
                })
                .collect::<Result<Vec<_>>>()?;
            let done = store.submit(&files, Utc::now().date_naive())?;
            println!("{} added, {} already on file", done.added, done.unchanged);
        }
        Command::Report { ask: a, json } => {
            let answers = ask(&store, a)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&answers)?);
            } else {
                println!("| Part | Inventory (we own) | Price per unit | MOQ | Suppliers | In stock (can order) | Lead time |");
                println!("|---|---|---|---|---|---|---|");
                for a in &answers {
                    println!("{}", row(a));
                }
            }
        }
        Command::Gaps { ask: a } => {
            #[cfg(feature = "inventory")]
            if a.parts.is_empty() {
                let as_of = a.as_of.unwrap_or_else(|| Utc::now().date_naive());
                for (system, item) in unmatched(&store.records()?, as_of) {
                    println!("{item} in {system}\twhich_part");
                }
            }
            for a in ask(&store, a)? {
                for field in &a.unknown {
                    println!("{}\t{}", a.part, field.as_str());
                }
                #[cfg(feature = "inventory")]
                let Some(i) = &a.inventory.value
                else {
                    continue;
                };
                #[cfg(feature = "inventory")]
                for (open, what) in [
                    (i.places.iter().any(|p| p.place.site.is_none()), "place"),
                    (i.last_verified.is_none(), "never_verified"),
                    (!i.differences.is_empty(), "sources_differ"),
                    (!i.partly_recounted.is_empty(), "partly_recounted"),
                    (!i.replaced_counts.is_empty(), "count_replaced"),
                ] {
                    if open {
                        println!("{}\tinventory_{what}", a.part);
                    }
                }
            }
        }
    }
    Ok(())
}
