/// Xero API HTTP client with automatic token refresh (blocking).
use std::path::PathBuf;
use std::time::Duration;

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::{
    auth::{XeroAuth, XeroConfig, XeroTokens},
    error::{XeroError, XeroResult},
    types::{
        AccountsResponse, BankTransactionWire, ContactsResponse, InvoiceWire, PaymentWire,
        XeroAccount, XeroBankAccount, XeroBankTransaction, XeroContact, XeroInvoice, XeroPayment,
        XeroTenant,
    },
};

/// Free-plan friendly paging: 100 rows per page, and a hard stop so a server
/// that never ends cannot loop forever.
pub const PAGE_SIZE: usize = 100;
pub const MAX_PAGES: usize = 50;

pub struct XeroClient {
    auth: XeroAuth,
    http: reqwest::blocking::Client,
    tokens: Option<XeroTokens>,
    endpoints: crate::auth::XeroEndpoints,
}

impl XeroClient {
    /// Build with the production Xero endpoints.
    pub fn new(config: XeroConfig, token_path: PathBuf) -> XeroResult<Self> {
        Self::with_endpoints(config, token_path, crate::auth::XeroEndpoints::production())
    }

    /// Build with explicit endpoints (tests use a fake server on 127.0.0.1).
    pub fn with_endpoints(
        config: XeroConfig,
        token_path: PathBuf,
        endpoints: crate::auth::XeroEndpoints,
    ) -> XeroResult<Self> {
        let auth = XeroAuth::with_endpoints(config, token_path, endpoints.clone());
        let tokens = auth.load_tokens()?;
        let http = reqwest::blocking::Client::builder()
            .user_agent(concat!("ledgerr/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            auth,
            http,
            tokens,
            endpoints,
        })
    }

    pub fn is_authenticated(&self) -> bool {
        self.tokens
            .as_ref()
            .map(|t| !t.is_expired())
            .unwrap_or(false)
    }

    /// A usable sign-in: a token file exists and holds a refresh token, so an
    /// expired access token can be refreshed, saved, then used. Only a
    /// missing token file or a missing refresh token means not signed in.
    pub fn is_signed_in(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(|t| t.refresh_token.is_some())
    }

    /// Whether the saved sign-in resolved an organisation connection. A
    /// sign-in that failed after the code exchange leaves tokens without one.
    pub fn has_organisation(&self) -> bool {
        self.tokens.as_ref().is_some_and(|t| t.tenant_id.is_some())
    }

    pub fn get_auth_url(&mut self) -> XeroResult<String> {
        self.auth.get_auth_url()
    }

    pub fn exchange_code(&mut self, code: String, state: String) -> XeroResult<XeroTenant> {
        let tokens = self.auth.exchange_code(code, state)?;
        let tenant = XeroTenant {
            tenant_id: tokens.tenant_id.clone().unwrap_or_default(),
            tenant_name: tokens.tenant_name.clone().unwrap_or_default(),
            tenant_type: "ORGANISATION".into(),
        };
        self.tokens = Some(tokens);
        Ok(tenant)
    }

    fn access_token(&mut self) -> XeroResult<String> {
        let tokens = self
            .tokens
            .as_ref()
            .ok_or(XeroError::NotAuthenticated)?
            .clone();

        if tokens.is_expired() {
            debug!("Xero token expired, refreshing");
            let refreshed = self.auth.refresh_tokens(&tokens)?;
            let tok = refreshed.access_token.clone();
            self.tokens = Some(refreshed);
            return Ok(tok);
        }

        Ok(tokens.access_token.clone())
    }

    fn tenant_id(&self) -> XeroResult<String> {
        self.tokens
            .as_ref()
            .and_then(|t| t.tenant_id.clone())
            .ok_or(XeroError::NoTenant)
    }

    fn get<T: serde::de::DeserializeOwned>(
        &mut self,
        path: &str,
        query: Option<&[(&str, &str)]>,
        required_scope: &'static str,
    ) -> XeroResult<T> {
        let body = self.get_text(path, query, required_scope)?;
        Ok(serde_json::from_str(&body)?)
    }

    /// Perform one GET and return the raw body. Errors carry the status (and
    /// at most Xero's fixed insufficient-scope word), never the body.
    fn get_text(
        &mut self,
        path: &str,
        query: Option<&[(&str, &str)]>,
        required_scope: &'static str,
    ) -> XeroResult<String> {
        let token = self.access_token()?;
        let tenant = self.tenant_id()?;
        let url = format!("{}/{}", self.endpoints.api_base, path);

        let mut req = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .header("Xero-tenant-id", &tenant)
            .header("Accept", "application/json");

        if let Some(params) = query {
            req = req.query(params);
        }

        let resp = req.send()?;
        let status = resp.status().as_u16();
        if status == 429 {
            return Err(XeroError::RateLimited {
                retry_after: resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok()),
            });
        }
        if status == 401 || status == 403 {
            // Xero spells it both ways in the wild; accept either.
            let www = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_lowercase();
            if www.contains("insufficient_scope") || www.contains("insufficent_scope") {
                return Err(XeroError::InsufficientScope {
                    required: required_scope,
                });
            }
        }
        if status >= 400 {
            return Err(XeroError::ApiError { status });
        }

