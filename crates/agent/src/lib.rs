use async_trait::async_trait;
use serde_json::Value;
#[cfg(all(target_arch = "wasm32", feature = "spin-component"))]
use spin_sdk::{
    http::{IntoResponse, Request as SpinRequest, Response as SpinResponse},
    http_component, variables,
};
use wasmagenthq_protocol::{
    Checkpoint, Delegation, Invocation, InvocationOutcome, ModelInvokeRequest, ModelInvokeResponse,
    ModelMessage,
};

const MAX_REQUEST_BODY_BYTES: usize = 65_536;
const MAX_CHECKPOINT_STATE_BYTES: usize = 16_384;
const MODEL_PROFILE: &str = "reasoning";
const MAX_OUTPUT_TOKENS: u32 = 1_024;

#[derive(Debug, PartialEq, Eq)]
pub struct CoreRequest {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    pub authorization: Option<String>,
}

impl CoreRequest {
    pub fn new(method: impl Into<String>, path: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: method.into(),
            path: path.into(),
            body,
            authorization: None,
        }
    }

    pub fn with_authorization(mut self, authorization: Option<String>) -> Self {
        self.authorization = authorization;
        self
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoreResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GatewayResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[async_trait(?Send)]
pub trait CapabilityGateway {
    async fn post(
        &self,
        path: &str,
        capability_token: &str,
        body: &[u8],
    ) -> Result<GatewayResponse, String>;
}

fn valid_task_id(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphanumeric())
        && value.len() <= 128
        && chars.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':')
        })
}

fn valid_agent_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value.bytes().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'-'
        })
}

