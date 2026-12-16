use crate::journal::JournalError;
use crate::metrics::{ControlPlaneMetrics, DenialReason};
use crate::postgres::{OperationReservation, PostgresJournal};
use crate::providers::{
    MODEL_DEADLINE, ModelProvider, ProviderError, ProviderSpendLimits, SEARCH_DEADLINE,
    SearchResultItem, WebSearchProvider,
};
use crate::token::{TaskClaims, TaskTokenSigner, TokenError};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;
use wasmagenthq_protocol::{ModelInvokeRequest, ModelInvokeResponse, WebSearchRequest};

#[async_trait]
pub trait OperationJournal: Send + Sync {
    async fn validate_attempt(&self, task_id: Uuid, fence: i64) -> anyhow::Result<()>;

    async fn tenant_for_task(&self, _task_id: Uuid) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn agent_for_task(&self, _task_id: Uuid) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn reserve(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        capability: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation>;

    async fn reserve_with_budget(
        &self,
        _task_id: Uuid,
        _fence: i64,
        _key: &str,
        _request: &Value,
        _budget: u64,
    ) -> anyhow::Result<OperationReservation> {
        anyhow::bail!("budgeted model reservations are not supported")
    }

    async fn reserve_general_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        self.reserve(task_id, fence, key, "model.invoke", request)
            .await
    }

    async fn reserve_search(
        &self,
        _task_id: Uuid,
        _fence: i64,
        _key: &str,
        _legacy_key: &str,
        _request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        anyhow::bail!("legacy search reservations are not supported")
    }

    async fn reserve_paid_search(
        &self,
        _task_id: Uuid,
        _fence: i64,
        _key: &str,
        _legacy_key: Option<&str>,
        _request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        anyhow::bail!("paid search reservations are not supported")
    }

    async fn finish_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        response: &Value,
        failed: bool,
    ) -> anyhow::Result<()> {
        if failed {
            self.fail(task_id, fence, key, response).await
        } else {
            self.complete(task_id, fence, key, response).await
        }
    }

    async fn complete(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()>;

    async fn fail(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()>;
}

#[async_trait]
impl OperationJournal for PostgresJournal {
    async fn validate_attempt(&self, task_id: Uuid, fence: i64) -> anyhow::Result<()> {
        PostgresJournal::validate_attempt(self, task_id, fence).await
    }

    async fn tenant_for_task(&self, task_id: Uuid) -> anyhow::Result<Option<String>> {
        PostgresJournal::tenant_for_task(self, task_id).await
    }

    async fn agent_for_task(&self, task_id: Uuid) -> anyhow::Result<Option<String>> {
        sqlx::query_scalar("SELECT agent_name FROM tasks WHERE id=$1")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(Into::into)
    }

    async fn reserve(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        capability: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        self.reserve_operation(task_id, fence, idempotency_key, capability, request)
            .await
    }

    async fn reserve_with_budget(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        request: &Value,
        budget: u64,
    ) -> anyhow::Result<OperationReservation> {
        self.reserve_model_with_budget(task_id, fence, key, request, budget)
            .await
    }

    async fn reserve_general_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        PostgresJournal::reserve_general_model(self, task_id, fence, key, request).await
    }

    async fn reserve_search(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: &str,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        self.reserve_search_with_legacy_key(task_id, fence, key, legacy_key, request)
            .await
    }

    async fn reserve_paid_search(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: Option<&str>,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        PostgresJournal::reserve_paid_search(self, task_id, fence, key, legacy_key, request).await
    }

    async fn finish_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        response: &Value,
        failed: bool,
    ) -> anyhow::Result<()> {
        self.finish_reserved_model(task_id, fence, key, response, failed)
            .await
    }

    async fn complete(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        self.complete_operation(task_id, fence, idempotency_key, response)
            .await
    }

    async fn fail(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        self.fail_operation(task_id, fence, idempotency_key, response)
            .await
    }
}

