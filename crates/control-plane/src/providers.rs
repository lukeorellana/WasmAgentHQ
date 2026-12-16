use crate::azure_identity::{TokenCredential, WorkloadIdentityConfig, WorkloadIdentityCredential};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use wasmagenthq_protocol::ModelInvokeRequest;
pub use wasmagenthq_protocol::SearchResultItem;

const BODY_LIMIT: usize = 65_536;
pub(crate) const MODEL_DEADLINE: Duration = Duration::from_secs(12);
pub(crate) const SEARCH_DEADLINE: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Default)]
pub struct ProviderSpendLimits {
    pub model_kill_switch: bool,
    pub search_kill_switch: bool,
    pub model_hourly_tokens: Option<u64>,
    pub search_hourly_calls: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantSpendPolicy {
    pub tenant_id: String,
    pub model_kill_switch: bool,
    pub search_kill_switch: bool,
    pub model_hourly_tokens: Option<u64>,
    pub search_hourly_calls: Option<u64>,
}

impl TenantSpendPolicy {
    pub fn from_value(value: &Value) -> anyhow::Result<Option<Self>> {
        let tenant_id = value
            .get("tenantId")
            .or_else(|| value.get("tenant_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        anyhow::ensure!(
            !tenant_id.is_empty()
                && tenant_id.len() <= 128
                && tenant_id.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                }),
            "invalid tenantId"
        );
        fn flag(value: Option<&Value>, name: &str) -> anyhow::Result<bool> {
            match value.and_then(Value::as_bool) {
                None if value.is_none() => Ok(false),
                Some(value) => Ok(value),
                None => anyhow::bail!("{name} must be true or false"),
            }
        }
        fn limit(value: Option<&Value>, name: &str) -> anyhow::Result<Option<u64>> {
            let Some(value) = value else {
                return Ok(None);
            };
            let parsed = value
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("{name} must be an unsigned integer"))?;
            anyhow::ensure!(
                parsed <= i64::MAX as u64,
                "{name} exceeds PostgreSQL bigint"
            );
            Ok((parsed != 0).then_some(parsed))
        }
        Ok(Some(Self {
            tenant_id: tenant_id.to_owned(),
            model_kill_switch: flag(
                value
                    .get("modelKillSwitch")
                    .or_else(|| value.get("model_kill_switch")),
                "modelKillSwitch",
            )?,
            search_kill_switch: flag(
                value
                    .get("searchKillSwitch")
                    .or_else(|| value.get("search_kill_switch")),
                "searchKillSwitch",
            )?,
            model_hourly_tokens: limit(
                value
                    .get("modelHourlyTokens")
                    .or_else(|| value.get("model_hourly_tokens")),
                "modelHourlyTokens",
            )?,
            search_hourly_calls: limit(
                value
                    .get("searchHourlyCalls")
                    .or_else(|| value.get("search_hourly_calls")),
                "searchHourlyCalls",
            )?,
        }))
    }

    pub fn parse_json(value: &str) -> anyhow::Result<Vec<Self>> {
        let parsed: Value = serde_json::from_str(value)
            .map_err(|_| anyhow::anyhow!("invalid tenant spend JSON"))?;
        let values = parsed
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("tenant spend JSON must be an object"))?;
        values
            .iter()
            .map(|(tenant_id, policy)| {
                let mut policy = policy.clone();
                if let Value::Object(fields) = &mut policy {
                    fields.insert("tenantId".to_owned(), Value::String(tenant_id.clone()));
                }
                TenantSpendPolicy::from_value(&policy)?
                    .ok_or_else(|| anyhow::anyhow!("invalid tenant spend policy"))
            })
            .collect()
    }
}

