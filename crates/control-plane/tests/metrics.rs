use std::sync::Arc;

use async_trait::async_trait;
use axum::{body::Body, http::Request};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use wasmagenthq_control_plane::gateway::{GatewayState, OperationJournal, gateway_router};
use wasmagenthq_control_plane::journal::JournalError;
use wasmagenthq_control_plane::metrics::{
    ControlPlaneMetrics, InvocationStatus, TaskOutcome, metrics_router,
};
use wasmagenthq_control_plane::postgres::OperationReservation;
use wasmagenthq_control_plane::token::{TaskIdentity, TaskTokenSigner};

struct ExpiredLease;

#[async_trait]
impl OperationJournal for ExpiredLease {
    async fn validate_attempt(&self, _: Uuid, _: i64) -> anyhow::Result<()> {
        Err(JournalError::LeaseExpired.into())
    }

    async fn reserve(
        &self,
        _: Uuid,
        _: i64,
        _: &str,
        _: &str,
        _: &Value,
    ) -> anyhow::Result<OperationReservation> {
        Err(JournalError::LeaseExpired.into())
    }

    async fn reserve_search(
        &self,
        _: Uuid,
        _: i64,
        _: &str,
        _: &str,
        _: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        Err(JournalError::LeaseExpired.into())
    }

    async fn complete(&self, _: Uuid, _: i64, _: &str, _: &Value) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn fail(&self, _: Uuid, _: i64, _: &str, _: &Value) -> anyhow::Result<()> {
        unreachable!()
    }
}

fn signer() -> TaskTokenSigner {
    TaskTokenSigner::new(
        b"metrics-test-secret-at-least-thirty-two-bytes",
        "gateway",
        Duration::minutes(5),
    )
}

#[tokio::test]
async fn capability_denials_are_observed_without_exposing_credentials() {
    let metrics = Arc::new(ControlPlaneMetrics::default());
    let state = GatewayState::with_operation_journal(signer(), Arc::new(ExpiredLease))
        .with_metrics(metrics.clone());
    let app = gateway_router(state);
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: "7d376ec1-b4ed-46f8-9326-713f6526e22d".into(),
                agent_name: "researcher".into(),
                image_digest: "sha256:digest".into(),
                attempt_fence: 1,
                capabilities: vec!["web.search".into()],
            },
            Utc::now(),
        )
        .unwrap();
    for (auth, payload, status) in [
        ("Bearer not-a-token", json!({"query":"private prompt"}), 401),
        (token.as_str(), json!({"query":"private prompt"}), 401),
        (
            token.as_str(),
            json!({"query":"private prompt","idempotencyKey":"explicit"}),
            401,
        ),
    ] {
        let auth = if auth == token {
            format!("Bearer {auth}")
        } else {
            auth.to_owned()
        };
        let request = Request::post("/v1/capabilities/web.search")
            .header("content-type", "application/json")
            .header("authorization", auth)
            .body(Body::from(payload.to_string()))
            .unwrap();
        assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
    }
    let response = metrics_router(metrics)
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains(
        "wasmagenthq_capability_denied_total{capability=\"web.search\",reason=\"invalid_token\"} 1"
    ));
    assert!(body.contains(
        "wasmagenthq_capability_denied_total{capability=\"web.search\",reason=\"lease_expired\"} 2"
    ));
    assert!(!body.contains("7d376ec1-b4ed-46f8-9326-713f6526e22d"));
    assert!(!body.contains("private prompt"));
    assert!(!body.contains(&token));
    let response = app
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[test]
fn active_attempt_returns_to_zero_on_error_and_panic() {
    let metrics = ControlPlaneMetrics::default();
    fn fail(metrics: &ControlPlaneMetrics) -> anyhow::Result<()> {
        let _attempt = metrics.attempt("researcher", 1);
        anyhow::bail!("transport failed");
    }
    assert!(fail(&metrics).is_err());
    let panic = std::panic::catch_unwind(|| {
        let _attempt = metrics.attempt("researcher", 1);
        panic!("failure");
    });
    assert!(panic.is_err());
    let text = metrics.render();
    assert!(text.contains("wasmagenthq_tasks_running 0\n"));
    assert!(
        text.contains("wasmagenthq_tasks_total{agent_name=\"researcher\",outcome=\"failed\"} 2\n")
    );
}

