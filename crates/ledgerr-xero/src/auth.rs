/// Xero OAuth2 PKCE authentication flow — manual implementation using blocking reqwest.
///
/// Avoids the `oauth2` crate to keep everything synchronous without adapter hacks.
///
/// Endpoints are constructor arguments, never read from the environment or a
/// command-line option: changing them would send the client secret elsewhere.
/// The production binary always passes [`XeroEndpoints::production`]; tests
/// point them at a fake server on 127.0.0.1.
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{XeroError, XeroResult};

const AUTH_URL: &str = "https://login.xero.com/identity/connect/authorize";
const TOKEN_URL: &str = "https://identity.xero.com/connect/token";
const CONNECTIONS_URL: &str = "https://api.xero.com/connections";

/// The four Xero endpoints the flow and the API client talk to.
#[derive(Debug, Clone)]
pub struct XeroEndpoints {
    pub authorize_url: String,
    pub token_url: String,
    pub connections_url: String,
    pub api_base: String,
}

impl XeroEndpoints {
    /// The real Xero endpoints. Not reachable from environment or options.
    pub fn production() -> Self {
        Self {
            authorize_url: AUTH_URL.into(),
            token_url: TOKEN_URL.into(),
            connections_url: CONNECTIONS_URL.into(),
            api_base: "https://api.xero.com/api.xro/2.0".into(),
        }
    }
}

impl Default for XeroEndpoints {
    fn default() -> Self {
        Self::production()
    }
}

/// The default scope set for new Xero apps on the Free plan.
///
/// `accounting.transactions.read` is deprecated and new apps cannot get it;
/// the granular scopes below cover invoices, payments, bank transactions and
/// the settings/contacts reads ledgrrr needs. `offline_access` is required for
/// a refresh token.
pub fn default_scopes() -> Vec<String> {
    vec![
        "accounting.contacts.read".into(),
        "accounting.settings.read".into(),
        "accounting.invoices.read".into(),
        "accounting.payments.read".into(),
        "accounting.banktransactions.read".into(),
        "offline_access".into(),
    ]
}

// WHY: the deprecated default set is kept here for reference.
// fn default_scopes() -> Vec<String> {
//     vec![
//         "accounting.contacts.read".into(),
//         "accounting.settings.read".into(),
//         "accounting.transactions.read".into(),
//         "offline_access".into(),
//     ]
// }

/// Parse a `XERO_SCOPES` value (space- or comma-separated). Empty or unset
/// means [`default_scopes`]. Shared by the CLI and ledgerr-mcp.
pub fn parse_scopes(raw: Option<&str>) -> Vec<String> {
    let scopes: Vec<String> = raw
        .unwrap_or_default()
        .split([' ', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if scopes.is_empty() {
        default_scopes()
    } else {
        scopes
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct XeroConfig {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default = "default_port")]
    pub redirect_port: u16,
    #[serde(default = "default_scopes", skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

fn default_port() -> u16 {
    8080
}

// WHY: no derived Debug — it would print the client secret.
// #[derive(Debug, Clone, Serialize, Deserialize)]
impl fmt::Debug for XeroConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XeroConfig")
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("redirect_port", &self.redirect_port)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct XeroTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub tenant_id: Option<String>,
    pub tenant_name: Option<String>,
}

// WHY: no derived Debug — it would print tokens and the organisation id/name.
// #[derive(Debug, Clone, Serialize, Deserialize)]
impl fmt::Debug for XeroTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XeroTokens")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("tenant_id", &"<redacted>")
            .field("tenant_name", &"<redacted>")
            .finish()
    }
}

impl XeroTokens {
    pub fn is_expired(&self) -> bool {
        Utc::now() + Duration::seconds(30) >= self.expires_at
    }
}

/// PKCE code verifier and CSRF state, held between get_auth_url() and exchange_code().
struct PkceState {
    code_verifier: String,
    csrf_state: String,
}

pub struct XeroAuth {
    pub config: XeroConfig,
    pub token_path: PathBuf,
    endpoints: XeroEndpoints,
    pending: Option<PkceState>,
}

impl XeroAuth {
    /// Build with the production Xero endpoints.
    pub fn new(config: XeroConfig, token_path: PathBuf) -> Self {
        Self::with_endpoints(config, token_path, XeroEndpoints::production())
    }

    /// Build with explicit endpoints (tests use a fake server on 127.0.0.1).
    pub fn with_endpoints(
        config: XeroConfig,
        token_path: PathBuf,
        endpoints: XeroEndpoints,
    ) -> Self {
        Self {
            config,
            token_path,
            endpoints,
            pending: None,
        }
    }