impl ProviderSpendLimits {
    pub fn from_lookup<F: FnMut(&str) -> Option<String>>(mut lookup: F) -> anyhow::Result<Self> {
        fn flag(value: Option<String>, name: &str) -> anyhow::Result<bool> {
            match value.as_deref() {
                None | Some("false") => Ok(false),
                Some("true") => Ok(true),
                _ => anyhow::bail!("{name} must be true or false"),
            }
        }
        fn limit(value: Option<String>, name: &str) -> anyhow::Result<Option<u64>> {
            let Some(value) = value else { return Ok(None) };
            anyhow::ensure!(
                !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()),
                "{name} must be an unsigned integer"
            );
            let parsed: u64 = value
                .parse()
                .map_err(|_| anyhow::anyhow!("{name} must be an unsigned integer"))?;
            anyhow::ensure!(
                parsed <= i64::MAX as u64,
                "{name} exceeds PostgreSQL bigint"
            );
            Ok((parsed != 0).then_some(parsed))
        }
        Ok(Self {
            model_kill_switch: flag(
                lookup("GENERAL_MODEL_KILL_SWITCH"),
                "GENERAL_MODEL_KILL_SWITCH",
            )?,
            search_kill_switch: flag(lookup("WEB_SEARCH_KILL_SWITCH"), "WEB_SEARCH_KILL_SWITCH")?,
            model_hourly_tokens: limit(
                lookup("GENERAL_MODEL_HOURLY_TOKEN_LIMIT"),
                "GENERAL_MODEL_HOURLY_TOKEN_LIMIT",
            )?,
            search_hourly_calls: limit(
                lookup("WEB_SEARCH_HOURLY_CALL_LIMIT"),
                "WEB_SEARCH_HOURLY_CALL_LIMIT",
            )?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("provider request failed")]
pub enum ProviderError {
    Failed,
    UsageExceeded { total_tokens: u64 },
    InvalidResponse { total_tokens: u64 },
}

pub struct ModelProviderOutput {
    pub text: String,
    pub profile: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn invoke(
        &self,
        request: &ModelInvokeRequest,
    ) -> Result<ModelProviderOutput, ProviderError>;
}

#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResultItem>, ProviderError>;
}

fn endpoint(value: &str, loopback: bool) -> anyhow::Result<reqwest::Url> {
    let url =
        reqwest::Url::parse(value).map_err(|_| anyhow::anyhow!("invalid provider endpoint"))?;
    anyhow::ensure!(
        (url.scheme() == "https"
            || (loopback && url.scheme() == "http" && url.host_str() == Some("127.0.0.1")))
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port_or_known_default()
                == Some(if url.scheme() == "https" {
                    443
                } else {
                    url.port().unwrap_or(80)
                }),
        "invalid provider endpoint"
    );
    Ok(url)
}

pub fn validate_egress_endpoint(value: &str, loopback: bool) -> anyhow::Result<()> {
    endpoint(value, loopback).map(|_| ())
}

fn client(deadline: Duration) -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(deadline)
        .build()?)
}

