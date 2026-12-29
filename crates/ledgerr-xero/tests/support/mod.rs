//! Shared fake Xero server for ledgerr-xero tests.
//!
//! A tiny HTTP/1.1 server on 127.0.0.1 (std TcpListener only). Tests hand it a
//! handler (or a queued list of responses) and it records every request so
//! ordering can be asserted. Nothing here ever touches the real Xero.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct FakeRequest {
    pub method: String,
    pub path: String,
    /// Query parameters, percent-decoded.
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl FakeRequest {
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    pub fn query_value(&self, name: &str) -> Option<String> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }

    /// The `where` clause of a Xero list query, percent-decoded.
    pub fn where_clause(&self) -> Option<String> {
        self.query_value("where")
    }
}

#[derive(Clone)]
pub struct FakeResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl FakeResponse {
    pub fn json(body: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.into(),
        }
    }

    pub fn with_status(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.into(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

pub type Handler = Arc<dyn Fn(&FakeRequest) -> FakeResponse + Send + Sync>;

pub struct FakeServer {
    pub addr: SocketAddr,
    log: Arc<Mutex<Vec<FakeRequest>>>,
    stop: Arc<AtomicBool>,
}

impl FakeServer {
    /// Start a server whose every response comes from `handler`.
    pub fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let addr = listener.local_addr().expect("fake server local addr");
        let log: Arc<Mutex<Vec<FakeRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let (log_thread, stop_thread) = (Arc::clone(&log), Arc::clone(&stop));
        let handler_thread = Arc::clone(&handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        let log = Arc::clone(&log_thread);
                        let handler = Arc::clone(&handler_thread);
                        std::thread::spawn(move || {
                            if let Ok(request) = read_request(&stream) {
                                log.lock().expect("log lock").push(request.clone());
                                let response = handler(&request);
                                let _ = write_response(&stream, &response);
                            }
                        });
                    }
                    Err(_) => break,
                }
            }
        });

        Self { addr, log, stop }
    }

    /// Start a server that replies with `responses` in order; once the queue
    /// is empty it answers 500 so a stray extra request is obvious.
    pub fn queued(responses: Vec<FakeResponse>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let queue_thread = Arc::clone(&queue);
        Self::start(Arc::new(move |_request: &FakeRequest| {
            let mut q = queue_thread.lock().expect("queue lock");
            q.pop_front().unwrap_or_else(|| {
                FakeResponse::with_status(500, "{\"unexpected extra request\":true}")
            })
        }))
    }

    /// Base URL, e.g. `http://127.0.0.1:34567`.
    pub fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Every request received so far, in order.
    pub fn log(&self) -> Vec<FakeRequest> {
        self.log.lock().expect("log lock").clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn read_request(stream: &TcpStream) -> std::io::Result<FakeRequest> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name.to_string(), value));
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target.clone(), Vec::new()),
    };

    Ok(FakeRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(byte) = u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                    16,
                ) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn write_response(stream: &TcpStream, response: &FakeResponse) -> std::io::Result<()> {
    let mut out = stream.try_clone()?;
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    };
    write!(out, "HTTP/1.1 {} {}\r\n", response.status, reason)?;
    for (name, value) in &response.headers {
        write!(out, "{name}: {value}\r\n")?;
    }
    write!(
        out,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        response.body.len()
    )?;
    out.write_all(response.body.as_bytes())?;
    out.flush()?;
    Ok(())
}

// ── Invented Xero-shaped JSON builders ────────────────────────────────────────

/// One bank transaction row, exactly the shape Xero sends on the wire.
pub fn bank_tx(id: &str, kind: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "BankTransactionID": id,
        "Type": kind,
        "Status": status,
        "IsReconciled": false,
        "Contact": {"ContactID": "contact-a", "Name": "Example Pty Ltd"},
        "DateString": "2026-08-13T00:00:00",
        "Date": "/Date(1476316800000+0000)/",
        "Reference": "REF-1",
        "CurrencyCode": "AUD",
        "SubTotal": 10,
        "TotalTax": 0,
        "Total": 10.5,
        "LineItems": [{"Description": "Consulting for Example Pty Ltd"}],
    })
}

/// One ACCPAY bill row, exactly the shape Xero sends on the wire.
pub fn bill(id: &str, total: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "InvoiceID": id,
        "Type": "ACCPAY",
        "Status": "AUTHORISED",
        "Contact": {"ContactID": "contact-b", "Name": "Example Supplies"},
        "DateString": "2026-08-20T00:00:00",
        "Reference": "BILL-1",
        "CurrencyCode": "NZD",
        "Total": total,
        "LineItems": [{"Description": "Printer paper"}],
        "Payments": [],
    })
}

/// A `BankTransactions` page with the pagination object Xero sends.
pub fn bank_page(rows: &[serde_json::Value], page: u32, page_count: u32) -> String {
    serde_json::json!({
        "pagination": {"page": page, "pageSize": 100, "pageCount": page_count, "itemCount": 0},
        "BankTransactions": rows,
    })
    .to_string()
}

/// An `Invoices` page with the pagination object Xero sends.
pub fn invoice_page(rows: &[serde_json::Value], page: u32, page_count: u32) -> String {
    serde_json::json!({
        "pagination": {"page": page, "pageSize": 100, "pageCount": page_count, "itemCount": 0},
        "Invoices": rows,
    })
    .to_string()
}

/// A connections list entry.
pub fn connection(
    tenant_id: &str,
    tenant_type: &str,
    tenant_name: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": format!("conn-{tenant_id}"),
        "authEventId": "auth-event-1",
        "tenantId": tenant_id,
        "tenantType": tenant_type,
        "tenantName": tenant_name,
    })
}

/// The status values Xero accepts in a `Status==` filter. ACCPAY and the
/// other kinds are Types, not Statuses.
pub const VALID_INVOICE_STATUSES: [&str; 6] = [
    "DRAFT",
    "SUBMITTED",
    "AUTHORISED",
    "PAID",
    "VOIDED",
    "DELETED",
];

/// Strict Xero-shaped `where` handling for the fake server:
/// - a `Status==` clause with a value that is not a real status is answered
///   with 400 (Xero would never match it);
/// - a `Type==` clause keeps only rows whose `Type` field matches.
pub fn strict_rows(
    req: &FakeRequest,
    rows: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, FakeResponse> {
    let mut out = rows;
    if let Some(where_clause) = req.where_clause() {
        for clause in where_clause.split(" AND ") {
            let clause = clause.trim();
            if let Some(value) = clause.strip_prefix("Status==") {
                let value = value.trim().trim_matches('"');
                if !VALID_INVOICE_STATUSES.contains(&value) {
                    return Err(FakeResponse::with_status(
                        400,
                        r#"{"Title":"400 Bad Request"}"#,
                    ));
                }
            }
            if let Some(value) = clause.strip_prefix("Type==") {
                let value = value.trim().trim_matches('"').to_string();
                out.retain(|row| row.get("Type").and_then(|t| t.as_str()) == Some(value.as_str()));
            }
        }
    }
    Ok(out)
}

pub fn token_response(access: &str, refresh: &str) -> String {
    serde_json::json!({
        "access_token": access,
        "expires_in": 1800,
        "refresh_token": refresh,
        "token_type": "Bearer",
    })
    .to_string()
}
