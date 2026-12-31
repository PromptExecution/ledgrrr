use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use clap::Parser;
use ledgerr_cases::{
    app, Backend, BackendConfig, BackendError, Config, Error, Gate, NoBackend, OpenTodo, Result,
    Vikunja,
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
        required_unless_present = "back_up"
    )]
    config: Option<PathBuf>,
    /// The SQLite file. Created if missing; back it up
    #[arg(long, env = "LEDGRRR_CASES_STORE")]
    store: PathBuf,
    /// Copy the store to this new file and exit. Fine while the service runs
    #[arg(long, value_name = "FILE")]
    back_up: Option<PathBuf>,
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
        return ledgerr_cases::back_up(&cli.store, to);
    }
    let path = cli.config.unwrap_or_default();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    let config = Config::parse(&text)?;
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
    let gate = Arc::new(Gate::open(
        &cli.store,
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
