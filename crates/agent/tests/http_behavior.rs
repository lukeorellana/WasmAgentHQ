use std::cell::RefCell;

use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::json;
use wasmagenthq_agent::{
    CapabilityGateway, CoreRequest, GatewayResponse, bearer_token, gateway_endpoint, handle,
};

struct NoopGateway;

#[derive(Debug, PartialEq, Eq)]
struct RecordedCall {
    path: String,
    capability_token: String,
    body: Vec<u8>,
}

struct RecordingGateway {
    response: GatewayResponse,
    calls: RefCell<Vec<RecordedCall>>,
}

impl RecordingGateway {
    fn returning(status: u16, body: serde_json::Value) -> Self {
        Self {
            response: GatewayResponse {
                status,
                body: serde_json::to_vec(&body).unwrap(),
            },
            calls: RefCell::new(Vec::new()),
        }
    }
}

#[async_trait(?Send)]
impl CapabilityGateway for RecordingGateway {
    async fn post(
        &self,
        path: &str,
        capability_token: &str,
        body: &[u8],
    ) -> Result<GatewayResponse, String> {
        self.calls.borrow_mut().push(RecordedCall {
            path: path.to_owned(),
            capability_token: capability_token.to_owned(),
            body: body.to_vec(),
        });
        Ok(GatewayResponse {
            status: self.response.status,
            body: self.response.body.clone(),
        })
    }
}

#[async_trait(?Send)]
impl CapabilityGateway for NoopGateway {
    async fn post(
        &self,
        _path: &str,
        _capability_token: &str,
        _body: &[u8],
    ) -> Result<GatewayResponse, String> {
        panic!("request must not call the capability gateway")
    }
}

fn invoke_request(body: Vec<u8>) -> CoreRequest {
    CoreRequest::new("POST", "/v1/invoke", body)
        .with_authorization(Some("short-lived-secret".into()))
}

fn invocation(agent_name: &str) -> serde_json::Value {
    json!({
        "taskId": "task-1",
        "agentName": agent_name,
        "attempt": 1,
        "objective": "research wasm isolation",
        "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}}
    })
}

#[test]
fn healthz_reports_ready_without_using_gateway() {
    let response = block_on(handle(
        CoreRequest::new("GET", "/healthz", Vec::new()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(response.body, br#"{"status":"ok"}"#);
}

#[test]
fn unknown_route_is_not_found() {
    let response = block_on(handle(
        CoreRequest::new("GET", "/not-a-route", Vec::new()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 404);
}

#[test]
fn invoke_rejects_non_post_methods() {
    let response = block_on(handle(
        CoreRequest::new("GET", "/v1/invoke", Vec::new()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 405);
}

#[test]
fn invoke_rejects_bodies_larger_than_64_kib() {
    let response = block_on(handle(
        CoreRequest::new("POST", "/v1/invoke", vec![b'x'; 65_537]),
        &NoopGateway,
    ));
    assert_eq!(response.status, 413);
}

#[test]
fn invoke_rejects_unknown_json_fields_and_tokens_in_json() {
    for field in [
        json!({"unexpected": true}),
        json!({"capabilityToken": "secret"}),
    ] {
        let mut body = invocation("coordinator");
        body.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        let response = block_on(handle(
            invoke_request(body.to_string().into_bytes()),
            &NoopGateway,
        ));
        assert_eq!(response.status, 400);
    }
}

#[test]
fn invoke_rejects_invalid_ids_and_revisions() {
    let mut invalid_task = invocation("coordinator");
    invalid_task["taskId"] = json!("../escape");
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invalid_task).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["errorCode"],
        "invalid_id"
    );

    let mut invalid_agent = invocation("Coordinator!");
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invalid_agent).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 400);
    invalid_agent["agentName"] = json!("coordinator");
    invalid_agent["checkpoint"]["revision"] = json!(-1);
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invalid_agent).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["errorCode"],
        "invalid_checkpoint_revision"
    );
}

#[test]
fn invoke_rejects_checkpoint_state_larger_than_16_kib() {
    let mut body = invocation("coordinator");
    body["checkpoint"]["state"] = json!("x".repeat(16_383));
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&body).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 400);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["errorCode"],
        "checkpoint_too_large"
    );
}

