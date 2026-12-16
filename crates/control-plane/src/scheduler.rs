use crate::api::{WasmAgent, WasmAgentSpec, validate_dns1123_label, validate_wasm_agent};
use crate::journal::NewTask;
use crate::metrics::{ControlPlaneMetrics, InvocationStatus, TaskOutcome};
use crate::postgres::PostgresJournal;
use crate::runtime_spin::{SpinKubeConfig, runtime_identity};
use crate::token::{TaskIdentity, TaskTokenSigner};
use anyhow::Context;
use futures::StreamExt;
use kube::api::{ApiResource, DynamicObject, GroupVersionKind};
use kube::{Api, Client, ResourceExt};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Semaphore;
pub use wasmagenthq_protocol::{
    Checkpoint, Delegation, Invocation, InvocationOutcome, WorkloadClass,
};

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const LEASE_DURATION: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_AGENT_RESPONSE_BYTES: usize = 65_536;
const MAX_CHECKPOINT_STATE_BYTES: usize = 16_384;
const MAX_RESULT_PAYLOAD_BYTES: usize = 32_768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerConfig {
    pub total_capacity: usize,
    pub foreground_reserved_capacity: usize,
    pub per_tenant_concurrency_limit: usize,
    pub per_tenant_foreground_limit: usize,
    pub foreground_queue_limit: usize,
    pub background_queue_limit: usize,
}

