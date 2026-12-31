//! Two MCP tools over HTTP. Who is calling comes from the token, never from an argument.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use http::{
    header::{AUTHORIZATION, CONTENT_TYPE},
    request::Parts,
    StatusCode,
};
use rmcp::handler::server::{tool::Extension, wrapper::Parameters};
use rmcp::model::{CallToolResult, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{Answer, Caller, Gate, Submission};

/// How long a ticket may wait for the ticket system before `/healthz` says so.
const LATE_AFTER_SECONDS: i64 = 900;

#[derive(Clone)]
struct Surface {
    gate: Arc<Gate>,
}

/// Put on the request by `authorised`.
#[derive(Clone)]
struct Who(String);

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusOf {
    /// The request_id you submitted.
    request_id: String,
}

#[tool_router]
impl Surface {
    #[tool(
        description = "Hand in a ticket. `logged` comes with a case number: the ticket system has it. `pending` means it is kept and will be tried again, and there is no case number yet, so do not make one up. Calling again with the same request_id is safe."
    )]
    async fn case_submit(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(submission): Parameters<Submission>,
    ) -> Result<CallToolResult, ErrorData> {
        let who = who(&parts)?;
        self.blocking(move |gate| gate.submit(&who, submission, Utc::now()))
            .await
    }

    #[tool(description = "Whether a ticket you handed in has its case number yet.")]
    async fn case_status(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(of): Parameters<StatusOf>,
    ) -> Result<CallToolResult, ErrorData> {
        let who = who(&parts)?;
        self.blocking(move |gate| gate.status(&who, &of.request_id))
            .await
    }
}

impl Surface {
    async fn blocking(
        &self,
        work: impl FnOnce(&Gate) -> crate::Result<Answer> + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        let gate = self.gate.clone();
        let answer = tokio::task::spawn_blocking(move || work(&gate)).await;
        // The caller is told that it failed, not why.
        let failed = || ErrorData::internal_error("the gate could not do this now", None);
        let answer = answer.map_err(|_| failed())?.map_err(|error| {
            tracing::error!(%error);
            failed()
        })?;
        let value = serde_json::to_value(&answer).map_err(|_| failed())?;
        Ok(match answer {
            Answer::Refused { .. } => CallToolResult::structured_error(value),
            _ => CallToolResult::structured(value),
        })
    }
}

fn who(parts: &Parts) -> Result<String, ErrorData> {
    let who = parts.extensions.get::<Who>().map(|w| w.0.clone());
    who.ok_or_else(|| ErrorData::internal_error("no caller", None))
}

#[tool_handler]
impl ServerHandler for Surface {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

/// `allowed_hosts` are the names clients may use for this service, besides localhost.
pub fn app(gate: Arc<Gate>, callers: &[Caller], allowed_hosts: &[String]) -> Router {
    let mut config = StreamableHttpServerConfig::default();
    config.legacy_session_mode = false; // each call stands alone, so there is no session to hijack or lose
    config.json_response = true;
    config.allowed_hosts.extend(allowed_hosts.iter().cloned());
    let health = Router::new()
        .route("/healthz", get(healthz))
        .with_state(gate.clone());
    let surface = Surface { gate };
    let service = StreamableHttpService::new(
        move || Ok(surface.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let callers: Arc<[Caller]> = callers.into();
    Router::new()
        .nest_service("/mcp", service)
        .layer(from_fn_with_state(callers, authorised))
        .merge(health)
}

/// Needs no token and names nothing. 503 once a ticket has waited longer than it should, so that any monitor can raise an alarm.
async fn healthz(State(gate): State<Arc<Gate>>) -> Response {
    let Ok(Ok((waiting, oldest))) =
        tokio::task::spawn_blocking(move || gate.waiting(Utc::now())).await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let seconds = oldest.map_or(0, |at| (Utc::now() - at).num_seconds().max(0));
    let status = if seconds > LATE_AFTER_SECONDS {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let body = serde_json::json!({"waiting": waiting, "oldest_waiting_seconds": seconds});
    let json = [(CONTENT_TYPE, "application/json")];
    (status, json, body.to_string()).into_response()
}

/// Hashes are compared, so how long the comparison takes says nothing useful about a token.
async fn authorised(
    State(callers): State<Arc<[Caller]>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let hash = token.map(|t| format!("sha256:{:x}", Sha256::digest(t)));
    let Some(caller) = hash.and_then(|h| callers.iter().find(|c| c.token_hash == h)) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(Who(caller.name.clone()));
    next.run(request).await
}
