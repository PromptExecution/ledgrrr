/// Operator CLI for Xero sign-in and a read-only charge lookup.
///
/// The logic lives here so tests can drive it with fake endpoints, captured
/// output and piped input. The binary (`src/bin/ledgerr-xero.rs`) is thin.
///
/// Endpoints are always the production Xero URLs: they are deliberately NOT
/// changeable by environment variable or command-line option, because that
/// would send the client secret somewhere else.
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use chrono::{DateTime, Datelike as _, Duration, NaiveDate, Utc};

use crate::auth::{parse_scopes, XeroAuth, XeroConfig, XeroEndpoints};
use crate::client::XeroClient;
use crate::error::XeroResult;
use crate::types::{XeroBankTransaction, XeroInvoice};

/// Settings read from the environment. `XERO_SCOPES` is optional; empty or
/// unset means the default scope set.
pub struct CliSettings {
    pub client_id: String,
    pub client_secret: String,
    pub scopes: Option<String>,
    pub redirect_port: u16,
    pub token_file: PathBuf,
}

/// Read the settings from the environment. The Err text is one clear line.
pub fn settings_from_env() -> Result<CliSettings, String> {
    let required = |key: &str| -> Result<String, String> {
        std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| format!("{key} is required and must not be empty"))
    };

    let client_id = required("XERO_CLIENT_ID")?;
    let client_secret = required("XERO_CLIENT_SECRET")?;
    let token_file = required("XERO_TOKEN_FILE")?;

    let redirect_port = match std::env::var("XERO_REDIRECT_PORT") {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<u16>()
            .map_err(|_| "XERO_REDIRECT_PORT must be a number".to_string())?,
        _ => 8080,
    };

    let scopes = std::env::var("XERO_SCOPES")
        .ok()
        .filter(|v| !v.trim().is_empty());

    Ok(CliSettings {
        client_id,
        client_secret,
        scopes,
        redirect_port,
        token_file: PathBuf::from(token_file),
    })
}

/// Entry point for the binary. Exit codes: 0 success, 1 runtime error,
/// 2 missing/empty setting or bad usage.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let settings = match settings_from_env() {
        Ok(s) => s,
        Err(msg) => {
            let _ = writeln!(err, "ledgerr-xero: {msg}");
            return 2;
        }
    };

    // WHY: endpoints stay fixed production values; see the module comment.
    let endpoints = XeroEndpoints::production();

    let mut command_iter = args.iter();
    let Some(command) = command_iter.next() else {
        let _ = writeln!(
            err,
            "ledgerr-xero: usage: ledgerr-xero login | ledgerr-xero charges --since YYYY-MM-DD [--contact TEXT]"
        );
        return 2;
    };

    let rest: Vec<&String> = command_iter.collect();

    match command.as_str() {
        "login" => {
            if let Some(extra) = rest.first() {
                let _ = writeln!(err, "ledgerr-xero: login takes no arguments (got {extra})");
                return 2;
            }
            login(&settings, &endpoints, &mut terminal_address, out, err)
        }
        "charges" => {
            let mut since: Option<String> = None;
            let mut contact: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                let arg = rest[i];
                match arg.as_str() {
                    "--since" => {
                        i += 1;
                        match rest.get(i) {
                            Some(v) => since = Some(v.to_string()),
                            None => {
                                let _ = writeln!(err, "ledgerr-xero: --since needs a date");
                                return 2;
                            }
                        }
                    }
                    "--contact" => {
                        i += 1;
                        match rest.get(i) {
                            Some(v) => contact = Some(v.to_string()),
                            None => {
                                let _ = writeln!(err, "ledgerr-xero: --contact needs text");
                                return 2;
                            }
                        }
                    }
                    other if other.starts_with("--") => {
                        let _ = writeln!(err, "ledgerr-xero: unknown option {other}");
                        return 2;
                    }
                    other => {
                        let _ = writeln!(
                            err,
                            "ledgerr-xero: unexpected argument {other}; usage: ledgerr-xero charges --since YYYY-MM-DD [--contact TEXT]"
                        );
                        return 2;
                    }
                }
                i += 1;
            }

            let Some(since_text) = since else {
                let _ = writeln!(err, "ledgerr-xero: --since YYYY-MM-DD is required");
                return 2;
            };
            let since_date = match NaiveDate::parse_from_str(since_text.trim(), "%Y-%m-%d") {
                Ok(d) => d,
                Err(_) => {
                    let _ = writeln!(err, "ledgerr-xero: --since must be a date like 2026-08-01");
                    return 2;
                }
            };

            charges(
                &settings,
                &endpoints,
                since_date,
                contact.as_deref(),
                Utc::now().date_naive(),
                out,
                err,
            )
        }
        other => {
            let _ = writeln!(
                err,
                "ledgerr-xero: unknown command {other}; usage: ledgerr-xero login | ledgerr-xero charges --since YYYY-MM-DD [--contact TEXT]"
            );
            2
        }
    }
}