impl SchedulerConfig {
    pub fn for_one_node() -> Self {
        Self::default()
    }
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            total_capacity: 300,
            foreground_reserved_capacity: 60,
            per_tenant_concurrency_limit: 30,
            per_tenant_foreground_limit: 30,
            foreground_queue_limit: 300,
            background_queue_limit: 3000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionError {
    CapacityExceeded,
    TenantLimitExceeded,
    ForegroundPressure,
    QueueFull,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledTask<T> {
    pub workload_class: WorkloadClass,
    pub tenant_id: String,
    pub payload: T,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerSnapshot {
    pub foreground_queued: usize,
    pub background_queued: usize,
    pub foreground_active: usize,
    pub background_active: usize,
}

#[derive(Debug)]
pub struct WorkloadQueue<T> {
    config: SchedulerConfig,
    foreground: VecDeque<ScheduledTask<T>>,
    background: VecDeque<ScheduledTask<T>>,
    tenant_active: HashMap<String, usize>,
    tenant_foreground_active: HashMap<String, usize>,
    foreground_active: usize,
    background_active: usize,
}

impl<T> WorkloadQueue<T> {
    pub fn new(config: SchedulerConfig) -> Self {
        assert!(config.total_capacity >= config.foreground_reserved_capacity);
        assert!(config.foreground_reserved_capacity > 0);
        assert!(config.per_tenant_foreground_limit <= config.per_tenant_concurrency_limit);
        Self {
            config,
            foreground: VecDeque::new(),
            background: VecDeque::new(),
            tenant_active: HashMap::new(),
            tenant_foreground_active: HashMap::new(),
            foreground_active: 0,
            background_active: 0,
        }
    }

    pub fn config(&self) -> SchedulerConfig {
        self.config
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        SchedulerSnapshot {
            foreground_queued: self.foreground.len(),
            background_queued: self.background.len(),
            foreground_active: self.foreground_active,
            background_active: self.background_active,
        }
    }

    fn tenant_active(&self, tenant_id: &str) -> usize {
        self.tenant_active
            .get(tenant_id)
            .copied()
            .unwrap_or_default()
    }

    fn tenant_foreground_active(&self, tenant_id: &str) -> usize {
        self.tenant_foreground_active
            .get(tenant_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn enqueue(
        &mut self,
        workload_class: WorkloadClass,
        tenant_id: impl Into<String>,
        payload: T,
    ) -> Result<(), AdmissionError> {
        let tenant_id = tenant_id.into();
        let tenant_active = self.tenant_active(&tenant_id);
        if tenant_active >= self.config.per_tenant_concurrency_limit {
            return Err(AdmissionError::TenantLimitExceeded);
        }

        let active_total = self.foreground_active + self.background_active;
        if active_total >= self.config.total_capacity {
            return Err(AdmissionError::CapacityExceeded);
        }

        match workload_class {
            WorkloadClass::Foreground => {
                if self.tenant_foreground_active(&tenant_id)
                    >= self.config.per_tenant_foreground_limit
                {
                    return Err(AdmissionError::TenantLimitExceeded);
                }
                if self.foreground.len() >= self.config.foreground_queue_limit {
                    return Err(AdmissionError::QueueFull);
                }
                self.foreground.push_back(ScheduledTask {
                    workload_class,
                    tenant_id,
                    payload,
                });
            }
            WorkloadClass::Background => {
                if !self.foreground.is_empty()
                    || self.foreground_active >= self.config.foreground_reserved_capacity
                {
                    return Err(AdmissionError::ForegroundPressure);
                }
                let background_capacity =
                    self.config.total_capacity - self.config.foreground_reserved_capacity;
                if self.background_active >= background_capacity {
                    return Err(AdmissionError::CapacityExceeded);
                }
                if self.background.len() >= self.config.background_queue_limit {
                    return Err(AdmissionError::QueueFull);
                }
                self.background.push_back(ScheduledTask {
                    workload_class,
                    tenant_id,
                    payload,
                });
            }
        }
        Ok(())
    }

    pub fn dequeue(&mut self) -> Option<ScheduledTask<T>> {
        if self.foreground_active + self.background_active < self.config.total_capacity {
            let queued = self.foreground.len();
            for _ in 0..queued {
                let task = self.foreground.pop_front()?;
                let tenant = task.tenant_id.as_str();
                if self.tenant_active(tenant) >= self.config.per_tenant_concurrency_limit
                    || self.tenant_foreground_active(tenant)
                        >= self.config.per_tenant_foreground_limit
                {
                    self.foreground.push_back(task);
                    continue;
                }
                self.foreground_active += 1;
                *self
                    .tenant_active
                    .entry(task.tenant_id.clone())
                    .or_default() += 1;
                *self
                    .tenant_foreground_active
                    .entry(task.tenant_id.clone())
                    .or_default() += 1;
                return Some(task);
            }
        }

        let background_capacity =
            self.config.total_capacity - self.config.foreground_reserved_capacity;
        if self.background_active >= background_capacity {
            return None;
        }
        if self.foreground_active >= self.config.foreground_reserved_capacity
            || self.foreground_active + self.background_active >= self.config.total_capacity
        {
            return None;
        }
        let queued = self.background.len();
        for _ in 0..queued {
            let task = self.background.pop_front()?;
            let tenant = task.tenant_id.as_str();
            if self.tenant_active(tenant) >= self.config.per_tenant_concurrency_limit {
                self.background.push_back(task);
                continue;
            }
            self.background_active += 1;
            *self
                .tenant_active
                .entry(task.tenant_id.clone())
                .or_default() += 1;
            return Some(task);
        }
        None
    }

    pub fn complete(&mut self, task: &ScheduledTask<T>) {
        match task.workload_class {
            WorkloadClass::Foreground => {
                self.foreground_active = self.foreground_active.saturating_sub(1);
                if let Some(active) = self.tenant_foreground_active.get_mut(&task.tenant_id) {
                    *active = active.saturating_sub(1);
                    if *active == 0 {
                        self.tenant_foreground_active.remove(&task.tenant_id);
                    }
                }
            }
            WorkloadClass::Background => {
                self.background_active = self.background_active.saturating_sub(1);
            }
        }
        if let Some(active) = self.tenant_active.get_mut(&task.tenant_id) {
            *active = active.saturating_sub(1);
            if *active == 0 {
                self.tenant_active.remove(&task.tenant_id);
            }
        }
    }
}

pub type PriorityTaskQueue<T> = WorkloadQueue<T>;

fn validate_outcome(invocation: &Invocation, outcome: &InvocationOutcome) -> anyhow::Result<()> {
    let checkpoint = match outcome {
        InvocationOutcome::Complete { checkpoint, .. }
        | InvocationOutcome::Waiting { checkpoint, .. }
        | InvocationOutcome::Failed { checkpoint, .. }
        | InvocationOutcome::Cancelled { checkpoint } => checkpoint,
    };
    if invocation.checkpoint.revision.checked_add(1) != Some(checkpoint.revision) {
        anyhow::bail!("checkpoint revision must advance exactly once");
    }
    if checkpoint.schema_version != invocation.checkpoint.schema_version {
        anyhow::bail!("checkpoint schema must match invocation");
    }
    if serde_json::to_vec(&checkpoint.state)?.len() > MAX_CHECKPOINT_STATE_BYTES {
        anyhow::bail!("checkpoint state exceeds {MAX_CHECKPOINT_STATE_BYTES} bytes");
    }
    if let InvocationOutcome::Complete { result, .. } = outcome
        && serde_json::to_vec(result)?.len() > MAX_RESULT_PAYLOAD_BYTES
    {
        anyhow::bail!("result payload exceeds {MAX_RESULT_PAYLOAD_BYTES} bytes");
    }
    Ok(())
}

pub fn service_invoke_url(service_name: &str, namespace: &str) -> anyhow::Result<reqwest::Url> {
    validate_dns1123_label(service_name).map_err(anyhow::Error::msg)?;
    validate_dns1123_label(namespace).map_err(anyhow::Error::msg)?;

    let expected_host = format!("{service_name}.{namespace}.svc.cluster.local");
    let mut url = reqwest::Url::parse("http://svc.cluster.local")?;
    url.set_host(Some(&expected_host))
        .map_err(|_| anyhow::anyhow!("failed to construct internal service host"))?;
    url.set_path("/v1/invoke");
    if url.scheme() != "http"
        || url.host_str() != Some(expected_host.as_str())
        || !expected_host.ends_with(".svc.cluster.local")
    {
        anyhow::bail!("dispatch URL must target an internal same-namespace service");
    }
    Ok(url)
}

pub fn runtime_object_serves_snapshot(
    observed: Option<&serde_json::Value>,
    service_name: &str,
    runtime_revision: &str,
    image_digest: &str,
) -> bool {
    observed.is_some_and(|object| {
        let basic_identity_matches = object
            .pointer("/metadata/name")
            .and_then(serde_json::Value::as_str)
            == Some(service_name)
            && object
                .pointer("/metadata/annotations/wasmagenthq.io~1runtime-revision")
                .and_then(serde_json::Value::as_str)
                == Some(runtime_revision)
            && object
                .pointer("/spec/image")
                .and_then(serde_json::Value::as_str)
                == Some(image_digest);
        if !basic_identity_matches {
            return false;
        }
        let Some(logical_agent) = object
            .pointer("/metadata/annotations/wasmagenthq.io~1logical-agent")
            .and_then(serde_json::Value::as_str)
        else {
            return false;
        };
        let Some(policy) = object
            .pointer("/metadata/annotations/wasmagenthq.io~1policy-snapshot")
            .and_then(serde_json::Value::as_str)
            .and_then(|encoded| serde_json::from_str::<WasmAgentSpec>(encoded).ok())
        else {
            return false;
        };
        let Some(runtime_spec) = object.pointer("/spec") else {
            return false;
        };
        let expected_spec_hash = object
            .pointer("/metadata/annotations/wasmagenthq.io~1reconcile-hash")
            .and_then(serde_json::Value::as_str);
        let Ok(encoded_spec) = serde_json::to_vec(runtime_spec) else {
            return false;
        };
        let observed_spec_hash = format!("{:x}", Sha256::digest(encoded_spec));
        if expected_spec_hash != Some(observed_spec_hash.as_str())
            || policy.service_name != logical_agent
            || policy.image != image_digest
        {
            return false;
        }
        let Ok(encoded_identity) =
            serde_json::to_vec(&(logical_agent, &policy, runtime_spec.clone()))
        else {
            return false;
        };
        format!("{:x}", Sha256::digest(encoded_identity)) == runtime_revision
    })
}

/// The HTTP dispatcher accepts only a target validated against a task snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchTarget {
    service_name: String,
}

impl DispatchTarget {
    pub fn for_snapshot(
        observed: Option<&serde_json::Value>,
        service_name: &str,
        runtime_revision: &str,
        image_digest: &str,
    ) -> Option<Self> {
        runtime_object_serves_snapshot(observed, service_name, runtime_revision, image_digest).then(
            || Self {
                service_name: service_name.to_owned(),
            },
        )
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DelegatedChildPolicy {
    pub task: NewTask,
    pub service_name: String,
    pub allowed_delegate_agents: Vec<String>,
    pub limits: serde_json::Value,
}

pub fn delegated_child_policy(
    parent_id: uuid::Uuid,
    delegation: &Delegation,
    child: &WasmAgent,
    runtime_config: &SpinKubeConfig,
) -> anyhow::Result<DelegatedChildPolicy> {
    if child.name_any() != delegation.agent_name {
        anyhow::bail!("loaded child agent does not match delegation target");
    }
    validate_wasm_agent(child).map_err(anyhow::Error::msg)?;
    let runtime = runtime_identity(&delegation.agent_name, &child.spec, runtime_config)?;
    let ready = child.status.as_ref().is_some_and(|status| {
        status.ready
            && status.runtime_revision.as_deref() == Some(runtime.revision.as_str())
            && status.runtime_service_name.as_deref() == Some(runtime.service_name.as_str())
    });
    if !ready {
        anyhow::bail!("delegated WasmAgent runtime revision is not ready for this configuration");
    }
    Ok(DelegatedChildPolicy {
        task: NewTask {
            idempotency_key: delegation.idempotency_key.clone(),
            agent_name: delegation.agent_name.clone(),
            image_digest: child.spec.image.clone(),
            objective: delegation.objective.clone(),
            capabilities: child.spec.capabilities.clone(),
            parent_id: Some(parent_id),
            runtime_revision: runtime.revision,
            runtime_service_name: runtime.service_name.clone(),
        },
        service_name: runtime.service_name,
        allowed_delegate_agents: child.spec.allowed_delegate_agents.clone(),
        limits: serde_json::to_value(&child.spec.limits)?,
    })
}

#[derive(Clone)]
pub struct AgentHttpClient {
    client: reqwest::Client,
    concurrency: Arc<Semaphore>,
    foreground_concurrency: Arc<Semaphore>,
}

pub struct DispatchPermit {
    _permit: tokio::sync::OwnedSemaphorePermit,
    semaphore: Arc<Semaphore>,
}

impl AgentHttpClient {
    pub fn new(client: reqwest::Client) -> Self {
        Self::new_with_concurrency(client, 1, 1)
    }

    pub fn new_with_concurrency(
        client: reqwest::Client,
        background_capacity: usize,
        foreground_capacity: usize,
    ) -> Self {
        Self {
            client,
            concurrency: Arc::new(Semaphore::new(background_capacity.max(1))),
            foreground_concurrency: Arc::new(Semaphore::new(foreground_capacity.max(1))),
        }
    }

    pub const fn request_timeout() -> std::time::Duration {
        REQUEST_TIMEOUT
    }

    pub async fn invoke(
        &self,
        target: &DispatchTarget,
        namespace: &str,
        invocation: &Invocation,
        task_token: &str,
    ) -> anyhow::Result<InvocationOutcome> {
        let url = service_invoke_url(target.service_name(), namespace)?;
        self.invoke_url(url, invocation, task_token).await
    }

    pub async fn acquire_dispatch(&self) -> anyhow::Result<DispatchPermit> {
        Ok(DispatchPermit {
            _permit: self
                .concurrency
                .clone()
                .acquire_owned()
                .await
                .context("dispatch concurrency semaphore closed")?,
            semaphore: self.concurrency.clone(),
        })
    }

    pub async fn acquire_dispatch_for(
        &self,
        workload_class: WorkloadClass,
    ) -> anyhow::Result<DispatchPermit> {
        match workload_class {
            WorkloadClass::Foreground => Ok(DispatchPermit {
                _permit: self
                    .foreground_concurrency
                    .clone()
                    .acquire_owned()
                    .await
                    .context("foreground dispatch concurrency semaphore closed")?,
                semaphore: self.foreground_concurrency.clone(),
            }),
            WorkloadClass::Background => self.acquire_dispatch().await,
        }
    }

    pub async fn invoke_url_for<U: reqwest::IntoUrl>(
        &self,
        workload_class: WorkloadClass,
        url: U,
        invocation: &Invocation,
        task_token: &str,
    ) -> anyhow::Result<InvocationOutcome> {
        let permit = self.acquire_dispatch_for(workload_class).await?;
        self.invoke_url_with_permit(&permit, url, invocation, task_token)
            .await
    }

    pub async fn invoke_with_permit(
        &self,
        permit: &DispatchPermit,
        target: &DispatchTarget,
        namespace: &str,
        invocation: &Invocation,
        task_token: &str,
    ) -> anyhow::Result<InvocationOutcome> {
        let url = service_invoke_url(target.service_name(), namespace)?;
        self.invoke_url_with_permit(permit, url, invocation, task_token)
            .await
    }

    pub async fn invoke_url<U: reqwest::IntoUrl>(
        &self,
        url: U,
        invocation: &Invocation,
        task_token: &str,
    ) -> anyhow::Result<InvocationOutcome> {
        let permit = self.acquire_dispatch().await?;
        self.invoke_url_with_permit(&permit, url, invocation, task_token)
            .await
    }

    async fn invoke_url_with_permit<U: reqwest::IntoUrl>(
        &self,
        permit: &DispatchPermit,
        url: U,
        invocation: &Invocation,
        task_token: &str,
    ) -> anyhow::Result<InvocationOutcome> {
        anyhow::ensure!(
            Arc::ptr_eq(&permit.semaphore, &self.concurrency),
            "dispatch permit belongs to a different client"
        );
        let response = self
            .client
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(task_token)
            .json(invocation)
            .send()
            .await
            .context("dispatch request failed")?;
        let response = response
            .error_for_status()
            .context("dispatch returned an error status")?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_AGENT_RESPONSE_BYTES as u64)
        {
            anyhow::bail!("agent response exceeds {MAX_AGENT_RESPONSE_BYTES} bytes");
        }
        let mut body = Vec::new();
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.context("read dispatch response body")?;
            if body.len().saturating_add(chunk.len()) > MAX_AGENT_RESPONSE_BYTES {
                anyhow::bail!("agent response exceeds {MAX_AGENT_RESPONSE_BYTES} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        let outcome = serde_json::from_slice::<InvocationOutcome>(&body)
            .context("dispatch returned an invalid outcome")?;
        validate_outcome(invocation, &outcome)?;
        Ok(outcome)
    }
}

/// Opt-in shared-worker dispatch override (disabled by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedWorkerDispatchConfig {
    service_name: String,
    port: u16,
}

impl SharedWorkerDispatchConfig {
    pub fn from_lookup<F: FnMut(&str) -> Option<String>>(
        mut lookup: F,
    ) -> anyhow::Result<Option<Self>> {
        let enabled = match lookup("SHARED_WORKER_DISPATCH_ENABLED").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            _ => anyhow::bail!("SHARED_WORKER_DISPATCH_ENABLED must be true or false"),
        };
        if !enabled {
            return Ok(None);
        }
        let service_name = lookup("SHARED_WORKER_SERVICE_NAME")
            .unwrap_or_default()
            .trim()
            .to_owned();
        validate_dns1123_label(&service_name).map_err(anyhow::Error::msg)?;
        let port = match lookup("SHARED_WORKER_SERVICE_PORT") {
            None => 8080,
            Some(raw) => {
                let parsed: u16 = raw.trim().parse().map_err(|_| {
                    anyhow::anyhow!("SHARED_WORKER_SERVICE_PORT must be a TCP port")
                })?;
                anyhow::ensure!(parsed >= 1, "SHARED_WORKER_SERVICE_PORT must be >= 1");
                parsed
            }
        };
        Ok(Some(Self { service_name, port }))
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    pub fn invoke_url(&self, namespace: &str) -> anyhow::Result<reqwest::Url> {
        validate_dns1123_label(&self.service_name).map_err(anyhow::Error::msg)?;
        validate_dns1123_label(namespace).map_err(anyhow::Error::msg)?;
        let expected_host = format!("{}.{}.svc.cluster.local", self.service_name, namespace);
        let mut url = reqwest::Url::parse("http://svc.cluster.local")?;
        url.set_host(Some(&expected_host))
            .map_err(|_| anyhow::anyhow!("failed to construct internal shared worker host"))?;
        url.set_port(Some(self.port))
            .map_err(|_| anyhow::anyhow!("failed to set shared worker port"))?;
        url.set_path("/v1/invoke");
        if url.scheme() != "http"
            || url.host_str() != Some(expected_host.as_str())
            || !expected_host.ends_with(".svc.cluster.local")
        {
            anyhow::bail!("shared worker URL must target an internal same-namespace service");
        }
        Ok(url)
    }
}

#[derive(Clone)]
pub struct Worker {
    journal: PostgresJournal,
    kube_client: Client,
    invoker: AgentHttpClient,
    signer: TaskTokenSigner,
    runtime_config: SpinKubeConfig,
    namespace: String,
    worker_id: String,
    lease_seconds: i64,
    metrics: Arc<ControlPlaneMetrics>,
    shared_worker: Option<SharedWorkerDispatchConfig>,
}

impl Worker {
    pub const fn lease_duration() -> std::time::Duration {
        LEASE_DURATION
    }

    pub fn new(
        journal: PostgresJournal,
        kube_client: Client,
        signer: TaskTokenSigner,
        runtime_config: SpinKubeConfig,
        namespace: impl Into<String>,
        worker_id: impl Into<String>,
    ) -> Self {
        Self {
            journal,
            kube_client,
            invoker: AgentHttpClient::new(reqwest::Client::new()),
            signer,
            runtime_config,
            namespace: namespace.into(),
            worker_id: worker_id.into(),
            lease_seconds: LEASE_DURATION.as_secs() as i64,
            metrics: Arc::new(ControlPlaneMetrics::default()),
            shared_worker: None,
        }
    }

    pub fn with_metrics(mut self, metrics: Arc<ControlPlaneMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    pub fn with_invoker(mut self, invoker: AgentHttpClient) -> Self {
        self.invoker = invoker;
        self
    }

    pub fn with_shared_worker(mut self, shared_worker: Option<SharedWorkerDispatchConfig>) -> Self {
        self.shared_worker = shared_worker;
        self
    }

    pub async fn run(self) {
        loop {
            match self.run_once().await {
                Ok(true) => {}
                Ok(false) => {
                    // sdlc-keep-reason: Pace idle task polling.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "task dispatch failed; lease left for at-least-once retry");
                    // sdlc-keep-reason: Back off after failed dispatch.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        }
    }

    pub async fn run_once(&self) -> anyhow::Result<bool> {
        let Some(claim) = self
            .journal
            .claim(&self.worker_id, self.lease_seconds)
            .await?
        else {
            return Ok(false);
        };
        let mut attempt = self.metrics.attempt(&claim.task.agent_name, claim.fence);
        let (runtime_revision, service_name) = self
            .journal
            .runtime_identity_snapshot(claim.task.policy_snapshot_id)
            .await?;
        let capabilities = self
            .journal
            .capability_snapshot(claim.task.policy_snapshot_id)
            .await?;
        let token = self
            .signer
            .issue(
                &TaskIdentity {
                    task_uid: claim.task.id.to_string(),
                    agent_name: claim.task.agent_name.clone(),
                    image_digest: claim.task.image_digest.clone(),
                    attempt_fence: claim.fence,
                    capabilities,
                },
                chrono::Utc::now(),
            )
            .context("issue task token")?;
        let (checkpoint, child_result) = self.journal.resume_context(claim.task.id).await?;
        let invocation = Invocation {
            task_id: claim.task.id.to_string(),
            agent_name: claim.task.agent_name.clone(),
            attempt: claim.fence,
            objective: crate::app_api::resolve_research_objective(
                &self.journal,
                claim.task.id,
                &claim.task.objective,
            )
            .await?,
            checkpoint: checkpoint
                .map(serde_json::from_value)
                .transpose()
                .context("decode checkpoint")?
                .unwrap_or_default(),
            child_result,
        };
        let outcome = if let Some(shared) = &self.shared_worker {
            let shared_url = shared.invoke_url(&self.namespace)?;
            tracing::info!(
                task_id = %claim.task.id,
                agent_name = %claim.task.agent_name,
                runtime_revision = %runtime_revision,
                shared_worker_service = %shared.service_name(),
                attempt = claim.fence,
                "dispatching agent task to opt-in shared worker"
            );
            match self
                .invoker
                .invoke_url(shared_url, &invocation, &token)
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.metrics
                        .invocation(&claim.task.agent_name, InvocationStatus::TransportError);
                    return Err(error);
                }
            }
        } else {
            let gvk = GroupVersionKind::gvk("core.spinkube.dev", "v1alpha1", "SpinApp");
            let resource = ApiResource::from_gvk_with_plural(&gvk, "spinapps");
            let runtimes: Api<DynamicObject> =
                Api::namespaced_with(self.kube_client.clone(), &self.namespace, &resource);
            let observed = runtimes.get_opt(&service_name).await?;
            let observed = observed.as_ref().map(serde_json::to_value).transpose()?;
            let Some(dispatch_target) = DispatchTarget::for_snapshot(
                observed.as_ref(),
                &service_name,
                &runtime_revision,
                &claim.task.image_digest,
            ) else {
                self.journal
                    .mark_failed(
                        claim.task.id,
                        claim.fence,
                        "snapshotted runtime revision is unavailable or mismatched",
                    )
                    .await?;
                return Ok(true);
            };
            tracing::info!(
                task_id = %claim.task.id,
                agent_name = %claim.task.agent_name,
                runtime_revision = %runtime_revision,
                runtime_service_name = %service_name,
                attempt = claim.fence,
                "dispatching agent task"
            );
            match self
                .invoker
                .invoke(&dispatch_target, &self.namespace, &invocation, &token)
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.metrics
                        .invocation(&claim.task.agent_name, InvocationStatus::TransportError);
                    return Err(error);
                }
            }
        };
        self.metrics
            .invocation(&claim.task.agent_name, InvocationStatus::from(&outcome));
        match outcome {
            InvocationOutcome::Complete { checkpoint, result } => {
                let checkpoint_value = serde_json::to_value(&checkpoint)?;
                self.journal
                    .checkpoint(
                        claim.task.id,
                        claim.fence,
                        &format!("checkpoint:{}", checkpoint.revision),
                        &checkpoint_value,
                    )
                    .await?;
                self.journal
                    .commit_result(
                        claim.task.id,
                        claim.fence,
                        &format!("result:{}", claim.fence),
                        &result,
                    )
                    .await?;
                attempt.finish(Some(TaskOutcome::Completed));
            }
            InvocationOutcome::Failed {
                checkpoint,
                error_code,
                error,
            } => {
                let checkpoint_value = serde_json::to_value(&checkpoint)?;
                self.journal
                    .checkpoint(
                        claim.task.id,
                        claim.fence,
                        &format!("checkpoint:{}", checkpoint.revision),
                        &checkpoint_value,
                    )
                    .await?;
                self.journal
                    .mark_failed(
                        claim.task.id,
                        claim.fence,
                        &format!("{error_code}: {error}"),
                    )
                    .await?;
                attempt.finish(Some(TaskOutcome::Failed));
            }
            InvocationOutcome::Cancelled { checkpoint } => {
                let checkpoint_value = serde_json::to_value(&checkpoint)?;
                self.journal
                    .cancellation_checkpoint(
                        claim.task.id,
                        claim.fence,
                        &format!("checkpoint:{}", checkpoint.revision),
                        &checkpoint_value,
                    )
                    .await?;
                self.journal
                    .acknowledge_cancel(claim.task.id, claim.fence)
                    .await?;
                attempt.finish(Some(TaskOutcome::Cancelled));
            }
            InvocationOutcome::Waiting {
                checkpoint,
                delegation,
            } => {
                let agents: Api<WasmAgent> =
                    Api::namespaced(self.kube_client.clone(), &self.namespace);
                let child = agents
                    .get(&delegation.agent_name)
                    .await
                    .context("load delegated WasmAgent")?;
                if !child.status.as_ref().is_some_and(|status| status.ready) {
                    anyhow::bail!("delegated WasmAgent runtime revision is not ready");
                }
                let policy = delegated_child_policy(
                    claim.task.id,
                    &delegation,
                    &child,
                    &self.runtime_config,
                )?;
                let checkpoint_value = serde_json::to_value(&checkpoint)?;
                self.journal
                    .delegate(
                        claim.task.id,
                        claim.fence,
                        &delegation.idempotency_key,
                        &policy.task,
                        &policy.service_name,
                        &checkpoint_value,
                        &policy.allowed_delegate_agents,
                        &policy.limits,
                    )
                    .await?;
                attempt.finish(None);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;

    fn small_config() -> SchedulerConfig {
        SchedulerConfig {
            total_capacity: 4,
            foreground_reserved_capacity: 2,
            per_tenant_concurrency_limit: 2,
            per_tenant_foreground_limit: 1,
            foreground_queue_limit: 8,
            background_queue_limit: 2,
        }
    }

    #[test]
    fn foreground_is_never_starved_by_a_saturated_background_queue() {
        let mut queue = WorkloadQueue::new(small_config());

        for i in 0..2 {
            queue
                .enqueue(WorkloadClass::Background, "tenant-a", i)
                .unwrap();
        }
        assert_eq!(
            queue
                .enqueue(WorkloadClass::Background, "tenant-b", 2)
                .unwrap_err(),
            AdmissionError::QueueFull
        );

        queue
            .enqueue(WorkloadClass::Foreground, "tenant-b", 99)
            .unwrap();
        assert_eq!(
            queue.dequeue().unwrap(),
            ScheduledTask {
                workload_class: WorkloadClass::Foreground,
                tenant_id: "tenant-b".into(),
                payload: 99,
            }
        );
    }

    #[test]
    fn background_admission_is_bounded_during_foreground_pressure() {
        let mut queue = WorkloadQueue::new(small_config());
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-a", "turn")
            .unwrap();

        assert_eq!(
            queue
                .enqueue(WorkloadClass::Background, "tenant-b", "eval")
                .unwrap_err(),
            AdmissionError::ForegroundPressure
        );
    }

    #[test]
    fn per_tenant_concurrency_cap_releases_with_completion() {
        let mut queue = WorkloadQueue::new(small_config());
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-1")
            .unwrap();
        let first = queue.dequeue().unwrap();

        assert_eq!(
            queue
                .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-2")
                .unwrap_err(),
            AdmissionError::TenantLimitExceeded
        );

        queue.complete(&first);
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-2")
            .unwrap();
    }

    #[test]
    fn foreground_queue_scan_skips_a_tenant_at_its_active_limit() {
        let mut queue = WorkloadQueue::new(small_config());
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-1")
            .unwrap();
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-2")
            .unwrap();
        let tenant_a = queue.dequeue().unwrap();
        queue
            .enqueue(WorkloadClass::Foreground, "tenant-b", "turn-3")
            .unwrap();

        let scheduled = queue.dequeue().unwrap();
        assert_eq!(scheduled.tenant_id, "tenant-b");
        assert_eq!(scheduled.payload, "turn-3");

        queue.complete(&scheduled);
        queue.complete(&tenant_a);
    }

    #[test]
    fn workload_class_defaults_to_background_for_backwards_compatibility() {
        assert_eq!(WorkloadClass::default(), WorkloadClass::Background);
    }
}
