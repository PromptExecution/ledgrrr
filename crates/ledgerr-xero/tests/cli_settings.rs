//! CLI settings from the environment (task item 5): missing or empty means
//! one clear line and exit 2. One test function because env is process-wide.
mod support;

use ledgerr_xero::cli;

const KEYS: [&str; 5] = [
    "XERO_CLIENT_ID",
    "XERO_CLIENT_SECRET",
    "XERO_SCOPES",
    "XERO_REDIRECT_PORT",
    "XERO_TOKEN_FILE",
];

fn run_code(args: &[&str]) -> (i32, String) {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::<u8>::new();
    let mut err = Vec::<u8>::new();
    let code = cli::run(&args, &mut out, &mut err);
    (code, String::from_utf8(err).unwrap())
}

#[test]
fn settings_require_id_secret_and_token_file_and_reject_empty_values() {
    for key in KEYS {
        std::env::remove_var(key);
    }

    let (code, err) = run_code(&[]);
    assert_eq!(code, 2);
    assert_eq!(err.lines().count(), 1, "one clear line: {err:?}");
    assert!(err.contains("XERO_CLIENT_ID"), "{err}");
    // Messages name the binary as ledgerr-xero.
    assert!(err.contains("ledgerr-xero:"), "{err}");

    std::env::set_var("XERO_CLIENT_ID", "client-a");
    let (code, err) = run_code(&["login"]);
    assert_eq!(code, 2);
    assert!(err.contains("XERO_CLIENT_SECRET"), "{err}");

    std::env::set_var("XERO_CLIENT_SECRET", "secret-a");
    let (code, err) = run_code(&["login"]);
    assert_eq!(code, 2);
    assert!(err.contains("XERO_TOKEN_FILE"), "{err}");

    // Empty counts as missing.
    std::env::set_var("XERO_TOKEN_FILE", "");
    let (code, err) = run_code(&["login"]);
    assert_eq!(code, 2);
    assert!(err.contains("XERO_TOKEN_FILE"), "{err}");

    // All set: parsing works and optional values are honoured.
    std::env::set_var("XERO_TOKEN_FILE", "/tmp/example-xero-tokens.json");
    std::env::set_var("XERO_REDIRECT_PORT", "9090");
    std::env::set_var(
        "XERO_SCOPES",
        "accounting.contacts.read accounting.settings.read",
    );
    let settings = cli::settings_from_env().expect("complete settings");
    assert_eq!(settings.client_id, "client-a");
    assert_eq!(settings.client_secret, "secret-a");
    assert_eq!(settings.redirect_port, 9090);
    assert_eq!(
        settings.token_file.to_string_lossy(),
        "/tmp/example-xero-tokens.json"
    );
    assert_eq!(
        settings.scopes.as_deref(),
        Some("accounting.contacts.read accounting.settings.read")
    );

    // Unknown subcommand: usage, exit 2.
    let (code, err) = run_code(&["nonsense"]);
    assert_eq!(code, 2);
    assert!(err.contains("usage"), "{err}");

    // charges without --since: usage, exit 2.
    let (code, err) = run_code(&["charges"]);
    assert_eq!(code, 2);
    assert!(err.contains("--since"), "{err}");

    for key in KEYS {
        std::env::remove_var(key);
    }
}