#[test]
fn retries_are_counted_only_after_the_first_fence() {
    let metrics = ControlPlaneMetrics::default();
    drop(metrics.attempt("researcher", 1));
    drop(metrics.attempt("researcher", 2));
    drop(metrics.attempt("researcher", 3));
    assert!(
        metrics
            .render()
            .contains("wasmagenthq_task_retries_total{agent_name=\"researcher\"} 2\n")
    );
}

#[test]
fn invalid_labels_are_bucketed_without_leaking_input() {
    let metrics = ControlPlaneMetrics::default();
    for name in [
        "Private Prompt",
        "task/7d376ec1",
        "bad\"label",
        &"a".repeat(64),
    ] {
        metrics.invocation(name, InvocationStatus::TransportError);
    }
    let text = metrics.render();
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"invalid\",status=\"transport_error\"} 4\n"
    ));
    for secret in [
        "Private Prompt",
        "task/7d376ec1",
        "bad\\\"label",
        &"a".repeat(64),
    ] {
        assert!(!text.contains(secret));
    }
}

#[test]
fn attempt_outcomes_and_waiting_have_distinct_metrics() {
    let metrics = ControlPlaneMetrics::default();
    for (status, outcome) in [
        (InvocationStatus::Complete, Some(TaskOutcome::Completed)),
        (InvocationStatus::Waiting, None),
        (InvocationStatus::Failed, Some(TaskOutcome::Failed)),
        (InvocationStatus::Cancelled, Some(TaskOutcome::Cancelled)),
    ] {
        let mut attempt = metrics.attempt("researcher", 1);
        metrics.invocation("researcher", status);
        attempt.finish(outcome);
    }
    let text = metrics.render();
    for outcome in ["completed", "failed", "cancelled"] {
        assert!(text.contains(&format!(
            "wasmagenthq_tasks_total{{agent_name=\"researcher\",outcome=\"{outcome}\"}} 1\n"
        )));
        assert!(text.contains(&format!("wasmagenthq_task_duration_seconds_bucket{{agent_name=\"researcher\",outcome=\"{outcome}\",le=\"+Inf\"}} 1\n")));
        assert!(text.contains(&format!("wasmagenthq_task_duration_seconds_count{{agent_name=\"researcher\",outcome=\"{outcome}\"}} 1\n")));
    }
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"researcher\",status=\"waiting\"} 1\n"
    ));
    assert!(text.contains("wasmagenthq_tasks_running 0\n"));
}

#[test]
fn families_are_grouped_and_more_than_128_valid_names_remain_distinct() {
    let metrics = Arc::new(ControlPlaneMetrics::default());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let metrics = metrics.clone();
            scope.spawn(move || {
                for i in 0..160 {
                    let name = format!("agent-{i}");
                    drop(metrics.attempt(&name, 2));
                    metrics.invocation(&name, InvocationStatus::Complete);
                }
            });
        }
    });
    let text = metrics.render();
    for i in 0..160 {
        let name = format!("agent-{i}");
        for sample in [
            format!("wasmagenthq_tasks_total{{agent_name=\"{name}\",outcome=\"failed\"}} 4"),
            format!("wasmagenthq_task_retries_total{{agent_name=\"{name}\"}} 4"),
            format!(
                "wasmagenthq_task_duration_seconds_count{{agent_name=\"{name}\",outcome=\"failed\"}} 4"
            ),
            format!(
                "wasmagenthq_agent_invocations_total{{agent_name=\"{name}\",status=\"complete\"}} 4"
            ),
        ] {
            assert!(text.lines().any(|line| line == sample), "missing {sample}");
        }
    }
    let mut current = "";
    let mut families = std::collections::HashSet::new();
    let mut types = std::collections::HashSet::new();
    for line in text.lines() {
        if let Some(metadata) = line.strip_prefix("# HELP ") {
            current = metadata.split_whitespace().next().unwrap();
            assert!(families.insert(current), "duplicate family {current}");
        } else if let Some(metadata) = line.strip_prefix("# TYPE ") {
            assert_eq!(metadata.split_whitespace().next().unwrap(), current);
            assert!(types.insert(current));
        } else {
            let sample = line.split(['{', ' ']).next().unwrap();
            assert!(
                sample == current
                    || sample
                        .strip_prefix(current)
                        .is_some_and(|suffix| matches!(suffix, "_bucket" | "_sum" | "_count")),
                "interleaved sample {line}"
            );
        }
    }
    assert_eq!(families.len(), 7);
    assert_eq!(families, types);
}