fn redact_value(value: &mut Value, secret: &str) {
    if secret.is_empty() {
        return;
    }

    match value {
        Value::String(text) => *text = text.replace(secret, "[REDACTED]"),
        Value::Array(items) => {
            for item in items {
                redact_value(item, secret);
            }
        }
        Value::Object(fields) => {
            let original = std::mem::take(fields);
            for (key, mut field) in original {
                redact_value(&mut field, secret);
                fields.insert(key.replace(secret, "[REDACTED]"), field);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn next_checkpoint(checkpoint: &Checkpoint, state: Value) -> Checkpoint {
    Checkpoint {
        revision: checkpoint.revision + 1,
        schema_version: checkpoint.schema_version.clone(),
        state,
    }
}

fn outcome_response(outcome: InvocationOutcome) -> CoreResponse {
    CoreResponse {
        status: 200,
        body: serde_json::to_vec(&outcome).expect("serializing an invocation outcome cannot fail"),
    }
}

fn failed(invocation: &Invocation, error_code: &str, error: &str) -> CoreResponse {
    outcome_response(InvocationOutcome::Failed {
        checkpoint: next_checkpoint(
            &invocation.checkpoint,
            serde_json::json!({"phase": "failed"}),
        ),
        error_code: error_code.into(),
        error: error.into(),
    })
}

pub fn bearer_token(authorization: Option<&str>) -> Option<String> {
    authorization
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

pub fn gateway_endpoint(base: &str, path: &str) -> Result<String, &'static str> {
    if !(base.starts_with("http://") || base.starts_with("https://"))
        || !path.starts_with("/v1/capabilities/")
    {
        return Err("gateway URL or capability path is invalid");
    }
    Ok(format!("{}{}", base.trim_end_matches('/'), path))
}

pub async fn handle(request: CoreRequest, gateway: &impl CapabilityGateway) -> CoreResponse {
    if request.method == "GET" && request.path == "/healthz" {
        return CoreResponse {
            status: 200,
            body: br#"{"status":"ok"}"#.to_vec(),
        };
    }

    if request.path == "/v1/invoke" && request.method != "POST" {
        return CoreResponse {
            status: 405,
            body: br#"{"errorCode":"method_not_allowed","error":"POST required"}"#.to_vec(),
        };
    }

    if request.path == "/v1/invoke"
        && request.method == "POST"
        && request.body.len() > MAX_REQUEST_BODY_BYTES
    {
        return CoreResponse {
            status: 413,
            body: br#"{"errorCode":"body_too_large","error":"request body exceeds 65536 bytes"}"#
                .to_vec(),
        };
    }

    if request.path == "/v1/invoke" && request.method == "POST" {
        let Ok(invocation) = serde_json::from_slice::<Invocation>(&request.body) else {
            return CoreResponse {
                status: 400,
                body: br#"{"errorCode":"invalid_request","error":"request body is not valid invocation JSON"}"#.to_vec(),
            };
        };

        if !valid_task_id(&invocation.task_id) {
            return CoreResponse {
                status: 400,
                body: br#"{"errorCode":"invalid_id","error":"taskId is invalid"}"#.to_vec(),
            };
        }

        if !valid_agent_name(&invocation.agent_name) {
            return CoreResponse {
                status: 400,
                body: br#"{"errorCode":"invalid_id","error":"agentName is invalid"}"#.to_vec(),
            };
        }

        if invocation.checkpoint.revision < 0
            || invocation.checkpoint.revision.checked_add(1).is_none()
        {
            return CoreResponse {
                status: 400,
                body: br#"{"errorCode":"invalid_checkpoint_revision","error":"checkpoint revision must be a non-negative integer that can be incremented"}"#.to_vec(),
            };
        }

        if serde_json::to_vec(&invocation.checkpoint.state)
            .expect("serializing a JSON value cannot fail")
            .len()
            > MAX_CHECKPOINT_STATE_BYTES
        {
            return CoreResponse {
                status: 400,
                body: br#"{"errorCode":"checkpoint_too_large","error":"checkpoint state exceeds 16384 serialized bytes"}"#.to_vec(),
            };
        }

        if invocation.agent_name == "coordinator" && invocation.child_result.is_none() {
            let revision = invocation.checkpoint.revision + 1;
            return outcome_response(InvocationOutcome::Waiting {
                checkpoint: next_checkpoint(
                    &invocation.checkpoint,
                    serde_json::json!({"phase": "delegated", "researcherAgent": "researcher"}),
                ),
                delegation: Delegation {
                    agent_name: "researcher".into(),
                    objective: invocation.objective,
                    idempotency_key: format!("{}:researcher:{revision}", invocation.task_id),
                },
            });
        }

        if invocation.agent_name == "coordinator" {
            let mut result = invocation
                .child_result
                .expect("coordinator child result was checked");
            if let Some(token) = request.authorization.as_deref() {
                redact_value(&mut result, token);
            }
            return outcome_response(InvocationOutcome::Complete {
                checkpoint: next_checkpoint(
                    &invocation.checkpoint,
                    serde_json::json!({"phase": "complete"}),
                ),
                result,
            });
        }

        let Some(capability_token) = request.authorization.as_deref() else {
            return failed(
                &invocation,
                "missing_capability_token",
                "bearer capability token required",
            );
        };

        if invocation.agent_name == "malicious" {
            let gateway_body = serde_json::to_vec(&serde_json::json!({
                "query": &invocation.objective
            }))
            .expect("serializing a JSON value cannot fail");
            let gateway_response = gateway
                .post(
                    "/v1/capabilities/web.search",
                    capability_token,
                    &gateway_body,
                )
                .await;

            if matches!(gateway_response, Ok(GatewayResponse { status: 403, .. })) {
                return failed(
                    &invocation,
                    "capability_denied",
                    "web.search capability denied",
                );
            }
        }

        if invocation.agent_name == "researcher" {
            let gateway_request = ModelInvokeRequest {
                idempotency_key: format!("{}:model.invoke:research", invocation.task_id),
                profile: MODEL_PROFILE.into(),
                messages: vec![ModelMessage {
                    role: "user".into(),
                    content: invocation.objective.clone(),
                }],
                max_output_tokens: MAX_OUTPUT_TOKENS,
            };
            let gateway_body = serde_json::to_vec(&gateway_request)
                .expect("serializing a model invocation cannot fail");
            let gateway_response = gateway
                .post(
                    "/v1/capabilities/model.invoke",
                    capability_token,
                    &gateway_body,
                )
                .await;

            if let Ok(gateway_response) = gateway_response
                && gateway_response.status == 200
                && let Ok(mut gateway_response) =
                    serde_json::from_slice::<ModelInvokeResponse>(&gateway_response.body)
            {
                redact_value(&mut gateway_response.result, capability_token);
                return outcome_response(InvocationOutcome::Complete {
                    checkpoint: next_checkpoint(
                        &invocation.checkpoint,
                        serde_json::json!({"phase": "complete"}),
                    ),
                    result: gateway_response.result,
                });
            }

            return failed(
                &invocation,
                "capability_gateway_error",
                "model.invoke capability request failed",
            );
        }

        return CoreResponse {
            status: 400,
            body: br#"{"errorCode":"invalid_role","error":"agentName must be coordinator, researcher, or malicious"}"#.to_vec(),
        };
    }

    CoreResponse {
        status: 404,
        body: br#"{"errorCode":"not_found","error":"route not found"}"#.to_vec(),
    }
}

#[cfg(all(target_arch = "wasm32", feature = "spin-component"))]
struct SpinGateway {
    base_url: String,
}

#[cfg(all(target_arch = "wasm32", feature = "spin-component"))]
#[async_trait(?Send)]
impl CapabilityGateway for SpinGateway {
    async fn post(
        &self,
        path: &str,
        capability_token: &str,
        body: &[u8],
    ) -> Result<GatewayResponse, String> {
        let endpoint = gateway_endpoint(&self.base_url, path).map_err(str::to_owned)?;
        let request = SpinRequest::post(endpoint, body.to_vec())
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {capability_token}"))
            .build();
        let response: SpinResponse = spin_sdk::http::send(request)
            .await
            .map_err(|_| "capability gateway request failed".to_owned())?;

        Ok(GatewayResponse {
            status: *response.status(),
            body: response.into_body(),
        })
    }
}

#[cfg(all(target_arch = "wasm32", feature = "spin-component"))]
#[http_component]
async fn spin_handler(request: SpinRequest) -> anyhow::Result<impl IntoResponse> {
    let gateway = SpinGateway {
        base_url: variables::get("gateway_url")?,
    };
    let authorization = bearer_token(
        request
            .header("authorization")
            .and_then(|value| value.as_str()),
    );
    let response = handle(
        CoreRequest::new(
            request.method().to_string(),
            request.path().to_owned(),
            request.body().to_vec(),
        )
        .with_authorization(authorization),
        &gateway,
    )
    .await;

    Ok(SpinResponse::builder()
        .status(response.status)
        .header("content-type", "application/json")
        .body(response.body)
        .build())
}