async fn body(mut response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > BODY_LIMIT as u64)
    {
        return Err(ProviderError::Failed);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ProviderError::Failed)? {
        if bytes.len().saturating_add(chunk.len()) > BODY_LIMIT {
            return Err(ProviderError::Failed);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub struct AzureOpenAiModelProvider {
    credential: Arc<dyn TokenCredential>,
    base: reqwest::Url,
    reasoning: String,
    fast: String,
    client: reqwest::Client,
    deadline: Duration,
}

impl AzureOpenAiModelProvider {
    pub fn new(
        credential: Arc<dyn TokenCredential>,
        base: &str,
        reasoning: &str,
        fast: &str,
    ) -> anyhow::Result<Self> {
        Self::configure(credential, base, reasoning, fast, MODEL_DEADLINE, false)
    }

    pub fn with_test_transport(
        credential: Arc<dyn TokenCredential>,
        base: &str,
        reasoning: &str,
        fast: &str,
        deadline: Duration,
    ) -> anyhow::Result<Self> {
        Self::configure(credential, base, reasoning, fast, deadline, true)
    }

    fn configure(
        credential: Arc<dyn TokenCredential>,
        base: &str,
        reasoning: &str,
        fast: &str,
        deadline: Duration,
        loopback: bool,
    ) -> anyhow::Result<Self> {
        let base = endpoint(base, loopback)?;
        anyhow::ensure!(
            base.path() == "/"
                && base.query().is_none()
                && !deadline.is_zero()
                && deadline <= MODEL_DEADLINE,
            "invalid model configuration"
        );
        for deployment in [reasoning, fast] {
            anyhow::ensure!(
                !deployment.is_empty()
                    && deployment.len() <= 128
                    && deployment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid model deployment"
            );
        }
        Ok(Self {
            credential,
            base,
            reasoning: reasoning.into(),
            fast: fast.into(),
            client: client(deadline)?,
            deadline,
        })
    }

    async fn call(
        &self,
        request: &ModelInvokeRequest,
    ) -> Result<ModelProviderOutput, ProviderError> {
        let deployment = match request.profile.as_str() {
            "reasoning" => &self.reasoning,
            "fast" | "default" => &self.fast,
            _ => return Err(ProviderError::Failed),
        };
        if request.max_output_tokens == 0
            || request.messages.is_empty()
            || request.messages.iter().any(|m| {
                !matches!(m.role.as_str(), "system" | "user" | "assistant") || m.content.is_empty()
            })
        {
            return Err(ProviderError::Failed);
        }
        let token = self
            .credential
            .bearer_token()
            .await
            .map_err(|_| ProviderError::Failed)?;
        if token.is_empty() {
            return Err(ProviderError::Failed);
        }
        let mut url = self.base.clone();
        url.set_path(&format!(
            "/openai/deployments/{deployment}/chat/completions"
        ));
        url.set_query(Some("api-version=2025-04-01-preview"));
        let response = self
            .client
            .post(url)
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "messages": request.messages, "max_completion_tokens": request.max_output_tokens
            }))
            .send()
            .await
            .map_err(|_| ProviderError::Failed)?;
        let bytes = body(response).await?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply {
            choices: Vec<Choice>,
            usage: Usage,
            #[serde(rename = "id")]
            _id: Option<String>,
            #[serde(rename = "object")]
            _object: Option<String>,
            #[serde(rename = "created")]
            _created: Option<u64>,
            #[serde(rename = "model")]
            _model: Option<String>,
            #[serde(rename = "system_fingerprint")]
            _system_fingerprint: Option<String>,
            #[serde(rename = "prompt_filter_results")]
            _prompt_filter_results: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Choice {
            finish_reason: String,
            message: Message,
            #[serde(rename = "index")]
            _index: Option<u64>,
            #[serde(rename = "logprobs")]
            _logprobs: Option<serde_json::Value>,
            #[serde(rename = "content_filter_results")]
            _content_filter_results: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Message {
            role: String,
            content: Option<String>,
            refusal: Option<String>,
            tool_calls: Option<Vec<serde_json::Value>>,
            function_call: Option<serde_json::Value>,
            annotations: Option<Vec<serde_json::Value>>,
            audio: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Usage {
            prompt_tokens: u64,
            completion_tokens: u64,
            total_tokens: u64,
            #[serde(rename = "prompt_tokens_details")]
            _prompt_tokens_details: Option<serde_json::Value>,
            #[serde(rename = "completion_tokens_details")]
            _completion_tokens_details: Option<serde_json::Value>,
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| ProviderError::Failed)?;
        let reported_tokens = value
            .pointer("/usage/total_tokens")
            .and_then(|v| v.as_u64());
        let components = value
            .pointer("/usage/prompt_tokens")
            .and_then(|v| v.as_u64())
            .zip(
                value
                    .pointer("/usage/completion_tokens")
                    .and_then(|v| v.as_u64()),
            )
            .map(|(prompt, completion)| prompt.saturating_add(completion));
        let reported_tokens = match (reported_tokens, components) {
            (Some(total), Some(parts)) => Some(total.max(parts)),
            (total, parts) => total.or(parts),
        };
        let invalid = || match reported_tokens {
            Some(total_tokens) => ProviderError::InvalidResponse { total_tokens },
            None => ProviderError::Failed,
        };
        let reply: Reply = serde_json::from_value(value).map_err(|_| invalid())?;
        let usage = reply.usage;
        if usage.total_tokens > 0 && usage.completion_tokens > u64::from(request.max_output_tokens)
        {
            return Err(ProviderError::UsageExceeded {
                total_tokens: reported_tokens.unwrap_or(usage.total_tokens),
            });
        }
        if reply.choices.len() != 1 {
            return Err(invalid());
        }
        let choice = reply.choices.into_iter().next().ok_or_else(invalid)?;
        let text = choice.message.content.ok_or_else(invalid)?;
        if choice.finish_reason != "stop"
            || choice.message.role != "assistant"
            || choice.message.refusal.is_some()
            || choice
                .message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
            || choice.message.function_call.is_some()
            || choice.message.audio.is_some()
            || text.trim().is_empty()
            || text.len() > 32_768
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            || text.contains(&token)
            || usage.prompt_tokens == 0
            || usage.completion_tokens == 0
            || usage.completion_tokens > u64::from(request.max_output_tokens)
            || usage.prompt_tokens.checked_add(usage.completion_tokens) != Some(usage.total_tokens)
        {
            return Err(invalid());
        }
        let _ = choice.message.annotations;
        Ok(ModelProviderOutput {
            text,
            profile: request.profile.clone(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        })
    }
}

#[async_trait]
impl ModelProvider for AzureOpenAiModelProvider {
    async fn invoke(
        &self,
        request: &ModelInvokeRequest,
    ) -> Result<ModelProviderOutput, ProviderError> {
        tokio::time::timeout(self.deadline, self.call(request))
            .await
            .map_err(|_| ProviderError::Failed)?
    }
}

pub struct OpenAiCompatibleModelProvider {
    endpoint: reqwest::Url,
    api_key: String,
    reasoning: String,
    fast: String,
    client: reqwest::Client,
    deadline: Duration,
}

impl OpenAiCompatibleModelProvider {
    pub fn new(
        base: &str,
        api_key: &str,
        reasoning_model: &str,
        fast_model: &str,
    ) -> anyhow::Result<Self> {
        Self::configure(
            base,
            api_key,
            reasoning_model,
            fast_model,
            MODEL_DEADLINE,
            false,
        )
    }

    pub fn with_test_transport(
        base: &str,
        api_key: &str,
        reasoning_model: &str,
        fast_model: &str,
        deadline: Duration,
    ) -> anyhow::Result<Self> {
        Self::configure(base, api_key, reasoning_model, fast_model, deadline, true)
    }

    fn configure(
        base: &str,
        api_key: &str,
        reasoning_model: &str,
        fast_model: &str,
        deadline: Duration,
        loopback: bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !base
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control()),
            "invalid model configuration"
        );
        let mut endpoint = endpoint(base, loopback)?;
        let rest = base.split_once("://").map(|(_, rest)| rest).unwrap_or("");
        let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        anyhow::ensure!(
            matches!(endpoint.path(), "/" | "/v1" | "/v1/")
                && matches!(path, "" | "/" | "/v1" | "/v1/")
                && endpoint.query().is_none()
                && !authority.contains('@')
                && (endpoint.scheme() != "http"
                    || authority.strip_prefix("127.0.0.1:").is_some_and(
                        |port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                    ))
                && !deadline.is_zero()
                && deadline <= MODEL_DEADLINE,
            "invalid model configuration"
        );
        for model in [reasoning_model, fast_model] {
            anyhow::ensure!(
                !model.is_empty()
                    && model.len() <= 128
                    && !model.contains("..")
                    && model.bytes().all(|b| b.is_ascii_alphanumeric()
                        || matches!(b, b'.' | b'_' | b':' | b'/' | b'-')),
                "invalid model name"
            );
        }
        anyhow::ensure!(
            !api_key.is_empty()
                && api_key.len() <= 512
                && api_key.bytes().all(|b| (0x21..=0x7e).contains(&b)),
            "invalid model API key"
        );
        endpoint.set_path("/v1/chat/completions");
        Ok(Self {
            endpoint,
            api_key: api_key.into(),
            reasoning: reasoning_model.into(),
            fast: fast_model.into(),
            client: client(deadline)?,
            deadline,
        })
    }

    async fn call(
        &self,
        request: &ModelInvokeRequest,
    ) -> Result<ModelProviderOutput, ProviderError> {
        let model = match request.profile.as_str() {
            "reasoning" => &self.reasoning,
            "fast" | "default" => &self.fast,
            _ => return Err(ProviderError::Failed),
        };
        if request.max_output_tokens == 0
            || request.messages.is_empty()
            || request.messages.iter().any(|message| {
                !matches!(message.role.as_str(), "system" | "user" | "assistant")
                    || message.content.trim().is_empty()
            })
        {
            return Err(ProviderError::Failed);
        }
        let response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({
                "model": model,
                "messages": request.messages,
                "max_tokens": request.max_output_tokens,
                "stream": false
            }))
            .send()
            .await
            .map_err(|_| ProviderError::Failed)?;
        let bytes = body(response).await?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| ProviderError::Failed)?;
        let total = value
            .pointer("/usage/total_tokens")
            .and_then(|v| v.as_u64());
        let prompt = value
            .pointer("/usage/prompt_tokens")
            .and_then(|v| v.as_u64());
        let completion = value
            .pointer("/usage/completion_tokens")
            .and_then(|v| v.as_u64());
        let components = match (prompt, completion) {
            (Some(p), Some(c)) => Some(p.saturating_add(c)),
            (p, c) => p.or(c),
        };
        let reported = match (total, components) {
            (Some(total), Some(parts)) => Some(total.max(parts)),
            (total, parts) => total.or(parts),
        };
        let invalid = || match reported {
            Some(total_tokens) => ProviderError::InvalidResponse { total_tokens },
            None => ProviderError::Failed,
        };
        if completion.is_some_and(|tokens| tokens > u64::from(request.max_output_tokens)) {
            return Err(match reported {
                Some(total_tokens) => ProviderError::UsageExceeded { total_tokens },
                None => ProviderError::Failed,
            });
        }
        let (prompt_tokens, completion_tokens, total_tokens) = match (prompt, completion, total) {
            (Some(p), Some(c), Some(t)) if p > 0 && c > 0 && p.checked_add(c) == Some(t) => {
                (p, c, t)
            }
            _ => return Err(invalid()),
        };
        let choices = value
            .get("choices")
            .and_then(|v| v.as_array())
            .ok_or_else(invalid)?;
        if choices.len() != 1 {
            return Err(invalid());
        }
        let choice = &choices[0];
        let message = choice.get("message").ok_or_else(invalid)?;
        let text = message
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(invalid)?;
        if choice.get("finish_reason").and_then(|v| v.as_str()) != Some("stop")
            || message.get("role").and_then(|v| v.as_str()) != Some("assistant")
            || message.get("refusal").is_some_and(|v| !v.is_null())
            || message.get("function_call").is_some_and(|v| !v.is_null())
            || message
                .get("tool_calls")
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
            || message.get("audio").is_some_and(|v| !v.is_null())
            || text.trim().is_empty()
            || text.len() > 16_384
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
            || text.contains(&self.api_key)
        {
            return Err(invalid());
        }
        Ok(ModelProviderOutput {
            text: text.into(),
            profile: request.profile.clone(),
            prompt_tokens,
            completion_tokens,
            total_tokens,
        })
    }
}

