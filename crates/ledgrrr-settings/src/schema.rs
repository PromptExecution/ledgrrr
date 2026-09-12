use serde::{Deserialize, Serialize};

use crate::model_provider::ModelProviderLabel;
use crate::notification::{NotificationBackend, NotificationTestResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSchemaVersion {
    V1,
    #[default]
    V2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowNotificationsFor {
    pub approval_required: bool,
    pub transaction_submitted: bool,
    pub run_failed: bool,
    pub run_completed: bool,
}

impl Default for ShowNotificationsFor {
    fn default() -> Self {
        Self {
            approval_required: true,
            transaction_submitted: true,
            run_failed: true,
            run_completed: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSettings {
    #[serde(default = "default_chat_endpoint")]
    pub endpoint_url: String,
    #[serde(default = "default_chat_api_key")]
    pub api_key: String,
    #[serde(default = "default_chat_model")]
    pub model: String,
    #[serde(default = "default_chat_system_prompt")]
    pub system_prompt: String,
}

/// A tenant-neutral description of one Entra-registered Ledgrrr backend.
/// `backend_id` is the Entra application/client ID and is the stable key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendProfile {
    pub backend_id: String,
    pub service_principal_id: String,
    pub display_name: String,
    pub endpoint_url: String,
    pub audience: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub accounts: Vec<String>,
    #[serde(default)]
    pub processes: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackendRegistry {
    #[serde(default)]
    pub backends: Vec<BackendProfile>,
}

impl BackendRegistry {
    pub fn upsert(&mut self, profile: BackendProfile) {
        if let Some(existing) = self
            .backends
            .iter_mut()
            .find(|existing| existing.backend_id == profile.backend_id)
        {
            *existing = profile;
        } else {
            self.backends.push(profile);
        }
        self.backends
            .sort_by(|left, right| left.backend_id.cmp(&right.backend_id));
    }

    pub fn remove(&mut self, backend_id: &str) -> bool {
        let before = self.backends.len();
        self.backends
            .retain(|backend| backend.backend_id != backend_id);
        before != self.backends.len()
    }

    pub fn get(&self, backend_id: &str) -> Option<&BackendProfile> {
        self.backends
            .iter()
            .find(|backend| backend.backend_id == backend_id)
    }
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            endpoint_url: default_chat_endpoint(),
            api_key: default_chat_api_key(),
            model: default_chat_model(),
            system_prompt: default_chat_system_prompt(),
        }
    }
}

fn default_chat_endpoint() -> String {
    "http://127.0.0.1:15115/v1/chat/completions".to_string()
}

fn default_chat_api_key() -> String {
    "local-tool-tray".to_string()
}

fn default_chat_model() -> String {
    "phi-4-mini-reasoning".to_string()
}

fn default_chat_system_prompt() -> String {
    "You are a concise assistant inside the l3dg3rr operator tray.".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub schema_version: SettingsSchemaVersion,
    #[serde(default = "default_model_provider")]
    pub model_provider: ModelProviderLabel,
    pub toast_enabled: bool,
    pub toast_backend_preference: NotificationBackend,
    pub start_minimized_to_tray: bool,
    pub window_visible_on_start: bool,
    #[serde(default)]
    pub show_notifications_for: ShowNotificationsFor,
    #[serde(default)]
    pub chat: ChatSettings,
    #[serde(default = "default_enable_tray")]
    pub enable_tray: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_test_result: Option<NotificationTestResult>,
    /// b00t-server API key (`b00t-sk-...`) for `ledgerr-llm`'s document/receipt
    /// extraction client. Minted lazily by `ledgerr-llm` via `b00t server key
    /// create` on first use and persisted here so it survives process restarts
    /// (l3dg3rr#212). `None` until a key has been minted or the operator sets
    /// one manually.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b00t_server_api_key: Option<String>,
    /// Entra-discovered Ledgrrr backends available to the signed-in user.
    #[serde(default)]
    pub backend_registry: BackendRegistry,
}

fn default_enable_tray() -> bool {
    true
}

fn default_model_provider() -> ModelProviderLabel {
    ModelProviderLabel::LocalDemo
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: SettingsSchemaVersion::V2,
            model_provider: default_model_provider(),
            toast_enabled: true,
            toast_backend_preference: NotificationBackend::Native,
            start_minimized_to_tray: false,
            window_visible_on_start: true,
            show_notifications_for: ShowNotificationsFor::default(),
            chat: ChatSettings::default(),
            enable_tray: true,
            last_test_result: None,
            b00t_server_api_key: None,
            backend_registry: BackendRegistry::default(),
        }
    }
}
