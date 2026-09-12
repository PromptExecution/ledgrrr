//! Tenant-neutral discovery of Entra-registered Ledgrrr backends.
//!
//! The caller supplies delegated Microsoft Graph responses. This module does
//! not contain tenant IDs, app IDs, deployment names, or credentials.

use ledgrrr_settings::{BackendProfile, BackendRegistry};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

const LEDGRRR_TAG: &str = "ledgrrr-backend";

#[derive(Debug, Error)]
pub enum BackendDiscoveryError {
    #[error("invalid Microsoft Graph response: {0}")]
    InvalidResponse(String),
    #[error("Microsoft Graph request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Microsoft Graph returned HTTP {status}: {body}")]
    Http {
        status: reqwest::StatusCode,
        body: String,
    },
}

#[derive(Debug, Deserialize)]
struct GraphCollection {
    value: Vec<Value>,
}

/// Minimal delegated Microsoft Graph client for backend discovery.
///
/// Token acquisition is deliberately injected by the caller. The desktop
/// shell owns interactive Entra sign-in; this client only uses the resulting
/// delegated access token and never stores it.
pub struct EntraGraphClient {
    graph_base_url: String,
    http: reqwest::blocking::Client,
}

impl EntraGraphClient {
    pub fn new() -> Self {
        Self::with_base_url("https://graph.microsoft.com/v1.0".to_string())
    }

    pub fn with_base_url(graph_base_url: String) -> Self {
        Self {
            graph_base_url: graph_base_url.trim_end_matches('/').to_string(),
            http: reqwest::blocking::Client::new(),
        }
    }

    /// Walk Graph for all Ledgrrr service principals and the user's assigned
    /// application roles, then return the accessible backend intersection.
    pub fn discover(
        &self,
        access_token: &str,
        user_object_id: &str,
    ) -> Result<BackendRegistry, BackendDiscoveryError> {
        let service_principals = self.fetch_collection(
            access_token,
            format!(
                "{}/servicePrincipals?$filter=tags/any(t:t%20eq%20'{}')&$select=id,appId,displayName,tags",
                self.graph_base_url, LEDGRRR_TAG
            ),
        )?;
        let assignments = self.fetch_collection(
            access_token,
            format!(
                "{}/users/{}/appRoleAssignments?$select=resourceId,appRoleId",
                self.graph_base_url, user_object_id
            ),
        )?;
        discover_accessible_backends(
            &serde_json::to_string(&service_principals)
                .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?,
            &serde_json::to_string(&assignments)
                .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?,
        )
    }

    fn fetch_collection(
        &self,
        access_token: &str,
        initial_url: String,
    ) -> Result<Value, BackendDiscoveryError> {
        let mut next_url = Some(initial_url);
        let mut values = Vec::new();
        while let Some(url) = next_url.take() {
            let response = self.http.get(url).bearer_auth(access_token).send()?;
            let status = response.status();
            let body = response.text()?;
            if !status.is_success() {
                return Err(BackendDiscoveryError::Http { status, body });
            }
            let page: GraphCollection = serde_json::from_str(&body)
                .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?;
            values.extend(page.value);
            let parsed: Value = serde_json::from_str(&body)
                .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?;
            next_url = parsed
                .get("@odata.nextLink")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        Ok(serde_json::json!({ "value": values }))
    }
}

impl Default for EntraGraphClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the accessible backend registry from service principals and the
/// signed-in user's `/appRoleAssignments` response. The assignment endpoint
/// is already scoped by delegated Graph authorization.
pub fn discover_accessible_backends(
    service_principals_json: &str,
    assignments_json: &str,
) -> Result<BackendRegistry, BackendDiscoveryError> {
    let service_principals: GraphCollection = serde_json::from_str(service_principals_json)
        .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?;
    let assignments: GraphCollection = serde_json::from_str(assignments_json)
        .map_err(|error| BackendDiscoveryError::InvalidResponse(error.to_string()))?;

    let assigned_resource_ids: std::collections::HashSet<&str> = assignments
        .value
        .iter()
        .filter_map(|assignment| assignment.get("resourceId").and_then(Value::as_str))
        .collect();

    let mut registry = BackendRegistry::default();
    for service_principal in service_principals.value {
        let Some(object_id) = service_principal.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !assigned_resource_ids.contains(object_id) {
            continue;
        }
        let tags = service_principal
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| tags.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        if !tags.contains(&LEDGRRR_TAG) {
            continue;
        }
        let Some(backend_id) = service_principal.get("appId").and_then(Value::as_str) else {
            continue;
        };
        let metadata = Metadata::from_tags(&tags);
        let Some(endpoint_url) = metadata.endpoint else {
            continue;
        };
        registry.upsert(BackendProfile {
            backend_id: backend_id.to_string(),
            service_principal_id: object_id.to_string(),
            display_name: service_principal
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(backend_id)
                .to_string(),
            endpoint_url,
            audience: metadata.audience.unwrap_or_else(|| backend_id.to_string()),
            capabilities: metadata.capabilities,
            accounts: metadata.accounts,
            processes: metadata.processes,
            models: metadata.models,
        });
    }
    Ok(registry)
}

#[derive(Default)]
struct Metadata {
    endpoint: Option<String>,
    audience: Option<String>,
    capabilities: Vec<String>,
    accounts: Vec<String>,
    processes: Vec<String>,
    models: Vec<String>,
}

impl Metadata {
    fn from_tags(tags: &[&str]) -> Self {
        let mut metadata = Self::default();
        for tag in tags {
            let Some((key, value)) = tag
                .strip_prefix("ledgrrr:")
                .and_then(|tag| tag.split_once('='))
            else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            match key {
                "endpoint" => metadata.endpoint = Some(value.to_string()),
                "audience" => metadata.audience = Some(value.to_string()),
                "capability" => metadata.capabilities.push(value.to_string()),
                "account" => metadata.accounts.push(value.to_string()),
                "process" => metadata.processes.push(value.to_string()),
                "model" => metadata.models.push(value.to_string()),
                _ => {}
            }
        }
        metadata
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_only_assigned_tagged_backends_and_keeps_profiles_separate() {
        let principals = include_str!("../tests/fixtures/entra_service_principals.json");
        let assignments = include_str!("../tests/fixtures/entra_user_app_role_assignments.json");
        let registry = discover_accessible_backends(principals, assignments).unwrap();

        assert_eq!(registry.backends.len(), 2);
        assert_eq!(registry.backends[0].backend_id, "app-a");
        assert_eq!(
            registry.backends[0].endpoint_url,
            "https://a.example.test/mcp"
        );
        assert_eq!(registry.backends[0].models, vec!["model-a"]);
        assert_eq!(registry.backends[1].backend_id, "app-b");
        assert_eq!(registry.backends[1].accounts, vec!["account-b"]);
    }

    #[test]
    fn rejects_malformed_graph_payloads() {
        let error = discover_accessible_backends("{}", "{}").unwrap_err();
        assert!(error
            .to_string()
            .contains("invalid Microsoft Graph response"));
    }
}