#[async_trait]
impl ModelProvider for OpenAiCompatibleModelProvider {
    async fn invoke(
        &self,
        request: &ModelInvokeRequest,
    ) -> Result<ModelProviderOutput, ProviderError> {
        tokio::time::timeout(self.deadline, self.call(request))
            .await
            .map_err(|_| ProviderError::Failed)?
    }
}

pub struct HttpsWebSearchProvider {
    endpoint: reqwest::Url,
    key: String,
    client: reqwest::Client,
    deadline: Duration,
}

impl HttpsWebSearchProvider {
    pub fn new(url: &str, key: &str) -> anyhow::Result<Self> {
        Self::configure(url, key, SEARCH_DEADLINE, false)
    }

    pub fn with_test_transport(url: &str, key: &str, deadline: Duration) -> anyhow::Result<Self> {
        Self::configure(url, key, deadline, true)
    }

    fn configure(url: &str, key: &str, deadline: Duration, loopback: bool) -> anyhow::Result<Self> {
        let endpoint = endpoint(url, loopback)?;
        anyhow::ensure!(
            !key.is_empty()
                && key.len() <= 4096
                && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
                && !deadline.is_zero()
                && deadline <= SEARCH_DEADLINE,
            "invalid search configuration"
        );
        Ok(Self {
            endpoint,
            key: key.into(),
            client: client(deadline)?,
            deadline,
        })
    }

