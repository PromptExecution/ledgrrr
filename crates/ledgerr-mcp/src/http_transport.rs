/// Axum-based Streamable HTTP + SSE transport for the MCP server (issue #227).
///
/// Exposes `build_http_app` so the server binary and integration tests share
/// exactly the same router code.  The binary injects its own `handle_request`
/// function as the dispatch callback; tests inject a lightweight stub.
///
/// Routes:
/// - `GET  /health`  — liveness probe (no auth, no state)
/// - `POST /session` — issue an HTTP session token for an agent (only when
///   the router is built with [`with_session_route`]; issue #228). Issuance
///   is gated behind the operator credential (`LEDGERR_MCP_ISSUE_TOKEN`) —
///   see [`gated_issue_session`]: unset credential → issuance disabled
///   (fail-closed); set → callers must present it as
///   `Authorization: Bearer <token>`.
/// - `POST /`        — JSON-RPC dispatch; response is `application/json`.
///   Caller identity: `X-Agent-Id` header. Session auth: `Authorization:
///   Bearer <token>` header (token from `POST /session`) — the token is
///   handed to the dispatch callback and gated by the server binary's
///   McpGateway (issue #228).
/// - `GET  /sse`     — SSE stream; receives `notifications/tools/list_changed`
///                    pushed when a POST / response carries the `_list_changed`
///                    sentinel (issue #226/#227)
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Response, StatusCode},
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

/// Build the axum Router for the HTTP transport.
///
/// `dispatch` is the synchronous JSON-RPC handler; it is called via
/// `spawn_blocking` so it never blocks the tokio runtime.  Parameters:
/// `(request_body: Value, agent_id: Option<String>, session_token: Option<String>)
/// -> Option<Value>`. `agent_id` comes from the `X-Agent-Id` header;
/// `session_token` from an `Authorization: Bearer <token>` header (issue
/// #228) — the handler decides whether to gate on it.
///
/// `notify_tx` is the broadcast sender for SSE events.  Pass a fresh
/// `broadcast::channel(64).0` from the server binary; tests create their own.
pub fn build_http_app<F>(
    dispatch: F,
    notify_tx: broadcast::Sender<String>,
) -> Router
where
    F: Fn(Value, Option<String>, Option<String>) -> Option<Value> + Send + Sync + Clone + 'static,
{
    let dispatch = Arc::new(dispatch);

    Router::new()
        .route("/health", get(|| async { (StatusCode::OK, "ok") }))
        .route(
            "/sse",
            get({
                let tx = notify_tx.clone();
                move || {
                    let rx = tx.subscribe();
                    let stream = BroadcastStream::new(rx).filter_map(|result| {
                        result.ok().map(|data| {
                            Ok::<Event, std::convert::Infallible>(Event::default().data(data))
                        })
                    });
                    async move { Sse::new(stream).keep_alive(KeepAlive::default()) }
                }
            }),
        )
        .route(
            "/",
            post({
                let tx = notify_tx.clone();
                move |headers: HeaderMap, body: String| {
                    let dispatch = Arc::clone(&dispatch);
                    let tx = tx.clone();
                    async move {
                        let agent_id = agent_id_from_headers(&headers);
                        let session_token = bearer_token_from_headers(&headers);
                        let parsed = match serde_json::from_str::<Value>(&body) {
                            Ok(v) => v,
                            Err(e) => {
                                return Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::from(format!("invalid JSON: {e}")))
                                    .unwrap()
                                    .into_response();
                            }
                        };

                        // Run the synchronous dispatcher off the tokio thread pool.
                        let result = tokio::task::spawn_blocking(move || {
                            dispatch(parsed, agent_id, session_token)
                        })
                        .await
                        .unwrap_or(None);

                        match result {
                            Some(mut resp) => {
                                // Strip `_list_changed` sentinel and push an SSE notification.
                                if let Some(obj) = resp.as_object_mut() {
                                    if obj.remove("_list_changed").is_some() {
                                        let notif = serde_json::to_string(&json!({
                                            "jsonrpc": "2.0",
                                            "method": "notifications/tools/list_changed",
                                            "params": {}
                                        }))
                                        .unwrap_or_default();
                                        let _ = tx.send(notif);
                                    }
                                }

                                let body_str = serde_json::to_string(&resp).unwrap_or_default();
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Body::from(body_str))
                                    .unwrap()
                                    .into_response()
                            }
                            None => Response::builder()
                                .status(StatusCode::NO_CONTENT)
                                .body(Body::empty())
                                .unwrap()
                                .into_response(),
                        }
                    }
                }
            }),
        )
}