/// Read the pasted callback address: no echo on a terminal (rpassword), one
/// plain line when stdin is not a terminal.
fn terminal_address() -> Option<String> {
    if std::io::stdin().is_terminal() {
        rpassword::prompt_password("Paste the callback address: ").ok()
    } else {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line),
            Err(_) => None,
        }
    }
}

/// `ledgerr-xero login`: print the address, ask for the pasted callback
/// address without echoing it, check state, exchange the code, save, and
/// report when the sign-in lapses if unused. The organisation name is never
/// printed.
pub fn login(
    settings: &CliSettings,
    endpoints: &XeroEndpoints,
    read_address: &mut dyn FnMut() -> Option<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let config = XeroConfig {
        client_id: settings.client_id.clone(),
        client_secret: settings.client_secret.clone(),
        redirect_port: settings.redirect_port,
        scopes: parse_scopes(settings.scopes.as_deref()),
    };
    let mut auth = XeroAuth::with_endpoints(config, settings.token_file.clone(), endpoints.clone());

    let url = match auth.get_auth_url() {
        Ok(u) => u,
        Err(e) => {
            let _ = writeln!(err, "ledgerr-xero: {e}");
            return 1;
        }
    };

    let _ = writeln!(out, "Open this address in a browser to sign in to Xero:");
    let _ = writeln!(out, "{url}");
    let _ = writeln!(out, "Then paste the full address the browser returns to:");

    let line = match read_address() {
        Some(l) => l,
        None => {
            let _ = writeln!(err, "ledgerr-xero: no address was pasted.");
            return 1;
        }
    };
    let line = line.trim();
    if line.is_empty() {
        let _ = writeln!(err, "ledgerr-xero: no address was pasted.");
        return 1;
    }

    let parsed = match url::Url::parse(line) {
        Ok(u) => u,
        Err(_) => {
            let _ = writeln!(
                err,
                "ledgerr-xero: that is not the address the browser returns. Paste the full address, starting with http://localhost."
            );
            return 1;
        }
    };

    // The pasted address must be the redirect address this flow asked for.
    let expected_origin = format!("http://localhost:{}", settings.redirect_port);
    let actual_origin = match parsed.port_or_known_default() {
        Some(port) => format!(
            "{}://{}:{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or(""),
            port
        ),
        None => format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or("")),
    };
    let actual_path = parsed.path();
    if actual_origin != expected_origin || actual_path != "/xero/callback" {
        let _ = writeln!(
            err,
            "ledgerr-xero: that is not the expected callback address for this sign-in."
        );
        return 1;
    }

    let params: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };

    if let Some(error) = param("error") {
        if error == "access_denied" {
            let _ = writeln!(err, "ledgerr-xero: the Xero sign-in was denied.");
        } else {
            let _ = writeln!(err, "ledgerr-xero: the Xero sign-in returned an error.");
        }
        return 1;
    }

    let (Some(code), Some(state)) = (param("code"), param("state")) else {
        let _ = writeln!(
            err,
            "ledgerr-xero: that address carries no code and state. Paste the full address the browser returned."
        );
        return 1;
    };

    match auth.exchange_code(code, state) {
        Ok(_) => {
            // A sign-in lapses after 60 days if it is never used.
            let lapse: DateTime<Utc> = Utc::now() + Duration::days(60);
            let _ = writeln!(
                out,
                "signed in — this sign-in lapses {} if unused.",
                lapse.date_naive()
            );
            0
        }
        Err(e) => {
            let _ = writeln!(err, "ledgerr-xero: {e}");
            1
        }
    }
}

/// The contact text `charges` matches when `--contact` is not given.
const DEFAULT_CONTACT: &str = "Xero";

