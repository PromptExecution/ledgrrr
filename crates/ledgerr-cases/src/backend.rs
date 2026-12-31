//! The ticket system behind the gate.

use crate::Ticket;

/// Never quotes a ticket: the text ends up in the log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The ticket certainly did not arrive.
    #[error("not sent: {0}")]
    NotSent(String),
    /// It may have arrived, for example when the reply was lost.
    #[error("no certain answer: {0}")]
    Unknown(String),
    /// The backend answered no.
    #[error("refused by the backend: {0}")]
    Refused(String),
}

/// Calls block, and must give up by themselves after seconds.
pub trait Backend: Send + Sync {
    /// Creates the ticket and returns the backend's own ID. The same key never creates a second ticket: it returns the first
    /// one's ID, also when that ticket is deleted by now.
    fn create(&self, key: &str, ticket: &Ticket) -> Result<String, BackendError>;
    /// The ticket as the backend has it now. `None` if it is not there or deleted.
    fn read(&self, id: &str) -> Result<Option<Ticket>, BackendError>;
    /// Removes the ticket for good. Fine if it is already gone.
    fn purge(&self, id: &str) -> Result<(), BackendError>;
}

/// No ticket system is connected. Every ticket waits, and none gets a case number.
pub struct NoBackend;

impl NoBackend {
    fn no<T>() -> Result<T, BackendError> {
        Err(BackendError::NotSent(
            "no ticket system is connected".into(),
        ))
    }
}

impl Backend for NoBackend {
    fn create(&self, _: &str, _: &Ticket) -> Result<String, BackendError> {
        Self::no()
    }
    fn read(&self, _: &str) -> Result<Option<Ticket>, BackendError> {
        Self::no()
    }
    fn purge(&self, _: &str) -> Result<(), BackendError> {
        Self::no()
    }
}
