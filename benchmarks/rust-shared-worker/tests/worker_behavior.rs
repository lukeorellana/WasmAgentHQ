use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode, header},
    routing::post,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wasmagenthq_protocol::{Checkpoint, Invocation, InvocationOutcome};
use wasmagenthq_rust_shared_worker::{WorkerConfig, build_router};

async fn start_stub_gateway() -> String {
    let app = Router::new().route(
        "/v1/capabilities/model.invoke",
        post(|headers: axum::http::HeaderMap| async move {
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if auth != "Bearer cap-token-123" {
                return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"})));
            }
            (
                StatusCode::OK,
                Json(json!({"result": {"text": "stub-answer", "tokenEcho": "cap-token-123"}})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn lifecycle_auth_and_protocol_parity() {
    let gateway_url = start_stub_gateway().await;
    let app = build_router(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        max_concurrency: 8,
    })
    .unwrap();

    // Healthz reports backend and 0 registered agents.
    let resp = app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["backend"], "rust_shared");
    assert_eq!(body["registeredAgents"], 0);

    // Unauthenticated registration is rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"agentId":"coordinator"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Register coordinator and researcher.
    for id in ["coordinator", "researcher"] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/agents")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(r#"{{"agentId":"{id}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    // Coordinator delegates cleanly without gateway calls.
    let coord_inv = Invocation {
        task_id: "task-1".into(),
        agent_name: "coordinator".into(),
        attempt: 1,
        objective: "benchmark parity".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&coord_inv).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let outcome: InvocationOutcome = serde_json::from_value(body_json(resp).await).unwrap();
    assert!(matches!(outcome, InvocationOutcome::Waiting { .. }));

    // Researcher invokes Capability Gateway and redacts capability token from result.
    let res_inv = Invocation {
        task_id: "task-2".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "call model".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header(header::AUTHORIZATION, "Bearer cap-token-123")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&res_inv).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let outcome: InvocationOutcome = serde_json::from_value(body_json(resp).await).unwrap();
    match outcome {
        InvocationOutcome::Complete { result, .. } => {
            assert_eq!(result["text"], "stub-answer");
            assert_eq!(result["tokenEcho"], "[REDACTED]");
        }
        other => panic!("expected Complete, got {other:?}"),
    }

    // Delete researcher; subsequent invocation returns 404.
    let resp = app
        .clone()
        .oneshot(
            Request::delete("/v1/agents/researcher")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header(header::AUTHORIZATION, "Bearer cap-token-123")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&res_inv).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_invocations_and_logical_agent_header_routing() {
    let gateway_url = start_stub_gateway().await;
    let app = build_router(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        max_concurrency: 16,
    })
    .unwrap();

    // Register 50 distinct logical agent IDs and invoke them concurrently.
    for i in 0..50 {
        let id = format!("logical-agent-{i}");
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/agents")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(r#"{{"agentId":"{id}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    let mut handles = Vec::new();
    for i in 0..50 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            let inv = Invocation {
                task_id: format!("task-{i}"),
                agent_name: "coordinator".into(),
                attempt: 1,
                objective: "concurrent".into(),
                checkpoint: Checkpoint::default(),
                child_result: None,
            };
            let resp = app
                .oneshot(
                    Request::post("/v1/invoke")
                        .header("x-wasmagent-id", format!("logical-agent-{i}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(serde_json::to_vec(&inv).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
}
