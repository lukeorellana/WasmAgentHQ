use crate::api::{AgentLimits, validate_dns1123_label};
use crate::postgres::PostgresJournal;
use crate::runtime_spin::{SpinKubeConfig, SpinKubeRuntime};
use anyhow::Context;
use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Path, Request, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::Jwk};
use kube::{
    Api, Client, ResourceExt,
    api::{ListParams, Patch, PatchParams, PostParams},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const BODY_LIMIT: usize = 65_536;
const CHECKPOINT_LIMIT: usize = 16_384;

#[derive(Clone, Debug)]
pub struct CallerPrincipal {
    pub app_id: String,
    pub tenant_id: Option<String>,
    pub tenant_claim_bound: bool,
    pub allowed_agents: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CallerConfig {
    app_id: String,
    #[serde(default, alias = "tenant_id", alias = "tenantId")]
    tenant_id: Option<String>,
    allowed_agents: BTreeSet<String>,
    current_token: String,
    previous_token: Option<String>,
}

#[derive(Clone)]
pub struct AppAuthenticator {
    tokens: Vec<([u8; 32], CallerPrincipal)>,
    oidc: Option<OidcAuthenticator>,
    tenant_enforcement: bool,
}

pub type BearerTokenAuthenticator = AppAuthenticator;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OidcConfig {
    issuer: String,
    audience: String,
    jwks: Jwks,
    subject_mappings: Vec<SubjectMapping>,
    #[serde(default, alias = "tenantClaim", alias = "tenant_claim")]
    tenant_claim: Option<String>,
    #[serde(default, alias = "tenantEnforcement", alias = "tenant_enforcement")]
    tenant_enforcement: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Jwks {
    keys: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubjectMapping {
    subject: String,
    app_id: String,
    #[serde(default, alias = "tenant_id", alias = "tenantId")]
    tenant_id: Option<String>,
    allowed_agents: BTreeSet<String>,
}

#[derive(Clone)]
struct OidcAuthenticator {
    keys: BTreeMap<String, (Algorithm, DecodingKey)>,
    subjects: BTreeMap<String, CallerPrincipal>,
    issuer: String,
    audience: String,
    tenant_claim: String,
    tenant_enforcement: bool,
}

#[derive(Deserialize)]
struct OidcClaims {
    sub: String,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    tid: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn validate_principal(app_id: &str, allowed_agents: &BTreeSet<String>) -> anyhow::Result<()> {
    let id = app_id.as_bytes();
    anyhow::ensure!(
        (1..=64).contains(&id.len())
            && (id[0].is_ascii_lowercase() || id[0].is_ascii_digit())
            && id
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        "invalid app API appId"
    );
    anyhow::ensure!(
        !allowed_agents.is_empty()
            && allowed_agents
                .iter()
                .all(|name| validate_dns1123_label(name).is_ok()),
        "invalid app API allowedAgents"
    );
    Ok(())
}

fn validate_optional_tenant(tenant_id: Option<&str>) -> anyhow::Result<Option<String>> {
    tenant_id
        .map(|tenant| {
            anyhow::ensure!(
                printable(tenant, 1, 128)
                    && tenant.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-'),
                "invalid app API tenantId"
            );
            Ok(tenant.to_owned())
        })
        .transpose()
}

impl OidcAuthenticator {
    fn from_json(config: &str) -> anyhow::Result<Self> {
        let config: OidcConfig = serde_json::from_str(config)
            .map_err(|_| anyhow::anyhow!("invalid app API OIDC JSON"))?;
        let valid_issuer = reqwest::Url::parse(&config.issuer).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) || config.issuer == "kubernetes/serviceaccount";
        anyhow::ensure!(valid_issuer, "invalid app API OIDC issuer");
        anyhow::ensure!(
            !config.audience.trim().is_empty(),
            "invalid app API OIDC audience"
        );
        let mut keys = BTreeMap::new();
        for value in config.jwks.keys {
            let kid = value
                .get("kid")
                .and_then(Value::as_str)
                .filter(|kid| printable(kid, 1, 128))
                .ok_or_else(|| anyhow::anyhow!("invalid app API OIDC kid"))?
                .to_owned();
            let algorithm = match (
                value.get("kty").and_then(Value::as_str),
                value.get("alg").and_then(Value::as_str),
            ) {
                (Some("RSA"), None | Some("RS256")) => Algorithm::RS256,
                (Some("EC"), None | Some("ES256"))
                    if value.get("crv").and_then(Value::as_str) == Some("P-256") =>
                {
                    Algorithm::ES256
                }
                _ => anyhow::bail!("unsupported app API OIDC key"),
            };
            anyhow::ensure!(
                ["d", "p", "q", "dp", "dq", "qi", "oth"]
                    .iter()
                    .all(|field| value.get(field).is_none())
                    && value.get("use").is_none_or(|v| v.as_str() == Some("sig")),
                "invalid app API OIDC public key"
            );
            let jwk: Jwk = serde_json::from_value(value)?;
            let key = DecodingKey::from_jwk(&jwk)?;
            anyhow::ensure!(
                keys.insert(kid, (algorithm, key)).is_none(),
                "duplicate app API OIDC kid"
            );
        }
        anyhow::ensure!(!keys.is_empty(), "app API OIDC keys required");
        let mut subjects = BTreeMap::new();
        for mapping in config.subject_mappings {
            anyhow::ensure!(
                printable(&mapping.subject, 1, 512),
                "invalid app API OIDC subject"
            );
            validate_principal(&mapping.app_id, &mapping.allowed_agents)?;
            let tenant_id = validate_optional_tenant(mapping.tenant_id.as_deref())?;
            let principal = CallerPrincipal {
                app_id: mapping.app_id,
                tenant_claim_bound: tenant_id.is_some(),
                tenant_id: tenant_id.clone(),
                allowed_agents: mapping.allowed_agents,
            };
            anyhow::ensure!(
                subjects.insert(mapping.subject, principal).is_none(),
                "duplicate app API OIDC subject"
            );
        }
        anyhow::ensure!(!subjects.is_empty(), "app API OIDC subjects required");
        Ok(Self {
            keys,
            subjects,
            issuer: config.issuer,
            audience: config.audience,
            tenant_claim: config
                .tenant_claim
                .unwrap_or_else(|| "tenant_id".to_owned()),
            tenant_enforcement: config.tenant_enforcement.unwrap_or(false),
        })
    }

    fn authenticate(&self, token: &str) -> Option<CallerPrincipal> {
        let header = decode_header(token).ok()?;
        let (algorithm, key) = self.keys.get(header.kid.as_deref()?)?;
        if header.alg != *algorithm {
            return None;
        }
        let mut validation = Validation::new(*algorithm);
        validation.set_audience(&[&self.audience]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        let claims = decode::<OidcClaims>(token, key, &validation).ok()?.claims;
        let mut principal = self.subjects.get(&claims.sub)?.clone();
        let claim_tenant = claims
            .extra
            .get(&self.tenant_claim)
            .and_then(Value::as_str)
            .or(if self.tenant_claim == "tenant_id" {
                claims.tenant_id.as_deref()
            } else {
                None
            })
            .or(claims.tid.as_deref());
        let claim_tenant: Option<String> = match claim_tenant {
            Some(tenant) => validate_optional_tenant(Some(tenant)).ok().flatten(),
            None => None,
        };
        if let Some(bound) = &principal.tenant_id {
            if claim_tenant.as_deref().is_none_or(|tenant| tenant != bound) {
                return None;
            }
        } else if self.tenant_enforcement {
            let tenant = claim_tenant.as_ref()?;
            principal.tenant_id = Some(tenant.clone());
            principal.tenant_claim_bound = true;
        } else if let Some(tenant) = claim_tenant {
            principal.tenant_id = Some(tenant);
            principal.tenant_claim_bound = true;
        }
        Some(principal)
    }
}

fn printable(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

impl AppAuthenticator {
    pub fn from_configs(callers: Option<&str>, oidc: Option<&str>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            callers.is_some() || oidc.is_some(),
            "app API authentication is required"
        );
        let tenant_enforcement = match std::env::var("APP_API_TENANT_ENFORCEMENT").ok().as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => anyhow::bail!("APP_API_TENANT_ENFORCEMENT must be true or false"),
        };
        let mut auth = match callers {
            Some(callers) => Self::from_json(callers)?,
            None => Self {
                tokens: Vec::new(),
                oidc: None,
                tenant_enforcement,
            },
        };
        auth.tenant_enforcement = tenant_enforcement;
        auth.oidc = oidc.map(OidcAuthenticator::from_json).transpose()?;
        Ok(auth)
    }

    pub fn from_json(config: &str) -> anyhow::Result<Self> {
        let callers: Vec<CallerConfig> = serde_json::from_str(config)
            .map_err(|_| anyhow::anyhow!("invalid app API callers JSON"))?;
        anyhow::ensure!(
            !callers.is_empty(),
            "at least one app API caller is required"
        );
        let mut ids = BTreeSet::new();
        let mut digests = BTreeSet::new();
        let mut tokens = Vec::new();
        for caller in callers {
            validate_principal(&caller.app_id, &caller.allowed_agents)?;
            let tenant_id = validate_optional_tenant(caller.tenant_id.as_deref())?;
            anyhow::ensure!(
                ids.insert((caller.app_id.clone(), tenant_id.clone())),
                "duplicate app API appId and tenantId"
            );
            let principal = CallerPrincipal {
                app_id: caller.app_id,
                tenant_claim_bound: tenant_id.is_some(),
                tenant_id: tenant_id.clone(),
                allowed_agents: caller.allowed_agents,
            };
            for token in std::iter::once(caller.current_token).chain(caller.previous_token) {
                anyhow::ensure!(printable(&token, 32, usize::MAX), "invalid app API token");
                let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
                anyhow::ensure!(digests.insert(digest), "duplicate app API token");
                tokens.push((digest, principal.clone()));
            }
        }
        Ok(Self {
            tokens,
            oidc: None,
            tenant_enforcement: false,
        })
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<CallerPrincipal> {
        let values = headers.get_all(header::AUTHORIZATION);
        let mut values = values.iter();
        let value = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        let token = value.strip_prefix("Bearer ")?;
        if !printable(token, 32, usize::MAX) {
            return None;
        }
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut principal = None;
        for (expected, caller) in &self.tokens {
            if bool::from(expected.ct_eq(&digest)) {
                principal = Some(caller.clone());
            }
        }
        let principal = principal.or_else(|| self.oidc.as_ref()?.authenticate(token));
        principal.and_then(|principal| {
            if let Some(bound) = &principal.tenant_id {
                let header_tenant = headers
                    .get("x-tenant-id")
                    .and_then(|value| value.to_str().ok());
                if header_tenant.is_some_and(|tenant| tenant != bound) {
                    return None;
                }
            } else if self.tenant_enforcement && !principal.tenant_claim_bound {
                return None;
            }
            Some(principal)
        })
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub name: String,
    pub ready: bool,
    pub runtime_revision: Option<String>,
    pub image_digest: String,
    pub capabilities: Vec<String>,
    pub limits: AgentLimits,
    #[serde(skip)]
    pub runtime_service_name: Option<String>,
    #[serde(skip)]
    pub allowed_delegate_agents: Vec<String>,
}

#[async_trait]
pub trait AppTaskRuntime: Send + Sync {
    async fn list_agents(&self) -> anyhow::Result<Vec<AgentSummary>>;
    async fn ensure_task_crd(
        &self,
        task_id: Uuid,
        agent_name: &str,
        objective_ref: &str,
    ) -> anyhow::Result<()>;
    async fn request_crd_cancellation(&self, task_id: Uuid) -> anyhow::Result<()>;
}

pub struct KubernetesAppTaskRuntime {
    client: Client,
    namespace: String,
    journal: PostgresJournal,
    runtime: SpinKubeRuntime,
}

impl KubernetesAppTaskRuntime {
    pub fn new(
        client: Client,
        namespace: String,
        journal: PostgresJournal,
        config: SpinKubeConfig,
    ) -> Self {
        Self {
            runtime: SpinKubeRuntime::new(client.clone(), config),
            client,
            namespace,
            journal,
        }
    }
}

#[async_trait]
impl AppTaskRuntime for KubernetesAppTaskRuntime {
    async fn list_agents(&self) -> anyhow::Result<Vec<AgentSummary>> {
        let api: Api<crate::api::WasmAgent> = Api::namespaced(self.client.clone(), &self.namespace);
        let list = api.list(&ListParams::default()).await?;
        anyhow::ensure!(
            list.metadata.continue_.as_deref().unwrap_or("").is_empty(),
            "incomplete agent list"
        );
        let mut agents = Vec::new();
        for agent in list {
            let name = agent.name_any();
            let status = agent.status.as_ref();
            let revision = status.and_then(|s| s.runtime_revision.clone());
            let service = status.and_then(|s| s.runtime_service_name.clone());
            let mut ready = status.is_some_and(|s| {
                s.ready
                    && s.observed_generation == agent.metadata.generation
                    && s.observed_generation.is_some()
            }) && crate::api::validate_wasm_agent(&agent).is_ok();
            let mut policy = agent.spec.clone();
            if ready {
                if let (Some(revision), Some(service)) = (revision.as_deref(), service.as_deref()) {
                    match self
                        .runtime
                        .bound_agent_policy(&self.namespace, &name, revision, service)
                        .await
                    {
                        Ok(bound) => policy = bound,
                        Err(error) => {
                            tracing::warn!(agent = %name, %error, "application API runtime unavailable");
                            ready = false;
                        }
                    }
                } else {
                    ready = false;
                }
            }
            agents.push(AgentSummary {
                name,
                ready,
                runtime_revision: revision,
                runtime_service_name: service,
                image_digest: policy.image,
                capabilities: policy.capabilities,
                limits: policy.limits,
                allowed_delegate_agents: policy.allowed_delegate_agents,
            });
        }
        Ok(agents)
    }

    async fn ensure_task_crd(
        &self,
        task_id: Uuid,
        agent_name: &str,
        objective_ref: &str,
    ) -> anyhow::Result<()> {
        let (revision, service): (String, String) = sqlx::query_as(
            "SELECT p.runtime_revision, p.service_name FROM tasks t JOIN policy_snapshots p ON p.id=t.policy_snapshot_id JOIN app_task_submissions s ON s.task_id=t.id WHERE t.id=$1 AND t.agent_name=$2 AND t.objective=$3",
        ).bind(task_id).bind(agent_name).bind(objective_ref).fetch_one(&self.journal.pool).await?;
        let name = format!("app-task-{task_id}");
        let api: Api<crate::api::AgentTask> = Api::namespaced(self.client.clone(), &self.namespace);
        let desired = crate::api::AgentTask::new(
            &name,
            crate::api::AgentTaskSpec {
                agent_ref: crate::api::AgentReference {
                    name: agent_name.into(),
                    runtime_revision: Some(revision),
                    runtime_service_name: Some(service),
                },
                objective: objective_ref.into(),
                cancellation_requested: false,
            },
        );
        let existing = match api.create(&PostParams::default(), &desired).await {
            Ok(task) => task,
            Err(kube::Error::Api(error)) if error.code == 409 => api.get(&name).await?,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            existing.spec.agent_ref == desired.spec.agent_ref
                && existing.spec.objective == desired.spec.objective,
            "application task projection identity conflicts with journal"
        );
        Ok(())
    }

    async fn request_crd_cancellation(&self, task_id: Uuid) -> anyhow::Result<()> {
        let api: Api<crate::api::AgentTask> = Api::namespaced(self.client.clone(), &self.namespace);
        let name = format!("app-task-{task_id}");
        if let Some(task) = api.get_opt(&name).await? {
            anyhow::ensure!(
                task.spec.objective == format!("app-task-v1:{task_id}"),
                "application task projection identity mismatch"
            );
            api.patch(&name, &PatchParams::default(), &Patch::Merge(json!({
                "metadata": {"resourceVersion": task.resource_version().context("task resource version missing")?},
                "spec": {"cancellationRequested": true}
            }))).await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AppApiState {
    pub journal: PostgresJournal,
    pub authenticator: AppAuthenticator,
    pub runtime: Arc<dyn AppTaskRuntime>,
}

type ApiResult<T> = Result<T, ApiError>;

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %error, "application API operation failed");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

async fn authenticate(
    State(auth): State<AppAuthenticator>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(principal) = auth.authenticate(request.headers()) else {
        return ApiError(StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    request.extensions_mut().insert(principal);
    next.run(request).await
}

pub fn app_api_router(state: AppApiState) -> Router {
    Router::new()
        .route("/v1/agents", get(agents))
        .route("/v1/tasks", post(submit))
        .route("/v1/tasks/{id}", get(task))
        .route("/v1/tasks/{id}/result", get(result))
        .route("/v1/tasks/{id}/cancel", post(cancel))
        .route("/v1/tasks/{id}/transition", post(transition))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(
            state.authenticator.clone(),
            authenticate,
        ))
        .with_state(state)
}

async fn agents(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
) -> ApiResult<Json<Value>> {
    let agents: Vec<_> = state
        .runtime
        .list_agents()
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|agent| principal.allowed_agents.contains(&agent.name))
        .collect();
    Ok(Json(json!({"agents": agents})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Submission {
    agent: String,
    objective: Option<String>,
    input: Value,
    idempotency_key: Option<String>,
}

fn research_question(input: &Value) -> Result<Option<&str>, &'static str> {
    let Some(fields) = input.as_object() else {
        return Ok(None);
    };
    if fields.get("workflow").and_then(Value::as_str) != Some("research-v1") {
        return Ok(None);
    }
    let question = fields
        .get("question")
        .and_then(Value::as_str)
        .ok_or("invalid research question")?;
    if fields.len() != 2
        || question.trim().is_empty()
        || question.chars().count() > 512
        || question.chars().any(char::is_control)
    {
        return Err("invalid research question");
    }
    Ok(Some(question))
}

pub async fn resolve_research_objective(
    journal: &PostgresJournal,
    task_id: Uuid,
    objective: &str,
) -> anyhow::Result<String> {
    if objective != format!("app-task-v1:{task_id}") {
        return Ok(objective.to_owned());
    }
    let input: Option<Value> =
        sqlx::query_scalar("SELECT input_payload FROM app_task_submissions WHERE task_id=$1")
            .bind(task_id)
            .fetch_optional(&journal.pool)
            .await?;
    match input.as_ref().map(research_question).transpose() {
        Ok(Some(Some(question))) => Ok(question.to_owned()),
        Ok(_) => Ok(objective.to_owned()),
        Err(error) => anyhow::bail!("{error}"),
    }
}

#[derive(FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskStatus {
    task_id: Uuid,
    app_id: String,
    tenant_id: String,
    agent: String,
    phase: String,
    attempt: i64,
    checkpoint_version: i64,
    checkpoint: Option<Value>,
    cancellation_requested: bool,
    approval_prompt: Option<String>,
    approval_decision: Option<String>,
    approved_by: Option<String>,
    decided_at: Option<chrono::DateTime<chrono::Utc>>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    error: Option<String>,
}

const TASK_QUERY: &str = "SELECT t.id AS task_id, s.app_id, s.tenant_id, t.agent_name AS agent, t.phase, \
    t.current_fence AS attempt, ((SELECT count(*) FROM checkpoints c WHERE c.task_id=t.id) + COALESCE(a.checkpoint_version, 0)) AS checkpoint_version, \
    CASE WHEN a.checkpoint_updated_at >= COALESCE((SELECT max(c.created_at) FROM checkpoints c WHERE c.task_id=t.id), '-infinity'::timestamptz) \
         THEN a.checkpoint ELSE (SELECT c.payload FROM checkpoints c WHERE c.task_id=t.id ORDER BY c.created_at DESC, c.id DESC LIMIT 1) END AS checkpoint, \
    t.cancellation_requested, a.approval_prompt, a.approval_decision, a.approved_by, a.decided_at, t.created_at, t.updated_at, \
    CASE WHEN t.phase = 'Failed' THEN 'task_failed' WHEN t.phase = 'Cancelled' THEN 'task_cancelled' ELSE NULL END AS error \
    FROM tasks t JOIN app_task_submissions s ON s.task_id=t.id LEFT JOIN app_task_transition_state a ON a.task_id=t.id \
    WHERE t.id=$1 AND s.app_id=$2 AND ($3::text IS NULL AND s.tenant_id='' OR s.tenant_id=$3)";

async fn load_task(
    pool: &PgPool,
    app_id: &str,
    tenant_id: Option<&str>,
    id: Uuid,
) -> ApiResult<TaskStatus> {
    sqlx::query_as::<_, TaskStatus>(TASK_QUERY)
        .bind(id)
        .bind(app_id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))
}

const SUBMISSION_QUERY: &str = "SELECT task_id, request_hash FROM app_task_submissions WHERE app_id=$1 AND tenant_id=$2 AND idempotency_key=$3";

fn existing_submission((id, existing_hash): (Uuid, String), hash: &str) -> ApiResult<Uuid> {
    if existing_hash != hash {
        return Err(ApiError(StatusCode::CONFLICT, "idempotency_conflict"));
    }
    Ok(id)
}

async fn submit(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let body = body.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            ApiError(StatusCode::BAD_REQUEST, "invalid_body")
        }
    })?;
    if body.len() > BODY_LIMIT {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"));
    }
    let request: Submission = serde_json::from_slice(&body)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_body"))?;
    let research = research_question(&request.input)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_research_input"))?;
    if research.is_some() && !["coordinator", "researcher"].contains(&request.agent.as_str()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_research_agent"));
    }
    let mut keys = headers.get_all("idempotency-key").iter();
    let header_key = keys
        .next()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_idempotency_key"))
        })
        .transpose()?;
    if keys.next().is_some()
        || header_key
            .zip(request.idempotency_key.as_deref())
            .is_some_and(|(a, b)| a != b)
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_idempotency_key"));
    }
    let key = header_key
        .or(request.idempotency_key.as_deref())
        .filter(|key| printable(key, 1, 128))
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_idempotency_key"))?;
    if !principal.allowed_agents.contains(&request.agent) {
        return Err(ApiError(StatusCode::FORBIDDEN, "agent_not_allowed"));
    }
    let hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&json!({
                "agent": request.agent,
                "objective": request.objective,
                "input": request.input,
            }))
            .map_err(internal)?
        )
    );
    let tenant_key = principal.tenant_id.as_deref().unwrap_or("");
    let submission_key = format!("app:{}:tenant:{}:{key}", principal.app_id, tenant_key);
    let existing: Option<(Uuid, String)> = sqlx::query_as(SUBMISSION_QUERY)
        .bind(&principal.app_id)
        .bind(tenant_key)
        .bind(key)
        .fetch_optional(&state.journal.pool)
        .await
        .map_err(internal)?;
    let (id, status) = if let Some(existing) = existing {
        (existing_submission(existing, &hash)?, StatusCode::OK)
    } else {
        let agent = state
            .runtime
            .list_agents()
            .await
            .map_err(internal)
            .and_then(|agents| {
                agents
                    .into_iter()
                    .find(|agent| agent.name == request.agent)
                    .ok_or(ApiError(StatusCode::NOT_FOUND, "agent_not_found"))
            });
        let mut tx = state.journal.pool.begin().await.map_err(internal)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&submission_key)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        let existing: Option<(Uuid, String)> = sqlx::query_as(SUBMISSION_QUERY)
            .bind(&principal.app_id)
            .bind(tenant_key)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
        let result = if let Some(existing) = existing {
            (existing_submission(existing, &hash)?, StatusCode::OK)
        } else {
            let agent = agent?;
            if !agent.ready {
                return Err(ApiError(StatusCode::CONFLICT, "agent_not_ready"));
            }
            let revision = agent
                .runtime_revision
                .as_deref()
                .ok_or(ApiError(StatusCode::CONFLICT, "agent_not_ready"))?;
            let service = agent
                .runtime_service_name
                .as_deref()
                .ok_or(ApiError(StatusCode::CONFLICT, "agent_not_ready"))?;
            let lifecycle = PostgresJournal::lock_runtime(&mut tx, revision, service)
                .await
                .map_err(internal)?;
            if lifecycle != "Active" {
                return Err(ApiError(StatusCode::CONFLICT, "agent_not_ready"));
            }
            let id = Uuid::new_v4();
            let policy_id = Uuid::new_v4();
            sqlx::query("INSERT INTO policy_snapshots (id,agent_name,runtime_revision,service_name,image_digest,capabilities,allowed_delegate_agents,limits) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(policy_id).bind(&agent.name).bind(revision).bind(service).bind(&agent.image_digest)
                .bind(json!(agent.capabilities)).bind(json!(agent.allowed_delegate_agents)).bind(json!(agent.limits))
                .execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("INSERT INTO tasks (id,submission_key,agent_name,image_digest,objective,phase,policy_snapshot_id) VALUES ($1,$2,$3,$4,$5,'Queued',$6)")
                .bind(id).bind(&submission_key).bind(&agent.name).bind(&agent.image_digest)
                .bind(format!("app-task-v1:{id}")).bind(policy_id).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("INSERT INTO app_task_submissions (task_id,app_id,tenant_id,idempotency_key,request_hash,input_payload) VALUES ($1,$2,$3,$4,$5,$6)")
                .bind(id).bind(&principal.app_id).bind(tenant_key).bind(key).bind(&hash).bind(&request.input)
                .execute(&mut *tx).await.map_err(internal)?;
            (id, StatusCode::CREATED)
        };
        tx.commit().await.map_err(internal)?;
        result
    };
    let task = load_task(
        &state.journal.pool,
        &principal.app_id,
        principal.tenant_id.as_deref(),
        id,
    )
    .await?;
    state
        .runtime
        .ensure_task_crd(id, &task.agent, &format!("app-task-v1:{id}"))
        .await
        .map_err(internal)?;
    if task.cancellation_requested
        && let Err(error) = state.runtime.request_crd_cancellation(id).await
    {
        tracing::warn!(%error, "application task cancellation projection failed");
    }
    Ok((status, Json(serde_json::to_value(task).map_err(internal)?)))
}