#[derive(Clone)]
pub struct GatewayState {
    signer: TaskTokenSigner,
    operations: Arc<dyn OperationJournal>,
    model_provider: Option<Arc<dyn ModelProvider>>,
    search_provider: Option<Arc<dyn WebSearchProvider>>,
    spend_limits: ProviderSpendLimits,
    metrics: Arc<ControlPlaneMetrics>,
}

impl GatewayState {
    pub fn new(signer: TaskTokenSigner, journal: PostgresJournal) -> Self {
        Self::with_operation_journal(signer, Arc::new(journal))
    }

    pub fn with_operation_journal(
        signer: TaskTokenSigner,
        operations: Arc<dyn OperationJournal>,
    ) -> Self {
        Self {
            signer,
            operations,
            model_provider: None,
            search_provider: None,
            spend_limits: ProviderSpendLimits::default(),
            metrics: Arc::new(ControlPlaneMetrics::default()),
        }
    }

    pub fn with_model_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.model_provider = Some(provider);
        self
    }

    pub fn with_search_provider(mut self, provider: Arc<dyn WebSearchProvider>) -> Self {
        self.search_provider = Some(provider);
        self
    }

    pub fn with_spend_limits(mut self, limits: ProviderSpendLimits) -> Self {
        self.spend_limits = limits;
        self
    }

    pub fn with_metrics(mut self, metrics: Arc<ControlPlaneMetrics>) -> Self {
        self.metrics = metrics;
        self
    }
}

pub fn gateway_router(state: GatewayState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/v1/capabilities/model.invoke", post(model_invoke))
        .route("/v1/capabilities/web.search", post(web_search))
        .with_state(state)
}

fn authorize(
    state: &GatewayState,
    headers: &HeaderMap,
    capability: &str,
) -> Result<TaskClaims, (StatusCode, Json<Value>)> {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| {
            state.metrics.denial(capability, DenialReason::InvalidToken);
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token"})),
            )
        })?;
    state
        .signer
        .validate(token, capability, chrono::Utc::now())
        .map_err(|error| match error {
            TokenError::CapabilityDenied => {
                state
                    .metrics
                    .denial(capability, DenialReason::CapabilityNotGranted);
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error": "capability_denied"})),
                )
            }
            TokenError::Replay | TokenError::ScopeMismatch => {
                state.metrics.denial(capability, DenialReason::InvalidToken);
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error": "invalid_token"})),
                )
            }
            TokenError::Invalid | TokenError::Expired => {
                state.metrics.denial(capability, DenialReason::InvalidToken);
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "invalid_token"})),
                )
            }
        })
}

async fn authorize_task_scope(
    state: &GatewayState,
    claims: &TaskClaims,
    capability: &str,
) -> Result<Uuid, (StatusCode, Json<Value>)> {
    let task_id = Uuid::parse_str(&claims.task_uid).map_err(|_| {
        state.metrics.denial(capability, DenialReason::InvalidToken);
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_token"})),
        )
    })?;
    let task_tenant = state
        .operations
        .tenant_for_task(task_id)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "operation_journal_error"})),
            )
        })?;
    let task_agent = state
        .operations
        .agent_for_task(task_id)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "operation_journal_error"})),
            )
        })?;
    let tenant_matches = match (claims.tenant_id.as_deref(), task_tenant.as_deref()) {
        (Some(claim), Some(task)) => claim == task,
        (None, None) => true,
        _ => false,
    };
    let agent_matches = task_agent
        .as_deref()
        .is_none_or(|agent| agent == claims.agent_name);
    if !tenant_matches
        || !agent_matches
        || claims.resource != "*" && claims.resource != capability
        || claims.jti.is_empty()
    {
        state
            .metrics
            .denial(capability, DenialReason::CapabilityNotGranted);
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "capability_denied"})),
        ));
    }
    Ok(task_id)
}

