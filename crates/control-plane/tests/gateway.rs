use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use wasmagenthq_control_plane::gateway::{GatewayState, OperationJournal, gateway_router};
use wasmagenthq_control_plane::journal::JournalError;
use wasmagenthq_control_plane::postgres::{
    OperationRecord, OperationReservation, classify_operation,
};
use wasmagenthq_control_plane::providers::{
    ModelProvider, ModelProviderOutput, OpenAiCompatibleModelProvider, ProviderError,
    SearchResultItem, WebSearchProvider,
};
use wasmagenthq_control_plane::token::{TaskIdentity, TaskTokenSigner};
use wasmagenthq_protocol::ModelInvokeRequest;

const TASK_ID: &str = "7d376ec1-b4ed-46f8-9326-713f6526e22d";

fn signer() -> TaskTokenSigner {
    TaskTokenSigner::new(
        b"gateway-secret-at-least-thirty-two!",
        "capability-gateway",
        Duration::minutes(5),
    )
}

fn token(capabilities: Vec<String>, fence: i64) -> String {
    signer()
        .issue(
            &TaskIdentity {
                task_uid: TASK_ID.into(),
                agent_name: "researcher".into(),
                image_digest: format!("sha256:{}", "e".repeat(64)),
                attempt_fence: fence,
                capabilities,
            },
            Utc::now(),
        )
        .unwrap()
}

#[derive(Default)]
struct MemoryOperations {
    expected_fence: i64,
    cancelled: bool,
    records: Mutex<HashMap<(Uuid, String), OperationRecord>>,
}

impl MemoryOperations {
    fn active_at(fence: i64) -> Self {
        Self {
            expected_fence: fence,
            cancelled: false,
            records: Mutex::new(HashMap::new()),
        }
    }

    fn cancelled_at(fence: i64) -> Self {
        Self {
            expected_fence: fence,
            cancelled: true,
            records: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl OperationJournal for MemoryOperations {
    async fn validate_attempt(&self, _task_id: Uuid, fence: i64) -> anyhow::Result<()> {
        if fence != self.expected_fence {
            return Err(JournalError::StaleFence.into());
        }
        if self.cancelled {
            return Err(JournalError::Cancelled.into());
        }
        Ok(())
    }

    async fn reserve(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        capability: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        if fence != self.expected_fence {
            return Err(JournalError::StaleFence.into());
        }
        if self.cancelled {
            return Err(JournalError::Cancelled.into());
        }
        let mut records = self.records.lock().unwrap();
        let key = (task_id, idempotency_key.to_owned());
        if let Some(record) = records.get(&key) {
            return classify_operation(record, capability, request).map_err(Into::into);
        }
        records.insert(
            key,
            OperationRecord {
                capability: capability.into(),
                request: request.clone(),
                response: None,
                status: "Started".into(),
            },
        );
        Ok(OperationReservation::Reserved)
    }

    async fn reserve_with_budget(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        request: &Value,
        _budget: u64,
    ) -> anyhow::Result<OperationReservation> {
        self.reserve(task_id, fence, key, "model.invoke", request)
            .await
    }

    async fn reserve_search(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: &str,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        let selected = {
            let records = self.records.lock().unwrap();
            if !records.contains_key(&(task_id, key.to_owned()))
                && records.contains_key(&(task_id, legacy_key.to_owned()))
            {
                legacy_key
            } else {
                key
            }
        };
        Ok((
            selected.to_owned(),
            self.reserve(task_id, fence, selected, "web.search", request)
                .await?,
        ))
    }

    async fn reserve_paid_search(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: Option<&str>,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        if let Some(legacy_key) = legacy_key {
            self.reserve_search(task_id, fence, key, legacy_key, request)
                .await
        } else {
            Ok((
                key.to_owned(),
                self.reserve(task_id, fence, key, "web.search", request)
                    .await?,
            ))
        }
    }

    async fn complete(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        if fence != self.expected_fence {
            return Err(JournalError::StaleFence.into());
        }
        let mut records = self.records.lock().unwrap();
        let record = records
            .get_mut(&(task_id, idempotency_key.to_owned()))
            .ok_or_else(|| anyhow!(JournalError::NotFound))?;
        if record.status != "Started" {
            return Err(JournalError::InvalidTransition.into());
        }
        record.status = "Completed".into();
        record.response = Some(response.clone());
        Ok(())
    }

    async fn fail(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .get_mut(&(task_id, idempotency_key.to_owned()))
            .ok_or_else(|| anyhow!(JournalError::NotFound))?;
        if fence != self.expected_fence || record.status != "Started" {
            return Err(JournalError::StaleFence.into());
        }
        record.status = "Failed".into();
        record.response = Some(response.clone());
        Ok(())
    }
}

fn app(operations: Arc<MemoryOperations>) -> axum::Router {
    gateway_router(GatewayState::with_operation_journal(signer(), operations))
}

fn model_request(auth: &str, content: &str) -> axum::http::Request<Body> {
    let payload = json!({
        "idempotencyKey": "task:model.invoke:research",
        "profile": "reasoning",
        "messages": [{"role": "user", "content": content}],
        "maxOutputTokens": 32
    });
    axum::http::Request::post("/v1/capabilities/model.invoke")
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(Body::from(payload.to_string()))
        .unwrap()
}

#[tokio::test]
async fn health_endpoint_is_public() {
    let response = app(Arc::new(MemoryOperations::active_at(3)))
        .oneshot(
            axum::http::Request::get("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn model_invoke_returns_deterministic_provider_neutral_output() {
    let operations = Arc::new(MemoryOperations::active_at(3));
    let app = app(operations.clone());
    let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 3));

    let first = app
        .clone()
        .oneshot(model_request(&auth, "hello"))
        .await
        .unwrap();
    let second = app.oneshot(model_request(&auth, "hello")).await.unwrap();
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 200);
    let a = first.into_body().collect().await.unwrap().to_bytes();
    let b = second.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(a, b);
    let response: Value = serde_json::from_slice(&a).unwrap();
    assert!(
        response["result"]["text"]
            .as_str()
            .unwrap()
            .starts_with("deterministic:")
    );
    assert!(response.get("output").is_none());
    assert_eq!(operations.records.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn reused_model_operation_key_with_different_payload_conflicts() {
    let app = app(Arc::new(MemoryOperations::active_at(3)));
    let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 3));
    assert_eq!(
        app.clone()
            .oneshot(model_request(&auth, "hello"))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.oneshot(model_request(&auth, "different"))
            .await
            .unwrap()
            .status(),
        409
    );
}

#[tokio::test]
async fn stale_fence_is_rejected_before_provider_work() {
    let app = app(Arc::new(MemoryOperations::active_at(3)));
    let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 2));
    assert_eq!(
        app.oneshot(model_request(&auth, "hello"))
            .await
            .unwrap()
            .status(),
        409
    );
}

