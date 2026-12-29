use chrono::NaiveDate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const TITLE_MAX: usize = 200;
const BODY_MAX: usize = 20_000;
const PRODUCT_MAX: usize = 200;
const REQUEST_ID_MAX: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Something does not work.
    Bug,
    /// Something a person has to deal with.
    Referral,
}

/// What a caller hands in. It has no field for the recipient or the ticket system: those are not the caller's to choose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    /// Your own ID for this ticket: up to 100 letters, digits, `.`, `_`, `:` or `-`. Send the same one when you try again.
    pub request_id: String,
    pub kind: Kind,
    /// One line, 200 characters at most.
    pub title: String,
    /// What happened, 20000 characters at most. No passwords or codes.
    pub body: String,
    /// The product or site it is about, if known.
    #[serde(default)]
    pub product: String,
    /// Whether the person reporting it has proven who they are.
    #[serde(default)]
    pub reporter_authenticated: bool,
    /// Last day the ticket may be kept. The gate's own limit applies if it is sooner, or if this is left out.
    #[serde(default)]
    pub expires_on: Option<NaiveDate>,
}

impl Submission {
    /// Tidied, or why not.
    pub(crate) fn checked(mut self) -> Result<Self, String> {
        let id_ok = |c: char| c.is_ascii_alphanumeric() || "._:-".contains(c);
        if self.request_id.is_empty()
            || self.request_id.len() > REQUEST_ID_MAX
            || !self.request_id.chars().all(id_ok)
        {
            return Err(format!(
                "request_id must be 1 to {REQUEST_ID_MAX} letters, digits, or . _ : -"
            ));
        }
        self.title = one_line(&self.title);
        self.product = one_line(&self.product);
        self.body = self
            .body
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        self.body = self.body.trim().to_owned();
        let within = |s: &str, max| s.chars().count() <= max;
        if self.title.is_empty() || !within(&self.title, TITLE_MAX) {
            return Err(format!("title must be 1 to {TITLE_MAX} characters"));
        }
        if self.body.is_empty() || !within(&self.body, BODY_MAX) {
            return Err(format!("body must be 1 to {BODY_MAX} characters"));
        }
        if !within(&self.product, PRODUCT_MAX) {
            return Err(format!("product must be at most {PRODUCT_MAX} characters"));
        }
        Ok(self)
    }
}

fn one_line(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the ticket system gets, and what has to come back unchanged before a case number exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub title: String,
    /// Markdown.
    pub body: String,
    pub recipient: String,
}

impl Ticket {
    /// What people wrote goes in a code block. A link or image in it is then text: it cannot pass for ours, and opening the
    /// ticket loads nothing.
    pub(crate) fn new(
        caller: &str,
        s: &Submission,
        expires_on: NaiveDate,
        recipient: &str,
    ) -> Self {
        let text = if s.product.is_empty() {
            s.body.clone()
        } else {
            format!("product: {}\n\n{}", s.product, s.body)
        };
        let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest.max(2) + 1);
        let kind = match s.kind {
            Kind::Bug => "bug",
            Kind::Referral => "referral",
        };
        let proven = if s.reporter_authenticated {
            "yes"
        } else {
            "no"
        };
        Self {
            title: s.title.clone(),
            body: format!(
                "kind: {kind}  \nfiled by: {caller}  \nreporter authenticated: {proven}  \ndelete after: {expires_on}\n\n{fence}text\n{text}\n{fence}"
            ),
            recipient: recipient.to_owned(),
        }
    }
}
