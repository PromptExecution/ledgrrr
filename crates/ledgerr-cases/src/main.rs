use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use clap::Parser;
use ledgerr_cases::{
    app, Backend, BackendConfig, BackendError, Config, Error, Gate, NoBackend, OpenTodo,
    PostgresStore, Result, SqliteStore, Store, Vikunja,
};

/// Takes tickets from agents over MCP at /mcp, and issues a case number once the ticket system has the ticket
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Loopback by default: there is no TLS here
    #[arg(long, env = "LEDGRRR_CASES_LISTEN", default_value = "127.0.0.1:8770")]
    listen: SocketAddr,
    #[arg(
        long,
        env = "LEDGRRR_CASES_CONFIG",
        required_unless_present_any = ["back_up", "migrate_store"]
    )]
    config: Option<PathBuf>,
    /// The SQLite file. Created if missing; back it up. Not together with --store-uri
    #[arg(
        long,
        env = "LEDGRRR_CASES_STORE",
        required_unless_present_any = ["back_up", "store_uri", "migrate_store"]
    )]
    store: Option<PathBuf>,
    /// Postgres URL of the ledger store: the gate's own schema in the shared database, reached by the
    /// gate's own role. Overrides the config's store_uri. The URL holds credentials: give it through
    /// the environment or the private config, never as a bare argument in a shared shell.
    #[arg(long, env = "LEDGRRR_CASES_STORE_URI", value_name = "URI")]
    store_uri: Option<String>,
    /// Copy the store to this new file and exit. Fine while the service runs. SQLite only
    #[arg(long, value_name = "FILE")]
    back_up: Option<PathBuf>,
    /// Copy the SQLite ledger at this path into the Postgres store and exit. Rows keep their seq;
    /// sequences are re-based. Fine while the service runs
    #[arg(long, value_name = "SQLITE_FILE")]
    migrate_store: Option<PathBuf>,
}

fn main() {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    if let Err(error) = run(Cli::parse()) {
        tracing::error!(%error);
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Some(to) = &cli.back_up {
        let store = cli
            .store
            .clone()
            .ok_or_else(|| Error::Config("--back_up needs --store (a SQLite file)".into()))?;
        if cli.store_uri.is_some() {
            return Err(Error::Config(
                "--back_up copies a SQLite file; it has no meaning with --store-uri".into(),
            ));
        }
        return ledgerr_cases::back_up(&store, to);
    }
    if let Some(from) = &cli.migrate_store {
        let config = match &cli.config {
            Some(path) => Some(read_config(path)?),
            None => None,
        };
        let uri = cli
            .store_uri
            .or_else(|| config.and_then(|c| c.store_uri))
            .ok_or_else(|| {
                Error::Config(
                    "--migrate_store needs a Postgres target: --store-uri or store_uri in the config"
                        .into(),
                )
            })?;
        let (requests, events) = ledgerr_cases::migrate(from, &uri)?;
        tracing::info!(requests, events, "the ledger is in postgres now");
        return Ok(());
    }
    let path = cli
        .config
        .clone()
        .ok_or_else(|| Error::Config("--config is required to serve".into()))?;
    let config = read_config(&path)?;
    let store_uri = cli.store_uri.or_else(|| config.store_uri.clone());
    let store: Box<dyn Store> = match (&cli.store, &store_uri) {
        (Some(path), None) => Box::new(SqliteStore::open(path)?),
        (None, Some(uri)) => Box::new(PostgresStore::open(uri)?),
        (Some(_), Some(_)) => {
            return Err(Error::Config(
                "choose one store: --store (SQLite) or --store-uri (Postgres), not both".into(),
            ))
        }
        (None, None) => {
            return Err(Error::Config(
                "no store: give --store (a SQLite file) or --store-uri (Postgres)".into(),
            ))
        }
    };
    let backend: Box<dyn Backend> = match &config.backend {
        BackendConfig::None => {
            tracing::warn!(
                "no ticket system is connected: tickets wait, and nobody gets a case number"
            );
            Box::new(NoBackend)
        }
        BackendConfig::Opentodo {
            base_url,
            project,
            token_file,
        } => {
            let token = std::fs::read_to_string(token_file)
                .map_err(|e| Error::Config(format!("{}: {e}", token_file.display())))?;
            let opentodo = OpenTodo::new(base_url, project, &token)?;
            match opentodo.check(&config.recipient) {
                Ok(()) => {}
                // It may be starting up. Tickets wait here until it answers.
                Err(BackendError::Unknown(why)) => tracing::warn!(why, "OpenTodo is not ready"),
                Err(e) => return Err(Error::Config(format!("OpenTodo: {e}"))),
            }
            Box::new(opentodo)
        }
        BackendConfig::Vikunja {
            base_url,
            project,
            token_file,
            recipient_username,
        } => {
            let token = std::fs::read_to_string(token_file)
                .map_err(|e| Error::Config(format!("{}: {e}", token_file.display())))?;
            let vikunja = Vikunja::new(
                base_url,
                project,
                &token,
                &config.recipient,
                recipient_username,
            )?;
            match vikunja.check() {
                Ok(()) => {}
                // It may be starting up. Tickets wait here until it answers.
                Err(BackendError::Unknown(why)) => tracing::warn!(why, "Vikunja is not ready"),
                Err(e) => return Err(Error::Config(format!("Vikunja: {e}"))),
            }
            Box::new(vikunja)
        }
    };
    let gate = Arc::new(Gate::open_store(
        store,
        backend,
        &config.recipient,
        config.limits,
    )?);
    let router = app(gate.clone(), &config.callers, &config.allowed_hosts);
    // The backend's HTTP client must not be dropped inside the runtime, so `gate` outlives it.
    let ticking = gate.clone();
    tokio::runtime::Runtime::new()?.block_on(async {
        let listener = tokio::net::TcpListener::bind(cli.listen).await?;
        tracing::info!(address = %listener.local_addr()?, "listening");
        tokio::spawn(rounds(ticking));
        axum::serve(listener, router)
            .with_graceful_shutdown(stop())
            .await?;
        Ok(())
    })
}

fn read_config(path: &std::path::Path) -> Result<Config> {
    let text =
        std::fs::read_to_string(path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    Config::parse(&text)
}

async fn rounds(gate: Arc<Gate>) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(5));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let gate = gate.clone();
        match tokio::task::spawn_blocking(move || gate.tick(Utc::now())).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "round failed"),
            Err(error) => tracing::error!(%error, "round failed"),
        }
    }
}

async fn stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
