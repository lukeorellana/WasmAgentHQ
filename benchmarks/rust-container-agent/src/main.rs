use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{StatusCode, header},
    response::Response,
    routing::any,
};
use std::{env, error::Error, sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::LocalSet,
};
use wasmagenthq_agent::{
    CapabilityGateway, CoreRequest, GatewayResponse, bearer_token, gateway_endpoint, handle,
};

const BODY_LIMIT: usize = 65_536;
const MAX_IN_FLIGHT: usize = 64;

fn gateway_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

#[derive(Clone)]
struct Gateway {
    base_url: String,
    client: reqwest::Client,
}

#[async_trait(?Send)]
impl CapabilityGateway for Gateway {
    async fn post(&self, path: &str, token: &str, body: &[u8]) -> Result<GatewayResponse, String> {
        let endpoint = gateway_endpoint(&self.base_url, path).map_err(str::to_owned)?;
        let mut response = self
            .client
            .post(endpoint)
            .bearer_auth(token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .send()
            .await
            .map_err(|_| "capability gateway request failed".to_owned())?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "capability gateway response failed".to_owned())?
        {
            if chunk.len() > BODY_LIMIT - body.len() {
                return Err("capability gateway response exceeds body limit".to_owned());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(GatewayResponse { status, body })
    }
}

type Work = (
    CoreRequest,
    oneshot::Sender<wasmagenthq_agent::CoreResponse>,
);

fn app(gateway: Gateway) -> Router {
    let (sender, mut receiver) = mpsc::channel::<Work>(128);
    tokio::task::spawn_local(async move {
        let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
        while let Some((request, sender)) = receiver.recv().await {
            let permit = permits
                .clone()
                .acquire_owned()
                .await
                .expect("semaphore open");
            let gateway = gateway.clone();
            tokio::task::spawn_local(async move {
                let _permit = permit;
                let _ = sender.send(handle(request, &gateway).await);
            });
        }
    });
    Router::new().fallback(any(dispatch)).with_state(sender)
}

async fn dispatch(State(worker): State<mpsc::Sender<Work>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = if parts.method == "POST" && parts.uri.path() == "/" {
        "/v1/invoke"
    } else {
        parts.uri.path()
    };
    let authorization = bearer_token(
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
    );
    let body = if parts.method == "POST" && path == "/v1/invoke" {
        match to_bytes(body, BODY_LIMIT).await {
            Ok(body) => body.to_vec(),
            Err(error) => {
                let mut source: Option<&(dyn Error + 'static)> = Some(&error);
                while let Some(current) = source {
                    if current.is::<http_body_util::LengthLimitError>() {
                        return Response::builder()
                            .status(StatusCode::PAYLOAD_TOO_LARGE)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(
                                r#"{"errorCode":"body_too_large","error":"request body exceeds 65536 bytes"}"#,
                            ))
                            .expect("valid response");
                    }
                    source = current.source();
                }
                return Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Body::from("Bad Request"))
                    .expect("valid response");
            }
        }
    } else {
        Vec::new()
    };
    let request =
        CoreRequest::new(parts.method.to_string(), path, body).with_authorization(authorization);
    let (sender, receiver) = oneshot::channel();
    let response = match worker.send((request, sender)).await {
        Ok(()) => receiver.await.ok(),
        Err(_) => None,
    };
    match response {
        Some(response) => Response::builder()
            .status(response.status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(response.body))
            .expect("valid core response"),
        None => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("agent handler failed"))
            .expect("valid response"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let address = env::var("LISTEN_ADDRESS").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let base_url = env::var("GATEWAY_URL").unwrap_or_else(|_| "http://127.0.0.1:8081".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let gateway = Gateway {
        base_url,
        client: gateway_client()?,
    };
    LocalSet::new()
        .run_until(async { axum::serve(listener, app(gateway)).await })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;
    use wasmagenthq_protocol::InvocationOutcome;

    fn gateway() -> Gateway {
        Gateway {
            base_url: "http://127.0.0.1:1".into(),
            client: gateway_client().unwrap(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_contract_matches_shared_core() {
        LocalSet::new()
            .run_until(async {
                let invocation = json!({
                    "taskId": "task-1", "agentName": "coordinator", "attempt": 1,
                    "objective": "research",
                    "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}}
                });
                let body = serde_json::to_vec(&invocation).unwrap();
                let expected = handle(
                    CoreRequest::new("POST", "/v1/invoke", body.clone()),
                    &gateway(),
                )
                .await;
                for path in ["/v1/invoke", "/"] {
                    let response = app(gateway())
                        .oneshot(
                            Request::post(path)
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Body::from(body.clone()))
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), expected.status);
                    let received = to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
                    assert_eq!(
                        serde_json::from_slice::<Value>(&received).unwrap(),
                        serde_json::from_slice::<Value>(&expected.body).unwrap()
                    );
                    assert_eq!(
                        serde_json::from_slice::<Value>(&received).unwrap()["status"],
                        "waiting"
                    );
                    assert!(matches!(
                        serde_json::from_slice::<InvocationOutcome>(&received).unwrap(),
                        InvocationOutcome::Waiting { .. }
                    ));
                }
                for (method, path, body) in [
                    ("GET", "/healthz", ""),
                    ("GET", "/v1/invoke", ""),
                    ("POST", "/v1/invoke", "{}"),
                    ("GET", "/missing", ""),
                ] {
                    let expected = handle(
                        CoreRequest::new(method, path, body.as_bytes().to_vec()),
                        &gateway(),
                    )
                    .await;
                    let response = app(gateway())
                        .oneshot(
                            Request::builder()
                                .method(method)
                                .uri(path)
                                .body(Body::from(body))
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), expected.status);
                    assert_eq!(
                        to_bytes(response.into_body(), BODY_LIMIT).await.unwrap(),
                        expected.body
                    );
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tcp_server_dispatches_from_axum_connection_tasks() {
        LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let router = app(gateway());
                let server = tokio::spawn(async move {
                    axum::serve(listener, router).await.unwrap();
                });
                let client = reqwest::Client::new();
                let response = client
                    .get(format!("http://{address}/healthz"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                assert_eq!(response.text().await.unwrap(), r#"{"status":"ok"}"#);
                let response = client
                    .post(format!("http://{address}/v1/invoke"))
                    .body("{}")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 400);
                server.abort();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_body_limit_and_read_errors_are_distinguished() {
        LocalSet::new()
            .run_until(async {
                for (length, expected) in [
                    (BODY_LIMIT, StatusCode::BAD_REQUEST),
                    (BODY_LIMIT + 1, StatusCode::PAYLOAD_TOO_LARGE),
                ] {
                    let response = app(gateway())
                        .oneshot(
                            Request::post("/v1/invoke")
                                .body(Body::from(vec![b'x'; length]))
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), expected);
                    if length > BODY_LIMIT {
                        let body = to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
                        assert_eq!(
                            serde_json::from_slice::<Value>(&body).unwrap()["errorCode"],
                            "body_too_large"
                        );
                    }
                }
                let broken = futures_util::stream::iter([Err::<Vec<u8>, _>(
                    std::io::Error::other("broken request stream"),
                )]);
                let response = app(gateway())
                    .oneshot(
                        Request::post("/v1/invoke")
                            .body(Body::from_stream(broken))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_limits_streamed_responses_and_does_not_follow_redirects() {
        LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let router = Router::new().fallback(any(|request: Request<Body>| async move {
                    if request.uri().path().ends_with("/redirect") {
                        return Response::builder()
                            .status(StatusCode::FOUND)
                            .header(header::LOCATION, "http://127.0.0.1:1/")
                            .body(Body::empty())
                            .unwrap();
                    }
                    let extra = usize::from(request.uri().path().ends_with("/oversized"));
                    let chunks = futures_util::stream::iter([
                        Ok::<_, std::io::Error>(vec![b'a'; BODY_LIMIT / 2]),
                        Ok(vec![b'b'; BODY_LIMIT / 2 + extra]),
                    ]);
                    Response::new(Body::from_stream(chunks))
                }));
                let server = tokio::spawn(async move {
                    axum::serve(listener, router).await.unwrap();
                });
                let gateway = Gateway {
                    base_url: format!("http://{address}"),
                    client: gateway_client().unwrap(),
                };
                let response = gateway
                    .post("/v1/capabilities/exact", "token", b"{}")
                    .await
                    .unwrap();
                assert_eq!(response.body.len(), BODY_LIMIT);
                assert_eq!(
                    gateway
                        .post("/v1/capabilities/oversized", "token", b"{}")
                        .await
                        .err()
                        .unwrap(),
                    "capability gateway response exceeds body limit"
                );
                let response = gateway
                    .post("/v1/capabilities/redirect", "token", b"{}")
                    .await
                    .unwrap();
                assert_eq!(response.status, StatusCode::FOUND.as_u16());
                server.abort();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handler_concurrency_is_bounded() {
        LocalSet::new()
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let started = Arc::new(AtomicUsize::new(0));
                let release = Arc::new(Semaphore::new(0));
                let router = Router::new().fallback(any({
                    let started = started.clone();
                    let release = release.clone();
                    move || {
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            started.fetch_add(1, Ordering::SeqCst);
                            release.acquire().await.unwrap().forget();
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    }
                }));
                let server = tokio::spawn(async move {
                    axum::serve(listener, router).await.unwrap();
                });
                let router = app(Gateway {
                    base_url: format!("http://{address}"),
                    client: gateway_client().unwrap(),
                });
                let body = serde_json::to_vec(&json!({
                    "taskId": "task-1", "agentName": "researcher", "attempt": 1,
                    "objective": "research",
                    "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}}
                }))
                .unwrap();
                let mut tasks = Vec::new();
                for _ in 0..=MAX_IN_FLIGHT {
                    let router = router.clone();
                    let body = body.clone();
                    tasks.push(tokio::task::spawn_local(async move {
                        router
                            .oneshot(
                                Request::post("/v1/invoke")
                                    .header(header::AUTHORIZATION, "Bearer token")
                                    .body(Body::from(body))
                                    .unwrap(),
                            )
                            .await
                            .unwrap()
                    }));
                }
                let wait_for = |count| {
                    let started = &started;
                    async move {
                        while started.load(Ordering::SeqCst) < count {
                            tokio::task::yield_now().await;
                        }
                    }
                };
                tokio::time::timeout(Duration::from_secs(5), wait_for(MAX_IN_FLIGHT))
                    .await
                    .unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), wait_for(MAX_IN_FLIGHT + 1))
                        .await
                        .is_err()
                );
                release.add_permits(1);
                tokio::time::timeout(Duration::from_secs(5), wait_for(MAX_IN_FLIGHT + 1))
                    .await
                    .unwrap();
                for task in tasks {
                    task.abort();
                }
                server.abort();
            })
            .await;
    }
}
