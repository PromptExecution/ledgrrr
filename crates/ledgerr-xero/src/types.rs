use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// ── Contacts ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroContact {
    #[serde(rename = "ContactID")]
    pub contact_id: String,
    pub name: String,
    #[serde(default)]
    pub email_address: Option<String>,
    #[serde(default)]
    pub is_supplier: bool,
    #[serde(default)]
    pub is_customer: bool,
    #[serde(default)]
    pub tax_number: Option<String>,
    #[serde(default)]
    pub account_number: Option<String>,
    #[serde(default)]
    pub contact_status: Option<String>,
}

impl XeroContact {
    pub fn id(&self) -> &str {
        &self.contact_id
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ContactsResponse {
    pub contacts: Vec<XeroContact>,
}

// ── Chart of Accounts ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroAccount {
    #[serde(rename = "AccountID")]
    pub account_id: String,
    pub code: Option<String>,
    pub name: String,
    #[serde(rename = "Type")]
    pub account_type: String,
    pub description: Option<String>,
    #[serde(default)]
    pub currency_code: Option<String>,
    pub status: Option<String>,
}

impl XeroAccount {
    pub fn id(&self) -> &str {
        &self.account_id
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct AccountsResponse {
    pub accounts: Vec<XeroAccount>,
}

// ── Bank Accounts ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroBankAccount {
    #[serde(rename = "AccountID")]
    pub account_id: String,
    pub name: String,
    pub bank_account_number: Option<String>,
    pub bank_account_type: Option<String>,
    pub currency_code: String,
    pub status: Option<String>,
}

impl XeroBankAccount {
    pub fn id(&self) -> &str {
        &self.account_id
    }
}

// ── Invoices ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroInvoice {
    #[serde(rename = "InvoiceID")]
    pub invoice_id: String,
    #[serde(default)]
    pub invoice_number: Option<String>,
    pub contact: XeroContactRef,
    pub date: Option<String>,
    #[serde(default)]
    pub date_string: Option<String>,
    pub due_date: Option<String>,
    #[serde(default)]
    pub amount_due: Option<Decimal>,
    #[serde(default)]
    pub amount_paid: Option<Decimal>,
    pub status: String,
    #[serde(rename = "Type")]
    pub invoice_type: String,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub currency_code: Option<String>,
    #[serde(default)]
    pub total: Option<Decimal>,
    #[serde(default)]
    pub line_items: Vec<XeroLineItem>,
    #[serde(default)]
    pub payments: Vec<XeroInvoicePayment>,
}

impl XeroInvoice {
    pub fn id(&self) -> &str {
        &self.invoice_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroContactRef {
    #[serde(rename = "ContactID")]
    pub contact_id: String,
    #[serde(default)]
    pub name: Option<String>,
}

// WHY: XeroInvoice is now deserialized through the wire struct below (paging
// wrappers); it stays a plain Serialize output type.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InvoiceWire {
    #[serde(rename = "InvoiceID")]
    pub invoice_id: String,
    #[serde(default)]
    pub invoice_number: Option<String>,
    #[serde(default)]
    pub contact: Option<XeroContactRef>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub date_string: Option<String>,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default)]
    pub amount_due: Option<Decimal>,
    #[serde(default)]
    pub amount_paid: Option<Decimal>,
    #[serde(default)]
    pub status: String,
    #[serde(rename = "Type")]
    pub invoice_type: String,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub currency_code: Option<String>,
    #[serde(default)]
    pub total: Option<Decimal>,
    #[serde(default)]
    pub line_items: Vec<XeroLineItem>,
    #[serde(default)]
    pub payments: Vec<XeroInvoicePayment>,
}