    pub fn get_auth_url(&mut self) -> XeroResult<String> {
        let code_verifier = pkce_verifier();
        let code_challenge = pkce_challenge(&code_verifier);
        let csrf_state = random_state();

        let redirect_uri = format!(
            "http://localhost:{}/xero/callback",
            self.config.redirect_port
        );

        let scopes = if self.config.scopes.is_empty() {
            default_scopes().join(" ")
        } else {
            self.config.scopes.join(" ")
        };

        // WHY: the authorize address is now a constructor argument so tests
        // can point the flow at a fake server; production passes
        // XeroEndpoints::production(). The old line hardcoded the constant:
        //
        // let mut url = Url::parse(AUTH_URL).map_err(|e| XeroError::Auth(e.to_string()))?;
        let mut url = Url::parse(&self.endpoints.authorize_url)
            .map_err(|e| XeroError::Auth(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("scope", &scopes)
            .append_pair("state", &csrf_state)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");

        self.pending = Some(PkceState {
            code_verifier,
            csrf_state,
        });

        Ok(url.to_string())
    }

    pub fn exchange_code(&mut self, code: String, state: String) -> XeroResult<XeroTokens> {
        let pending = self
            .pending
            .take()
            .ok_or_else(|| XeroError::Auth("No pending auth flow".into()))?;

        if state != pending.csrf_state {
            // WHY: "CSRF state mismatch" is jargon; the new text tells the
            // operator what happened without the term:
            //
            // return Err(XeroError::Auth("CSRF state mismatch".into()));
            return Err(XeroError::Auth(
                "The state in that address does not match this sign-in attempt".into(),
            ));
        }

        let redirect_uri = format!(
            "http://localhost:{}/xero/callback",
            self.config.redirect_port
        );

        let http = reqwest::blocking::Client::new();

        let resp = post_token(
            &http,
            &self.config,
            &self.endpoints,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &redirect_uri),
                ("code_verifier", &pending.code_verifier),
            ],
        )?;

        let expires_in = resp.expires_in.unwrap_or(1800);
        let expires_at = Utc::now() + Duration::seconds(expires_in as i64);

        // WHY: the refresh token rotates on every exchange, so the new tokens
        // are saved BEFORE the new access token is used for anything. The old
        // order fetched the connections first:
        //
        // let (tenant_id, tenant_name) = fetch_tenant_blocking(&resp.access_token, &http)?;
        // let tokens = XeroTokens { ... tenant_id: Some(tenant_id), tenant_name: Some(tenant_name) };
        // self.save_tokens(&tokens)?;
        //
        // WHY: the token endpoint now answers through post_token, which turns
        // an HTTP error into a clear status error (and invalid_grant into a
        // re-sign-in) instead of passing the body on as a JSON error. The old
        // direct post did:
        //
        // #[derive(Deserialize)]
        // struct TokenResponse { access_token: String, refresh_token: Option<String>, expires_in: Option<u64> }
        // let resp: TokenResponse = http
        //     .post(TOKEN_URL)
        //     .basic_auth(&self.config.client_id, Some(&self.config.client_secret))
        //     .form(&[("grant_type", "authorization_code"), ...])
        //     .send()?
        //     .json()?;
        let mut tokens = XeroTokens {
            access_token: resp.access_token,
            refresh_token: resp.refresh_token,
            expires_at,
            tenant_id: None,
            tenant_name: None,
        };
        self.save_tokens(&tokens)?;

        let (tenant_id, tenant_name) =
            fetch_tenant_blocking(&tokens.access_token, &http, &self.endpoints)?;
        tokens.tenant_id = Some(tenant_id);
        tokens.tenant_name = tenant_name;
        self.save_tokens(&tokens)?;

        Ok(tokens)
    }

    pub fn refresh_tokens(&self, tokens: &XeroTokens) -> XeroResult<XeroTokens> {
        let refresh = tokens
            .refresh_token
            .as_deref()
            .ok_or_else(|| XeroError::Auth("No refresh token".into()))?;

        let http = reqwest::blocking::Client::new();

        // WHY: the old direct post passed the body on through
        // json().map_err; post_token reports the status instead, and
        // invalid_grant says the sign-in must be done again:
        //
        // let resp: TokenResponse = http
        //     .post(TOKEN_URL)
        //     .basic_auth(&self.config.client_id, Some(&self.config.client_secret))
        //     .form(&[("grant_type", "refresh_token"), ("refresh_token", refresh)])
        //     .send()?
        //     .json()
        //     .map_err(|e| XeroError::TokenExpired(e.to_string()))?;
        let resp = post_token(
            &http,
            &self.config,
            &self.endpoints,
            &[("grant_type", "refresh_token"), ("refresh_token", refresh)],
        )?;

        let expires_in = resp.expires_in.unwrap_or(1800);
        let expires_at = Utc::now() + Duration::seconds(expires_in as i64);

        let new_tokens = XeroTokens {
            access_token: resp.access_token,
            refresh_token: resp.refresh_token.or_else(|| tokens.refresh_token.clone()),
            expires_at,
            tenant_id: tokens.tenant_id.clone(),
            tenant_name: tokens.tenant_name.clone(),
        };

        // WHY: rotation means a new refresh token; it is stored before the new
        // access token is used, and a failed save reaches the caller.
        self.save_tokens(&new_tokens)?;
        Ok(new_tokens)
    }

