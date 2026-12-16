use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use wasmagenthq_control_plane::{
    azure_identity::TokenCredential,
    providers::{
        AzureOpenAiModelProvider, HttpsWebSearchProvider, ModelProvider,
        OpenAiCompatibleModelProvider, ProviderError, WebSearchProvider, providers_from_lookup,
    },
};
use wasmagenthq_protocol::{ModelInvokeRequest, ModelMessage};

struct Credential;
#[async_trait]
impl TokenCredential for Credential {
    async fn bearer_token(&self) -> anyhow::Result<String> {
        Ok("test-secret-token".into())
    }
}

async fn server(
    status: StatusCode,
    response: String,
    delay: Duration,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(post(move |headers: HeaderMap, body: Body| {
        let response = response.clone();
        async move {
            assert!(headers.get("authorization").is_some());
            drop(body);
            // sdlc-keep-reason: intentional delayed loopback response exceeding client timeout to verify provider timeout refusal
            tokio::time::sleep(delay).await;
            (status, response)
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), handle)
}

fn request() -> ModelInvokeRequest {
    ModelInvokeRequest {
        idempotency_key: "test".into(),
        profile: "reasoning".into(),
        messages: vec![ModelMessage {
            role: "user".into(),
            content: "hello".into(),
        }],
        max_output_tokens: 32,
    }
}

fn model_reply(text: &str, finish: &str) -> String {
    json!({"choices":[{"finish_reason":finish,"message":{"role":"assistant","content":text,"refusal":null}}],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}).to_string()
}

#[tokio::test]
async fn azure_model_executes_and_rejects_refusal_and_credential_leaks() {
    for (text, finish, valid) in [
        ("A useful answer", "stop", true),
        ("test-secret-token", "stop", false),
        ("cut off", "length", false),
    ] {
        let (url, handle) = server(StatusCode::OK, model_reply(text, finish), Duration::ZERO).await;
        let provider = AzureOpenAiModelProvider::with_test_transport(
            Arc::new(Credential),
            &url,
            "reason",
            "fast",
            Duration::from_secs(2),
        )
        .unwrap();
        let result = provider.invoke(&request()).await;
        if valid {
            let output = result.unwrap();
            assert_eq!(output.text, text);
            assert_eq!(
                (
                    output.prompt_tokens,
                    output.completion_tokens,
                    output.total_tokens
                ),
                (12, 3, 15)
            );
        } else {
            assert_eq!(result.err().unwrap().to_string(), "provider request failed");
        }
        handle.abort();
    }
}

#[tokio::test]
async fn search_rejects_non_https_results_and_secrets() {
    for url in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "http://example.org/",
        "https://example.org/?secret=test-secret-token",
    ] {
        let body = json!({"results":[{"title":"title", "url":url, "snippet":"text"}]}).to_string();
        let (endpoint, handle) = server(StatusCode::OK, body, Duration::ZERO).await;
        let provider = HttpsWebSearchProvider::with_test_transport(
            &endpoint,
            "test-secret-token",
            Duration::from_secs(2),
        )
        .unwrap();
        let result = provider.search("query", 5).await;
        assert!(result.is_err());
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "provider request failed");
        handle.abort();
    }
}