impl From<InvoiceWire> for XeroInvoice {
    fn from(w: InvoiceWire) -> Self {
        Self {
            invoice_id: w.invoice_id,
            invoice_number: w.invoice_number,
            // Xero always sends a contact on an invoice; a missing one stays
            // an empty ref rather than a fabricated name.
            contact: w.contact.unwrap_or(XeroContactRef {
                contact_id: String::new(),
                name: None,
            }),
            date: w.date,
            date_string: w.date_string,
            due_date: w.due_date,
            amount_due: w.amount_due,
            amount_paid: w.amount_paid,
            status: w.status,
            invoice_type: w.invoice_type,
            reference: w.reference,
            currency_code: w.currency_code,
            total: w.total,
            line_items: w.line_items,
            payments: w.payments,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroLineItem {
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct XeroInvoicePayment {
    #[serde(rename = "PaymentID")]
    pub payment_id: String,
    #[serde(default)]
    pub amount: Option<Decimal>,
    #[serde(default)]
    pub date: Option<String>,
}

// ── Bank Transactions ────────────────────────────────────────────────────────

/// One bank transaction, as returned by `BankTransactions`. Missing values
/// stay missing: Contact, Reference and DateString can be absent on the wire.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct XeroBankTransaction {
    #[serde(default)]
    pub bank_transaction_id: Option<String>,
    /// SPEND, SPEND-OVERPAYMENT, SPEND-PREPAYMENT, SPEND-TRANSFER and the
    /// same with RECEIVE.
    pub tx_type: String,
    /// AUTHORISED, DELETED or VOIDED.
    pub status: String,
    /// Missing stays missing: a bank transaction without IsReconciled is
    /// printed "unknown", never a fabricated "no".
    pub is_reconciled: Option<bool>,
    /// The wire `DateString`, when present.
    pub date: Option<String>,
    /// The contact name, when a Contact was sent.
    pub contact: Option<String>,
    pub reference: Option<String>,
    pub total: Option<Decimal>,
    pub currency: Option<String>,
    pub line_descriptions: Vec<String>,
}

// WHY: XeroBankTransaction is built from the wire struct below; it is a plain
// output type.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct BankTransactionWire {
    // WHY: PascalCase would guess "BankTransactionId"; the wire says
    // "BankTransactionID".
    #[serde(default, rename = "BankTransactionID")]
    pub bank_transaction_id: Option<String>,
    #[serde(rename = "Type")]
    pub tx_type: String,
    pub status: String,
    #[serde(default)]
    pub is_reconciled: Option<bool>,
    #[serde(default)]
    pub date_string: Option<String>,
    #[serde(default)]
    pub contact: Option<BankContactWire>,
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub total: Option<Decimal>,
    #[serde(default)]
    pub currency_code: Option<String>,
    #[serde(default)]
    pub line_items: Vec<XeroLineItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct BankContactWire {
    #[serde(default)]
    pub name: Option<String>,
}

impl From<BankTransactionWire> for XeroBankTransaction {
    fn from(w: BankTransactionWire) -> Self {
        Self {
            bank_transaction_id: w.bank_transaction_id,
            tx_type: w.tx_type,
            status: w.status,
            is_reconciled: w.is_reconciled,
            date: w.date_string,
            contact: w.contact.and_then(|c| c.name),
            reference: w.reference,
            total: w.total,
            currency: w.currency_code,
            line_descriptions: w
                .line_items
                .into_iter()
                .filter_map(|item| item.description)
                .collect(),
        }
    }
}

// ── Payments ──────────────────────────────────────────────────────────────────

/// One payment, as returned by `GET Payments/{PaymentID}`. A missing
/// IsReconciled stays missing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct XeroPayment {
    pub payment_id: String,
    pub status: Option<String>,
    pub is_reconciled: Option<bool>,
    pub amount: Option<Decimal>,
    pub date: Option<String>,
}

// WHY: XeroPayment is built from the wire struct below.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PaymentWire {
    #[serde(rename = "PaymentID")]
    pub payment_id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub is_reconciled: Option<bool>,
    #[serde(default)]
    pub amount: Option<Decimal>,
    #[serde(default)]
    pub date: Option<String>,
}

impl From<PaymentWire> for XeroPayment {
    fn from(w: PaymentWire) -> Self {
        Self {
            payment_id: w.payment_id,
            status: w.status,
            is_reconciled: w.is_reconciled,
            amount: w.amount,
            date: w.date,
        }
    }
}

// WHY: dead code — the paging wrappers in client.rs deserialize each page
// inline; nothing reads this struct.
// #[derive(Debug, Deserialize)]
// #[serde(rename_all = "PascalCase")]
// pub(crate) struct InvoicesResponse {
//     pub invoices: Vec<InvoiceWire>,
// }

// ── Organization / Tenant ─────────────────────────────────────────────────────

// WHY: no derived Debug — it would print the organisation id and name.
// #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XeroTenant {
    pub tenant_id: String,
    pub tenant_name: String,
    pub tenant_type: String,
}

impl fmt::Debug for XeroTenant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XeroTenant")
            .field("tenant_id", &"<redacted>")
            .field("tenant_name", &"<redacted>")
            .field("tenant_type", &self.tenant_type)
            .finish()
    }
}

/// Compact representation for agent display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XeroEntityRef {
    pub entity_type: String,
    pub xero_id: String,
    pub display_name: String,
}

impl From<&XeroContact> for XeroEntityRef {
    fn from(c: &XeroContact) -> Self {
        Self {
            entity_type: "contact".into(),
            xero_id: c.contact_id.clone(),
            display_name: c.name.clone(),
        }
    }
}

impl From<&XeroBankAccount> for XeroEntityRef {
    fn from(b: &XeroBankAccount) -> Self {
        Self {
            entity_type: "bank_account".into(),
            xero_id: b.account_id.clone(),
            display_name: b.name.clone(),
        }
    }
}

impl From<&XeroAccount> for XeroEntityRef {
    fn from(a: &XeroAccount) -> Self {
        Self {
            entity_type: "account".into(),
            xero_id: a.account_id.clone(),
            display_name: a.name.clone(),
        }
    }
}
