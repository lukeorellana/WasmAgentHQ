use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.wasmagenthq.io",
    version = "v1alpha1",
    kind = "WasmAgent",
    plural = "wasmagents",
    namespaced,
    status = "WasmAgentStatus",
    shortname = "wa"
)]
#[serde(rename_all = "camelCase")]
pub struct WasmAgentSpec {
    pub image: String,
    pub service_name: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub allowed_delegate_agents: Vec<String>,
    #[serde(default)]
    pub limits: AgentLimits,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentLimits {
    #[serde(default = "default_duration")]
    pub max_duration_seconds: u32,
    #[serde(default = "default_children")]
    pub max_child_tasks: u32,
    #[serde(default = "default_tokens")]
    pub max_model_tokens: u64,
}

const fn default_duration() -> u32 {
    120
}
const fn default_children() -> u32 {
    4
}
const fn default_tokens() -> u64 {
    50_000
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_duration_seconds: default_duration(),
            max_child_tasks: default_children(),
            max_model_tokens: default_tokens(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WasmAgentStatus {
    pub observed_generation: Option<i64>,
    pub ready: bool,
    pub runtime_revision: Option<String>,
    pub runtime_service_name: Option<String>,
    pub conditions: Vec<Condition>,
}

#[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.wasmagenthq.io",
    version = "v1alpha1",
    kind = "AgentTask",
    plural = "agenttasks",
    namespaced,
    status = "AgentTaskStatus",
    shortname = "at"
)]
#[serde(rename_all = "camelCase")]
pub struct AgentTaskSpec {
    pub agent_ref: AgentReference,
    pub objective: String,
    #[serde(default)]
    pub cancellation_requested: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentReference {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_service_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub enum AgentTaskPhase {
    Queued,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub reason: String,
    pub message: String,
    pub last_transition_time: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTaskStatus {
    pub observed_generation: i64,
    pub phase: AgentTaskPhase,
    pub attempt: i64,
    pub conditions: Vec<Condition>,
}

impl AgentTaskStatus {
    pub fn bound(&mut self) {
        self.conditions.truncate(8);
        for condition in &mut self.conditions {
            condition.message = condition.message.chars().take(256).collect();
            condition.reason = condition.reason.chars().take(64).collect();
        }
    }
}

pub struct JournalProjection {
    pub phase: AgentTaskPhase,
    pub attempt: i64,
    pub reason: String,
    pub message: String,
}

pub fn project_task_status(projection: JournalProjection, generation: i64) -> AgentTaskStatus {
    let mut status = AgentTaskStatus {
        observed_generation: generation,
        phase: projection.phase,
        attempt: projection.attempt,
        conditions: vec![Condition {
            type_: "Execution".into(),
            status: if matches!(projection.phase, AgentTaskPhase::Failed) {
                "False"
            } else {
                "True"
            }
            .into(),
            reason: projection.reason,
            message: projection.message,
            last_transition_time: chrono::Utc::now().to_rfc3339(),
        }],
    };
    status.bound();
    status
}

pub fn validate_dns1123_label(value: &str) -> Result<(), &'static str> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 63
        || (!bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit())
        || (!bytes[bytes.len() - 1].is_ascii_lowercase()
            && !bytes[bytes.len() - 1].is_ascii_digit())
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        return Err("value must be a DNS-1123 label");
    }
    Ok(())
}

pub fn validate_dns1123_subdomain(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > 253 {
        return Err("value must be a DNS-1123 subdomain");
    }
    for segment in value.split('.') {
        let bytes = segment.as_bytes();
        if bytes.is_empty()
            || (!bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit())
            || (!bytes[bytes.len() - 1].is_ascii_lowercase()
                && !bytes[bytes.len() - 1].is_ascii_digit())
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        {
            return Err("value must be a DNS-1123 subdomain");
        }
    }
    Ok(())
}

pub fn validate_agent_identity(name: &str, service_name: &str) -> Result<(), &'static str> {
    if name != service_name {
        return Err("serviceName must equal metadata.name");
    }
    validate_dns1123_label(service_name).map_err(|_| "serviceName must be a DNS-1123 label")
}

pub fn validate_wasm_agent(agent: &WasmAgent) -> Result<(), &'static str> {
    let name = agent
        .metadata
        .name
        .as_deref()
        .ok_or("WasmAgent metadata.name is required")?;
    validate_agent_identity(name, &agent.spec.service_name)?;
    validate_digest_image(&agent.spec.image)
}

pub fn validate_digest_image(image: &str) -> Result<(), &'static str> {
    let Some((repository, digest)) = image.rsplit_once("@sha256:") else {
        return Err("image must be pinned by sha256 digest");
    };
    if repository.is_empty()
        || digest.len() != 64
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("image must use a 64-character sha256 digest");
    }
    Ok(())
}