/// Extract calling agent identity from `X-Agent-Id` HTTP header (issue #224).
/// Case-insensitive; absent → `None` (fail-open default).
pub fn agent_id_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-agent-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Extract an `Authorization: Bearer <token>` session token (issue #228).
/// Absent or non-Bearer scheme → `None`. The token itself is never logged;
/// it is handed to the dispatch callback for gateway validation.
pub fn bearer_token_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Add the `POST /session` token-issuance route (issue #228).
///
/// `issue_session` receives the raw JSON request body (expected shape:
/// `{"agent_id": "<id>"}`) plus the request headers, and returns the JSON
/// response (on success: `{"token": "...", "agent_id": "...",
/// "expires_at_secs": N}`; on failure: an `{"error": "..."}` body). The
/// server binary supplies [`gated_issue_session`] wrapping the real
/// `LedgrrHttpGateway::issue_session`; tests and auth-less builds simply
/// don't add the route.
pub fn with_session_route<I>(app: Router, issue_session: I) -> Router
where
    I: Fn(Value, HeaderMap) -> Value + Send + Sync + Clone + 'static,
{
    app.route(
        "/session",
        post(move |headers: HeaderMap, body: String| {
            let issue_session = issue_session.clone();
            async move {
                let parsed = serde_json::from_str::<Value>(&body)
                    .unwrap_or_else(|_| json!({ "agent_id": "" }));
                let response = issue_session(parsed, headers);
                let body_str = serde_json::to_string(&response).unwrap_or_default();
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(body_str))
                    .unwrap()
                    .into_response()
            }
        }),
    )
}

/// Constant-time comparison of two byte strings (XOR accumulation, no early
/// exit on the first differing byte). The length check is not constant-time
/// and leaks only the length — token length is not secret.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

/// Does the request carry `Authorization: Bearer <expected>` (constant-time
/// compare)? Absent / wrong scheme / wrong token → `false`.
pub fn operator_bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    match bearer_token_from_headers(headers) {
        Some(presented) => constant_time_eq(presented.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

/// Wrap the raw session issuer with the operator-credential gate (b00t task
/// #4 — "gate POST /session token issuance"). The gateway's internal
/// `issue_session` hands a token to ANY presented `agent_id`; that is fine
/// LAN-bound behind this route, but the route must not be an open token
/// fountain before wider exposure.
///
/// `operator_token` is the operator credential (`LEDGERR_MCP_ISSUE_TOKEN`,
/// read once at host startup):
///
/// - `None` → issuance DISABLED, fail-closed: every request gets an
///   `{"error": ..., "code": 403}` body; no token is ever issued.
/// - `Some(expected)` → the request must carry
///   `Authorization: Bearer <expected>` (constant-time); otherwise denied.
///
/// Only when the gate passes does `inner` (the real issuer) run.
pub fn gated_issue_session<I>(
    operator_token: Option<String>,
    inner: I,
) -> impl Fn(Value, HeaderMap) -> Value + Clone + Send + Sync + 'static
where
    I: Fn(Value) -> Value + Clone + Send + Sync + 'static,
{
    move |body: Value, headers: HeaderMap| match &operator_token {
        None => json!({
            "error": "session issuance disabled: operator credential (LEDGERR_MCP_ISSUE_TOKEN) not configured",
            "code": 403,
        }),
        Some(expected) => {
            if operator_bearer_matches(&headers, expected) {
                inner(body)
            } else {
                json!({
                    "error": "session issuance requires the operator credential (Authorization: Bearer <LEDGERR_MCP_ISSUE_TOKEN>)",
                    "code": 403,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// Minimal stub handler for transport-layer tests.
    fn stub_dispatch(
        req: Value,
        _agent_id: Option<String>,
        _session_token: Option<String>,
    ) -> Option<Value> {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        match method {
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": [] }
            })),
            "notifications/initialized" => None,
            // Simulate a tool call that triggers _list_changed.
            "tools/call" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "_list_changed": true,
                "result": { "content": [{"type": "text", "text": "ok"}] }
            })),
            other => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            })),
        }
    }

    fn test_app() -> (Router, broadcast::Sender<String>) {
        let (tx, _) = broadcast::channel::<String>(16);
        let app = build_http_app(stub_dispatch, tx.clone());
        (app, tx)
    }

    #[tokio::test]
    async fn health_returns_200() {
        let (app, _) = test_app();
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_tools_list_returns_json() {
        let (app, _) = test_app();
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list"
        }))
        .unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("application/json"), "content-type was: {ct}");
    }

    #[tokio::test]
    async fn notification_returns_204() {
        let (app, _) = test_app();
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn sse_endpoint_returns_event_stream_content_type() {
        let (app, _) = test_app();
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/sse")
                    .header("accept", "text/event-stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("text/event-stream"),
            "expected text/event-stream, got: {ct}"
        );
    }

    #[tokio::test]
    async fn post_with_list_changed_pushes_sse_event() {
        let (app, tx) = test_app();
        // Subscribe to SSE events BEFORE the POST arrives.
        let mut rx = tx.subscribe();

        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": { "name": "ledgerr_scope", "arguments": { "action": "request_increase" } }
        }))
        .unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Response should be OK (not 204 — stub_dispatch returns Some for tools/call).
        assert_eq!(response.status(), StatusCode::OK);

        // The stub injects `_list_changed: true` in the response; the
        // transport layer must have stripped it and pushed an SSE notification.
        let notif_str = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            async { rx.recv().await.expect("notification must have been sent") },
        )
        .await
        .expect("SSE notification must arrive within 200ms");

        let notif: Value = serde_json::from_str(&notif_str).unwrap();
        assert_eq!(
            notif["method"].as_str(),
            Some("notifications/tools/list_changed"),
            "unexpected notification: {notif}"
        );

        // The HTTP response body must NOT contain _list_changed (sentinel stripped).
        let resp_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert!(
            resp_json.get("_list_changed").is_none(),
            "_list_changed must be stripped from the response body"
        );
    }

    #[tokio::test]
    async fn invalid_json_returns_400() {
        let (app, _) = test_app();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .body(Body::from("not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_path_returns_404() {
        let (app, _) = test_app();
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/not-a-route")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn bearer_token_from_headers_extracts_bearer_scheme() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token_from_headers(&headers), None);

        headers.insert("authorization", "Bearer abc.def".parse().unwrap());
        assert_eq!(
            bearer_token_from_headers(&headers),
            Some("abc.def".to_string())
        );

        // Non-Bearer schemes and empty tokens are not extracted.
        headers.insert("authorization", "Basic abc".parse().unwrap());
        assert_eq!(bearer_token_from_headers(&headers), None);
        headers.insert("authorization", "Bearer ".parse().unwrap());
        assert_eq!(bearer_token_from_headers(&headers), None);
    }

    #[tokio::test]
    async fn session_route_issues_token_via_gated_issuer() {
        let (tx, _) = broadcast::channel::<String>(16);
        let app = with_session_route(
            build_http_app(stub_dispatch, tx),
            gated_issue_session(
                Some("operator-token".to_string()),
                |body: Value| {
                    let agent_id = body.get("agent_id").and_then(Value::as_str).unwrap_or("");
                    if agent_id.is_empty() {
                        json!({ "error": "agent_id required" })
                    } else {
                        json!({ "token": format!("tok-for-{agent_id}"), "agent_id": agent_id })
                    }
                },
            ),
        );

        // Correct operator credential → token issued.
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/session")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer operator-token")
                    .body(Body::from(
                        serde_json::to_string(&json!({ "agent_id": "bicep-ops-mate" })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["token"].as_str(), Some("tok-for-bicep-ops-mate"));
        assert_eq!(parsed["agent_id"].as_str(), Some("bicep-ops-mate"));
    }

    #[tokio::test]
    async fn session_route_denied_without_operator_credential() {
        // Gate configured, request carries no Authorization header → no token.
        let (tx, _) = broadcast::channel::<String>(16);
        let app = with_session_route(
            build_http_app(stub_dispatch, tx),
            gated_issue_session(
                Some("operator-token".to_string()),
                |body: Value| {
                    json!({ "token": "must-not-be-reached", "agent_id": body.get("agent_id") })
                },
            ),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/session")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&json!({ "agent_id": "bicep-ops-mate" })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            parsed.get("token").is_none(),
            "no token without operator credential: {parsed}"
        );
        assert_eq!(parsed["code"].as_i64(), Some(403));
    }

    #[tokio::test]
    async fn session_route_denied_with_wrong_operator_credential() {
        let (tx, _) = broadcast::channel::<String>(16);
        let app = with_session_route(
            build_http_app(stub_dispatch, tx),
            gated_issue_session(
                Some("operator-token".to_string()),
                |body: Value| {
                    json!({ "token": "must-not-be-reached", "agent_id": body.get("agent_id") })
                },
            ),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/session")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer wrong-token")
                    .body(Body::from(
                        serde_json::to_string(&json!({ "agent_id": "bicep-ops-mate" })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            parsed.get("token").is_none(),
            "no token with wrong credential: {parsed}"
        );
        assert_eq!(parsed["code"].as_i64(), Some(403));
    }

    #[tokio::test]
    async fn session_route_disabled_when_operator_credential_unset() {
        // Fail-closed default: no operator credential configured → issuance
        // disabled even for a valid agent_id (b00t task #4).
        let (tx, _) = broadcast::channel::<String>(16);
        let app = with_session_route(
            build_http_app(stub_dispatch, tx),
            gated_issue_session(
                None,
                |body: Value| json!({ "token": "must-not-be-reached", "agent_id": body.get("agent_id") }),
            ),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/session")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer operator-token")
                    .body(Body::from(
                        serde_json::to_string(&json!({ "agent_id": "bicep-ops-mate" })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            parsed.get("token").is_none(),
            "issuance disabled must never issue: {parsed}"
        );
        assert_eq!(parsed["code"].as_i64(), Some(403));
    }

    #[test]
    fn operator_bearer_matches_is_exact_and_scheme_aware() {
        let mut headers = HeaderMap::new();
        assert!(!operator_bearer_matches(&headers, "secret"));
        headers.insert("authorization", "Bearer secret".parse().unwrap());
        assert!(operator_bearer_matches(&headers, "secret"));
        assert!(!operator_bearer_matches(&headers, "secreT"));
        assert!(!operator_bearer_matches(&headers, "secret2"));
        assert!(!operator_bearer_matches(&headers, ""));
        // Wrong scheme does not count.
        let mut basic = HeaderMap::new();
        basic.insert("authorization", "Basic secret".parse().unwrap());
        assert!(!operator_bearer_matches(&basic, "secret"));
    }

    #[tokio::test]
    async fn dispatch_receives_session_token_from_authorization_header() {
        // Capture what the dispatch callback receives for the session token.
        let captured: Arc<std::sync::Mutex<Option<Option<String>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_inner = Arc::clone(&captured);
        let dispatch = move |req: Value,
                             _agent_id: Option<String>,
                             session_token: Option<String>| {
            *captured_inner.lock().unwrap() = Some(session_token);
            stub_dispatch(req, None, None)
        };
        let (tx, _) = broadcast::channel::<String>(16);
        let app = build_http_app(dispatch, tx);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer sess-token-123")
                    .body(Body::from(
                        serde_json::to_string(&json!({
                            "jsonrpc": "2.0", "id": 1, "method": "tools/list"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            *captured.lock().unwrap(),
            Some(Some("sess-token-123".to_string()))
        );
    }
}