        Ok(resp.text()?)
    }

    /// Walk every page of a list endpoint. Paging ends at
    /// `pagination.pageCount`; without that object, at a page with fewer rows
    /// than the page size. A server that never ends stops with a clear error
    /// after [`MAX_PAGES`].
    fn get_all_pages<T>(
        &mut self,
        path: &str,
        base_query: Vec<(String, String)>,
        required_scope: &'static str,
        parse: impl Fn(&str) -> XeroResult<Page<T>>,
    ) -> XeroResult<Vec<T>> {
        let mut out: Vec<T> = Vec::new();
        let mut page: u32 = 1;
        loop {
            if page as usize > MAX_PAGES {
                return Err(XeroError::TooManyPages { limit: MAX_PAGES });
            }
            let mut query = base_query.clone();
            query.push(("page".into(), page.to_string()));
            query.push(("pageSize".into(), PAGE_SIZE.to_string()));
            let refs: Vec<(&str, &str)> = query
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let body = self.get_text(path, Some(&refs), required_scope)?;
            let parsed = parse(&body)?;

            let count = parsed.items.len();
            let done = match parsed.pagination.and_then(|p| p.page_count) {
                Some(page_count) => page >= page_count,
                None => count < PAGE_SIZE,
            };
            out.extend(parsed.items);
            if done || count == 0 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    // ── Contacts ──────────────────────────────────────────────────────────────

    pub fn get_contacts(&mut self) -> XeroResult<Vec<XeroContact>> {
        let resp: ContactsResponse = self.get("Contacts", None, "accounting.contacts.read")?;
        Ok(resp.contacts)
    }

    pub fn search_contacts(&mut self, query: &str) -> XeroResult<Vec<XeroContact>> {
        // Escape double-quotes in the query to prevent filter expression injection.
        let escaped = query.replace('"', "\\\"");
        let where_clause = format!("Name.Contains(\"{escaped}\")");
        let resp: ContactsResponse = self.get(
            "Contacts",
            Some(&[("where", where_clause.as_str())]),
            "accounting.contacts.read",
        )?;
        Ok(resp.contacts)
    }

    pub fn get_contact(&mut self, contact_id: &str) -> XeroResult<Option<XeroContact>> {
        let resp: ContactsResponse = self.get(
            &format!("Contacts/{contact_id}"),
            None,
            "accounting.contacts.read",
        )?;
        Ok(resp.contacts.into_iter().next())
    }

    // ── Accounts ──────────────────────────────────────────────────────────────

    pub fn get_accounts(&mut self) -> XeroResult<Vec<XeroAccount>> {
        let resp: AccountsResponse = self.get("Accounts", None, "accounting.settings.read")?;
        Ok(resp.accounts)
    }

    pub fn get_bank_accounts(&mut self) -> XeroResult<Vec<XeroBankAccount>> {
        let resp: AccountsResponse = self.get(
            "Accounts",
            Some(&[("where", "Type==\"BANK\"")]),
            "accounting.settings.read",
        )?;
        Ok(resp
            .accounts
            .into_iter()
            .map(|a| XeroBankAccount {
                account_id: a.account_id,
                name: a.name,
                bank_account_number: None,
                bank_account_type: Some(a.account_type),
                currency_code: a.currency_code.unwrap_or_else(|| "USD".into()),
                status: a.status,
            })
            .collect())
    }

    // ── Invoices ──────────────────────────────────────────────────────────────

    /// Invoices for one status, every page. Kept for existing callers;
    /// [`XeroClient::get_invoices_filtered`] adds a type and a date range.
    pub fn get_invoices(&mut self, status: Option<&str>) -> XeroResult<Vec<XeroInvoice>> {
        // WHY: the old body did a single un-paged GET and could not combine a
        // status with a Type or a date range; it now delegates so every page
        // is walked:
        //
        // if let Some(s) = status {
        //     let where_val = format!("Status==\"{s}\"");
        //     let resp: InvoicesResponse =
        //         self.get("Invoices", Some(&[("where", where_val.as_str())]))?;
        //     Ok(resp.invoices)
        // } else {
        //     let resp: InvoicesResponse = self.get("Invoices", None)?;
        //     Ok(resp.invoices)
        // }
        self.get_invoices_filtered(status, None, None, None)
    }

    /// Invoices, every page, optional status filter, optional `Type==` filter
    /// (a supplier bill is `Type=="ACCPAY"`; ACCPAY is a Type, never a
    /// Status), plus an optional date range (`to` exclusive), in the `where`
    /// text Xero documents.
    pub fn get_invoices_filtered(
        &mut self,
        status: Option<&str>,
        invoice_type: Option<&str>,
        from: Option<NaiveDate>,
        to: Option<NaiveDate>,
    ) -> XeroResult<Vec<XeroInvoice>> {
        let mut clauses: Vec<String> = Vec::new();
        if let Some(s) = status {
            clauses.push(format!("Status==\"{s}\""));
        }
        if let Some(t) = invoice_type {
            clauses.push(format!("Type==\"{t}\""));
        }
        if let (Some(from), Some(to)) = (from, to) {
            clauses.push(date_range_clause(from, to));
        }
        // WHY: a lone bound must still filter; the previous code only pushed
        // a clause when both bounds were given, silently dropping a single
        // `from` or `to`.
        if let (Some(from), None) = (from, to) {
            clauses.push(date_from_clause(from));
        }
        if let (None, Some(to)) = (from, to) {
            clauses.push(date_before_clause(to));
        }
        let query = if clauses.is_empty() {
            Vec::new()
        } else {
            vec![("where".to_string(), clauses.join(" AND "))]
        };
        let mut base = query;
        base.push(("order".to_string(), "InvoiceID".to_string()));

        let invoices =
            self.get_all_pages("Invoices", base, "accounting.invoices.read", |body| {
                #[derive(Deserialize)]
                #[serde(rename_all = "PascalCase")]
                struct PageBody {
                    #[serde(default, rename = "pagination")]
                    pagination: Option<PaginationMeta>,
                    #[serde(rename = "Invoices")]
                    invoices: Vec<InvoiceWire>,
                }
                let parsed: PageBody = serde_json::from_str(body)?;
                Ok(Page {
                    pagination: parsed.pagination,
                    items: parsed.invoices.into_iter().map(XeroInvoice::from).collect(),
                })
            })?;
        Ok(invoices)
    }

    // ── Bank Transactions ─────────────────────────────────────────────────────

    /// Bank transactions whose Date falls in `[from, to)` (`to` exclusive),
    /// every page, ordered by BankTransactionID.
    pub fn get_bank_transactions(
        &mut self,
        from: NaiveDate,
        to: NaiveDate,
    ) -> XeroResult<Vec<XeroBankTransaction>> {
        let base = vec![
            ("where".to_string(), date_range_clause(from, to)),
            ("order".to_string(), "BankTransactionID".to_string()),
        ];
        let txs = self.get_all_pages(
            "BankTransactions",
            base,
            "accounting.banktransactions.read",
            |body| {
                #[derive(Deserialize)]
                #[serde(rename_all = "PascalCase")]
                struct PageBody {
                    #[serde(default, rename = "pagination")]
                    pagination: Option<PaginationMeta>,
                    #[serde(rename = "BankTransactions")]
                    bank_transactions: Vec<BankTransactionWire>,
                }
                let parsed: PageBody = serde_json::from_str(body)?;
                Ok(Page {
                    pagination: parsed.pagination,
                    items: parsed
                        .bank_transactions
                        .into_iter()
                        .map(XeroBankTransaction::from)
                        .collect(),
                })
            },
        )?;
        Ok(txs)
    }

    // ── Payments ──────────────────────────────────────────────────────────────

    /// One payment by id, with its reconciled state.
    pub fn get_payment(&mut self, payment_id: &str) -> XeroResult<Option<XeroPayment>> {
        let resp: PaymentsResponse = self.get(
            &format!("Payments/{payment_id}"),
            None,
            "accounting.payments.read",
        )?;
        Ok(resp.payments.into_iter().next().map(XeroPayment::from))
    }

    pub fn raw_get(&mut self, path: &str, required_scope: &'static str) -> XeroResult<Value> {
        // WHY: raw_get now names the scope the endpoint needs, like the typed
        // methods; the old signature took no scope.
        // pub fn raw_get(&mut self, path: &str) -> XeroResult<Value>
        self.get(path, None, required_scope)
    }
}

/// `Date>=DateTime(YYYY, MM, DD) AND Date<DateTime(YYYY, MM, DD)`, exactly the
/// text Xero documents for list filters. `to` is exclusive.
pub fn date_range_clause(from: NaiveDate, to: NaiveDate) -> String {
    format!(
        "Date>=DateTime({}) AND Date<DateTime({})",
        ymd(from),
        ymd(to)
    )
}

/// The `from` half of a range on its own: `Date>=DateTime(YYYY, MM, DD)`.
fn date_from_clause(from: NaiveDate) -> String {
    format!("Date>=DateTime({})", ymd(from))
}

/// The `to` half of a range on its own: `Date<DateTime(YYYY, MM, DD)`.
fn date_before_clause(to: NaiveDate) -> String {
    format!("Date<DateTime({})", ymd(to))
}

fn ymd(date: NaiveDate) -> String {
    date.format("%Y, %m, %d").to_string()
}

#[derive(Deserialize)]
struct PaginationMeta {
    #[serde(rename = "pageCount")]
    page_count: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PaymentsResponse {
    payments: Vec<PaymentWire>,
}

struct Page<T> {
    pagination: Option<PaginationMeta>,
    items: Vec<T>,
}