    async fn call(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResultItem>, ProviderError> {
        if !(1..=10).contains(&max_results)
            || query.trim().is_empty()
            || query.chars().count() > 512
            || query.chars().any(char::is_control)
        {
            return Err(ProviderError::Failed);
        }
        let response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.key)
            .json(&serde_json::json!({"query":query,"maxResults":max_results}))
            .send()
            .await
            .map_err(|_| ProviderError::Failed)?;
        let bytes = body(response).await?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply {
            results: Vec<SearchResultItem>,
        }
        let mut reply: Reply = serde_json::from_slice(&bytes).map_err(|_| ProviderError::Failed)?;
        if reply.results.len() > max_results {
            return Err(ProviderError::Failed);
        }
        for item in &mut reply.results {
            let url = reqwest::Url::parse(&item.url).map_err(|_| ProviderError::Failed)?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || item.url.chars().any(char::is_control)
            {
                return Err(ProviderError::Failed);
            }
            item.title.retain(|c| !c.is_control());
            item.snippet.retain(|c| !c.is_control());
            if item.title.trim().is_empty()
                || item.title.len() > 512
                || item.url.len() > 2048
                || item.snippet.len() > 2048
                || item.title.contains(&self.key)
                || item.url.contains(&self.key)
                || decoded_url_contains(&item.url, &self.key)
                || item.snippet.contains(&self.key)
            {
                return Err(ProviderError::Failed);
            }
        }
        if serde_json::to_vec(&reply.results)
            .map_err(|_| ProviderError::Failed)?
            .len()
            > 32_768
        {
            return Err(ProviderError::Failed);
        }
        Ok(reply.results)
    }
}

