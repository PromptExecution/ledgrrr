//! Agents hand in tickets here and get a case number back, but only once the ticket system has the ticket for certain.
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod backend;
mod config;
mod gate;
mod opentodo;
mod server;
mod store;
mod ticket;
mod vikunja;

pub use backend::{Backend, BackendError, NoBackend};
pub use config::{BackendConfig, Caller, Config};
pub use gate::{back_up, Answer, Gate, Limits};
pub use opentodo::OpenTodo;
pub use store::{migrate, reset_schema, Entry, Issued, Kept, Keep, PostgresStore, SqliteStore, Store};
pub use vikunja::Vikunja;
pub use server::app;
pub use ticket::{Kind, Submission, Ticket};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config: {0}")]
    Config(String),
    #[error("corrupt store: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Pg(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