async fn task(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
    Path(id): Path<String>,
) -> ApiResult<Json<TaskStatus>> {
    let id = id
        .parse()
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    Ok(Json(
        load_task(
            &state.journal.pool,
            &principal.app_id,
            principal.tenant_id.as_deref(),
            id,
        )
        .await?,
    ))
}

async fn result(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = id
        .parse()
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    let task = load_task(
        &state.journal.pool,
        &principal.app_id,
        principal.tenant_id.as_deref(),
        id,
    )
    .await?;
    match task.phase.as_str() {
        "Completed" => {
            let payload: Value = sqlx::query_scalar("SELECT payload FROM results WHERE task_id=$1")
                .bind(id)
                .fetch_one(&state.journal.pool)
                .await
                .map_err(internal)?;
            Ok(Json(json!({"taskId":id,"phase":task.phase,"result":payload})).into_response())
        }
        "Failed" | "Cancelled" => Ok(Json(
            json!({"taskId":id,"phase":task.phase,"result":null,"error":task.error}),
        )
        .into_response()),
        _ => Ok((
            StatusCode::CONFLICT,
            Json(json!({"error":"task_not_terminal","phase":task.phase})),
        )
            .into_response()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Transition {
    action: TransitionAction,
    idempotency_key: String,
    expected_checkpoint_version: i64,
    expected_attempt: i64,
    #[serde(default, deserialize_with = "present_value")]
    checkpoint: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    result: Option<Value>,
    #[serde(default)]
    approval_prompt: Option<String>,
    #[serde(default)]
    approved_by: Option<String>,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TransitionAction {
    Checkpoint,
    Wait,
    Resume,
    Complete,
    RequestApproval,
    Approve,
    Reject,
}

async fn transition(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<Json<Value>> {
    let id: Uuid = id
        .parse()
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    let body = body.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            ApiError(StatusCode::BAD_REQUEST, "invalid_body")
        }
    })?;
    if body.len() > BODY_LIMIT {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"));
    }
    let request: Transition = serde_json::from_slice(&body)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_body"))?;
    if !printable(&request.idempotency_key, 1, 128)
        || request.expected_attempt < 1
        || request.expected_checkpoint_version < 0
        || (request.action == TransitionAction::Checkpoint && request.checkpoint.is_none())
        || (request.action == TransitionAction::Complete && request.result.is_none())
        || (request.action != TransitionAction::Complete && request.result.is_some())
        || (request.action == TransitionAction::Complete && request.checkpoint.is_some())
        || (request.action == TransitionAction::RequestApproval
            && request
                .approval_prompt
                .as_deref()
                .is_none_or(|p| !printable(p, 1, 512)))
        || (request.action != TransitionAction::RequestApproval
            && request.approval_prompt.is_some())
        || (matches!(
            request.action,
            TransitionAction::Approve | TransitionAction::Reject
        ) && request
            .approved_by
            .as_deref()
            .is_none_or(|a| !printable(a, 1, 128)))
        || (!matches!(
            request.action,
            TransitionAction::Approve | TransitionAction::Reject
        ) && request.approved_by.is_some())
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_body"));
    }
    if let Some(checkpoint) = &request.checkpoint
        && serde_json::to_vec(checkpoint).map_err(internal)?.len() > CHECKPOINT_LIMIT
    {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "checkpoint_too_large",
        ));
    }
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_body"))?;
    let hash = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&payload).map_err(internal)?)
    );
    let mut tx = state.journal.pool.begin().await.map_err(internal)?;
    let current: Option<(String, i64, bool)> = sqlx::query_as(
        "SELECT t.phase, t.current_fence, t.cancellation_requested FROM tasks t \
         JOIN app_task_submissions s ON s.task_id=t.id \
         WHERE t.id = $1 AND s.app_id = $2 AND ($3::text IS NULL AND s.tenant_id='' OR s.tenant_id=$3) FOR UPDATE OF t",
    )
    .bind(id)
    .bind(&principal.app_id)
    .bind(principal.tenant_id.as_deref())
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let (phase, current_attempt, cancellation_requested) =
        current.ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    let previous: Option<(String, Value)> = sqlx::query_as(
        "SELECT request_hash, response FROM app_task_transitions WHERE task_id=$1 AND app_id=$2 AND tenant_id=$3 AND idempotency_key=$4",
    )
    .bind(id).bind(&principal.app_id).bind(principal.tenant_id.as_deref().unwrap_or("")).bind(&request.idempotency_key)
    .fetch_optional(&mut *tx).await.map_err(internal)?;
    if let Some((previous_hash, response)) = previous {
        if previous_hash != hash {
            return Err(ApiError(StatusCode::CONFLICT, "idempotency_conflict"));
        }
        tx.commit().await.map_err(internal)?;
        return Ok(Json(response));
    }
    if matches!(phase.as_str(), "Completed" | "Failed" | "Cancelled") || cancellation_requested {
        return Err(ApiError(StatusCode::CONFLICT, "task_terminal"));
    }
    if request.expected_attempt != current_attempt {
        return Err(ApiError(StatusCode::CONFLICT, "stale_attempt"));
    }
    let version: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM checkpoints WHERE task_id=$1) + \
         COALESCE((SELECT checkpoint_version FROM app_task_transition_state WHERE task_id=$1), 0)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    if request.expected_checkpoint_version != version {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "checkpoint_version_conflict",
        ));
    }
    let valid_phase = match request.action {
        TransitionAction::Checkpoint
        | TransitionAction::Wait
        | TransitionAction::RequestApproval => phase == "Running",
        TransitionAction::Resume => phase == "Waiting",
        TransitionAction::Approve | TransitionAction::Reject => phase == "WaitingApproval",
        TransitionAction::Complete => {
            matches!(phase.as_str(), "Queued" | "Running" | "Waiting")
        }
    };
    if !valid_phase {
        return Err(ApiError(StatusCode::CONFLICT, "invalid_transition"));
    }
    sqlx::query(
        "INSERT INTO app_task_transition_state (task_id) VALUES ($1) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    // A checkpoint version advances only when a checkpoint is supplied.
    if let Some(checkpoint) = &request.checkpoint {
        sqlx::query("UPDATE app_task_transition_state SET checkpoint_version=checkpoint_version+1, checkpoint=$2, checkpoint_updated_at=clock_timestamp() WHERE task_id=$1")
            .bind(id).bind(checkpoint).execute(&mut *tx).await.map_err(internal)?;
    }
    match request.action {
        TransitionAction::Checkpoint => {}
        TransitionAction::Wait => {
            sqlx::query(
                "UPDATE app_task_transition_state SET waiting_by_app=true WHERE task_id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query(
                "UPDATE tasks SET phase='Waiting', updated_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE attempts SET finished_at=clock_timestamp() WHERE task_id=$1 AND fence=$2 AND finished_at IS NULL")
                .bind(id).bind(current_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("DELETE FROM leases WHERE task_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
        }
        TransitionAction::RequestApproval => {
            sqlx::query(
                "UPDATE app_task_transition_state \
                 SET waiting_by_app=true, approval_prompt=$2, approval_decision=NULL, \
                     approved_by=NULL, decided_at=NULL \
                 WHERE task_id=$1",
            )
            .bind(id)
            .bind(request.approval_prompt.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query(
                "UPDATE tasks SET phase='WaitingApproval', updated_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE attempts SET finished_at=clock_timestamp() WHERE task_id=$1 AND fence=$2 AND finished_at IS NULL")
                .bind(id).bind(current_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("DELETE FROM leases WHERE task_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
        }
        TransitionAction::Approve => {
            let next_attempt = current_attempt
                .checked_add(1)
                .ok_or(ApiError(StatusCode::CONFLICT, "attempt_exhausted"))?;
            sqlx::query("INSERT INTO attempts (task_id, fence, worker_id) VALUES ($1,$2,'app-api-reserved')")
                .bind(id).bind(next_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query(
                "UPDATE app_task_transition_state \
                 SET reserved_fence=$2, waiting_by_app=false, approval_decision='approved', \
                     approved_by=$3, decided_at=clock_timestamp() \
                 WHERE task_id=$1",
            )
            .bind(id)
            .bind(next_attempt)
            .bind(request.approved_by.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE tasks SET phase='Queued', current_fence=$2, updated_at=clock_timestamp() WHERE id=$1")
                .bind(id).bind(next_attempt).execute(&mut *tx).await.map_err(internal)?;
        }
        TransitionAction::Reject => {
            sqlx::query(
                "UPDATE app_task_transition_state \
                 SET reserved_fence=NULL, waiting_by_app=false, approval_decision='rejected', \
                     approved_by=$2, decided_at=clock_timestamp() \
                 WHERE task_id=$1",
            )
            .bind(id)
            .bind(request.approved_by.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query(
                "UPDATE tasks SET phase='Cancelled', cancellation_requested=true, updated_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE attempts SET finished_at=clock_timestamp() WHERE task_id=$1 AND fence=$2 AND finished_at IS NULL")
                .bind(id).bind(current_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("DELETE FROM leases WHERE task_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
        }
        TransitionAction::Resume => {
            let next_attempt = current_attempt
                .checked_add(1)
                .ok_or(ApiError(StatusCode::CONFLICT, "attempt_exhausted"))?;
            sqlx::query("INSERT INTO attempts (task_id, fence, worker_id) VALUES ($1,$2,'app-api-reserved')")
                .bind(id).bind(next_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("UPDATE app_task_transition_state SET reserved_fence=$2, waiting_by_app=false WHERE task_id=$1")
                .bind(id)
                .bind(next_attempt)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            sqlx::query("UPDATE tasks SET phase='Queued', current_fence=$2, updated_at=clock_timestamp() WHERE id=$1")
                .bind(id).bind(next_attempt).execute(&mut *tx).await.map_err(internal)?;
        }
        TransitionAction::Complete => {
            sqlx::query("INSERT INTO results (id,task_id,fence,idempotency_key,payload) VALUES ($1,$2,$3,$4,$5)")
                .bind(Uuid::new_v4()).bind(id).bind(current_attempt).bind(&request.idempotency_key)
                .bind(request.result.as_ref().expect("validated result")).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query(
                "UPDATE tasks SET phase='Completed', updated_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE attempts SET finished_at=clock_timestamp() WHERE task_id=$1 AND fence=$2 AND finished_at IS NULL")
                .bind(id).bind(current_attempt).execute(&mut *tx).await.map_err(internal)?;
            sqlx::query("DELETE FROM leases WHERE task_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            sqlx::query(
                "UPDATE app_task_transition_state SET reserved_fence=NULL WHERE task_id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            sqlx::query("UPDATE tasks p SET phase='Queued', updated_at=clock_timestamp() FROM parent_child_links l WHERE l.child_task_id=$1 AND p.id=l.parent_task_id AND p.phase='Waiting' AND p.cancellation_requested=false AND NOT EXISTS (SELECT 1 FROM app_task_transition_state a WHERE a.task_id=p.id AND a.waiting_by_app)")
                .bind(id).execute(&mut *tx).await.map_err(internal)?;
        }
    }
    let task: TaskStatus = sqlx::query_as(TASK_QUERY)
        .bind(id)
        .bind(&principal.app_id)
        .bind(principal.tenant_id.as_deref())
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
    let response = serde_json::to_value(task).map_err(internal)?;
    sqlx::query("INSERT INTO app_task_transitions (task_id,app_id,tenant_id,idempotency_key,request_hash,response) VALUES ($1,$2,$3,$4,$5,$6)")
        .bind(id).bind(&principal.app_id).bind(principal.tenant_id.as_deref().unwrap_or("")).bind(&request.idempotency_key).bind(&hash).bind(&response)
        .execute(&mut *tx).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(response))
}

async fn cancel(
    State(state): State<AppApiState>,
    Extension(principal): Extension<CallerPrincipal>,
    Path(id): Path<String>,
) -> ApiResult<Json<TaskStatus>> {
    let id = id
        .parse()
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    load_task(
        &state.journal.pool,
        &principal.app_id,
        principal.tenant_id.as_deref(),
        id,
    )
    .await?;
    state.journal.request_cancel(id).await.map_err(internal)?;
    let task = load_task(
        &state.journal.pool,
        &principal.app_id,
        principal.tenant_id.as_deref(),
        id,
    )
    .await?;
    if task.cancellation_requested
        && let Err(error) = state.runtime.request_crd_cancellation(id).await
    {
        tracing::warn!(%error, "application task cancellation projection failed");
    }
    Ok(Json(task))
}