fn operation_error(
    state: &GatewayState,
    capability: &str,
    error: anyhow::Error,
) -> (StatusCode, Json<Value>) {
    let journal_error = error.downcast_ref::<JournalError>();
    let reason = match journal_error {
        Some(JournalError::LeaseExpired) => Some(DenialReason::LeaseExpired),
        Some(JournalError::StaleFence) => Some(DenialReason::StaleFence),
        Some(JournalError::LimitExceeded(_)) => Some(DenialReason::LimitExceeded),
        Some(JournalError::ProviderDisabled) => Some(DenialReason::KillSwitch),
        _ => None,
    };
    if let Some(reason) = reason {
        state.metrics.denial(capability, reason);
    }
    let status = match journal_error {
        Some(
            JournalError::IdempotencyConflict
            | JournalError::StaleFence
            | JournalError::OperationInProgress,
        ) => StatusCode::CONFLICT,
        Some(JournalError::LeaseExpired) => StatusCode::UNAUTHORIZED,
        Some(JournalError::NotFound | JournalError::Cancelled) => StatusCode::CONFLICT,
        Some(JournalError::LimitExceeded(_) | JournalError::ProviderDisabled) => {
            StatusCode::FORBIDDEN
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(json!({
            "error": match status {
                StatusCode::UNAUTHORIZED => "lease_expired",
                StatusCode::CONFLICT => "operation_conflict",
                StatusCode::FORBIDDEN if matches!(journal_error, Some(JournalError::ProviderDisabled)) => "provider_disabled_by_kill_switch",
                StatusCode::FORBIDDEN if matches!(journal_error, Some(JournalError::LimitExceeded("providerSpend"))) => "spend_limit_exceeded",
                StatusCode::FORBIDDEN => "limit_exceeded",
                _ => "operation_journal_error",
            }
        })),
    )
}

async fn guarded_provider_call<T>(
    state: &GatewayState,
    task_id: Uuid,
    fence: i64,
    deadline: std::time::Duration,
    call: impl std::future::Future<Output = Result<T, ProviderError>>,
) -> anyhow::Result<Result<T, ProviderError>> {
    let work = async {
        state.operations.validate_attempt(task_id, fence).await?;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(200));
        interval.tick().await;
        tokio::pin!(call);
        loop {
            tokio::select! {
                result = &mut call => return Ok(result),
                _ = interval.tick() => state.operations.validate_attempt(task_id, fence).await?,
            }
        }
    };
    match tokio::time::timeout(deadline, work).await {
        Ok(result) => result,
        Err(_) => Ok(Err(ProviderError::Failed)),
    }
}

fn deterministic_model_response(request: &ModelInvokeRequest) -> anyhow::Result<Value> {
    let canonical = serde_json::to_vec(request)?;
    let digest = format!("{:x}", Sha256::digest(canonical));
    let prompt = request
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let lower = prompt.to_lowercase();
    let research = lower.contains("research")
        || lower.contains("search")
        || prompt.contains('?')
        || prompt.contains("[1]")
        || lower.contains("https://");
    let second_source = prompt.contains("[2]") || lower.matches("https://").count() >= 2;
    let text = if research {
        let subject = if lower.contains("spinkube") {
            "SpinKube runs WebAssembly applications on Kubernetes"
        } else if lower.contains("wasm") || lower.contains("webassembly") {
            "WebAssembly provides a portable execution format"
        } else if lower.contains("kubernetes") {
            "Kubernetes orchestrates containerized workloads"
        } else {
            "The supplied research leads offer starting points for the question"
        };
        let comparison = if second_source {
            " Compare the second lead and verify both claims independently [2]."
        } else {
            " Verify the lead independently before relying on it."
        };
        format!(
            "deterministic:{}: {} [1].{} Demo citations are illustrative, not verified sources.",
            &digest[..24],
            subject,
            comparison
        )
    } else {
        format!("deterministic:{}", &digest[..24])
    };
    Ok(serde_json::to_value(ModelInvokeResponse {
        result: json!({
            "text": text,
            "finishReason": "stop",
            "usage": {"outputTokens": 1}
        }),
    })?)
}