#[tokio::test]
async fn unauthorized_web_search_is_forbidden() {
    let app = app(Arc::new(MemoryOperations::active_at(3)));
    let request = axum::http::Request::post("/v1/capabilities/web.search")
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {}", token(vec!["model.invoke".into()], 3)),
        )
        .body(Body::from(r#"{"query":"wasm"}"#))
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), 403);
}

#[tokio::test]
async fn web_search_rejects_stale_and_cancelled_attempt_tokens() {
    for (operations, fence) in [
        (MemoryOperations::active_at(3), 2),
        (MemoryOperations::cancelled_at(3), 3),
    ] {
        let request = axum::http::Request::post("/v1/capabilities/web.search")
            .header("content-type", "application/json")
            .header(
                "authorization",
                format!("Bearer {}", token(vec!["web.search".into()], fence)),
            )
            .body(Body::from(r#"{"query":"wasm"}"#))
            .unwrap();
        assert_eq!(
            app(Arc::new(operations))
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            409
        );
    }
}

#[tokio::test]
async fn missing_token_is_unauthorized() {
    let request = axum::http::Request::post("/v1/capabilities/model.invoke")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"idempotencyKey":"task:model.invoke:research","profile":"reasoning","messages":[],"maxOutputTokens":32}"#,
        ))
        .unwrap();
    assert_eq!(
        app(Arc::new(MemoryOperations::active_at(3)))
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        401
    );
}

struct SearchStub {
    calls: std::sync::atomic::AtomicUsize,
    fail: bool,
}

#[async_trait]
impl WebSearchProvider for SearchStub {
    async fn search(&self, _: &str, _: usize) -> Result<Vec<SearchResultItem>, ProviderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail {
            return Err(ProviderError::Failed);
        }
        Ok(vec![SearchResultItem {
            title: "Result".into(),
            url: "https://example.org/".into(),
            snippet: "Found".into(),
        }])
    }
}