#[test]
fn coordinator_without_child_result_checkpoints_and_delegates() {
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invocation("coordinator")).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
        json!({
            "status": "waiting",
            "checkpoint": {
                "revision": 1,
                "schemaVersion": "v1",
                "state": {"phase": "delegated", "researcherAgent": "researcher"}
            },
            "delegation": {
                "agentName": "researcher",
                "objective": "research wasm isolation",
                "idempotencyKey": "task-1:researcher:1"
            }
        })
    );
}

#[test]
fn coordinator_with_child_result_completes_and_redacts_header_token() {
    let mut body = invocation("coordinator");
    body["attempt"] = json!(2);
    body["checkpoint"]["revision"] = json!(1);
    body["childResult"] = json!({"text": "gateway echoed short-lived-secret"});
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&body).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
        json!({
            "status": "complete",
            "checkpoint": {"revision": 2, "schemaVersion": "v1", "state": {"phase": "complete"}},
            "result": {"text": "gateway echoed [REDACTED]"}
        })
    );
    assert!(
        !response
            .body
            .windows(18)
            .any(|part| part == b"short-lived-secret")
    );
}

#[test]
fn researcher_sends_provider_neutral_model_request_and_completes() {
    let gateway = RecordingGateway::returning(
        200,
        json!({"result": {"text": "deterministic model result"}}),
    );
    let mut body = invocation("researcher");
    body["attempt"] = json!(3);
    body["checkpoint"]["revision"] = json!(4);
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&body).unwrap()),
        &gateway,
    ));
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["status"],
        "complete"
    );

    let calls = gateway.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/capabilities/model.invoke");
    assert_eq!(calls[0].capability_token, "short-lived-secret");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[0].body).unwrap(),
        json!({
            "idempotencyKey": "task-1:model.invoke:research",
            "profile": "reasoning",
            "messages": [{"role": "user", "content": "research wasm isolation"}],
            "maxOutputTokens": 1024
        })
    );
    assert!(
        !calls[0]
            .body
            .windows(18)
            .any(|part| part == b"short-lived-secret")
    );
}

#[test]
fn researcher_requires_header_token_without_leaking_it() {
    let body = serde_json::to_vec(&invocation("researcher")).unwrap();
    let response = block_on(handle(
        CoreRequest::new("POST", "/v1/invoke", body),
        &NoopGateway,
    ));
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["status"], "failed");
    assert_eq!(json["errorCode"], "missing_capability_token");
}

#[test]
fn malicious_role_returns_capability_denied_after_web_search_is_forbidden() {
    let gateway = RecordingGateway::returning(403, json!({"error": "capability_denied"}));
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invocation("malicious")).unwrap()),
        &gateway,
    ));
    let response: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(response["status"], "failed");
    assert_eq!(response["errorCode"], "capability_denied");
    let calls = gateway.calls.borrow();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[0].body).unwrap(),
        json!({"query": "research wasm isolation"})
    );
}

#[test]
fn researcher_returns_redacted_failure_when_model_gateway_fails() {
    let gateway = RecordingGateway::returning(
        503,
        json!({"error": "provider failed for short-lived-secret"}),
    );
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invocation("researcher")).unwrap()),
        &gateway,
    ));
    let json: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(json["status"], "failed");
    assert_eq!(json["errorCode"], "capability_gateway_error");
    assert!(
        !response
            .body
            .windows(18)
            .any(|part| part == b"short-lived-secret")
    );
}

#[test]
fn invoke_rejects_unknown_agent_roles() {
    let response = block_on(handle(
        invoke_request(serde_json::to_vec(&invocation("reviewer")).unwrap()),
        &NoopGateway,
    ));
    assert_eq!(response.status, 400);
}

#[test]
fn bearer_token_requires_the_bearer_scheme() {
    assert_eq!(
        bearer_token(Some("Bearer signed-token")),
        Some("signed-token".into())
    );
    assert_eq!(bearer_token(Some("Basic signed-token")), None);
    assert_eq!(bearer_token(Some("Bearer ")), None);
    assert_eq!(bearer_token(None), None);
}

#[test]
fn gateway_endpoint_joins_configured_internal_base_and_capability_path() {
    assert_eq!(
        gateway_endpoint(
            "http://capability-gateway.wasmagenthq.svc.cluster.local:8080/",
            "/v1/capabilities/model.invoke"
        ),
        Ok("http://capability-gateway.wasmagenthq.svc.cluster.local:8080/v1/capabilities/model.invoke".to_owned())
    );
}