fn deterministic_search_results(query: &str, max_results: usize) -> Vec<SearchResultItem> {
    let lower = query.to_lowercase();
    let topics = [
        (
            ["spinkube", "spin kube"],
            "spinkube",
            "SpinKube and WebAssembly",
            "SpinKube supports running Spin WebAssembly applications on Kubernetes.",
        ),
        (
            ["wasm", "webassembly"],
            "webassembly",
            "WebAssembly overview",
            "WebAssembly is a portable binary instruction format designed for sandboxed execution.",
        ),
        (
            ["kubernetes", "k8s"],
            "kubernetes",
            "Kubernetes workload orchestration",
            "Kubernetes orchestrates workloads using resources such as Pods and Deployments.",
        ),
        (
            ["capability", "capabilities"],
            "capabilities",
            "Capability-based access",
            "Capability-based access grants specific operations rather than ambient authority.",
        ),
        (
            ["cilium", "network policy"],
            "cilium",
            "Cilium and network policy",
            "Cilium can enforce Kubernetes network policies governing pod traffic.",
        ),
        (
            ["security", "sandbox"],
            "security",
            "Sandboxing and security",
            "Sandboxing limits a workload's access to resources through defined interfaces and policy.",
        ),
    ];
    let mut results: Vec<_> = topics
        .into_iter()
        .filter(|(keywords, _, _, _)| keywords.iter().any(|keyword| lower.contains(keyword)))
        .take(max_results)
        .map(|(_, slug, title, snippet)| SearchResultItem {
            title: title.into(),
            url: format!("https://example.invalid/demo/research/{slug}"),
            snippet: format!("{snippet} Illustrative offline demo, not a retrieved source."),
        })
        .collect();
    if results.is_empty() {
        let digest = format!("{:x}", Sha256::digest(query.as_bytes()));
        let subject: String = query.trim().chars().take(128).collect();
        for (index, guidance) in [
            "Identify authoritative sources and define the scope of the question.",
            "Compare independent evidence and verify any claims before drawing conclusions.",
        ]
        .into_iter()
        .take(max_results)
        .enumerate()
        {
            results.push(SearchResultItem {
                title: format!("Offline research lead {}: {subject}", index + 1),
                url: format!(
                    "https://example.invalid/demo/research/{}-{}",
                    &digest[..24],
                    index + 1
                ),
                snippet: format!("{guidance} Illustrative offline demo, not a retrieved source."),
            });
        }
    }
    results
}