fn search_request(auth: &str, payload: Value) -> axum::http::Request<Body> {
    axum::http::Request::post("/v1/capabilities/web.search")
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(Body::from(payload.to_string()))
        .unwrap()
}

#[tokio::test]
async fn offline_research_returns_repeatable_snippets_and_cited_synthesis() {
    let app = app(Arc::new(MemoryOperations::active_at(3)));
    let auth = format!(
        "Bearer {}",
        token(vec!["web.search".into(), "model.invoke".into()], 3)
    );
    for (query, key, max) in [
        ("Wasm and Kubernetes security", "topics", 3),
        ("unusual research subject", "fallback", 2),
        ("anything else", "one", 1),
    ] {
        let payload = json!({"query":query,"idempotencyKey":key,"maxResults":max});
        let first = app
            .clone()
            .oneshot(search_request(&auth, payload.clone()))
            .await
            .unwrap();
        let second = app
            .clone()
            .oneshot(search_request(&auth, payload))
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(second.status(), 200);
        let first = first.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            first,
            second.into_body().collect().await.unwrap().to_bytes()
        );
        let response: Value = serde_json::from_slice(&first).unwrap();
        let results = response["results"].as_array().unwrap();
        assert!(!results.is_empty() && results.len() <= max);
        for result in results {
            assert!(!result["title"].as_str().unwrap().is_empty());
            assert!(
                result["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("https://example.invalid/demo/research/")
            );
            assert!(result["snippet"].as_str().unwrap().contains("offline demo"));
        }
        if key == "topics" {
            assert!(
                results[0]["snippet"]
                    .as_str()
                    .unwrap()
                    .contains("WebAssembly")
            );
            assert!(
                results
                    .iter()
                    .any(|result| result["snippet"].as_str().unwrap().contains("Kubernetes"))
            );
        }
    }
    let prompt = "Research Wasm and Kubernetes: [1] https://example.invalid/demo/research/webassembly [2] https://example.invalid/demo/research/kubernetes";
    let first = app
        .clone()
        .oneshot(model_request(&auth, prompt))
        .await
        .unwrap();
    let second = app.oneshot(model_request(&auth, prompt)).await.unwrap();
    assert_eq!(first.status(), 200);
    let first = first.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        first,
        second.into_body().collect().await.unwrap().to_bytes()
    );
    let response: Value = serde_json::from_slice(&first).unwrap();
    let text = response["result"]["text"].as_str().unwrap();
    assert!(text.contains("[1]") && text.contains("[2]") && text.contains("deterministic:"));
    assert_eq!(response["result"]["finishReason"], "stop");
    assert!(
        response["result"]["usage"]["outputTokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(response["result"].as_object().unwrap().len(), 3);
}

#[tokio::test]
async fn search_replay_never_calls_provider_twice_and_conflicts_on_changes() {
    let operations = Arc::new(MemoryOperations::active_at(3));
    let provider = Arc::new(SearchStub {
        calls: 0.into(),
        fail: false,
    });
    let app = gateway_router(
        GatewayState::with_operation_journal(signer(), operations.clone())
            .with_search_provider(provider.clone()),
    );
    let auth = format!("Bearer {}", token(vec!["web.search".into()], 3));
    let payload = json!({"query":"wasm", "idempotencyKey":"search-key"});
    let first = app
        .clone()
        .oneshot(search_request(&auth, payload.clone()))
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let bytes = first.into_body().collect().await.unwrap().to_bytes();
    let second = app
        .clone()
        .oneshot(search_request(&auth, payload))
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(
        bytes,
        second.into_body().collect().await.unwrap().to_bytes()
    );
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        app.oneshot(search_request(
            &auth,
            json!({"query":"other","idempotencyKey":"search-key"})
        ))
        .await
        .unwrap()
        .status(),
        409
    );
}

