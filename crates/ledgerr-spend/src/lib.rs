//! Turns provider billing exports into one FOCUS feed, and tracks compliance KPIs over it by tag.
//! See the crate README.

use std::path::{Path, PathBuf};

pub mod azure;
pub mod kpi;
pub mod status;
pub mod store;

pub use azure::read_azure_csv;
pub use kpi::{evaluate, totals_by_tag, Inputs, KpiChange, KpiFile, KpiState, KpiStatus, TagTotal};
pub use status::{status, StatusReport, StatusRequest};
pub use store::{
    read_export, read_focus_jsonl, FeedStore, ImportSummary, PeriodChange, RecordOutcome,
    UsageRecord,
};

/// `dir`, else `LEDGRRR_AUDIT_DIR`, else the default. The command line and the MCP server must agree on
/// it, also when a configuration file passes `~` unexpanded.
pub fn audit_dir(dir: Option<&Path>) -> PathBuf {
    let dir = dir
        .map(|d| d.to_string_lossy().into_owned())
        .or_else(|| std::env::var("LEDGRRR_AUDIT_DIR").ok())
        .unwrap_or_else(|| "~/.local/share/ledgrrr/audit".into());
    PathBuf::from(shellexpand::tilde(&dir).as_ref())
}

#[derive(Debug, thiserror::Error)]
pub enum SpendError {
    #[error("CSV header: {0}")]
    Header(String),
    #[error("line {line}: {reason}")]
    Row { line: usize, reason: String },
    #[error("nothing to import: the export has no rows")]
    EmptyImport,
    #[error("{0}")]
    Refused(String),
    #[error("record `{id}`: {reason}")]
    Record { id: String, reason: String },
    #[error("kpis: {0}")]
    Kpi(String),
    #[error("cost total overflows")]
    Overflow,
    #[error("the report does not belong to these charges")]
    ReportMismatch,
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{file} line {line}: {reason}")]
    Stored {
        file: &'static str,
        line: usize,
        reason: String,
    },
    #[error(transparent)]
    Audit(#[from] ledgerr_crypto_audit::AuditError),
    #[error("serialize: {0}")]
    Json(#[from] serde_json::Error),
}