/// `ledgerr-xero charges --since YYYY-MM-DD [--contact TEXT]`: read-only.
/// For every month from `since` to `today` (UTC), list each charge with date,
/// kind, amount and currency, and reconciled yes / no / not paid; or "not
/// found". Exits 0 also when every month is "not found".
pub fn charges(
    settings: &CliSettings,
    endpoints: &XeroEndpoints,
    since: NaiveDate,
    contact: Option<&str>,
    today: NaiveDate,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let config = XeroConfig {
        client_id: settings.client_id.clone(),
        client_secret: settings.client_secret.clone(),
        redirect_port: settings.redirect_port,
        scopes: parse_scopes(settings.scopes.as_deref()),
    };
    let mut client =
        match XeroClient::with_endpoints(config, settings.token_file.clone(), endpoints.clone()) {
            Ok(c) => c,
            Err(e) => {
                let _ = writeln!(err, "ledgerr-xero: {e}");
                return 1;
            }
        };
    if !client.is_signed_in() {
        let _ = writeln!(
            err,
            "ledgerr-xero: not signed in. Run `ledgerr-xero login` first."
        );
        return 1;
    }
    if !client.has_organisation() {
        // A sign-in that failed after the code exchange left tokens without
        // an organisation; the order of saving is kept, the operator just has
        // to sign in again.
        let _ = writeln!(
            err,
            "ledgerr-xero: sign-in incomplete, run `ledgerr-xero login` again."
        );
        return 1;
    }

    // WHY: without a default the job would print every company expense;
    // `--contact ""` is how the operator sees all.
    let contact = Some(contact.unwrap_or(DEFAULT_CONTACT));

    let end_month = (today.year(), today.month());
    let mut ym = (since.year(), since.month());
    while ym <= end_month {
        let (year, month) = ym;
        let month_start = match NaiveDate::from_ymd_opt(year, month, 1) {
            Some(d) => d,
            None => {
                let _ = writeln!(err, "ledgerr-xero: cannot build a month for {year}-{month}");
                return 1;
            }
        };
        let next = next_month(year, month);
        let month_end = match NaiveDate::from_ymd_opt(next.0, next.1, 1) {
            Some(d) => d,
            None => {
                let _ = writeln!(err, "ledgerr-xero: cannot build a month for {year}-{month}");
                return 1;
            }
        };

        // The first month starts at --since; the current month ends at today.
        let from = if (year, month) == (since.year(), since.month()) {
            since
        } else {
            month_start
        };
        let to = if (year, month) == end_month {
            today + Duration::days(1)
        } else {
            month_end
        };

        match month_charges(&mut client, from, to, contact) {
            Ok(lines) if lines.is_empty() => {
                let _ = writeln!(out, "{year:04}-{month:02} not found");
            }
            Ok(lines) => {
                for line in lines {
                    let _ = writeln!(out, "{line}");
                }
            }
            Err(e) => {
                let _ = writeln!(err, "ledgerr-xero: {e}");
                return 1;
            }
        }

        ym = next;
    }

    let _ = writeln!(
        out,
        "note: a bank line nobody has coded yet is not visible to this API, so \"not found\" is not proof that nothing was charged."
    );
    0
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

/// Charges for one month window (`to` exclusive). A charge is a SPEND* bank
/// transaction that isn't DELETED/VOIDED, or an ACCPAY bill that isn't
/// DRAFT/DELETED/VOIDED, whose contact name, reference or a line description
/// contains the contact text, ignoring case. A transfer is not a charge.
fn month_charges(
    client: &mut XeroClient,
    from: NaiveDate,
    to: NaiveDate,
    contact: Option<&str>,
) -> XeroResult<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();

    let banks = client.get_bank_transactions(from, to)?;
    for tx in banks.iter().filter(|tx| is_bank_charge(tx)).filter(|tx| {
        let mut haystacks: Vec<Option<&str>> = vec![tx.contact.as_deref(), tx.reference.as_deref()];
        haystacks.extend(tx.line_descriptions.iter().map(|s| Some(s.as_str())));
        text_matches(contact, &haystacks)
    }) {
        lines.push(format!(
            "{}  bank transaction  {}  reconciled: {}{}",
            short_date(tx.date.as_deref()),
            money(tx.total.as_ref(), tx.currency.as_deref()),
            yes_no_unknown(tx.is_reconciled),
            contact_suffix(tx.contact.as_deref()),
        ));
    }

    let bills = client.get_invoices_filtered(None, Some("ACCPAY"), Some(from), Some(to))?;
    for bill in bills
        .iter()
        .filter(|inv| is_bill_charge(inv))
        .filter(|inv| {
            let mut haystacks: Vec<Option<&str>> =
                vec![inv.contact.name.as_deref(), inv.reference.as_deref()];
            haystacks.extend(
                inv.line_items
                    .iter()
                    .map(|item| item.description.as_deref()),
            );
            text_matches(contact, &haystacks)
        })
    {
        let reconciled = bill_reconciled(client, bill)?;
        lines.push(format!(
            "{}  bill  {}  reconciled: {}{}",
            short_date(bill.date_string.as_deref()),
            money(bill.total.as_ref(), bill.currency_code.as_deref()),
            reconciled,
            contact_suffix(bill.contact.name.as_deref()),
        ));
    }

    Ok(lines)
}