#[tokio::test]
async fn search_legacy_key_uses_exact_query_and_conflicts_on_limit_changes() {
    use sha2::{Digest, Sha256};
    let operations = Arc::new(MemoryOperations::active_at(3));
    let provider = Arc::new(SearchStub {
        calls: 0.into(),
        fail: false,
    });
    let app = gateway_router(
        GatewayState::with_operation_journal(signer(), operations.clone())
            .with_search_provider(provider.clone()),
    );
    let auth = format!("Bearer {}", token(vec!["web.search".into()], 3));
    let query = "é".repeat(512);
    for (payload, expected) in [
        (json!({"query":query,"maxResults":5}), 200),
        (json!({"query":query,"maxResults":5}), 200),
        (json!({"query":query,"maxResults":6}), 409),
        (json!({"query":" wasm ","idempotencyKey":"explicit"}), 200),
        (json!({"query":"wasm","idempotencyKey":"explicit"}), 409),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(search_request(&auth, payload))
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let key = format!(
        "{TASK_ID}:web.search:{:x}",
        Sha256::digest(query.as_bytes())
    );
    assert_eq!(
        operations.records.lock().unwrap()[&(Uuid::parse_str(TASK_ID).unwrap(), key)].request,
        json!({"query":query,"maxResults":5})
    );
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

struct LargeSearch;

#[async_trait]
impl WebSearchProvider for LargeSearch {
    async fn search(&self, _: &str, _: usize) -> Result<Vec<SearchResultItem>, ProviderError> {
        Ok(vec![
            SearchResultItem {
                title: "x".repeat(512),
                url: format!("https://example.org/{}", "x".repeat(2028)),
                snippet: "x".repeat(1450),
            };
            8
        ])
    }
}

#[tokio::test]
async fn search_rejects_complete_response_above_limit_and_journals_failure() {
    let items = LargeSearch.search("query", 8).await.unwrap();
    assert!(serde_json::to_vec(&items).unwrap().len() <= 32_768);
    let operations = Arc::new(MemoryOperations::active_at(3));
    let app = gateway_router(
        GatewayState::with_operation_journal(signer(), operations.clone())
            .with_search_provider(Arc::new(LargeSearch)),
    );
    let auth = format!("Bearer {}", token(vec!["web.search".into()], 3));
    let response = app
        .oneshot(search_request(&auth, json!({"query":"q".repeat(512)})))
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    let records = operations.records.lock().unwrap();
    let operation = records.values().next().unwrap();
    assert_eq!(operation.status, "Failed");
    assert_eq!(operation.response, Some(json!({"error":"provider_error"})));
}

struct BrokenModel;

struct ModelUsageError(bool);

#[async_trait]
impl ModelProvider for ModelUsageError {
    async fn invoke(&self, _: &ModelInvokeRequest) -> Result<ModelProviderOutput, ProviderError> {
        if self.0 {
            Err(ProviderError::UsageExceeded { total_tokens: 300 })
        } else {
            Err(ProviderError::InvalidResponse { total_tokens: 300 })
        }
    }
}

#[tokio::test]
async fn provider_usage_errors_are_durably_recorded() {
    for (exceeded, status) in [(true, 403), (false, 502)] {
        let operations = Arc::new(MemoryOperations::active_at(3));
        let metrics = Arc::new(wasmagenthq_control_plane::metrics::ControlPlaneMetrics::default());
        let app = gateway_router(
            GatewayState::with_operation_journal(signer(), operations.clone())
                .with_model_provider(Arc::new(ModelUsageError(exceeded)))
                .with_metrics(metrics.clone()),
        );
        let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 3));
        assert_eq!(
            app.oneshot(model_request(&auth, "hello"))
                .await
                .unwrap()
                .status(),
            status
        );
        let records = operations.records.lock().unwrap();
        let record = records.values().next().unwrap();
        assert_eq!(record.status, "Failed");
        assert_eq!(
            record.response.as_ref().unwrap()["usage"]["totalTokens"],
            300
        );
        assert!(record.request.get("reservedPromptTokens").is_none());
        assert!(metrics.render().contains(&format!(
            "wasmagenthq_capability_denied_total{{capability=\"model.invoke\",reason=\"limit_exceeded\"}} {}\n",
            u8::from(exceeded)
        )));
    }
}

