//! Who may spend money on what, until when, up to how much.
//!
//! A person approves a [`Mandate`] per project: a reason, the models, a daily ceiling, who may hold a grant and for how
//! long. Within it, a [`Grant`] is issued without a person, to one holder for one project, and always expires. Whatever
//! enforces the grants (a model gateway) works from a [`Snapshot`], which itself is only valid for minutes.
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod mandate;
mod registry;

pub use mandate::{Mandate, Mandates};
pub use registry::{Event, Grant, Registry, Request, Snapshot, SnapshotGrant};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("mandates: {0}")]
    Mandates(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("no such active grant: {0}")]
    NotFound(String),
    #[error("registry belongs to tenant `{found}`, the mandates to `{given}`")]
    Tenant { found: String, given: String },
    #[error("corrupt registry: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
