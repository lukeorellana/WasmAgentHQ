use anyhow::{Context, bail};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    error::Error,
    path::{Component as PathComponent, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use wasmagenthq_agent::{bearer_token, gateway_endpoint};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, Store, StoreLimits,
    StoreLimitsBuilder,
    component::{Component, Linker, ResourceTable},
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

wasmtime::component::bindgen!({
    path: "../agent-wit/wit",
    world: "shared-agent",
    imports: {
        default: async,
    },
    exports: {
        default: async,
    },
});

pub const BODY_LIMIT: usize = 65_536;
pub const DEFAULT_MAX_CONCURRENCY: usize = 64;
pub const DEFAULT_MAX_CACHED_COMPONENTS: usize = 64;
pub const DEFAULT_MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_MEMORY_LIMIT_BYTES: u64 = 32 * 1024 * 1024;
pub const EPOCH_TICK_MS: u64 = 10;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterAgentRequest {
    pub agent_id: String,
    pub artifact: String,
    pub sha256: String,
    #[serde(default = "default_memory_limit_bytes")]
    pub memory_limit_bytes: u64,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub fuel_limit: Option<u64>,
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
    pub artifact: String,
    pub sha256: String,
    pub memory_limit_bytes: u64,
    pub timeout_ms: u64,
    pub fuel_limit: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub gateway_url: String,
    pub admin_token: String,
    pub catalog_dir: PathBuf,
    pub max_concurrency: usize,
    pub use_pooling_allocator: bool,
    pub max_cached_components: usize,
    pub max_cache_bytes: usize,
    pub precompiled_cache_dir: Option<PathBuf>,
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

    async fn post(
        &self,
        path: &str,
        capability_token: &str,
        body: &[u8],
    ) -> Result<wasmagenthq::agent::types::GatewayResponse, String> {
        let endpoint = gateway_endpoint(&self.base_url, path).map_err(str::to_owned)?;
        let mut response = self
            .client
            .post(endpoint)
            .bearer_auth(capability_token)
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
        Ok(wasmagenthq::agent::types::GatewayResponse { status, body: out })
    }
}

struct InvocationState {
    gateway: HttpGateway,
    limits: StoreLimits,
    wasi: WasiCtx,
    table: ResourceTable,
}

impl WasiView for InvocationState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl wasmagenthq::agent::types::Host for InvocationState {}

impl wasmagenthq::agent::gateway::Host for InvocationState {
    async fn post(
        &mut self,
        path: String,
        capability_token: String,
        body: Vec<u8>,
    ) -> Result<wasmagenthq::agent::types::GatewayResponse, String> {
        if body.len() > BODY_LIMIT {
            return Err("capability gateway request exceeds body limit".to_owned());
        }
        self.gateway.post(&path, &capability_token, &body).await
    }
}

struct CompiledEntry {
    component: Component,
    estimated_bytes: usize,
    last_used_seq: u64,
}

#[derive(Default)]
struct ComponentCache {
    entries: HashMap<String, CompiledEntry>,
    cached_bytes: usize,
    seq: u64,
    hits: u64,
    misses: u64,
    compilations: u64,
    disk_reloads: u64,
    evictions: u64,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub cached_components: usize,
    pub max_cached_components: usize,
    pub cached_bytes: usize,
    pub max_cache_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub compilations: u64,
    pub disk_reloads: u64,
    pub evictions: u64,
}

#[derive(Clone)]
pub struct WorkerRuntime {
    engine: Engine,
    linker: Arc<Linker<InvocationState>>,
    gateway: HttpGateway,
    admin_token: String,
    catalog_dir: PathBuf,
    precompiled_cache_dir: Option<PathBuf>,
    max_cached_components: usize,
    max_cache_bytes: usize,
    agents: Arc<RwLock<HashMap<String, RegisteredAgent>>>,
    components: Arc<RwLock<ComponentCache>>,
    in_flight_compiles: Arc<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>>,
    permits: Arc<Semaphore>,
}

impl WorkerRuntime {
    pub fn new(config: WorkerConfig) -> anyhow::Result<Self> {
        let mut wasm_cfg = Config::new();
        wasm_cfg.async_support(true);
        wasm_cfg.wasm_component_model(true);
        wasm_cfg.epoch_interruption(true);
        wasm_cfg.consume_fuel(true);
        if config.use_pooling_allocator {
            let mut pooling = PoolingAllocationConfig::default();
            let instances = u32::try_from(config.max_concurrency.max(1)).unwrap_or(64);
            pooling.total_component_instances(instances);
            pooling.total_core_instances(instances.saturating_mul(2));
            pooling.total_memories(instances.saturating_mul(2));
            pooling.total_tables(instances.saturating_mul(2));
            pooling.max_memory_size(64 * 1024 * 1024);
            wasm_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pooling));
        }

        let engine = Engine::new(&wasm_cfg)?;
        let mut linker: Linker<InvocationState> = Linker::new(&engine);
        // Add minimal WASI p2 shims so Rust std compiled for wasm32-wasip2 can link,
        // with empty WasiCtx (zero preopened dirs, zero inherited env, zero sockets).
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
        SharedAgent::add_to_linker::<_, wasmtime::component::HasSelf<_>>(&mut linker, |state| {
            state
        })?;

        let engine_for_ticker = engine.clone();
        std::thread::Builder::new()
            .name("wasm-epoch-ticker".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(EPOCH_TICK_MS));
                    engine_for_ticker.increment_epoch();
                }
            })
            .context("failed to spawn wasm epoch ticker thread")?;

        let catalog_dir = config
            .catalog_dir
            .canonicalize()
            .with_context(|| format!("catalog_dir does not exist: {:?}", config.catalog_dir))?;
        let precompiled_cache_dir = if let Some(dir) = config.precompiled_cache_dir {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("failed to create precompiled_cache_dir: {:?}", dir))?;
            Some(dir.canonicalize().with_context(|| {
                format!("failed to canonicalize precompiled_cache_dir: {:?}", dir)
            })?)
        } else {
            None
        };
        let max_cached_components = if config.max_cached_components == 0 {
            DEFAULT_MAX_CACHED_COMPONENTS
        } else {
            config.max_cached_components
        };
        let max_cache_bytes = if config.max_cache_bytes == 0 {
            DEFAULT_MAX_CACHE_BYTES
        } else {
            config.max_cache_bytes
        };
        let gateway = HttpGateway::new(config.gateway_url)?;

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            gateway,
            admin_token: config.admin_token,
            catalog_dir,
            precompiled_cache_dir,
            max_cached_components,
            max_cache_bytes,
            agents: Arc::new(RwLock::new(HashMap::new())),
            components: Arc::new(RwLock::new(ComponentCache::default())),
            in_flight_compiles: Arc::new(std::sync::Mutex::new(HashMap::new())),
            permits: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
        })
    }

    pub fn cached_component_count(&self) -> usize {
        self.components
            .read()
            .expect("components lock")
            .entries
            .len()
    }

    pub fn cache_stats(&self) -> CacheStats {
        let cache = self.components.read().expect("components lock");
        CacheStats {
            cached_components: cache.entries.len(),
            max_cached_components: self.max_cached_components,
            cached_bytes: cache.cached_bytes,
            max_cache_bytes: self.max_cache_bytes,
            hits: cache.hits,
            misses: cache.misses,
            compilations: cache.compilations,
            disk_reloads: cache.disk_reloads,
            evictions: cache.evictions,
        }
    }

    pub fn registered_agent_count(&self) -> usize {
        self.agents.read().expect("agents lock").len()
    }

    fn resolve_catalog_artifact(&self, artifact: &str) -> anyhow::Result<PathBuf> {
        let rel = std::path::Path::new(artifact);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, PathComponent::Normal(_)))
        {
            bail!("artifact path must be a relative path inside the catalog");
        }
        let full = self
            .catalog_dir
            .join(rel)
            .canonicalize()
            .context("artifact file not found in catalog")?;
        if !full.starts_with(&self.catalog_dir) || !full.is_file() {
            bail!("artifact escapes read-only catalog directory");
        }
        Ok(full)
    }

    fn precompiled_artifact_path(&self, digest: &str) -> Option<PathBuf> {
        self.precompiled_cache_dir
            .as_ref()
            .map(|dir| dir.join(format!("{digest}.cwasm")))
    }

    fn digest_compile_lock(&self, digest: &str) -> Arc<std::sync::Mutex<()>> {
        let mut map = self
            .in_flight_compiles
            .lock()
            .expect("in_flight_compiles lock");
        map.entry(digest.to_owned())
            .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
            .clone()
    }

    fn insert_into_cache(
        &self,
        digest: String,
        component: Component,
        estimated_bytes: usize,
        from_disk: bool,
    ) {
        let mut cache = self.components.write().expect("components lock");
        cache.seq = cache.seq.saturating_add(1);
        let seq = cache.seq;
        if from_disk {
            cache.disk_reloads = cache.disk_reloads.saturating_add(1);
        } else {
            cache.compilations = cache.compilations.saturating_add(1);
        }
        if let Some(prev) = cache.entries.remove(&digest) {
            cache.cached_bytes = cache.cached_bytes.saturating_sub(prev.estimated_bytes);
        }
        while !cache.entries.is_empty()
            && (cache.entries.len() >= self.max_cached_components
                || cache.cached_bytes.saturating_add(estimated_bytes) > self.max_cache_bytes)
        {
            let oldest_key = cache
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                if let Some(removed) = cache.entries.remove(&key) {
                    cache.cached_bytes = cache.cached_bytes.saturating_sub(removed.estimated_bytes);
                    cache.evictions = cache.evictions.saturating_add(1);
                }
            } else {
                break;
            }
        }
        cache.cached_bytes = cache.cached_bytes.saturating_add(estimated_bytes);
        cache.entries.insert(
            digest,
            CompiledEntry {
                component,
                estimated_bytes,
                last_used_seq: seq,
            },
        );
    }

    fn persist_precompiled(&self, digest: &str, component: &Component) -> Option<usize> {
        let serialized = component.serialize().ok()?;
        let len = serialized.len();
        if let Some(path) = self.precompiled_artifact_path(digest)
            && !path.exists()
        {
            let tmp_path = path.with_extension(format!("cwasm.tmp.{}", std::process::id()));
            if std::fs::write(&tmp_path, &serialized).is_ok() {
                let _ = std::fs::rename(&tmp_path, &path);
            }
        }
        Some(len)
    }

    fn load_precompiled(&self, digest: &str) -> Option<(Component, usize)> {
        let path = self.precompiled_artifact_path(digest)?;
        if !path.is_file() {
            return None;
        }
        let size = std::fs::metadata(&path)
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        // Safety: `.cwasm` files in `precompiled_cache_dir` are written exclusively by this
        // runtime keyed by verified SHA-256 of the source `.wasm` in the read-only catalog,
        // and we re-verify the catalog artifact SHA-256 before loading on cache miss.
        let result = unsafe { Component::deserialize_file(&self.engine, &path) };
        match result {
            Ok(component) => Some((component, size)),
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    fn compile_or_reload_locked(
        &self,
        digest: &str,
        wasm_bytes: &[u8],
    ) -> anyhow::Result<Component> {
        // Single-flight lock per digest prevents concurrent cold requests from compiling twice.
        let lock = self.digest_compile_lock(digest);
        let _guard = lock.lock().expect("digest compile lock");

        {
            let mut cache = self.components.write().expect("components lock");
            cache.seq = cache.seq.saturating_add(1);
            let seq = cache.seq;
            if let Some(entry) = cache.entries.get_mut(digest) {
                entry.last_used_seq = seq;
                let component = entry.component.clone();
                cache.hits = cache.hits.saturating_add(1);
                return Ok(component);
            }
        }

        if let Some((component, disk_bytes)) = self.load_precompiled(digest) {
            let est = disk_bytes.max(wasm_bytes.len());
            self.insert_into_cache(digest.to_owned(), component.clone(), est, true);
            return Ok(component);
        }

        let component = Component::from_binary(&self.engine, wasm_bytes)
            .context("failed to compile Wasm component")?;
        let est = self
            .persist_precompiled(digest, &component)
            .unwrap_or_else(|| wasm_bytes.len().saturating_mul(8))
            .max(wasm_bytes.len());
        self.insert_into_cache(digest.to_owned(), component.clone(), est, false);
        Ok(component)
    }

    fn verify_and_compile(&self, artifact: &str, expected_sha256: &str) -> anyhow::Result<String> {
        let normalized = expected_sha256.trim().to_ascii_lowercase();
        let expected_hex = normalized.strip_prefix("sha256:").unwrap_or(&normalized);
        if expected_hex.len() != 64 || !expected_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("sha256 must be a 64-character hex digest");
        }

        let path = self.resolve_catalog_artifact(artifact)?;
        let bytes = std::fs::read(&path).context("failed to read artifact")?;
        let actual_hex = format!("{:x}", Sha256::digest(&bytes));
        if !bool::from(actual_hex.as_bytes().ct_eq(expected_hex.as_bytes())) {
            bail!("artifact sha256 digest mismatch");
        }

        {
            let mut cache = self.components.write().expect("components lock");
            cache.seq = cache.seq.saturating_add(1);
            let seq = cache.seq;
            if let Some(entry) = cache.entries.get_mut(&actual_hex) {
                entry.last_used_seq = seq;
                cache.hits = cache.hits.saturating_add(1);
                return Ok(actual_hex);
            }
            cache.misses = cache.misses.saturating_add(1);
        }

        let _ = self.compile_or_reload_locked(&actual_hex, &bytes)?;
        Ok(actual_hex)
    }

    fn get_or_load_component(&self, agent: &RegisteredAgent) -> anyhow::Result<Component> {
        {
            let mut cache = self.components.write().expect("components lock");
            cache.seq = cache.seq.saturating_add(1);
            let seq = cache.seq;
            if let Some(entry) = cache.entries.get_mut(&agent.sha256) {
                entry.last_used_seq = seq;
                let component = entry.component.clone();
                cache.hits = cache.hits.saturating_add(1);
                return Ok(component);
            }
            cache.misses = cache.misses.saturating_add(1);
        }

        // Re-verify catalog artifact SHA-256 on cache miss before reloading precompiled or compiling.
        let path = self.resolve_catalog_artifact(&agent.artifact)?;
        let bytes = std::fs::read(&path).context("failed to read artifact")?;
        let actual_hex = format!("{:x}", Sha256::digest(&bytes));
        if !bool::from(actual_hex.as_bytes().ct_eq(agent.sha256.as_bytes())) {
            bail!("artifact sha256 digest mismatch on cache reload");
        }

        self.compile_or_reload_locked(&agent.sha256, &bytes)
    }

    fn evict_if_unreferenced(&self, digest: &str) {
        let still_referenced = self
            .agents
            .read()
            .expect("agents lock")
            .values()
            .any(|agent| agent.sha256 == digest);
        if !still_referenced {
            let mut cache = self.components.write().expect("components lock");
            if let Some(removed) = cache.entries.remove(digest) {
                cache.cached_bytes = cache.cached_bytes.saturating_sub(removed.estimated_bytes);
                cache.evictions = cache.evictions.saturating_add(1);
            }
        }
    }

    pub fn into_router(self) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/metrics", get(metrics))
            .route("/v1/agents", post(register_agent).get(list_agents))
            .route("/v1/agents/{agent_id}", delete(delete_agent))
            .route("/v1/invoke", post(invoke))
            .with_state(self)
    }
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