async fn model_invoke(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<ModelInvokeRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = authorize(&state, &headers, "model.invoke")?;
    if request.idempotency_key.is_empty()
        || request.idempotency_key.len() > 256
        || !request
            .idempotency_key
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_idempotency_key"})),
        ));
    }
    let task_id = authorize_task_scope(&state, &claims, "model.invoke").await?;
    let request_value = serde_json::to_value(&request).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_request"})),
        )
    })?;
    if state.spend_limits.model_kill_switch {
        state
            .metrics
            .denial("model.invoke", DenialReason::KillSwitch);
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error":"provider_disabled_by_kill_switch"})),
        ));
    }
    let budget = if state.model_provider.is_some() {
        // UTF-8 bytes bound text token counts; reserve extra space for chat framing.
        let prompt_bound = request
            .messages
            .iter()
            .try_fold(64_u64, |total, message| {
                total
                    .checked_add(message.content.len() as u64)?
                    .checked_add(message.role.len() as u64)?
                    .checked_add(64)
            })
            .ok_or_else(|| {
                state
                    .metrics
                    .denial("model.invoke", DenialReason::LimitExceeded);
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error":"limit_exceeded"})),
                )
            })?;
        Some(
            prompt_bound
                .checked_add(u64::from(request.max_output_tokens))
                .ok_or_else(|| {
                    state
                        .metrics
                        .denial("model.invoke", DenialReason::LimitExceeded);
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error":"limit_exceeded"})),
                    )
                })?,
        )
    } else {
        None
    };
    let reservation = if let Some(budget) = budget {
        state
            .operations
            .reserve_with_budget(
                task_id,
                claims.attempt_fence,
                &request.idempotency_key,
                &request_value,
                budget,
            )
            .await
    } else {
        state
            .operations
            .reserve_general_model(
                task_id,
                claims.attempt_fence,
                &request.idempotency_key,
                &request_value,
            )
            .await
    }
    .map_err(|error| operation_error(&state, "model.invoke", error))?;
    match reservation {
        OperationReservation::Replay(response) => return Ok(Json(response)),
        OperationReservation::Reserved => {}
    }

    let provider_response = if let Some(provider) = &state.model_provider {
        let output = guarded_provider_call(
            &state,
            task_id,
            claims.attempt_fence,
            MODEL_DEADLINE,
            provider.invoke(&request),
        )
        .await
        .map_err(|error| operation_error(&state, "model.invoke", error))?;
        let usage_exceeded = match &output {
            Ok(output)
                if output.total_tokens > budget.expect("model budget")
                    || output.completion_tokens > u64::from(request.max_output_tokens)
                    || output.prompt_tokens.checked_add(output.completion_tokens)
                        != Some(output.total_tokens) =>
            {
                Some(
                    output.total_tokens.max(
                        output
                            .prompt_tokens
                            .saturating_add(output.completion_tokens),
                    ),
                )
            }
            Err(ProviderError::UsageExceeded { total_tokens }) => Some(*total_tokens),
            _ => None,
        };
        if let Some(total_tokens) = usage_exceeded {
            let failure =
                json!({"error": "limit_exceeded", "usage": {"totalTokens": total_tokens}});
            state
                .operations
                .finish_model(
                    task_id,
                    claims.attempt_fence,
                    &request.idempotency_key,
                    &failure,
                    true,
                )
                .await
                .map_err(|error| operation_error(&state, "model.invoke", error))?;
            state
                .metrics
                .denial("model.invoke", DenialReason::LimitExceeded);
            return Err((StatusCode::FORBIDDEN, Json(failure)));
        }
        if let Err(ProviderError::InvalidResponse { total_tokens }) = &output {
            let failure = json!({"error":"provider_error","usage":{"totalTokens":total_tokens}});
            state
                .operations
                .finish_model(
                    task_id,
                    claims.attempt_fence,
                    &request.idempotency_key,
                    &failure,
                    true,
                )
                .await
                .map_err(|error| operation_error(&state, "model.invoke", error))?;
            return Err((
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":"provider_error"})),
            ));
        }
        output
            .map(|output| {
                json!({"result": {
                    "text": output.text,
                    "profile": output.profile,
                    "finishReason": "stop",
                    "usage": {
                        "inputTokens": output.prompt_tokens,
                        "outputTokens": output.completion_tokens,
                        "totalTokens": output.total_tokens
                    }
                }})
            })
            .map_err(anyhow::Error::from)
    } else {
        deterministic_model_response(&request)
    };
    let response = match provider_response {
        Ok(response) => response,
        Err(_error) => {
            let failure = json!({"error": "provider_error"});
            if budget.is_some() {
                state
                    .operations
                    .finish_model(
                        task_id,
                        claims.attempt_fence,
                        &request.idempotency_key,
                        &failure,
                        true,
                    )
                    .await
                    .map_err(|error| operation_error(&state, "model.invoke", error))?;
            } else {
                state
                    .operations
                    .fail(
                        task_id,
                        claims.attempt_fence,
                        &request.idempotency_key,
                        &failure,
                    )
                    .await
                    .map_err(|error| operation_error(&state, "model.invoke", error))?;
            }
            tracing::warn!(task_id = %task_id, "model provider work failed");
            return Err((StatusCode::BAD_GATEWAY, Json(failure)));
        }
    };
    if budget.is_some() {
        state
            .operations
            .finish_model(
                task_id,
                claims.attempt_fence,
                &request.idempotency_key,
                &response,
                false,
            )
            .await
            .map_err(|error| operation_error(&state, "model.invoke", error))?;
    } else {
        state
            .operations
            .complete(
                task_id,
                claims.attempt_fence,
                &request.idempotency_key,
                &response,
            )
            .await
            .map_err(|error| operation_error(&state, "model.invoke", error))?;
    }
    Ok(Json(response))
}