    pub fn load_tokens(&self) -> XeroResult<Option<XeroTokens>> {
        if !self.token_path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&self.token_path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    /// Save atomically: a new, unique temporary file in the same folder with
    /// mode 0600 (Unix), written, fsynced, renamed over the target, then the
    /// folder fsynced (Unix). No leftover temporary file after a failure.
    pub fn save_tokens(&self, tokens: &XeroTokens) -> XeroResult<()> {
        if let Some(parent) = self.token_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let payload = serde_json::to_string_pretty(tokens)?;
        // WHY: the refresh token rotates, so a plain write could leave a torn
        // or readable file behind mid-refresh; the atomic 0600 temporary-file
        // write replaced it:
        //
        // std::fs::write(&self.token_path, serde_json::to_string_pretty(tokens)?)?;
        write_atomic_private(&self.token_path, payload.as_bytes())
    }
}

/// Write `bytes` to `path` via a unique 0600 temporary file in the same
/// folder: create-new, write, fsync, rename, fsync the folder (Unix).
fn write_atomic_private(path: &Path, bytes: &[u8]) -> XeroResult<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| {
            XeroError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "token file path has no file name",
            ))
        })?
        .to_string_lossy()
        .to_string();

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{file_name}-{nanos}-{n}.tmp"));

    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;

    let write_result = (|| -> XeroResult<()> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_result {
        // No leftover temporary file after a failure.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }

    #[cfg(unix)]
    {
        // fsync the folder so the rename itself is durable.
        if let Ok(dir_file) = std::fs::File::open(dir) {
            let _ = dir_file.sync_all();
        }
    }

    Ok(())
}

// ── PKCE helpers ──────────────────────────────────────────────────────────────

fn pkce_verifier() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_state() -> String {
    let mut buf = [0u8; 16];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

// ── Token endpoint ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

/// POST to the token endpoint. An HTTP error is a clear error carrying the
/// status (and at most Xero's fixed error word), never the body as JSON text.
fn post_token(
    http: &reqwest::blocking::Client,
    config: &XeroConfig,
    endpoints: &XeroEndpoints,
    form: &[(&str, &str)],
) -> XeroResult<TokenResponse> {
    let resp = http
        .post(&endpoints.token_url)
        .basic_auth(&config.client_id, Some(&config.client_secret))
        .form(form)
        .send()?;

    let status = resp.status().as_u16();
    if status == 429 {
        return Err(XeroError::RateLimited {
            retry_after: retry_after_secs(&resp),
        });
    }
    if status >= 400 {
        let body = resp.text().unwrap_or_default();
        return Err(token_error(status, &body));
    }

    let text = resp.text()?;
    serde_json::from_str(&text).map_err(XeroError::from)
}

/// Xero's fixed OAuth error words. Anything else in the body is not passed on.
const SAFE_TOKEN_ERRORS: [&str; 9] = [
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
    "access_denied",
    "server_error",
    "temporarily_unavailable",
];

fn token_error(status: u16, body: &str) -> XeroError {
    let code = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .filter(|s| SAFE_TOKEN_ERRORS.contains(&s.as_str()));

    if code.as_deref() == Some("invalid_grant") {
        return XeroError::ReSignInRequired;
    }
    XeroError::TokenEndpoint { status, code }
}

fn retry_after_secs(resp: &reqwest::blocking::Response) -> Option<u64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

// ── Tenant fetch ──────────────────────────────────────────────────────────────

/// Resolve the single ORGANISATION connection. More than one is an error
/// naming the count; none is [`XeroError::NoTenant`]. A null tenantName stays
/// missing.
fn fetch_tenant_blocking(
    access_token: &str,
    http: &reqwest::blocking::Client,
    endpoints: &XeroEndpoints,
) -> XeroResult<(String, Option<String>)> {
    // WHY: the old version took the first connection whatever its type and
    // required a tenantName, which Xero may send as null:
    //
    // #[derive(Deserialize)]
    // #[serde(rename_all = "camelCase")]
    // struct Connection { tenant_id: String, tenant_name: String }
    // let resp: Vec<Connection> = http.get(CONNECTIONS_URL).bearer_auth(access_token).send()?.json()?;
    // resp.into_iter().next().map(|c| (c.tenant_id, c.tenant_name)).ok_or(XeroError::NoTenant)

    #[derive(Deserialize)]
    struct Connection {
        #[serde(rename = "tenantId")]
        tenant_id: String,
        #[serde(rename = "tenantType")]
        tenant_type: Option<String>,
        #[serde(rename = "tenantName")]
        tenant_name: Option<String>,
    }

    let resp = http
        .get(&endpoints.connections_url)
        .bearer_auth(access_token)
        .send()?;

    let status = resp.status().as_u16();
    if status == 429 {
        return Err(XeroError::RateLimited {
            retry_after: retry_after_secs(&resp),
        });
    }
    if status >= 400 {
        return Err(XeroError::ApiError { status });
    }

    let connections: Vec<Connection> = resp.json()?;
    let organisations: Vec<&Connection> = connections
        .iter()
        .filter(|c| c.tenant_type.as_deref() == Some("ORGANISATION"))
        .collect();

    match organisations.len() {
        0 => Err(XeroError::NoTenant),
        1 => {
            let org = organisations[0];
            Ok((org.tenant_id.clone(), org.tenant_name.clone()))
        }
        count => Err(XeroError::MultipleOrganisations { count }),
    }
}
