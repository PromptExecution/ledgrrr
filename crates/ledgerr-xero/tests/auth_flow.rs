//! Token file durability, save-before-first-use ordering, rotation and the
//! connections (tenant) rules (task items 2 and 4).
#![cfg(unix)] // mode 0600 and unwritable-folder checks are Unix filesystem behaviour

mod support;

use std::os::unix::fs::PermissionsExt;

use std::path::{Path, PathBuf};

use support::{connection, token_response, FakeResponse, FakeServer};

use ledgerr_xero::auth::{XeroAuth, XeroConfig, XeroTokens};
use ledgerr_xero::XeroEndpoints;

fn endpoints(server: &FakeServer) -> XeroEndpoints {
    XeroEndpoints {
        authorize_url: "http://unused.invalid/authorize".into(),
        token_url: format!("{}/connect/token", server.base()),
        connections_url: format!("{}/connections", server.base()),
        api_base: format!("{}/api.xro/2.0", server.base()),
    }
}

fn config() -> XeroConfig {
    XeroConfig {
        client_id: "client-a".into(),
        client_secret: "secret-a".into(),
        redirect_port: 8080,
        scopes: Vec::new(),
    }
}

fn token_path(dir: &Path) -> PathBuf {
    dir.join("xero-tokens.json")
}

#[test]
fn save_tokens_writes_mode_0600() {
    let dir = tempfile::tempdir().unwrap();
    let path = token_path(dir.path());
    let auth = XeroAuth::new(config(), path.clone());
    let tokens = XeroTokens {
        access_token: "token-a".into(),
        refresh_token: Some("refresh-a".into()),
        expires_at: chrono::Utc::now(),
        tenant_id: Some("tenant-a".into()),
        tenant_name: None,
    };
    auth.save_tokens(&tokens).unwrap();

    use std::os::unix::fs::MetadataExt;
    let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn old_token_file_survives_a_failed_write_whole() {
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let path = token_path(&locked);
    std::fs::write(&path, b"OLD CONTENT").unwrap();

    // Make the folder unwritable so the new temporary file cannot be created.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

    let auth = XeroAuth::new(config(), path.clone());
    let tokens = XeroTokens {
        access_token: "token-new".into(),
        refresh_token: None,
        expires_at: chrono::Utc::now(),
        tenant_id: None,
        tenant_name: None,
    };
    let result = auth.save_tokens(&tokens);

    // Restore so the directory can be listed and cleaned up.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(result.is_err(), "save into an unwritable folder must fail");
    assert_eq!(std::fs::read(&path).unwrap(), b"OLD CONTENT");
    // No leftover temporary file.
    let entries: Vec<String> = std::fs::read_dir(&locked)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["xero-tokens.json".to_string()]);
}

#[test]
fn tokens_are_saved_before_the_new_access_token_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-fresh", "refresh-fresh")),
        FakeResponse::json(
            &serde_json::to_string(&vec![connection(
                "tenant-a",
                "ORGANISATION",
                Some("Example Org"),
            )])
            .unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(dir.path()), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let tokens = auth
        .exchange_code("code-a".into(), query_param(&url, "state"))
        .unwrap();
    assert_eq!(tokens.access_token, "token-fresh");
    assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-fresh"));

    let log = server.log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].method, "POST");
    assert!(log[0].path.ends_with("/connect/token"));
    assert_eq!(log[1].method, "GET");
    assert!(log[1].path.ends_with("/connections"));
    server.stop();
}