#[tokio::test]
async fn search_rejects_percent_encoded_credentials_and_accepts_unicode_queries() {
    for url in [
        "https://example.org/abc%2B123",
        "https://example.org/?q=abc%252b123",
        "https://example.org/#abc%2b123",
    ] {
        let body = json!({"results":[{"title":"title", "url":url, "snippet":"text"}]}).to_string();
        let (endpoint, handle) = server(StatusCode::OK, body, Duration::ZERO).await;
        let provider = HttpsWebSearchProvider::with_test_transport(
            &endpoint,
            "abc+123",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(provider.search("é".repeat(512).as_str(), 5).await.is_err());
        handle.abort();
    }
    let (endpoint, handle) = server(
        StatusCode::OK,
        json!({"results":[]}).to_string(),
        Duration::ZERO,
    )
    .await;
    let provider =
        HttpsWebSearchProvider::with_test_transport(&endpoint, "abc+123", Duration::from_secs(2))
            .unwrap();
    assert!(provider.search(&"é".repeat(512), 5).await.is_ok());
    assert!(provider.search(&"é".repeat(513), 5).await.is_err());
    handle.abort();
}

#[tokio::test]
async fn model_rejects_unknown_fields_and_non_assistant_messages() {
    let valid: Value = serde_json::from_str(&model_reply("answer", "stop")).unwrap();
    for mutate in 0..6 {
        let mut reply = valid.clone();
        match mutate {
            0 => reply["choices"][0]["message"]["role"] = json!("user"),
            1 => reply["choices"][0]["message"]["tool_calls"] = json!([{"id":"call"}]),
            2 => reply["choices"][0]["unexpected"] = json!(true),
            3 => reply["unexpected"] = json!(true),
            4 => reply["usage"]["unexpected"] = json!(true),
            _ => {
                reply["choices"][0]["message"]
                    .as_object_mut()
                    .unwrap()
                    .remove("role");
            }
        }
        let (endpoint, handle) = server(StatusCode::OK, reply.to_string(), Duration::ZERO).await;
        let model = AzureOpenAiModelProvider::with_test_transport(
            Arc::new(Credential),
            &endpoint,
            "reason",
            "fast",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(
            model.invoke(&request()).await.is_err(),
            "invalid response case {mutate}"
        );
        handle.abort();
    }
}

#[tokio::test]
async fn model_accepts_empty_tool_calls_and_annotations_but_rejects_active_features() {
    for (field, value, accepted) in [
        ("tool_calls", json!([]), true),
        ("annotations", json!([]), true),
        ("tool_calls", json!([{"id":"call"}]), false),
        ("function_call", json!({"name":"run"}), false),
        ("audio", json!({"id":"audio"}), false),
    ] {
        let mut reply: Value = serde_json::from_str(&model_reply("answer", "stop")).unwrap();
        reply["choices"][0]["message"][field] = value;
        let (endpoint, handle) = server(StatusCode::OK, reply.to_string(), Duration::ZERO).await;
        let model = AzureOpenAiModelProvider::with_test_transport(
            Arc::new(Credential),
            &endpoint,
            "reason",
            "fast",
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(model.invoke(&request()).await.is_ok(), accepted, "{field}");
        handle.abort();
    }
}

#[tokio::test]
async fn model_reports_usage_on_rejected_responses() {
    use wasmagenthq_control_plane::providers::ProviderError;
    for (completion, finish, expected_exceeded) in [(33, "stop", true), (3, "length", false)] {
        let body = json!({
            "choices":[{"finish_reason":finish,"message":{"role":"assistant","content":"answer"}}],
            "usage":{"prompt_tokens":12,"completion_tokens":completion,"total_tokens":12+completion}
        })
        .to_string();
        let (endpoint, handle) = server(StatusCode::OK, body, Duration::ZERO).await;
        let model = AzureOpenAiModelProvider::with_test_transport(
            Arc::new(Credential),
            &endpoint,
            "reason",
            "fast",
            Duration::from_secs(2),
        )
        .unwrap();
        match model.invoke(&request()).await {
            Err(ProviderError::UsageExceeded { total_tokens }) if expected_exceeded => {
                assert_eq!(total_tokens, 45)
            }
            Err(ProviderError::InvalidResponse { total_tokens }) if !expected_exceeded => {
                assert_eq!(total_tokens, 15)
            }
            _ => panic!("missing usage on rejected response"),
        }
        handle.abort();
    }
}

#[tokio::test]
async fn search_executes_and_sanitizes_text() {
    let (endpoint, handle) = server(StatusCode::OK, json!({"results":[{"title":"a\nb", "url":"https://example.org/", "snippet":"one\u{0000}two"}]}).to_string(), Duration::ZERO).await;
    let provider = HttpsWebSearchProvider::with_test_transport(
        &endpoint,
        "test-secret-token",
        Duration::from_secs(2),
    )
    .unwrap();
    let items = provider.search("query", 5).await.unwrap();
    assert_eq!(items[0].title, "ab");
    assert_eq!(items[0].snippet, "onetwo");
    handle.abort();
}

#[tokio::test]
async fn provider_http_failures_timeouts_and_oversized_bodies_fail_closed() {
    for (status, oversized, delay) in [
        (StatusCode::INTERNAL_SERVER_ERROR, false, Duration::ZERO),
        (StatusCode::OK, true, Duration::ZERO),
        (StatusCode::OK, false, Duration::from_millis(250)),
    ] {
        // JSON whitespace keeps each response valid even when it exceeds the transport cap.
        let padding = if oversized {
            " ".repeat(65_537)
        } else {
            String::new()
        };
        let (endpoint, handle) = server(
            status,
            format!("{}{}", json!({"results":[]}), padding),
            delay,
        )
        .await;
        let search = HttpsWebSearchProvider::with_test_transport(
            &endpoint,
            "test-secret-token",
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(search.search("query", 5).await.is_err());
        handle.abort();
        let (endpoint, handle) = server(
            status,
            format!("{}{}", model_reply("answer", "stop"), padding),
            delay,
        )
        .await;
        let model = AzureOpenAiModelProvider::with_test_transport(
            Arc::new(Credential),
            &endpoint,
            "reason",
            "fast",
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(model.invoke(&request()).await.is_err());
        handle.abort();
    }
}

#[test]
fn production_configuration_is_off_by_default_and_rejects_insecure_urls() {
    let providers = providers_from_lookup(|_| None).unwrap();
    assert!(providers.model.is_none() && providers.search.is_none());
    assert!(HttpsWebSearchProvider::new("http://example.org/", "key").is_err());
    assert!(
        AzureOpenAiModelProvider::new(Arc::new(Credential), "http://example.org/", "a", "b")
            .is_err()
    );
    let vars: Value = json!({"WEB_SEARCH_PROVIDER_ENABLED":"true","WEB_SEARCH_ENDPOINT":"http://example.org","WEB_SEARCH_API_KEY":"key"});
    assert!(
        providers_from_lookup(|key| vars.get(key).and_then(Value::as_str).map(str::to_owned))
            .is_err()
    );
}

#[test]
fn azure_model_configuration_requires_valid_projected_identity() {
    let mut vars = json!({
        "GENERAL_MODEL_PROVIDER_ENABLED":"true",
        "GENERAL_MODEL_AUTH_MODE":"azure_workload_identity",
        "GENERAL_MODEL_ENDPOINT":"https://model.example.org",
        "GENERAL_MODEL_REASONING_DEPLOYMENT":"reason",
        "GENERAL_MODEL_FAST_DEPLOYMENT":"fast",
        "AZURE_CLIENT_ID":"11111111-1111-4111-8111-111111111111",
        "AZURE_TENANT_ID":"22222222-2222-4222-8222-222222222222",
        "AZURE_FEDERATED_TOKEN_FILE":"/var/run/secrets/azure/tokens/azure-identity-token"
    });
    let configure = |value: &Value| {
        providers_from_lookup(|key| value.get(key).and_then(Value::as_str).map(str::to_owned))
    };
    assert!(configure(&vars).unwrap().model.is_some());
    vars["AZURE_FEDERATED_TOKEN_FILE"] = json!("relative-token");
    assert!(configure(&vars).is_err());
    vars["AZURE_FEDERATED_TOKEN_FILE"] = json!("/token");
    vars["AZURE_TENANT_ID"] = json!("invalid");
    assert!(configure(&vars).is_err());
}

#[test]
fn spend_configuration_rejects_invalid_values() {
    use wasmagenthq_control_plane::providers::ProviderSpendLimits;
    let defaults = ProviderSpendLimits::from_lookup(|_| None).unwrap();
    assert!(!defaults.model_kill_switch && !defaults.search_kill_switch);
    assert_eq!(defaults.model_hourly_tokens, None);
    for (name, value) in [
        ("GENERAL_MODEL_KILL_SWITCH", "yes"),
        ("WEB_SEARCH_KILL_SWITCH", ""),
        ("GENERAL_MODEL_HOURLY_TOKEN_LIMIT", "-1"),
        ("WEB_SEARCH_HOURLY_CALL_LIMIT", "+1"),
        ("WEB_SEARCH_HOURLY_CALL_LIMIT", "18446744073709551616"),
    ] {
        assert!(
            ProviderSpendLimits::from_lookup(|key| (key == name).then(|| value.to_owned()))
                .is_err()
        );
    }
    let configured = ProviderSpendLimits::from_lookup(|key| match key {
        "GENERAL_MODEL_KILL_SWITCH" => Some("true".into()),
        "GENERAL_MODEL_HOURLY_TOKEN_LIMIT" => Some("100".into()),
        "WEB_SEARCH_HOURLY_CALL_LIMIT" => Some("0".into()),
        _ => None,
    })
    .unwrap();
    assert!(configured.model_kill_switch);
    assert_eq!(configured.model_hourly_tokens, Some(100));
    assert_eq!(configured.search_hourly_calls, None);
}

#[test]
fn tenant_spend_configuration_is_typed_and_validated() {
    use wasmagenthq_control_plane::providers::TenantSpendPolicy;
    let policies = TenantSpendPolicy::parse_json(
        r#"{"tenant-a":{"modelKillSwitch":true,"modelHourlyTokens":100,"searchHourlyCalls":10},"tenant-b":{"searchKillSwitch":true}}"#,
    )
    .unwrap();
    assert_eq!(policies.len(), 2);
    assert_eq!(policies[0].tenant_id, "tenant-a");
    assert!(policies[0].model_kill_switch);
    assert_eq!(policies[0].model_hourly_tokens, Some(100));
    assert_eq!(policies[0].search_hourly_calls, Some(10));
    assert!(policies[1].search_kill_switch);
    assert!(TenantSpendPolicy::parse_json(r#"{"Tenant A":{"modelKillSwitch":true}}"#).is_err());
}

#[tokio::test]
async fn compatible_model_sends_normalized_non_streaming_requests() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(post(
        move |uri: axum::http::Uri, headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
            let sender = sender.clone();
            async move {
                sender.send((uri, headers, body)).unwrap();
                axum::Json(serde_json::from_str::<Value>(&model_reply("answer", "stop")).unwrap())
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (base, profile, expected) in [
        ("", "reasoning", "org/reason:v1"),
        ("/", "reasoning", "org/reason:v1"),
        ("/v1", "fast", "fast-model"),
        ("/v1/", "default", "fast-model"),
    ] {
        let provider = OpenAiCompatibleModelProvider::with_test_transport(
            &format!("http://{address}{base}"),
            "test-secret-token",
            "org/reason:v1",
            "fast-model",
            Duration::from_secs(2),
        )
        .unwrap();
        let mut input = request();
        input.profile = profile.into();
        let output = provider.invoke(&input).await.unwrap();
        assert_eq!((output.text.as_str(), output.total_tokens), ("answer", 15));
        let (uri, headers, body) = receiver.recv().await.unwrap();
        assert_eq!(uri.path(), "/v1/chat/completions");
        assert_eq!(headers["authorization"], "Bearer test-secret-token");
        assert_eq!(body["model"], expected);
        assert_eq!(body["messages"][0]["content"], "hello");
        assert_eq!(body["max_tokens"], 32);
        assert_eq!(body["stream"], false);
        assert!(body.get("max_completion_tokens").is_none());
    }
    handle.abort();
}

#[tokio::test]
async fn compatible_model_rejects_api_key_leaks() {
    let (endpoint, handle) = server(
        StatusCode::OK,
        model_reply("test-secret-token", "stop"),
        Duration::ZERO,
    )
    .await;
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        &endpoint,
        "test-secret-token",
        "reason",
        "fast",
        Duration::from_secs(2),
    )
    .unwrap();
    let result = provider.invoke(&request()).await;
    assert!(result.is_err());
    let error = result.err().unwrap();
    assert!(matches!(
        error,
        ProviderError::InvalidResponse { total_tokens: 15 }
    ));
    assert_eq!(error.to_string(), "provider request failed");
    handle.abort();
}

#[tokio::test]
async fn compatible_model_rejects_redirects() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let redirected = calls.clone();
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/redirected")],
                )
            }),
        )
        .route(
            "/redirected",
            axum::routing::get(move || {
                let redirected = redirected.clone();
                async move {
                    redirected.fetch_add(1, Ordering::SeqCst);
                    model_reply("answer", "stop")
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        &format!("http://{address}"),
        "test-secret-token",
        "reason",
        "fast",
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(provider.invoke(&request()).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    handle.abort();
}

#[tokio::test]
async fn compatible_model_rejects_bad_usage_and_transport_failures() {
    for (body, expected) in [
            (json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":9}}).to_string(), Some((false, 15))),
            (json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":33,"total_tokens":45}}).to_string(), Some((true, 45))),
            (json!({"choices":[],"usage":{"prompt_tokens":0,"completion_tokens":3,"total_tokens":3}}).to_string(), Some((false, 3))),
            (json!({"usage":{"completion_tokens":500}}).to_string(), Some((true, 500))),
            (json!({"usage":{"completion_tokens":500,"total_tokens":10}}).to_string(), Some((true, 500))),
            (json!({"usage":{"completion_tokens":500,"total_tokens":600}}).to_string(), Some((true, 600))),
            (json!({"usage":{"prompt_tokens":5000}}).to_string(), Some((false, 5000))),
            (json!({"usage":{"prompt_tokens":5000,"total_tokens":10}}).to_string(), Some((false, 5000))),
            (json!({"usage":{"completion_tokens":3}}).to_string(), Some((false, 3))),
            (json!({"usage":{"prompt_tokens":u64::MAX,"completion_tokens":1}}).to_string(), Some((false, u64::MAX))),
            (format!("{}{}", model_reply("answer", "stop"), " ".repeat(65_537)), None),
        ] {
            let (endpoint, handle) = server(StatusCode::OK, body, Duration::ZERO).await;
            let provider = OpenAiCompatibleModelProvider::with_test_transport(
                &endpoint, "test-secret-token", "reason", "fast", Duration::from_secs(2),
            ).unwrap();
            let error = provider.invoke(&request()).await.err().unwrap();
            match (error, expected) {
                (ProviderError::UsageExceeded { total_tokens }, Some((true, expected))) |
                (ProviderError::InvalidResponse { total_tokens }, Some((false, expected))) => assert_eq!(total_tokens, expected),
                (ProviderError::Failed, None) => {},
                _ => panic!("unexpected provider error"),
            }
            handle.abort();
        }
    let (endpoint, handle) = server(
        StatusCode::OK,
        model_reply("answer", "stop"),
        Duration::from_millis(250),
    )
    .await;
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        &endpoint,
        "test-secret-token",
        "reason",
        "fast",
        Duration::from_millis(30),
    )
    .unwrap();
    assert!(provider.invoke(&request()).await.is_err());
    handle.abort();
}

#[test]
fn compatible_configuration_fails_closed_and_does_not_require_azure() {
    assert!(
        OpenAiCompatibleModelProvider::with_test_transport(
            "http://127.0.0.1:80",
            "key",
            "reason",
            "fast",
            Duration::from_secs(1),
        )
        .is_ok()
    );
    for endpoint in ["http://127.0.0.1", "http://127.1:80"] {
        assert!(
            OpenAiCompatibleModelProvider::with_test_transport(
                endpoint,
                "key",
                "reason",
                "fast",
                Duration::from_secs(1),
            )
            .is_err()
        );
    }
    for endpoint in [
        "http://example.org",
        "https://example.org:444",
        "https://u@example.org",
        "https://@example.org",
        "https://example.org/v2",
        "https://example.org/a/../v1",
        "https://example.org\\a\\..\\v1",
        "https://example.org\\v1",
        "https://example.org/%2e%2e/v1",
        "https://example.org/v1?x=y",
        "https://example.org/#x",
        " https://example.org",
        "https://example.org ",
        "https://exam\tple.org/v1",
        "https://example.org/\n",
        "https://example.org/\0",
        "https://example.org/\x7f",
    ] {
        assert!(
            OpenAiCompatibleModelProvider::new(endpoint, "key", "model", "fast").is_err(),
            "{endpoint}"
        );
    }
    for model in ["", "a b", "../foo", "a?b", "a#b", &"a".repeat(129)] {
        assert!(
            OpenAiCompatibleModelProvider::new("https://example.org", "key", model, "fast")
                .is_err(),
            "{model}"
        );
    }
    for key in ["", "abc def", "abc\n", &"x".repeat(513)] {
        assert!(
            OpenAiCompatibleModelProvider::new("https://example.org", key, "reason", "fast")
                .is_err()
        );
    }
    let mut vars = json!({"GENERAL_MODEL_PROVIDER_ENABLED":"true", "GENERAL_MODEL_AUTH_MODE":"openai_compatible",
            "GENERAL_MODEL_ENDPOINT":"https://model.example.org/v1", "GENERAL_MODEL_API_KEY":"secret",
            "GENERAL_MODEL_REASONING_MODEL":"org/reason:v1", "GENERAL_MODEL_FAST_MODEL":"fast"});
    let configure = |vars: &Value| {
        providers_from_lookup(|key| vars.get(key).and_then(Value::as_str).map(str::to_owned))
    };
    assert!(configure(&vars).unwrap().model.is_some());
    vars["GENERAL_MODEL_AUTH_MODE"] = json!("invalid");
    assert!(configure(&vars).is_err());
    vars["GENERAL_MODEL_AUTH_MODE"] = json!("azure_workload_identity");
    assert!(configure(&vars).is_err());
    vars["GENERAL_MODEL_AUTH_MODE"] = json!("openai_compatible");
    vars.as_object_mut()
        .unwrap()
        .remove("GENERAL_MODEL_API_KEY");
    assert!(configure(&vars).is_err());
}

#[tokio::test]
async fn compatible_model_rejects_invalid_requests() {
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        "http://127.0.0.1:1",
        "secret",
        "reason",
        "fast",
        Duration::from_secs(1),
    )
    .unwrap();
    for (profile, role, content) in [
        ("other", "user", "hello"),
        ("fast", "tool", "hello"),
        ("fast", "user", "  "),
    ] {
        let mut input = request();
        input.profile = profile.into();
        input.messages[0].role = role.into();
        input.messages[0].content = content.into();
        assert!(matches!(
            provider.invoke(&input).await,
            Err(ProviderError::Failed)
        ));
    }
}