fn decoded_url_contains(url: &str, key: &str) -> bool {
    let mut current = url.as_bytes().to_vec();
    loop {
        if current
            .windows(key.len())
            .any(|window| window == key.as_bytes())
        {
            return true;
        }
        let mut decoded = Vec::with_capacity(current.len());
        let mut pos = 0;
        while pos < current.len() {
            if current[pos] == b'%'
                && pos + 2 < current.len()
                && let (Some(high), Some(low)) = (
                    (current[pos + 1] as char).to_digit(16),
                    (current[pos + 2] as char).to_digit(16),
                )
            {
                decoded.push((high * 16 + low) as u8);
                pos += 3;
            } else {
                decoded.push(current[pos]);
                pos += 1;
            }
        }
        if decoded.len() == current.len() {
            return false;
        }
        current = decoded;
    }
}

#[async_trait]
impl WebSearchProvider for HttpsWebSearchProvider {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<SearchResultItem>, ProviderError> {
        tokio::time::timeout(self.deadline, self.call(query, max_results))
            .await
            .map_err(|_| ProviderError::Failed)?
    }
}

pub struct ProviderSet {
    pub model: Option<Arc<dyn ModelProvider>>,
    pub search: Option<Arc<dyn WebSearchProvider>>,
}

pub fn providers_from_lookup<F: FnMut(&str) -> Option<String>>(
    mut lookup: F,
) -> anyhow::Result<ProviderSet> {
    fn enabled(value: Option<String>) -> anyhow::Result<bool> {
        match value.as_deref().unwrap_or("false") {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => anyhow::bail!("provider enabled flag must be true or false"),
        }
    }
    let model = if enabled(lookup("GENERAL_MODEL_PROVIDER_ENABLED"))? {
        let base = lookup("GENERAL_MODEL_ENDPOINT")
            .ok_or_else(|| anyhow::anyhow!("model endpoint required"))?;
        let reasoning = lookup("GENERAL_MODEL_REASONING_DEPLOYMENT")
            .or_else(|| lookup("GENERAL_MODEL_REASONING_MODEL"))
            .ok_or_else(|| anyhow::anyhow!("reasoning deployment required"))?;
        let fast = lookup("GENERAL_MODEL_FAST_DEPLOYMENT")
            .or_else(|| lookup("GENERAL_MODEL_FAST_MODEL"))
            .ok_or_else(|| anyhow::anyhow!("fast deployment required"))?;
        let provider: Arc<dyn ModelProvider> = match lookup("GENERAL_MODEL_AUTH_MODE").as_deref() {
            Some("openai_compatible") => {
                let key = lookup("GENERAL_MODEL_API_KEY")
                    .ok_or_else(|| anyhow::anyhow!("model API key required"))?;
                Arc::new(OpenAiCompatibleModelProvider::new(
                    &base, &key, &reasoning, &fast,
                )?)
            }
            None | Some("azure_workload_identity") => {
                let identity = WorkloadIdentityConfig::from_lookup(&mut lookup)?;
                let credential = Arc::new(WorkloadIdentityCredential::for_cognitive_services(
                    &identity,
                )?);
                Arc::new(AzureOpenAiModelProvider::new(
                    credential, &base, &reasoning, &fast,
                )?)
            }
            _ => anyhow::bail!("invalid model authentication mode"),
        };
        Some(provider)
    } else {
        None
    };
    let search = if enabled(lookup("WEB_SEARCH_PROVIDER_ENABLED"))? {
        let url = lookup("WEB_SEARCH_ENDPOINT")
            .ok_or_else(|| anyhow::anyhow!("search endpoint required"))?;
        let key =
            lookup("WEB_SEARCH_API_KEY").ok_or_else(|| anyhow::anyhow!("search key required"))?;
        Some(Arc::new(HttpsWebSearchProvider::new(&url, &key)?) as Arc<dyn WebSearchProvider>)
    } else {
        None
    };
    Ok(ProviderSet { model, search })
}