async fn healthz(State(state): State<WorkerRuntime>) -> impl IntoResponse {
    let stats = state.cache_stats();
    Json(serde_json::json!({
        "status": "ok",
        "backend": "wasm_shared",
        "registeredAgents": state.registered_agent_count(),
        "cachedComponents": stats.cached_components,
        "maxCachedComponents": stats.max_cached_components,
        "cacheStats": stats,
    }))
}

async fn metrics(State(state): State<WorkerRuntime>) -> Response {
    let stats = state.cache_stats();
    let body = format!(
        "# TYPE wasmagenthq_worker_registered_agents gauge\n\
         wasmagenthq_worker_registered_agents {}\n\
         # TYPE wasmagenthq_worker_cached_components gauge\n\
         wasmagenthq_worker_cached_components {}\n\
         # TYPE wasmagenthq_worker_cached_bytes gauge\n\
         wasmagenthq_worker_cached_bytes {}\n\
         # TYPE wasmagenthq_worker_cache_hits_total counter\n\
         wasmagenthq_worker_cache_hits_total {}\n\
         # TYPE wasmagenthq_worker_cache_misses_total counter\n\
         wasmagenthq_worker_cache_misses_total {}\n\
         # TYPE wasmagenthq_worker_cache_compilations_total counter\n\
         wasmagenthq_worker_cache_compilations_total {}\n\
         # TYPE wasmagenthq_worker_cache_disk_reloads_total counter\n\
         wasmagenthq_worker_cache_disk_reloads_total {}\n\
         # TYPE wasmagenthq_worker_cache_evictions_total counter\n\
         wasmagenthq_worker_cache_evictions_total {}\n",
        state.registered_agent_count(),
        stats.cached_components,
        stats.cached_bytes,
        stats.hits,
        stats.misses,
        stats.compilations,
        stats.disk_reloads,
        stats.evictions,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4")
        .body(Body::from(body))
        .expect("valid metrics response")
}

async fn list_agents(State(state): State<WorkerRuntime>, headers: HeaderMap) -> Response {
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
    State(state): State<WorkerRuntime>,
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

    let state_clone = state.clone();
    let artifact = req.artifact.clone();
    let sha256 = req.sha256.clone();
    let compile_result =
        tokio::task::spawn_blocking(move || state_clone.verify_and_compile(&artifact, &sha256))
            .await;

    let digest = match compile_result {
        Ok(Ok(d)) => d,
        Ok(Err(err)) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_artifact",
                &err.to_string(),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "compile_task_failed",
                "component compilation task aborted",
            );
        }
    };

    let record = RegisteredAgent {
        agent_id: req.agent_id.clone(),
        artifact: req.artifact,
        sha256: digest.clone(),
        memory_limit_bytes: req.memory_limit_bytes,
        timeout_ms: req.timeout_ms,
        fuel_limit: req.fuel_limit,
    };

    let previous = state
        .agents
        .write()
        .expect("agents lock")
        .insert(req.agent_id, record.clone());
    if let Some(old) = previous {
        state.evict_if_unreferenced(&old.sha256);
    }

    (StatusCode::CREATED, Json(record)).into_response()
}