#[tokio::test]
async fn compatible_partial_usage_errors_are_durably_recorded() {
    for (usage, status, expected_tokens) in [
        (json!({"completion_tokens": 500}), 403, 500),
        (
            json!({"completion_tokens": 500, "total_tokens": 10}),
            403,
            500,
        ),
        (json!({"prompt_tokens": 5000}), 502, 5000),
        (
            json!({"prompt_tokens": 5000, "total_tokens": 10}),
            502,
            5000,
        ),
    ] {
        let response = json!({"usage": usage});
        let server = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let response = response.clone();
                async move { axum::Json(response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let provider = OpenAiCompatibleModelProvider::with_test_transport(
            &format!("http://{address}"),
            "secret",
            "reason",
            "fast",
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        let operations = Arc::new(MemoryOperations::active_at(3));
        let app = gateway_router(
            GatewayState::with_operation_journal(signer(), operations.clone())
                .with_model_provider(Arc::new(provider)),
        );
        let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 3));
        let result = app.oneshot(model_request(&auth, "hello")).await.unwrap();
        assert_eq!(result.status(), status);
        let records = operations.records.lock().unwrap();
        let record = records.values().next().unwrap();
        assert_eq!(record.status, "Failed");
        assert_eq!(
            record.response.as_ref().unwrap()["usage"]["totalTokens"],
            expected_tokens
        );
        handle.abort();
    }
}

#[async_trait]
impl ModelProvider for BrokenModel {
    async fn invoke(&self, _: &ModelInvokeRequest) -> Result<ModelProviderOutput, ProviderError> {
        Err(ProviderError::Failed)
    }
}

#[tokio::test]
async fn configured_model_failure_never_falls_back() {
    let operations = Arc::new(MemoryOperations::active_at(3));
    let app = gateway_router(
        GatewayState::with_operation_journal(signer(), operations.clone())
            .with_model_provider(Arc::new(BrokenModel)),
    );
    let auth = format!("Bearer {}", token(vec!["model.invoke".into()], 3));
    let response = app.oneshot(model_request(&auth, "hello")).await.unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.into_body().collect().await.unwrap().to_bytes())
            .unwrap(),
        json!({"error":"provider_error"})
    );
    assert_eq!(
        operations
            .records
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .status,
        "Failed"
    );
}

#[tokio::test]
async fn search_validation_precedes_reservation_and_failures_are_journaled() {
    let operations = Arc::new(MemoryOperations::active_at(3));
    let provider = Arc::new(SearchStub {
        calls: 0.into(),
        fail: true,
    });
    let app = gateway_router(
        GatewayState::with_operation_journal(signer(), operations.clone())
            .with_search_provider(provider.clone()),
    );
    let auth = format!("Bearer {}", token(vec!["web.search".into()], 3));
    for payload in [
        json!({"query":"  "}),
        json!({"query":"x\n"}),
        json!({"query":"é".repeat(513)}),
        json!({"query":"x","maxResults":0}),
        json!({"query":"x","maxResults":11}),
        json!({"query":"x","idempotencyKey":"bad key"}),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(search_request(&auth, payload))
                .await
                .unwrap()
                .status(),
            400
        );
    }
    assert!(operations.records.lock().unwrap().is_empty());
    let response = app
        .oneshot(search_request(&auth, json!({"query":"x"})))
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(
        operations
            .records
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .status,
        "Failed"
    );
}

#[tokio::test]
async fn search_http_provider_errors_return_502_and_record_failure() {
    for (status, body, delay) in [
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"results":[]}).to_string(),
            std::time::Duration::ZERO,
        ),
        (
            StatusCode::OK,
            format!("{}{}", json!({"results":[]}), " ".repeat(65_537)),
            std::time::Duration::ZERO,
        ),
        (
            StatusCode::OK,
            json!({"results":[]}).to_string(),
            std::time::Duration::from_millis(250),
        ),
    ] {
        let server = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move {
                // sdlc-keep-reason: intentional delayed loopback response exceeding 50ms client timeout to verify provider timeout refusal
                tokio::time::sleep(delay).await;
                (status, body)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let provider =
            wasmagenthq_control_plane::providers::HttpsWebSearchProvider::with_test_transport(
                &format!("http://{address}"),
                "search-secret",
                std::time::Duration::from_millis(50),
            )
            .unwrap();
        let operations = Arc::new(MemoryOperations::active_at(3));
        let app = gateway_router(
            GatewayState::with_operation_journal(signer(), operations.clone())
                .with_search_provider(Arc::new(provider)),
        );
        let auth = format!("Bearer {}", token(vec!["web.search".into()], 3));
        let response = app
            .oneshot(search_request(&auth, json!({"query":"wasm"})))
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes()
            )
            .unwrap(),
            json!({"error":"provider_error"})
        );
        assert_eq!(
            operations
                .records
                .lock()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .status,
            "Failed"
        );
        server_task.abort();
    }
}
