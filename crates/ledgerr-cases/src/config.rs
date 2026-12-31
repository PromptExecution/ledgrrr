//! Private data: the file names a person and holds hashes of the callers' tokens. It never belongs in a public repository.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Deserialize;

use crate::{Error, Limits, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    /// Who gets every ticket.
    pub recipient: String,
    #[serde(default)]
    pub limits: Limits,
    /// Postgres URL of the ledger store: the gate's own schema `ledgrrr_gate` in the shared neondb
    /// database, reached by the gate's own role. When set, the gate keeps its ledger there instead of
    /// in the SQLite file. The URL holds credentials, so it belongs in this private file or the
    /// environment, never in arguments or logs.
    #[serde(default)]
    pub store_uri: Option<String>,
    /// Names this service is reached by, besides localhost.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    pub backend: BackendConfig,
    #[serde(rename = "caller")]
    pub callers: Vec<Caller>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackendConfig {
    /// Tickets are kept here and wait. Nobody gets a case number.
    None,
    /// Tasks in one project of an OpenTodo server.
    Opentodo {
        /// `https://…`, or `http://` on localhost.
        base_url: String,
        /// The project's ID.
        project: String,
        /// Holds the API token of the gate's own account, an editor of that project.
        token_file: PathBuf,
    },
    /// Tasks in one project of a Vikunja server, over its v2 API.
    Vikunja {
        /// `https://…`, or `http://` on localhost.
        base_url: String,
        /// The project's numeric ID.
        project: String,
        /// Holds an API token (`tk_…`) of the gate's own account, a member of that project.
        token_file: PathBuf,
        /// The recipient's Vikunja username. Vikunja hides members' emails from non-admin
        /// viewers, so the private config names the account delivery is proved against.
        recipient_username: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub name: String,
    /// `sha256:<hex>` of the caller's token. The token itself never comes here.
    pub token_hash: String,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let bad = |why: String| Error::Config(why);
        // toml's own message quotes the line, which can be private.
        let mut config: Self =
            toml::from_str(text).map_err(|e: toml::de::Error| bad(e.message().to_owned()))?;
        if config.schema != 1 {
            return Err(bad(format!("schema {} is not supported", config.schema)));
        }
        config.recipient = config.recipient.trim().to_ascii_lowercase();
        if config.recipient.is_empty() {
            return Err(bad("recipient is empty".into()));
        }
        if config.callers.is_empty() {
            return Err(bad("there is no caller".into()));
        }
        if config.limits.keep_days == 0 || config.limits.per_day == 0 {
            return Err(bad("limits must be above zero".into()));
        }
        let (mut names, mut hashes) = (BTreeSet::new(), BTreeSet::new());
        for c in &config.callers {
            let name_ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
            if c.name.is_empty() || !c.name.bytes().all(name_ok) || !names.insert(&c.name) {
                return Err(bad("caller names must be unique, of a-z, 0-9 and -".into()));
            }
            let hex = c.token_hash.strip_prefix("sha256:").unwrap_or_default();
            if hex.len() != 64
                || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                || !hashes.insert(hex)
            {
                return Err(bad(format!(
                    "caller {}: token_hash must be its own sha256:<64 lowercase hex>",
                    c.name
                )));
            }
        }
        Ok(config)
    }
}