async fn delete_agent(
    State(state): State<WorkerRuntime>,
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
    let removed = state.agents.write().expect("agents lock").remove(&agent_id);
    let Some(old) = removed else {
        return json_error(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "agent is not registered",
        );
    };
    state.evict_if_unreferenced(&old.sha256);
    StatusCode::NO_CONTENT.into_response()
}

async fn invoke(State(state): State<WorkerRuntime>, request: Request) -> Response {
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

    let Some(agent_record) = state
        .agents
        .read()
        .expect("agents lock")
        .get(&agent_id)
        .cloned()
    else {
        return json_error(
            StatusCode::NOT_FOUND,
            "agent_not_registered",
            "logical agent is not registered on this worker",
        );
    };

    let state_for_load = state.clone();
    let agent_for_load = agent_record.clone();
    let component = match tokio::task::spawn_blocking(move || {
        state_for_load.get_or_load_component(&agent_for_load)
    })
    .await
    {
        Ok(Ok(component)) => component,
        Ok(Err(err)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "component_load_failed",
                &err.to_string(),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "component_load_failed",
                "component reload task aborted",
            );
        }
    };

    let Ok(_permit) = state.permits.clone().acquire_owned().await else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "worker_shutting_down",
            "worker concurrency queue closed",
        );
    };

    let memory_limit = usize::try_from(agent_record.memory_limit_bytes).unwrap_or(usize::MAX);
    let limits = StoreLimitsBuilder::new()
        .memory_size(memory_limit)
        .table_elements(10_000)
        .instances(16)
        .tables(16)
        .memories(4)
        .build();

    // Empty WasiCtx: no preopened dirs, no inherited env vars, no network sockets.
    let wasi = WasiCtxBuilder::new().build();
    let store_state = InvocationState {
        gateway: state.gateway.clone(),
        limits,
        wasi,
        table: ResourceTable::new(),
    };

    let mut store = Store::new(&state.engine, store_state);
    store.limiter(|s| &mut s.limits);

    let epoch_ticks = (agent_record.timeout_ms / EPOCH_TICK_MS).max(1);
    store.set_epoch_deadline(epoch_ticks);
    store.epoch_deadline_trap();

    let fuel = agent_record.fuel_limit.unwrap_or(u64::MAX / 2);
    if store.set_fuel(fuel).is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "fuel_config_error",
            "failed to configure guest instruction fuel",
        );
    }

    let timeout = Duration::from_millis(agent_record.timeout_ms);
    let wit_request = wasmagenthq::agent::types::CoreRequest {
        method: "POST".to_owned(),
        path: "/v1/invoke".to_owned(),
        body: body_bytes,
        authorization,
    };

    // Execute the guest on a blocking worker thread with its own current-thread runtime
    // so a tight CPU loop cannot starve Tokio async worker threads.
    let linker = state.linker.clone();
    let join_handle = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let bindings = SharedAgent::instantiate_async(&mut store, &component, &linker).await?;
            bindings.call_invoke(&mut store, &wit_request).await
        })
    });
    let exec_result = tokio::time::timeout(timeout, join_handle).await;

    match exec_result {
        Ok(Ok(Ok(core_resp))) => Response::builder()
            .status(
                StatusCode::from_u16(core_resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(core_resp.body))
            .expect("valid response"),
        Ok(Ok(Err(err))) => {
            if let Some(trap) = err.downcast_ref::<wasmtime::Trap>() {
                match trap {
                    wasmtime::Trap::Interrupt => {
                        return json_error(
                            StatusCode::GATEWAY_TIMEOUT,
                            "invocation_timeout",
                            "guest execution interrupted by deadline",
                        );
                    }
                    wasmtime::Trap::OutOfFuel => {
                        return json_error(
                            StatusCode::GATEWAY_TIMEOUT,
                            "out_of_fuel",
                            "guest execution exhausted fuel limit",
                        );
                    }
                    _ => {}
                }
            }
            json_error(
                StatusCode::BAD_GATEWAY,
                "guest_trap",
                "guest invocation trapped or exceeded resource limits",
            )
        }
        Ok(Err(_)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "worker_task_failed",
            "guest invocation task aborted",
        ),
        Err(_) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            "invocation_timeout",
            "guest invocation exceeded timeout",
        ),
    }
}
