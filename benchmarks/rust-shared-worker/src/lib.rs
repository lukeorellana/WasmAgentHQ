use async_trait::async_trait;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    error::Error,
    sync::{Arc, RwLock},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use wasmagenthq_agent::{
    CapabilityGateway, CoreRequest, GatewayResponse, bearer_token, gateway_endpoint, handle,
};

pub const BODY_LIMIT: usize = 65_536;
pub const DEFAULT_MAX_CONCURRENCY: usize = 64;
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_MEMORY_LIMIT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterAgentRequest {
    pub agent_id: String,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default = "default_memory_limit_bytes")]
    pub memory_limit_bytes: u64,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_memory_limit_bytes() -> u64 {
    DEFAULT_MEMORY_LIMIT_BYTES
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredAgent {
    pub agent_id: String,
    pub artifact: Option<String>,
    pub sha256: Option<String>,
    pub memory_limit_bytes: u64,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub gateway_url: String,
    pub admin_token: String,
    pub max_concurrency: usize,
}

#[derive(Clone)]
struct HttpGateway {
    base_url: String,
    client: reqwest::Client,
}

impl HttpGateway {
    fn new(base_url: String) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { base_url, client })
    }
}

#[async_trait(?Send)]
impl CapabilityGateway for HttpGateway {
    async fn post(&self, path: &str, token: &str, body: &[u8]) -> Result<GatewayResponse, String> {
        let endpoint = gateway_endpoint(&self.base_url, path).map_err(str::to_owned)?;
        let mut response = self
            .client
            .post(endpoint)
            .bearer_auth(token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .send()
            .await
            .map_err(|_| "capability gateway request failed".to_owned())?;
        let status = response.status().as_u16();
        let mut out = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "capability gateway response failed".to_owned())?
        {
            if chunk.len() > BODY_LIMIT - out.len() {
                return Err("capability gateway response exceeds body limit".to_owned());
            }
            out.extend_from_slice(&chunk);
        }
        Ok(GatewayResponse { status, body: out })
    }
}

#[derive(Clone)]
struct AppState {
    gateway: HttpGateway,
    admin_token: String,
    agents: Arc<RwLock<HashMap<String, RegisteredAgent>>>,
    permits: Arc<Semaphore>,
}

pub fn valid_agent_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn check_admin_auth(headers: &HeaderMap, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(token) = bearer_token(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    ) else {
        return false;
    };
    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    let payload = serde_json::json!({
        "errorCode": code,
        "error": message,
    });
    (status, Json(payload)).into_response()
}

pub fn build_router(config: WorkerConfig) -> anyhow::Result<Router> {
    let gateway = HttpGateway::new(config.gateway_url)?;
    let state = AppState {
        gateway,
        admin_token: config.admin_token,
        agents: Arc::new(RwLock::new(HashMap::new())),
        permits: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
    };
    Ok(Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/agents", post(register_agent).get(list_agents))
        .route("/v1/agents/{agent_id}", delete(delete_agent))
        .route("/v1/invoke", post(invoke))
        .with_state(state))
}

async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    let count = state.agents.read().expect("agents lock").len();
    Json(serde_json::json!({
        "status": "ok",
        "backend": "rust_shared",
        "registeredAgents": count,
    }))
}

async fn list_agents(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !check_admin_auth(&headers, &state.admin_token) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid admin token",
        );
    }
    let mut list: Vec<RegisteredAgent> = state
        .agents
        .read()
        .expect("agents lock")
        .values()
        .cloned()
        .collect();
    list.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    Json(serde_json::json!({ "agents": list })).into_response()
}

async fn register_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RegisterAgentRequest>,
) -> Response {
    if !check_admin_auth(&headers, &state.admin_token) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid admin token",
        );
    }
    if !valid_agent_id(&req.agent_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_agent_id",
            "agentId is invalid",
        );
    }
    if req.timeout_ms == 0 || req.memory_limit_bytes == 0 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_limits",
            "timeoutMs and memoryLimitBytes must be positive",
        );
    }
    let record = RegisteredAgent {
        agent_id: req.agent_id.clone(),
        artifact: req.artifact,
        sha256: req.sha256,
        memory_limit_bytes: req.memory_limit_bytes,
        timeout_ms: req.timeout_ms,
    };
    state
        .agents
        .write()
        .expect("agents lock")
        .insert(req.agent_id, record.clone());
    (StatusCode::CREATED, Json(record)).into_response()
}

async fn delete_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
) -> Response {
    if !check_admin_auth(&headers, &state.admin_token) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid admin token",
        );
    }
    let removed = state
        .agents
        .write()
        .expect("agents lock")
        .remove(&agent_id)
        .is_some();
    if !removed {
        return json_error(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "agent is not registered",
        );
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn invoke(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let authorization = bearer_token(
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    );
    let logical_agent_header = parts
        .headers
        .get("x-wasmagent-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let body_bytes = match to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) => bytes.to_vec(),
        Err(error) => {
            let mut source: Option<&(dyn Error + 'static)> = Some(&error);
            while let Some(current) = source {
                if current.is::<http_body_util::LengthLimitError>() {
                    return json_error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "body_too_large",
                        "request body exceeds 65536 bytes",
                    );
                }
                source = current.source();
            }
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "failed to read request body",
            );
        }
    };

    let target_agent_id = logical_agent_header.or_else(|| {
        serde_json::from_slice::<serde_json::Value>(&body_bytes)
            .ok()
            .and_then(|v| {
                v.get("agentName")
                    .and_then(|n| n.as_str())
                    .map(str::to_owned)
            })
    });

    let Some(agent_id) = target_agent_id else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body is not valid invocation JSON",
        );
    };

    let registered = {
        let guard = state.agents.read().expect("agents lock");
        guard.get(&agent_id).cloned()
    };

    let Some(agent_record) = registered else {
        return json_error(
            StatusCode::NOT_FOUND,
            "agent_not_registered",
            "logical agent is not registered on this worker",
        );
    };

    let Ok(_permit) = state.permits.clone().acquire_owned().await else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "worker_shutting_down",
            "worker concurrency queue closed",
        );
    };

    let core_req =
        CoreRequest::new("POST", "/v1/invoke", body_bytes).with_authorization(authorization);
    let gateway = state.gateway.clone();
    let timeout = Duration::from_millis(agent_record.timeout_ms);

    let handle_result = tokio::time::timeout(timeout, async move {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            let resp = rt.block_on(handle(core_req, &gateway));
            let _ = tx.send(resp);
        });
        rx.await.ok()
    })
    .await;

    match handle_result {
        Ok(Some(core_resp)) => Response::builder()
            .status(
                StatusCode::from_u16(core_resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(core_resp.body))
            .expect("valid response"),
        Ok(None) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "worker_task_failed",
            "agent invocation task aborted",
        ),
        Err(_) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            "invocation_timeout",
            "agent invocation exceeded timeout",
        ),
    }
}
