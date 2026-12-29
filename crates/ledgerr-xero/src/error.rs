use thiserror::Error;

/// Xero errors never carry a secret, token, code, state, client secret or
/// organisation id/name, and never pass on a response body: at most the HTTP
/// status plus Xero's own fixed word (error title/type) for the token
/// endpoint. reqwest and serde_json errors are converted to fixed words here
/// because their Display text embeds the request URL or a body fragment.
#[derive(Debug, Error)]
pub enum XeroError {
    // WHY: reqwest::Error's Display embeds the request URL; only a fixed word
    // is kept instead (see the hand-written From below).
    // #[error("HTTP error: {0}")]
    // Http(#[from] reqwest::Error),
    #[error("HTTP error: {0}")]
    Http(String),

    // WHY: serde_json error messages can quote the response body.
    // #[error("JSON error: {0}")]
    // Json(#[from] serde_json::Error),
    #[error("JSON error: {0}")]
    Json(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("OAuth2 error: {0}")]
    Auth(String),

    // WHY: "Run xero auth flow first" named a flow the operator cannot run;
    // the sign-in is `ledgerr-xero login`. The old text was:
    //
    // #[error("No active Xero tenant. Run xero auth flow first.")]
    #[error("No active Xero tenant. Run the Xero sign-in flow first.")]
    NoTenant,

    #[error("Token expired and refresh failed: {0}")]
    TokenExpired(String),

    // WHY: the body Xero sends must not be passed on; status only.
    // #[error("Xero API error {status}: {message}")]
    // ApiError { status: u16, message: String },
    #[error("Xero API error {status}")]
    ApiError { status: u16 },

    #[error("Not authenticated. Call get_auth_url() and exchange_code() first.")]
    NotAuthenticated,

    #[error(
        "Xero refused this request: the signed-in connection lacks the {required} scope. \
         Set XERO_SCOPES to include it (or leave it unset for the default set) and sign in again."
    )]
    InsufficientScope { required: &'static str },

    #[error(
        "Xero rate limit reached (Free plan: 60 calls a minute, 1,000 a day). \
         Wait{} and run the command again.",
        match retry_after {
            Some(secs) => format!(" about {secs} seconds"),
            None => String::new(),
        }
    )]
    RateLimited { retry_after: Option<u64> },

    #[error(
        "Xero kept sending full pages and never ended; stopping after {limit} pages \
         to avoid an endless loop."
    )]
    TooManyPages { limit: usize },

    #[error("Xero rejected the saved sign-in (invalid_grant). Run `ledgerr-xero login` again.")]
    ReSignInRequired,

    #[error(
        "Xero token endpoint error {status}{}",
        match code {
            Some(c) => format!(" ({c})"),
            None => String::new(),
        }
    )]
    TokenEndpoint { status: u16, code: Option<String> },

    #[error(
        "This Xero connection covers {count} organisations; ledgrrr reads one. \
         Disconnect the other organisations in Xero, then sign in again."
    )]
    MultipleOrganisations { count: usize },
}

impl From<reqwest::Error> for XeroError {
    fn from(e: reqwest::Error) -> Self {
        // WHY: the reqwest message embeds the URL and can echo request data;
        // only a fixed classification word is kept.
        let word = if e.is_timeout() {
            "timeout"
        } else if e.is_connect() {
            "connection failed"
        } else if e.is_request() {
            "request could not be built"
        } else {
            "request failed"
        };
        XeroError::Http(word.to_string())
    }
}

impl From<serde_json::Error> for XeroError {
    fn from(_e: serde_json::Error) -> Self {
        // WHY: serde_json messages can quote the body; a fixed word is kept
        // instead of the message.
        XeroError::Json("malformed or unexpected JSON response from Xero".to_string())
    }
}

pub type XeroResult<T> = Result<T, XeroError>;