async fn web_search(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<WebSearchRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let claims = authorize(&state, &headers, "web.search")?;
    if request.query.chars().any(char::is_control)
        || request.query.trim().is_empty()
        || request.query.chars().count() > 512
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_search_query"})),
        ));
    }
    let max_results = request.max_results.unwrap_or(5);
    if !(1..=10).contains(&max_results) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_max_results"})),
        ));
    }
    if request.idempotency_key.as_ref().is_some_and(|key| {
        key.is_empty() || key.len() > 256 || !key.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    }) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_idempotency_key"})),
        ));
    }
    let normalized = json!({"query": request.query, "maxResults": max_results});
    let key = request.idempotency_key.clone().unwrap_or_else(|| {
        format!(
            "{}:web.search:{:x}",
            claims.task_uid,
            Sha256::digest(request.query.as_bytes())
        )
    });
    let task_id = authorize_task_scope(&state, &claims, "web.search").await?;
    if state.spend_limits.search_kill_switch {
        state.metrics.denial("web.search", DenialReason::KillSwitch);
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error":"provider_disabled_by_kill_switch"})),
        ));
    }
    let (key, reservation) = if request.idempotency_key.is_none() {
        let legacy_key = format!(
            "{}:web.search:{:x}",
            claims.task_uid,
            Sha256::digest(normalized.to_string().as_bytes())
        );
        if state.search_provider.is_some() {
            state
                .operations
                .reserve_paid_search(
                    task_id,
                    claims.attempt_fence,
                    &key,
                    Some(&legacy_key),
                    &normalized,
                )
                .await
        } else {
            state
                .operations
                .reserve_search(
                    task_id,
                    claims.attempt_fence,
                    &key,
                    &legacy_key,
                    &normalized,
                )
                .await
        }
    } else if state.search_provider.is_some() {
        state
            .operations
            .reserve_paid_search(task_id, claims.attempt_fence, &key, None, &normalized)
            .await
    } else {
        state
            .operations
            .reserve(
                task_id,
                claims.attempt_fence,
                &key,
                "web.search",
                &normalized,
            )
            .await
            .map(|reservation| (key, reservation))
    }
    .map_err(|error| operation_error(&state, "web.search", error))?;
    match reservation {
        OperationReservation::Replay(response) => {
            return Ok(Json(response));
        }
        OperationReservation::Reserved => {}
    }
    let items = if let Some(provider) = &state.search_provider {
        match guarded_provider_call(
            &state,
            task_id,
            claims.attempt_fence,
            SEARCH_DEADLINE,
            provider.search(&request.query, max_results),
        )
        .await
        .map_err(|error| operation_error(&state, "web.search", error))?
        {
            Ok(items) => items,
            Err(_) => {
                let failure = json!({"error": "provider_error"});
                state
                    .operations
                    .fail(task_id, claims.attempt_fence, &key, &failure)
                    .await
                    .map_err(|error| operation_error(&state, "web.search", error))?;
                return Err((StatusCode::BAD_GATEWAY, Json(failure)));
            }
        }
    } else {
        deterministic_search_results(&request.query, max_results)
    };
    let response = json!({
        "taskUid": claims.task_uid,
        "query": request.query,
        "results": items
    });
    if serde_json::to_vec(&response)
        .map_err(anyhow::Error::from)
        .map_err(|error| operation_error(&state, "web.search", error))?
        .len()
        > 32_768
    {
        let failure = json!({"error": "provider_error"});
        state
            .operations
            .fail(task_id, claims.attempt_fence, &key, &failure)
            .await
            .map_err(|error| operation_error(&state, "web.search", error))?;
        return Err((StatusCode::BAD_GATEWAY, Json(failure)));
    }
    state
        .operations
        .complete(task_id, claims.attempt_fence, &key, &response)
        .await
        .map_err(|error| operation_error(&state, "web.search", error))?;
    Ok(Json(response))
}