#[test]
fn a_failed_save_stops_before_any_api_call() {
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-fresh", "refresh-fresh")),
        FakeResponse::json(
            &serde_json::to_string(&vec![connection(
                "tenant-a",
                "ORGANISATION",
                Some("Example Org"),
            )])
            .unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(&locked), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let result = auth.exchange_code("code-a".into(), query_param(&url, "state"));

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(result.is_err(), "failed save must reach the caller");
    let log = server.log();
    assert_eq!(
        log.len(),
        1,
        "only the token endpoint may be called; the connections fetch must not follow a failed save"
    );
    assert!(log[0].path.ends_with("/connect/token"));
    server.stop();
}

#[test]
fn rotation_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![FakeResponse::json(&token_response(
        "token-2",
        "refresh-2",
    ))]);

    let path = token_path(dir.path());
    let auth = XeroAuth::with_endpoints(config(), path.clone(), endpoints(&server));
    let old = XeroTokens {
        access_token: "token-1".into(),
        refresh_token: Some("refresh-1".into()),
        expires_at: chrono::Utc::now(),
        tenant_id: Some("tenant-a".into()),
        tenant_name: Some("Example Org".into()),
    };
    let new = auth.refresh_tokens(&old).unwrap();
    assert_eq!(new.refresh_token.as_deref(), Some("refresh-2"));

    let stored = auth.load_tokens().unwrap().expect("stored tokens");
    assert_eq!(stored.refresh_token.as_deref(), Some("refresh-2"));
    assert_eq!(stored.access_token, "token-2");
    assert_eq!(stored.tenant_id.as_deref(), Some("tenant-a"));
    server.stop();
}

#[test]
fn two_organisations_is_an_error_naming_the_count() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-a", "refresh-a")),
        FakeResponse::json(
            &serde_json::to_string(&vec![
                connection("tenant-a", "ORGANISATION", Some("Example Org One")),
                connection("tenant-b", "ORGANISATION", Some("Example Org Two")),
            ])
            .unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(dir.path()), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let err = auth
        .exchange_code("code-a".into(), query_param(&url, "state"))
        .unwrap_err();
    let text = format!("{err}");
    assert!(text.contains('2'), "error must say how many: {text}");
    assert!(
        text.to_lowercase().contains("disconnect"),
        "error must say what to do: {text}"
    );
    assert!(
        !text.contains("Example Org One") && !text.contains("tenant-a"),
        "no organisation id or name in the error: {text}"
    );
    server.stop();
}

#[test]
fn one_organisation_plus_a_practice_picks_the_organisation() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-a", "refresh-a")),
        FakeResponse::json(
            &serde_json::to_string(&vec![
                connection("tenant-p", "PRACTICEMANAGER", Some("Example Practice")),
                connection("tenant-a", "ORGANISATION", Some("Example Org")),
            ])
            .unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(dir.path()), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let tokens = auth
        .exchange_code("code-a".into(), query_param(&url, "state"))
        .unwrap();
    assert_eq!(tokens.tenant_id.as_deref(), Some("tenant-a"));
    assert_eq!(tokens.tenant_name.as_deref(), Some("Example Org"));
    server.stop();
}

#[test]
fn no_organisation_connection_is_no_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-a", "refresh-a")),
        FakeResponse::json(
            &serde_json::to_string(&vec![connection(
                "tenant-p",
                "PRACTICEMANAGER",
                Some("Example Practice"),
            )])
            .unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(dir.path()), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let err = auth
        .exchange_code("code-a".into(), query_param(&url, "state"))
        .unwrap_err();
    assert!(
        format!("{err}").contains("tenant"),
        "expected the NoTenant error, got: {err}"
    );
    server.stop();
}

#[test]
fn a_null_tenant_name_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let server = FakeServer::queued(vec![
        FakeResponse::json(&token_response("token-a", "refresh-a")),
        FakeResponse::json(
            &serde_json::to_string(&vec![connection("tenant-a", "ORGANISATION", None)]).unwrap(),
        ),
    ]);

    let mut auth = XeroAuth::with_endpoints(config(), token_path(dir.path()), endpoints(&server));
    let url = auth.get_auth_url().unwrap();
    let tokens = auth
        .exchange_code("code-a".into(), query_param(&url, "state"))
        .unwrap();
    assert_eq!(tokens.tenant_id.as_deref(), Some("tenant-a"));
    assert_eq!(tokens.tenant_name, None);
    server.stop();
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Read one query parameter out of the auth URL the flow just printed.
fn query_param(url: &str, name: &str) -> String {
    let parsed = url::Url::parse(url).expect("auth URL parses");
    parsed
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| panic!("auth URL has no {name} parameter"))
}
