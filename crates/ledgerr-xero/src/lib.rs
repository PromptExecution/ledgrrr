pub mod auth;
pub mod cli;
pub mod client;
pub mod error;
pub mod types;

pub use auth::{default_scopes, parse_scopes, XeroAuth, XeroConfig, XeroEndpoints, XeroTokens};
pub use client::XeroClient;
pub use error::{XeroError, XeroResult};
pub use types::{
    XeroAccount, XeroBankAccount, XeroBankTransaction, XeroContact, XeroEntityRef, XeroInvoice,
    XeroPayment, XeroTenant,
};
