use std::path::{Path, PathBuf};
use std::process::ExitCode;

use arc_kit_au::EvidenceStore;
use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};
use ledgerr_crypto_audit::{
    attest, audit, evidence, lockscan, read_feed, tags, Policy, Register, DEFAULT_POLICY,
};

/// Is our cloud spending post-quantum?
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Config {
    #[arg(long)]
    register: PathBuf,
    /// Defaults to the built-in ASD ISM target policy.
    #[arg(long)]
    policy: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Judge every charge; writes report.json, report.md, evidence.json and, signed, attestation.json/.sig.
    Audit {
        /// JSONL, one FOCUS row per line.
        #[arg(long)]
        feed: PathBuf,
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        as_of: NaiveDate,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long)]
        sign_key: Option<PathBuf>,
        /// Previous attestation.json, to chain to; its .sig must be beside it.
        #[arg(long, requires = "sign_key")]
        previous: Option<PathBuf>,
        /// Exit 2 unless every charge is compliant or not applicable.
        #[arg(long)]
        require_compliant: bool,
    },
    /// Create an ML-DSA-87 key and its .pub file.
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Check an attestation in an audit's out-dir against the original inputs.
    Verify {
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long)]
        feed: PathBuf,
        #[command(flatten)]
        config: Config,
        /// A public key you already trust.
        #[arg(long)]
        public_key: PathBuf,
        #[arg(long)]
        previous: Option<PathBuf>,
    },
    /// Print portable resource tags per asset.
    Tags {
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        as_of: NaiveDate,
    },
    /// List crates that can do quantum-vulnerable cryptography.
    ScanLock { lock: PathBuf },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()).into())
}

/// A statement and the `.sig` beside it.
fn read_signed(statement: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    Ok((read(statement)?, read(&statement.with_extension("sig"))?))
}

impl Config {
    /// Exact bytes of register and policy.
    fn read(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let policy = self
            .policy
            .as_deref()
            .map_or(Ok(DEFAULT_POLICY.to_vec()), read)?;
        Ok((read(&self.register)?, policy))
    }
}

fn main() -> ExitCode {
    // clap exits 2 on bad usage; here 2 means "not compliant", so errors are 1.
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
    run(cli.command).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

fn run(command: Command) -> Result<ExitCode> {
    match command {
        Command::Audit {
            feed,
            config,
            as_of,
            out_dir,
            sign_key,
            previous,
            require_compliant,
        } => {
            let feed = read(&feed)?;
            let (register, policy) = config.read()?;
            let charges = read_feed(&feed)?;
            let report = audit(
                &charges,
                &Register::load(&register)?,
                &Policy::load(&policy)?,
                as_of,
            )?;
            let report_bytes = serde_json::to_vec_pretty(&report)?;
            let markdown = report.to_markdown();
            let graph = evidence::build(&report, &feed, &policy)?;
            let key = sign_key.as_deref().map(attest::load_key).transpose()?;

            let out = |name: &str| out_dir.join(name);
            if out("attestation.json").exists() {
                return Err(format!(
                    "{} holds a signed audit; use a new --out-dir",
                    out_dir.display()
                )
                .into());
            }
            std::fs::create_dir_all(&out_dir)?;
            std::fs::write(out("report.json"), &report_bytes)?;
            std::fs::write(out("report.md"), &markdown)?;
            EvidenceStore::new(out("evidence.json")).save(&graph)?;
            if let Some(key) = key {
                let previous = previous.as_deref().map(read_signed).transpose()?;
                let subject = attest::Subject {
                    feed: &feed,
                    register: &register,
                    policy: &policy,
                    report: &report_bytes,
                    markdown: markdown.as_bytes(),
                    evidence: &read(&out("evidence.json"))?,
                    previous: previous.as_ref().map(|(s, sig)| (&s[..], &sig[..])),
                };
                let (statement, signature) = attest::attest(&key, subject, &report)?;
                std::fs::write(out("attestation.sig"), signature)?;
                std::fs::write(out("attestation.json"), statement)?;
            }
            println!("{}", report.headline);
            if require_compliant && !report.satisfied {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Keygen { out } => {
            println!("public key: {}", attest::keygen(&out)?.display());
        }
        Command::Verify {
            out_dir,
            feed,
            config,
            public_key,
            previous,
        } => {
            let (register, policy) = config.read()?;
            let previous = previous.as_deref().map(read_signed).transpose()?;
            let (statement, signature) = read_signed(&out_dir.join("attestation.json"))?;
            let (report, markdown) = (
                read(&out_dir.join("report.json"))?,
                read(&out_dir.join("report.md"))?,
            );
            let feed = read(&feed)?;
            let statement = attest::verify(
                &statement,
                &signature,
                &attest::parse_public_key(&String::from_utf8(read(&public_key)?)?)?,
                attest::Subject {
                    feed: &feed,
                    register: &register,
                    policy: &policy,
                    report: &report,
                    markdown: &markdown,
                    evidence: &read(&out_dir.join("evidence.json"))?,
                    previous: previous.as_ref().map(|(s, sig)| (&s[..], &sig[..])),
                },
            )?;
            // The signature says who signed; only a second run says the ruling follows from the inputs.
            let again = audit(
                &read_feed(&feed)?,
                &Register::load(&register)?,
                &Policy::load(&policy)?,
                statement.as_of.parse()?,
            )?;
            if again.engine != statement.engine {
                return Err(format!(
                    "signed by {}, this is {}: verify with the same version",
                    statement.engine, again.engine
                )
                .into());
            }
            if serde_json::to_vec_pretty(&again)? != report
                || again.to_markdown().as_bytes() != markdown
            {
                return Err("signed, but the report does not follow from the inputs".into());
            }
            println!(
                "verified: policy {} {}, as of {}",
                statement.policy_id, statement.policy_version, statement.as_of
            );
            // Verified is not compliant: say which one was signed.
            println!("{}", again.headline);
        }
        Command::Tags { config, as_of } => {
            let (register, policy) = config.read()?;
            let tags = tags(&Register::load(&register)?, &Policy::load(&policy)?, as_of);
            println!("{}", serde_json::to_string_pretty(&tags)?);
        }
        Command::ScanLock { lock } => {
            for f in lockscan::scan(&String::from_utf8(read(&lock)?)?)? {
                println!("{} {}: {}", f.krate, f.version, f.can_do);
            }
            println!("{}", lockscan::NOTE);
        }
    }
    Ok(ExitCode::SUCCESS)
}