#[test]
fn agent_series_are_bounded_under_concurrent_churn() {
    let metrics = Arc::new(ControlPlaneMetrics::default());
    for i in 0..160 {
        metrics.invocation(&format!("initial-{i}"), InvocationStatus::Complete);
    }
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let metrics = metrics.clone();
            scope.spawn(move || {
                for i in 0..100 {
                    metrics.invocation(
                        &format!("concurrent-{thread}-{i}"),
                        InvocationStatus::Complete,
                    );
                }
            });
        }
    });
    for i in 0..2000 {
        metrics.invocation(&format!("churn-{i}"), InvocationStatus::Complete);
    }
    metrics.invocation("initial-0", InvocationStatus::Complete);
    metrics.invocation("bad/name", InvocationStatus::Complete);
    metrics.invocation("_overflow", InvocationStatus::Complete);
    drop(metrics.attempt("another-excess", 2));
    let text = metrics.render();
    let complete = text
        .lines()
        .filter(|line| {
            line.starts_with("wasmagenthq_agent_invocations_total{")
                && line.contains("status=\"complete\"")
        })
        .collect::<Vec<_>>();
    assert_eq!(complete.len(), 512 + 2);
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"initial-0\",status=\"complete\"} 2\n"
    ));
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"_overflow\",status=\"complete\"} 2448\n"
    ));
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"invalid\",status=\"complete\"} 2\n"
    ));
    assert!(text.contains("wasmagenthq_task_retries_total{agent_name=\"_overflow\"} 1\n"));
    assert!(text.contains(
        "wasmagenthq_task_duration_seconds_count{agent_name=\"_overflow\",outcome=\"failed\"} 1\n"
    ));
    assert!(text.contains("wasmagenthq_metrics_agent_series_overflow_total 2449\n"));
    assert!(!text.contains("churn-0"));
}

