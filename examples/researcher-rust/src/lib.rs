use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wasmagenthq_protocol::{
    Checkpoint, Invocation, InvocationOutcome, ModelInvokeRequest, ModelInvokeResponse,
    ModelMessage, SearchResultItem, WebSearchRequest,
};

const BODY_LIMIT: usize = 65_536;
const RESPONSE_LIMIT: usize = 32_768;

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, PartialEq, Eq)]
enum BodyError {
    TooLarge,
    Read,
}

#[cfg(any(target_arch = "wasm32", test))]
fn content_length_exceeds_limit(values: &[Vec<u8>], limit: usize) -> bool {
    values.iter().any(|value| {
        value.is_empty()
            || value.iter().any(|byte| !byte.is_ascii_digit())
            || std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .is_none_or(|length| length > limit)
    })
}

#[cfg(any(target_arch = "wasm32", test))]
async fn read_bounded<E>(
    stream: impl futures::Stream<Item = Result<Vec<u8>, E>>,
    limit: usize,
) -> Result<Vec<u8>, BodyError> {
    use futures::StreamExt;
    futures::pin_mut!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyError::Read)?;
        if chunk.len() > limit - body.len() {
            return Err(BodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

#[async_trait(?Send)]
pub trait Gateway {
    async fn post(&self, path: &str, token: &str, body: &[u8]) -> Result<Response, ()>;
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Vec<SearchResultItem>,
}

fn response(status: u16, body: Value) -> Response {
    Response {
        status,
        body: serde_json::to_vec(&body).expect("JSON value serializes"),
    }
}

fn failed(invocation: &Invocation, code: &str) -> Response {
    let outcome = InvocationOutcome::Failed {
        checkpoint: next_checkpoint(invocation, "failed"),
        error_code: code.into(),
        error: "capability request failed".into(),
    };
    response(
        200,
        serde_json::to_value(outcome).expect("outcome serializes"),
    )
}

fn next_checkpoint(invocation: &Invocation, phase: &str) -> Checkpoint {
    Checkpoint {
        revision: invocation.checkpoint.revision + 1,
        schema_version: invocation.checkpoint.schema_version.clone(),
        state: json!({"phase": phase}),
    }
}

fn redact(value: &mut Value, token: &str) {
    match value {
        Value::String(value) => *value = value.replace(token, "[REDACTED]"),
        Value::Array(values) => values.iter_mut().for_each(|value| redact(value, token)),
        Value::Object(values) => {
            let original = std::mem::take(values);
            for (key, mut value) in original {
                redact(&mut value, token);
                values.insert(key.replace(token, "[REDACTED]"), value);
            }
        }
        _ => {}
    }
}

pub async fn handle(
    method: &str,
    path: &str,
    body: &[u8],
    authorization: Option<&str>,
    gateway: &impl Gateway,
) -> Response {
    if method == "GET" && path == "/healthz" {
        return response(200, json!({"status":"ok"}));
    }
    if path != "/v1/invoke" {
        return response(404, json!({"error":"not found"}));
    }
    if method != "POST" {
        return response(405, json!({"error":"POST required"}));
    }
    if body.len() > BODY_LIMIT {
        return response(413, json!({"error":"request too large"}));
    }
    let Ok(invocation) = serde_json::from_slice::<Invocation>(body) else {
        return response(400, json!({"error":"invalid invocation"}));
    };
    if invocation.agent_name != "researcher"
        || invocation.task_id.len() > 128
        || !invocation
            .task_id
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !invocation
            .task_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
        || invocation.objective.trim().is_empty()
        || invocation.objective.chars().count() > 512
        || invocation.objective.chars().any(char::is_control)
        || invocation.checkpoint.revision < 0
        || invocation.checkpoint.revision == i64::MAX
        || serde_json::to_vec(&invocation.checkpoint.state)
            .expect("JSON value serializes")
            .len()
            > 16_384
    {
        return response(400, json!({"error":"invalid invocation"}));
    }
    let Some(token) = authorization
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| !value.is_empty())
    else {
        return failed(&invocation, "missing_capability_token");
    };
    if invocation.objective.contains(token) || invocation.task_id.contains(token) {
        return failed(&invocation, "invalid_request");
    }
    let search = WebSearchRequest {
        query: invocation.objective.clone(),
        idempotency_key: Some(format!("{}:web.search:research", invocation.task_id)),
        max_results: Some(5),
    };
    let search = gateway
        .post(
            "/v1/capabilities/web.search",
            token,
            &serde_json::to_vec(&search).expect("search serializes"),
        )
        .await;
    let search = match search {
        Ok(result) if result.status == 403 => return failed(&invocation, "capability_denied"),
        Ok(result) if result.status == 200 && result.body.len() <= RESPONSE_LIMIT => result,
        _ => return failed(&invocation, "capability_gateway_error"),
    };
    let Ok(search) = serde_json::from_slice::<SearchResponse>(&search.body) else {
        return failed(&invocation, "capability_gateway_error");
    };
    let sources = search
        .results
        .iter()
        .enumerate()
        .map(|(index, item)| {
            format!(
                "[{}] {} {}: {}",
                index + 1,
                item.title,
                item.url,
                item.snippet
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(token, "[REDACTED]");
    let model = ModelInvokeRequest {
        idempotency_key: format!("{}:model.invoke:research", invocation.task_id),
        profile: "reasoning".into(),
        messages: vec![ModelMessage {
            role: "user".into(),
            content: format!("{}\n\nSources:\n{sources}", invocation.objective),
        }],
        max_output_tokens: 1024,
    };
    let model = gateway
        .post(
            "/v1/capabilities/model.invoke",
            token,
            &serde_json::to_vec(&model).expect("model request serializes"),
        )
        .await;
    let model = match model {
        Ok(result) if result.status == 403 => return failed(&invocation, "capability_denied"),
        Ok(result) if result.status == 200 && result.body.len() <= RESPONSE_LIMIT => result,
        _ => return failed(&invocation, "capability_gateway_error"),
    };
    let Ok(model) = serde_json::from_slice::<ModelInvokeResponse>(&model.body) else {
        return failed(&invocation, "capability_gateway_error");
    };
    let Some(answer) = model.result.get("text").and_then(Value::as_str) else {
        return failed(&invocation, "capability_gateway_error");
    };
    let mut result = json!({"answer":answer, "citations":search.results});
    redact(&mut result, token);
    if serde_json::to_vec(&result)
        .expect("JSON value serializes")
        .len()
        > RESPONSE_LIMIT
    {
        return failed(&invocation, "capability_gateway_error");
    }
    let outcome = InvocationOutcome::Complete {
        checkpoint: next_checkpoint(&invocation, "complete"),
        result,
    };
    response(
        200,
        serde_json::to_value(outcome).expect("outcome serializes"),
    )
}

#[cfg(target_arch = "wasm32")]
struct SpinGateway(String);

#[cfg(target_arch = "wasm32")]
#[async_trait(?Send)]
impl Gateway for SpinGateway {
    async fn post(&self, path: &str, token: &str, body: &[u8]) -> Result<Response, ()> {
        use spin_sdk::http::{IncomingResponse, Request};
        let request = Request::post(
            format!("{}{path}", self.0.trim_end_matches('/')),
            body.to_vec(),
        )
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .build();
        let result: IncomingResponse = spin_sdk::http::send(request).await.map_err(|_| ())?;
        let status = result.status();
        if content_length_exceeds_limit(&result.headers().get("content-length"), RESPONSE_LIMIT) {
            return Err(());
        }
        if status != 200 {
            return Ok(Response {
                status,
                body: Vec::new(),
            });
        }
        let body = read_bounded(result.take_body_stream(), RESPONSE_LIMIT)
            .await
            .map_err(|_| ())?;
        Ok(Response { status, body })
    }
}

#[cfg(target_arch = "wasm32")]
#[spin_sdk::http_component]
async fn spin_handler(
    request: spin_sdk::http::IncomingRequest,
) -> anyhow::Result<impl spin_sdk::http::IntoResponse> {
    let gateway = SpinGateway(spin_sdk::variables::get("gateway_url")?);
    let method = request.method().to_string();
    let path_and_query = request.path_with_query().unwrap_or_default();
    let path = path_and_query.split('?').next().unwrap_or_default();
    let headers = request.headers();
    let authorization = headers
        .get("authorization")
        .into_iter()
        .next()
        .and_then(|value| String::from_utf8(value).ok());
    let too_large = content_length_exceeds_limit(&headers.get("content-length"), BODY_LIMIT);
    drop(headers);
    let result = if method != "POST" || path != "/v1/invoke" {
        handle(&method, path, &[], authorization.as_deref(), &gateway).await
    } else if too_large {
        response(413, json!({"error":"request too large"}))
    } else {
        match read_bounded(request.into_body_stream(), BODY_LIMIT).await {
            Ok(body) => handle(&method, path, &body, authorization.as_deref(), &gateway).await,
            Err(BodyError::TooLarge) => response(413, json!({"error":"request too large"})),
            Err(BodyError::Read) => response(400, json!({"error":"invalid invocation"})),
        }
    };
    Ok(spin_sdk::http::Response::builder()
        .status(result.status)
        .header("content-type", "application/json")
        .body(result.body)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use std::cell::RefCell;

    #[test]
    fn bounded_body_accepts_limit_and_stops_on_overflow_or_read_error() {
        use futures::{StreamExt, stream};
        for limit in [BODY_LIMIT, RESPONSE_LIMIT] {
            let chunks = vec![Ok::<_, ()>(vec![1; limit - 1]), Ok(vec![2])];
            assert_eq!(
                block_on(read_bounded(stream::iter(chunks), limit))
                    .unwrap()
                    .len(),
                limit
            );

            let calls = RefCell::new(0);
            let chunks = stream::iter(vec![Ok::<_, ()>(vec![1; limit]), Ok(vec![2]), Ok(vec![3])])
                .inspect(|_| *calls.borrow_mut() += 1);
            assert_eq!(
                block_on(read_bounded(chunks, limit)),
                Err(BodyError::TooLarge)
            );
            assert_eq!(*calls.borrow(), 2);
            assert_eq!(
                block_on(read_bounded(
                    stream::iter(vec![Err::<Vec<u8>, _>(())]),
                    limit
                )),
                Err(BodyError::Read)
            );
        }
    }

    #[test]
    fn content_length_checks_limits_and_invalid_values() {
        for limit in [BODY_LIMIT, RESPONSE_LIMIT] {
            assert!(!content_length_exceeds_limit(&[], limit));
            assert!(!content_length_exceeds_limit(
                &[limit.to_string().into_bytes()],
                limit
            ));
            assert!(content_length_exceeds_limit(
                &[(limit + 1).to_string().into_bytes()],
                limit
            ));
            assert!(content_length_exceeds_limit(
                &[b"999999999999999999999999999999".to_vec()],
                limit
            ));
            assert!(content_length_exceeds_limit(&[b"invalid".to_vec()], limit));
        }
    }

    struct Fixture {
        denied: Option<&'static str>,
        calls: RefCell<Vec<(String, String, Value)>>,
    }

    #[async_trait(?Send)]
    impl Gateway for Fixture {
        async fn post(&self, path: &str, token: &str, body: &[u8]) -> Result<Response, ()> {
            self.calls.borrow_mut().push((
                path.into(),
                token.into(),
                serde_json::from_slice(body).unwrap(),
            ));
            if self.denied == Some(path) {
                return Ok(response(403, json!({"error":"capability_denied"})));
            }
            Ok(if path.ends_with("web.search") {
                response(
                    200,
                    json!({"results":[{"title":"WebAssembly","url":"https://example.test","snippet":"lead"}]}),
                )
            } else {
                response(200, json!({"result":{"text":"Answer [1]"}}))
            })
        }
    }

    fn invocation(question: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "taskId":"task-1","agentName":"researcher","attempt":1,"objective":question,
            "checkpoint":{"revision":0,"schemaVersion":"v1","state":{}}
        }))
        .unwrap()
    }

    fn fixture(denied: Option<&'static str>) -> Fixture {
        Fixture {
            denied,
            calls: RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn research_wire_contract_and_token_is_header_only() {
        let gateway = fixture(None);
        let result = block_on(handle(
            "POST",
            "/v1/invoke",
            &invocation("What is Wasm?"),
            Some("Bearer task-secret"),
            &gateway,
        ));
        let outcome: InvocationOutcome = serde_json::from_slice(&result.body).unwrap();
        let InvocationOutcome::Complete { checkpoint, result } = outcome else {
            panic!("expected completion")
        };
        assert_eq!(checkpoint.revision, 1);
        assert_eq!(result["answer"], "Answer [1]");
        assert_eq!(result["citations"][0]["title"], "WebAssembly");
        let calls = gateway.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "/v1/capabilities/web.search");
        assert_eq!(calls[1].0, "/v1/capabilities/model.invoke");
        assert!(
            calls.iter().all(|(_, token, body)| token == "task-secret"
                && !body.to_string().contains("task-secret"))
        );
        assert!(!result.to_string().contains("task-secret"));
    }

    #[test]
    fn empty_question_is_rejected() {
        let gateway = fixture(None);
        let result = block_on(handle(
            "POST",
            "/v1/invoke",
            &invocation("  "),
            Some("Bearer token"),
            &gateway,
        ));
        assert_eq!(result.status, 400);
        assert!(gateway.calls.borrow().is_empty());
    }

    #[test]
    fn denied_capability_fails_closed() {
        for path in [
            "/v1/capabilities/web.search",
            "/v1/capabilities/model.invoke",
        ] {
            let gateway = fixture(Some(path));
            let result = block_on(handle(
                "POST",
                "/v1/invoke",
                &invocation("What is Wasm?"),
                Some("Bearer token"),
                &gateway,
            ));
            assert!(
                matches!(serde_json::from_slice::<InvocationOutcome>(&result.body).unwrap(), InvocationOutcome::Failed { error_code, .. } if error_code == "capability_denied")
            );
        }
    }

    #[test]
    fn token_echoes_are_redacted_before_model_and_result() {
        struct Echo;
        #[async_trait(?Send)]
        impl Gateway for Echo {
            async fn post(&self, path: &str, _: &str, body: &[u8]) -> Result<Response, ()> {
                if path.ends_with("web.search") {
                    Ok(response(
                        200,
                        json!({"results":[{"title":"task-secret","url":"https://example.test","snippet":"lead"}]}),
                    ))
                } else {
                    assert!(!String::from_utf8_lossy(body).contains("task-secret"));
                    Ok(response(200, json!({"result":{"text":"task-secret"}})))
                }
            }
        }
        let result = block_on(handle(
            "POST",
            "/v1/invoke",
            &invocation("What is Wasm?"),
            Some("Bearer task-secret"),
            &Echo,
        ));
        let outcome: Value = serde_json::from_slice(&result.body).unwrap();
        assert_eq!(outcome["status"], "complete");
        assert!(!outcome.to_string().contains("task-secret"));
    }
}
