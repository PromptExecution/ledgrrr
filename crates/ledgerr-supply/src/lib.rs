//! What we know about buying a part, from whom we know it, and what we do not know.
//! See the crate README.

use std::path::{Path, PathBuf};

pub mod answer;
pub mod inventory;
pub mod record;
pub mod store;

pub use answer::{answer, Answer, Known, State, Supply};
pub use record::{Basis, Field, Record};
pub use store::{Submitted, SupplyStore};

/// `dir`, else `LEDGRRR_SUPPLY_DIR`, else the default.
pub fn supply_dir(dir: Option<&Path>) -> PathBuf {
    let dir = dir
        .map(|d| d.to_string_lossy().into_owned())
        .or_else(|| std::env::var("LEDGRRR_SUPPLY_DIR").ok())
        .unwrap_or_else(|| "~/.local/share/ledgrrr/supply".into());
    PathBuf::from(shellexpand::tilde(&dir).as_ref())
}

#[derive(Debug, thiserror::Error)]
pub enum SupplyError {
    #[error("{file} line {line}: {reason}")]
    Line {
        file: String,
        line: usize,
        reason: String,
    },
    #[error("nothing to submit: no records")]
    Empty,
    #[error("an amount overflows")]
    Overflow,
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("serialize: {0}")]
    Json(#[from] serde_json::Error),
}