#[tokio::test]
async fn metrics_listener_bounds_slow_connections_and_recovers_capacity() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{Duration, timeout};
    use wasmagenthq_control_plane::metrics::serve_metrics;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve_metrics(
        listener,
        Arc::default(),
        64,
        Duration::from_secs(1),
        async {
            let _ = shutdown.await;
        },
    ));
    let mut slow = Vec::new();
    for _ in 0..8 {
        let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
        connection
            .write_all(b"GET /metrics HTTP/1.1\r\nHost:")
            .await
            .unwrap();
        slow.push(connection);
    }
    let mut excess = tokio::net::TcpStream::connect(address).await.unwrap();
    excess
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0; 1024];
    let rejected = timeout(Duration::from_secs(2), excess.read(&mut buf))
        .await
        .unwrap();
    assert!(matches!(rejected, Ok(0) | Err(_)));
    for mut connection in slow {
        assert_eq!(
            timeout(Duration::from_secs(3), connection.read(&mut buf))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    let mut fresh = tokio::net::TcpStream::connect(address).await.unwrap();
    fresh
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), fresh.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(response)
            .unwrap()
            .starts_with("HTTP/1.1 200 OK")
    );
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_records_real_completion_waiting_transport_failure_and_recovery() {
    use axum::{Json, Router, http::StatusCode, routing::get};
    use sqlx::postgres::PgPoolOptions;
    use std::sync::atomic::{AtomicU8, Ordering};
    use wasmagenthq_control_plane::api::{AgentLimits, WasmAgent, WasmAgentSpec, WasmAgentStatus};
    use wasmagenthq_control_plane::journal::NewTask;
    use wasmagenthq_control_plane::postgres::PostgresJournal;
    use wasmagenthq_control_plane::runtime_spin::{
        SpinKubeConfig, build_spin_app, runtime_identity,
    };
    use wasmagenthq_control_plane::scheduler::{AgentHttpClient, Worker};

    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL not set; worker metrics integration skipped");
        return;
    };
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .unwrap();
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
        .execute(&pool)
        .await
        .unwrap();
    let journal = PostgresJournal::new(pool.clone());
    journal.migrate().await.unwrap();
    let config = SpinKubeConfig {
        service_account_name: "agent".into(),
        image_pull_secret: "".into(),
        gateway_url: "http://gateway.test.svc.cluster.local:8080".into(),
    };
    let spec = WasmAgentSpec {
        image: format!("example/researcher@sha256:{}", "a".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let identity = runtime_identity("researcher", &spec, &config).unwrap();
    let runtime = build_spin_app("test", "researcher", &spec, &config).unwrap();
    let mut child = WasmAgent::new("researcher", spec.clone());
    child.status = Some(WasmAgentStatus {
        observed_generation: Some(1),
        ready: true,
        runtime_revision: Some(identity.revision.clone()),
        runtime_service_name: Some(identity.service_name.clone()),
        conditions: vec![],
    });
    let mode = Arc::new(AtomicU8::new(0));
    let app = Router::new()
        .route(
            "/apis/core.spinkube.dev/v1alpha1/namespaces/test/spinapps/{name}",
            get({
                let runtime = runtime.clone();
                move || async move { Json(runtime) }
            }),
        )
        .route(
            "/apis/agents.wasmagenthq.io/v1alpha1/namespaces/test/wasmagents/{name}",
            get(move || async move { Json(child) }),
        )
        .route(
            "/v1/invoke",
            axum::routing::post({
                let mode = mode.clone();
                let pool = pool.clone();
                move |Json(invocation): Json<Value>| {
                    let mode = mode.clone();
                    let pool = pool.clone();
                    async move {
                        match mode.load(Ordering::SeqCst) {
                            1 => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))),
                            2 => (
                                StatusCode::OK,
                                Json(json!({"status":"waiting",
                                "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                                "delegation":{"agentName":"researcher","objective":"child work",
                                    "idempotencyKey":"child-1"}})),
                            ),
                            3 => (
                                StatusCode::OK,
                                Json(json!({"status":"failed",
                                "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                                "errorCode":"test","error":"failure"})),
                            ),
                            4 => {
                                let id = Uuid::parse_str(invocation["taskId"].as_str().unwrap())
                                    .unwrap();
                                sqlx::query(
                                    "UPDATE tasks SET cancellation_requested=true WHERE id=$1",
                                )
                                .bind(id)
                                .execute(&pool)
                                .await
                                .unwrap();
                                (
                                    StatusCode::OK,
                                    Json(json!({"status":"cancelled",
                                    "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}}})),
                                )
                            }
                            5 => (
                                StatusCode::OK,
                                Json(json!({"status":"complete",
                                "checkpoint":{"revision":0,"schemaVersion":"v1","state":{}},
                                "result":{}})),
                            ),
                            _ => (
                                StatusCode::OK,
                                Json(json!({"status":"complete",
                                "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                                "result":{"ok":true}})),
                            ),
                        }
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let kube = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .resolve(
            &format!("{}.test.svc.cluster.local", identity.service_name),
            address,
        )
        .build()
        .unwrap();
    let metrics = Arc::new(ControlPlaneMetrics::default());
    let worker = Worker::new(
        journal.clone(),
        kube,
        signer(),
        config,
        "test",
        "test-worker",
    )
    .with_invoker(AgentHttpClient::new(http))
    .with_metrics(metrics.clone());
    let submit = |key: &str| NewTask {
        idempotency_key: key.into(),
        agent_name: "researcher".into(),
        image_digest: spec.image.clone(),
        objective: "private objective".into(),
        capabilities: vec![],
        parent_id: None,
        runtime_revision: identity.revision.clone(),
        runtime_service_name: identity.service_name.clone(),
    };
    let limits = json!({"maxChildTasks":0,"maxDurationSeconds":120,"maxModelTokens":100});
    journal
        .submit(&submit("first"), &identity.service_name, &[], &limits)
        .await
        .unwrap();
    assert!(worker.run_once().await.unwrap());
    mode.store(1, Ordering::SeqCst);
    let task = journal
        .submit(&submit("second"), &identity.service_name, &[], &limits)
        .await
        .unwrap();
    assert!(worker.run_once().await.is_err());
    assert!(metrics.render().contains("wasmagenthq_tasks_running 0\n"));
    sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 second' WHERE task_id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    mode.store(0, Ordering::SeqCst);
    assert!(worker.run_once().await.unwrap());
    for (mode_value, key) in [(3, "failed"), (4, "cancelled"), (5, "invalid")] {
        mode.store(mode_value, Ordering::SeqCst);
        journal
            .submit(&submit(key), &identity.service_name, &[], &limits)
            .await
            .unwrap();
        let result = worker.run_once().await;
        if mode_value == 5 {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("checkpoint revision")
            );
        } else {
            assert!(result.unwrap());
        }
        if mode_value == 4 {
            let cancelled = journal.task_by_submission_key(key).await.unwrap().unwrap();
            assert_eq!(cancelled.phase, "Cancelled");
            let saved: i64 =
                sqlx::query_scalar("SELECT count(*) FROM checkpoints WHERE task_id=$1")
                    .bind(cancelled.id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(saved, 1);
        }
    }
    mode.store(2, Ordering::SeqCst);
    let parent = journal
        .submit(
            &submit("third"),
            &identity.service_name,
            &["researcher".into()],
            &json!({"maxChildTasks":1,"maxDurationSeconds":120,"maxModelTokens":100}),
        )
        .await
        .unwrap();
    assert!(worker.run_once().await.unwrap());
    assert_eq!(
        journal
            .task_by_submission_key("third")
            .await
            .unwrap()
            .unwrap()
            .phase,
        "Waiting"
    );
    let text = metrics.render();
    assert!(
        text.contains(
            "wasmagenthq_tasks_total{agent_name=\"researcher\",outcome=\"completed\"} 2\n"
        )
    );
    assert!(
        text.contains("wasmagenthq_tasks_total{agent_name=\"researcher\",outcome=\"failed\"} 3\n")
    );
    assert!(text.contains("wasmagenthq_task_retries_total{agent_name=\"researcher\"} 1\n"));
    assert!(text.contains("wasmagenthq_agent_invocations_total{agent_name=\"researcher\",status=\"transport_error\"} 2\n"));
    for (outcome, count) in [("completed", 2), ("failed", 3), ("cancelled", 1)] {
        assert!(text.contains(&format!(
            "wasmagenthq_tasks_total{{agent_name=\"researcher\",outcome=\"{outcome}\"}} {count}\n"
        )));
        assert!(text.contains(&format!("wasmagenthq_task_duration_seconds_count{{agent_name=\"researcher\",outcome=\"{outcome}\"}} {count}\n")));
        assert!(text.contains(&format!("wasmagenthq_task_duration_seconds_bucket{{agent_name=\"researcher\",outcome=\"{outcome}\",le=\"+Inf\"}} {count}\n")));
    }
    for status in ["failed", "cancelled"] {
        assert!(text.contains(&format!("wasmagenthq_agent_invocations_total{{agent_name=\"researcher\",status=\"{status}\"}} 1\n")));
    }
    assert!(text.contains(
        "wasmagenthq_agent_invocations_total{agent_name=\"researcher\",status=\"waiting\"} 1\n"
    ));
    assert!(!text.contains("private objective"));
    assert!(!text.contains(&task.id.to_string()));
    assert!(!text.contains(&parent.id.to_string()));
    server.abort();
}