fn is_bank_charge(tx: &XeroBankTransaction) -> bool {
    let kind = tx.tx_type.to_uppercase();
    kind.starts_with("SPEND")
        && !kind.contains("TRANSFER")
        && tx.status != "DELETED"
        && tx.status != "VOIDED"
}

fn is_bill_charge(inv: &XeroInvoice) -> bool {
    inv.invoice_type == "ACCPAY" && tx_status_ok(&inv.status)
}

fn tx_status_ok(status: &str) -> bool {
    status != "DRAFT" && status != "DELETED" && status != "VOIDED"
}

/// A bill is reconciled only if it has payments and all of them are. One
/// clear no wins; one unknown payment makes the whole bill "unknown" unless
/// another payment is a clear no.
fn bill_reconciled(client: &mut XeroClient, bill: &XeroInvoice) -> XeroResult<&'static str> {
    if bill.payments.is_empty() {
        return Ok("not paid");
    }
    let mut any_no = false;
    let mut any_unknown = false;
    for payment in &bill.payments {
        match client.get_payment(&payment.payment_id)? {
            Some(paid) => match paid.is_reconciled {
                Some(true) => {}
                Some(false) => any_no = true,
                None => any_unknown = true,
            },
            // The payment vanished from the API: its state is unknown.
            None => any_unknown = true,
        }
    }
    Ok(if any_no {
        "no"
    } else if any_unknown {
        "unknown"
    } else {
        "yes"
    })
}

fn text_matches(contact: Option<&str>, haystacks: &[Option<&str>]) -> bool {
    let Some(needle) = contact.map(str::to_lowercase) else {
        return true;
    };
    haystacks
        .iter()
        .filter_map(|h| *h)
        .any(|h| h.to_lowercase().contains(&needle))
}

/// Money printed with at least two decimals (35.1 becomes 35.10); a missing
/// value stays missing, never becomes zero. Extra decimals are never rounded
/// away: 35.125 stays 35.125.
fn money(total: Option<&rust_decimal::Decimal>, currency: Option<&str>) -> String {
    let amount = total
        .map(money_exact)
        .unwrap_or_else(|| "missing".to_string());
    let currency = currency.unwrap_or("missing");
    format!("{amount} {currency}")
}

fn money_exact(total: &rust_decimal::Decimal) -> String {
    // Pad with zeros, never round: 35.1 becomes 35.10, 35.125 stays 35.125.
    let s = total.to_string();
    let (whole, mut frac) = match s.split_once('.') {
        Some((whole, frac)) => (whole.to_string(), frac.to_string()),
        None => (s, String::new()),
    };
    while frac.len() < 2 {
        frac.push('0');
    }
    format!("{whole}.{frac}")
}

/// Show a wire date like `2026-08-13T00:00:00` as its date part. A byte slice
/// could panic inside a multi-byte character, so use a boundary-safe get.
fn short_date(date: Option<&str>) -> String {
    match date {
        Some(d) => d.get(..10).unwrap_or(d).to_string(),
        None => "missing".to_string(),
    }
}

fn yes_no_unknown(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        // Missing stays missing, never becomes "no".
        None => "unknown",
    }
}

fn contact_suffix(contact: Option<&str>) -> String {
    match contact {
        Some(name) => format!(" ({name})"),
        None => String::new(),
    }
}
