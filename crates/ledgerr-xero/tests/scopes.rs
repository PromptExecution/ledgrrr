//! Default scopes and XERO_SCOPES parsing (task item 1).
use ledgerr_xero::{default_scopes, parse_scopes};

#[test]
fn default_scopes_are_exactly_the_six_free_plan_scopes() {
    assert_eq!(
        default_scopes(),
        vec![
            "accounting.contacts.read",
            "accounting.settings.read",
            "accounting.invoices.read",
            "accounting.payments.read",
            "accounting.banktransactions.read",
            "offline_access",
        ]
    );
}

#[test]
fn parse_scopes_empty_or_unset_means_default() {
    assert_eq!(parse_scopes(None), default_scopes());
    assert_eq!(parse_scopes(Some("")), default_scopes());
    assert_eq!(parse_scopes(Some("   ")), default_scopes());
    assert_eq!(parse_scopes(Some(" ,  ")), default_scopes());
}

#[test]
fn parse_scopes_splits_on_spaces_and_commas_and_trims() {
    assert_eq!(
        parse_scopes(Some(" accounting.contacts.read ,accounting.settings.read ")),
        vec![
            "accounting.contacts.read".to_string(),
            "accounting.settings.read".to_string()
        ]
    );
    assert_eq!(
        parse_scopes(Some("a.read b.read,c.read,d.read")),
        vec![
            "a.read".to_string(),
            "b.read".to_string(),
            "c.read".to_string(),
            "d.read".to_string()
        ]
    );
}
