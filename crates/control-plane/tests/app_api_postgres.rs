use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tower::ServiceExt;
use uuid::Uuid;
use wasmagenthq_control_plane::{
    api::AgentLimits,
    app_api::{
        AgentSummary, AppApiState, AppTaskRuntime, BearerTokenAuthenticator,
        KubernetesAppTaskRuntime, app_api_router,
    },
    journal::JournalError,
    postgres::PostgresJournal,
    runtime_spin::SpinKubeConfig,
};

const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TOKEN_OLD: &str = "cccccccccccccccccccccccccccccccc";
const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct TestSchema {
    url: String,
    name: String,
    pool: Option<PgPool>,
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let url = self.url.clone();
        let name = self.name.clone();
        // Drop the pool handle without calling pool.close().await, which deadlocks
        // when a current-thread #[tokio::test] runtime is blocked in join().
        drop(self.pool.take());
        let handle = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let admin = PgPoolOptions::new()
                        .max_connections(1)
                        .acquire_timeout(std::time::Duration::from_secs(10))
                        .connect(&url)
                        .await
                        .unwrap();
                    // Terminate tagged test backends directly instead of calling pool.close().await,
                    // which deadlocks when a current-thread #[tokio::test] runtime is blocked in join().
                    sqlx::query(
                        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                         WHERE datname = current_database() AND application_name = $1 \
                           AND pid <> pg_backend_pid()",
                    )
                    .bind(&name)
                    .execute(&admin)
                    .await
                    .unwrap();
                    sqlx::query(&format!("DROP SCHEMA IF EXISTS {name} CASCADE"))
                        .execute(&admin)
                        .await
                        .unwrap();
                    admin.close().await;
                });
        });
        if let Err(err) = handle.join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(err);
        }
    }
}

#[derive(Default)]
struct Runtime {
    projections: Mutex<Vec<(Uuid, String, String)>>,
    cancellations: Mutex<Vec<Uuid>>,
}

#[async_trait]
impl AppTaskRuntime for Runtime {
    async fn list_agents(&self) -> anyhow::Result<Vec<AgentSummary>> {
        Ok(["researcher", "coordinator"]
            .into_iter()
            .map(|name| AgentSummary {
                name: name.into(),
                ready: true,
                runtime_revision: Some("a".repeat(64)),
                runtime_service_name: Some(format!("wa-{}", "a".repeat(48))),
                image_digest: format!("example.invalid/agent@sha256:{}", "b".repeat(64)),
                capabilities: vec!["model.invoke".into()],
                limits: AgentLimits::default(),
                allowed_delegate_agents: vec![],
            })
            .collect())
    }

    async fn ensure_task_crd(&self, id: Uuid, agent: &str, objective: &str) -> anyhow::Result<()> {
        self.projections
            .lock()
            .unwrap()
            .push((id, agent.into(), objective.into()));
        Ok(())
    }

    async fn request_crd_cancellation(&self, id: Uuid) -> anyhow::Result<()> {
        self.cancellations.lock().unwrap().push(id);
        Ok(())
    }
}

struct PausedRuntime {
    inner: Arc<Runtime>,
    started: Mutex<Option<oneshot::Sender<()>>>,
    resume: Mutex<Option<oneshot::Receiver<()>>>,
    fail: bool,
}

#[async_trait]
impl AppTaskRuntime for PausedRuntime {
    async fn list_agents(&self) -> anyhow::Result<Vec<AgentSummary>> {
        let started = self.started.lock().unwrap().take().unwrap();
        let resume = self.resume.lock().unwrap().take().unwrap();
        started.send(()).unwrap();
        resume.await?;
        if self.fail {
            anyhow::bail!("agent discovery unavailable");
        }
        self.inner.list_agents().await
    }

    async fn ensure_task_crd(&self, id: Uuid, agent: &str, objective: &str) -> anyhow::Result<()> {
        self.inner.ensure_task_crd(id, agent, objective).await
    }

    async fn request_crd_cancellation(&self, id: Uuid) -> anyhow::Result<()> {
        self.inner.request_crd_cancellation(id).await
    }
}

fn auth() -> BearerTokenAuthenticator {
    BearerTokenAuthenticator::from_json(&json!([
        {"appId":"app-a","allowedAgents":["researcher"],"currentToken":TOKEN_A,"previousToken":TOKEN_OLD},
        {"appId":"app-b","allowedAgents":["coordinator"],"currentToken":TOKEN_B}
    ]).to_string()).unwrap()
}

async fn setup() -> (TestSchema, PostgresJournal, Arc<Runtime>, Router) {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for application API tests");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&admin)
        .await
        .unwrap();
    assert!(database.starts_with("wahq_") || database == "wasmagenthq_ci");
    let name = format!("wahq_app_test_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {name}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let mut guard = TestSchema {
        url: url.clone(),
        name: name.clone(),
        pool: None,
    };
    let schema = name.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .after_connect(move |conn, _| {
            let query = format!("SET search_path TO {schema}");
            let application_name = format!("SET application_name TO '{schema}'");
            Box::pin(async move {
                sqlx::query(&query).execute(&mut *conn).await?;
                sqlx::query(&application_name).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    guard.pool = Some(pool.clone());
    let journal = PostgresJournal::new(pool);
    journal.migrate().await.unwrap();
    let runtime = Arc::new(Runtime::default());
    let router = app_api_router(AppApiState {
        journal: journal.clone(),
        authenticator: auth(),
        runtime: runtime.clone(),
    });
    (guard, journal, runtime, router)
}

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    key: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post_task(router: &Router, token: &str, key: &str, body: Value) -> (StatusCode, Value) {
    call(
        router,
        "POST",
        "/v1/tasks",
        Some(token),
        Some(key),
        serde_json::to_vec(&body).unwrap(),
    )
    .await
}

fn request(agent: &str, input: Value) -> Value {
    json!({"agent":agent,"objective":"caller objective","input":input})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_isolation() {
    let (_schema, _, _, router) = setup().await;
    let (status, created) = post_task(
        &router,
        TOKEN_A,
        "ownership",
        request("researcher", json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["taskId"].as_str().unwrap();
    for (method, suffix) in [("GET", ""), ("GET", "/result"), ("POST", "/cancel")] {
        let (status, body) = call(
            &router,
            method,
            &format!("/v1/tasks/{id}{suffix}"),
            Some(TOKEN_B),
            None,
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");
    }

    // Cross-tenant transition / approval / rejection attempts must also fail closed with 404.
    for payload in [
        json!({
            "action": "request_approval",
            "idempotencyKey": "xtenant-hold",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvalPrompt": "Cross-tenant probe"
        }),
        json!({
            "action": "approve",
            "idempotencyKey": "xtenant-approve",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvedBy": "attacker"
        }),
        json!({
            "action": "reject",
            "idempotencyKey": "xtenant-reject",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvedBy": "attacker"
        }),
    ] {
        let (status, body) = transition_call(&router, TOKEN_B, id, payload).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_agents_enforced() {
    let (_schema, _, _, router) = setup().await;
    let (status, body) = post_task(
        &router,
        TOKEN_A,
        "denied",
        request("coordinator", json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "agent_not_allowed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_conflicts() {
    let (_schema, _, _, router) = setup().await;
    let body = request("researcher", json!({"a":1,"b":2}));
    let (status, first) = post_task(&router, TOKEN_A, "idem", body.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, replay) = post_task(&router, TOKEN_A, "idem", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["taskId"], replay["taskId"]);
    let (status, conflict) = post_task(
        &router,
        TOKEN_A,
        "idem",
        request("researcher", json!({"a":3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"], "idempotency_conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_idempotent_submissions_share_one_task() {
    let (schema, _, _, router) = setup().await;
    let body = request("researcher", json!({"value": 1}));
    let (first, second) = tokio::join!(
        post_task(&router, TOKEN_A, "concurrent", body.clone()),
        post_task(&router, TOKEN_A, "concurrent", body)
    );
    assert!(matches!(
        (first.0, second.0),
        (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
    ));
    assert_eq!(first.1["taskId"], second.1["taskId"]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM app_task_submissions")
        .fetch_one(schema.pool.as_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_does_not_hold_database_resources_and_rechecks_idempotency() {
    let (schema, journal, runtime, router) = setup().await;
    for (key, fail, same_body, submit_concurrently) in [
        ("discovery-replay", true, true, true),
        ("discovery-conflict", false, false, true),
        ("discovery-failure", true, false, false),
    ] {
        let (started_tx, started_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let paused_router = app_api_router(AppApiState {
            journal: journal.clone(),
            authenticator: auth(),
            runtime: Arc::new(PausedRuntime {
                inner: runtime.clone(),
                started: Mutex::new(Some(started_tx)),
                resume: Mutex::new(Some(resume_rx)),
                fail,
            }),
        });
        let waiting = tokio::spawn(async move {
            post_task(
                &paused_router,
                TOKEN_A,
                key,
                request("researcher", json!(1)),
            )
            .await
        });
        started_rx.await.unwrap();
        let pool = schema.pool.as_ref().unwrap();
        let open_transactions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 \
             AND xact_start IS NOT NULL AND pid <> pg_backend_pid()",
        )
        .bind(&schema.name)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(open_transactions, 0);
        let mut tx = pool.begin().await.unwrap();
        let lock_available: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("app:app-a:{key}"))
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert!(lock_available);
        tx.commit().await.unwrap();

        let created = if submit_concurrently {
            let input = if same_body { json!(1) } else { json!(2) };
            let (status, created) =
                post_task(&router, TOKEN_A, key, request("researcher", input)).await;
            assert_eq!(status, StatusCode::CREATED);
            Some(created)
        } else {
            None
        };
        resume_tx.send(()).unwrap();
        let (status, response) = waiting.await.unwrap();
        if same_body {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(response["taskId"], created.unwrap()["taskId"]);
        } else if !submit_concurrently {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(response["error"], "internal_error");
        } else {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(response["error"], "idempotency_conflict");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_projects_only_when_recorded_in_journal() {
    let (_schema, journal, runtime, router) = setup().await;
    for phase in ["Completed", "Failed", "Queued"] {
        let (_, created) =
            post_task(&router, TOKEN_A, phase, request("researcher", json!({}))).await;
        let id: Uuid = created["taskId"].as_str().unwrap().parse().unwrap();
        if phase != "Queued" {
            let claim = journal.claim("worker", 60).await.unwrap().unwrap();
            assert_eq!(claim.task.id, id);
            if phase == "Completed" {
                journal
                    .commit_result(id, claim.fence, "result", &json!({}))
                    .await
                    .unwrap();
            } else {
                journal
                    .mark_failed(id, claim.fence, "failed")
                    .await
                    .unwrap();
            }
        }
        for _ in 0..2 {
            let (status, body) = call(
                &router,
                "POST",
                &format!("/v1/tasks/{id}/cancel"),
                Some(TOKEN_A),
                None,
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["cancellationRequested"], phase == "Queued");
            assert_eq!(
                body["phase"],
                if phase == "Queued" {
                    "Cancelled"
                } else {
                    phase
                }
            );
        }
        let cancellations = runtime.cancellations.lock().unwrap();
        assert_eq!(
            cancellations.iter().filter(|&&value| value == id).count(),
            if phase == "Queued" { 2 } else { 0 }
        );
    }
}

async fn capture_projection(
    State(projection): State<Arc<Mutex<Value>>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    *projection.lock().unwrap() = body.clone();
    Json(body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kubernetes_projection_contains_no_caller_input() {
    let (_schema, journal, _, router) = setup().await;
    let secret = "sensitive-private-input";
    let (status, created) = post_task(
        &router,
        TOKEN_A,
        "projection",
        request("researcher", json!({"private":secret})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = created["taskId"].as_str().unwrap().parse().unwrap();
    let captured = Arc::new(Mutex::new(Value::Null));
    let app = Router::new()
        .route(
            "/apis/agents.wasmagenthq.io/v1alpha1/namespaces/test/agenttasks",
            post(capture_projection),
        )
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = kube::Config::new(format!("http://{address}").parse().unwrap());
    let client = kube::Client::try_from(config).unwrap();
    let runtime = KubernetesAppTaskRuntime::new(
        client,
        "test".into(),
        journal,
        SpinKubeConfig {
            gateway_url: "http://gateway".into(),
            service_account_name: "agent".into(),
            image_pull_secret: String::new(),
        },
    );
    runtime
        .ensure_task_crd(id, "researcher", &format!("app-task-v1:{id}"))
        .await
        .unwrap();
    server.abort();
    let projection = captured.lock().unwrap();
    assert_eq!(projection["spec"]["objective"], format!("app-task-v1:{id}"));
    assert_eq!(projection["spec"]["agentRef"]["name"], "researcher");
    assert!(!projection.to_string().contains(secret));
    assert!(!projection.to_string().contains("caller objective"));
    assert!(projection["spec"].get("input").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn application_contract() {
    let (schema, journal, runtime, router) = setup().await;
    for token in [None, Some("invalid-invalid-invalid-invalid-invalid")] {
        let (status, body) = call(&router, "GET", "/v1/agents", token, None, vec![]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "unauthorized");
    }
    for token in [TOKEN_A, TOKEN_OLD] {
        let (status, body) = call(&router, "GET", "/v1/agents", Some(token), None, vec![]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["agents"].as_array().unwrap().len(), 1);
        assert_eq!(body["agents"][0]["name"], "researcher");
    }
    let oversized = request("researcher", json!("x".repeat(65_536)));
    let (status, _) = post_task(&router, TOKEN_A, "oversized", oversized).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = post_task(
        &router,
        TOKEN_A,
        "header",
        json!({"agent":"researcher","input":{},"idempotencyKey":"body"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let secret = "sensitive-private-payload";
    let (status, created) = post_task(
        &router,
        TOKEN_A,
        "result",
        request("researcher", json!({"secret":secret})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = created["taskId"].as_str().unwrap().parse().unwrap();
    let projection = runtime.projections.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        projection,
        (id, "researcher".into(), format!("app-task-v1:{id}"))
    );
    assert!(!format!("{projection:?}").contains(secret));
    let (objective, input): (String, Value) = sqlx::query_as("SELECT t.objective,s.input_payload FROM tasks t JOIN app_task_submissions s ON s.task_id=t.id WHERE t.id=$1")
        .bind(id)        .fetch_one(schema.pool.as_ref().unwrap()).await.unwrap();
    assert_eq!(objective, format!("app-task-v1:{id}"));
    assert_eq!(input["secret"], secret);
    let path = format!("/v1/tasks/{id}/result");
    let (status, body) = call(&router, "GET", &path, Some(TOKEN_A), None, vec![]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "task_not_terminal");
    let claim = journal.claim("worker", 60).await.unwrap().unwrap();
    assert_eq!(claim.task.id, id);
    journal
        .commit_result(id, claim.fence, "result", &json!({"answer":42}))
        .await
        .unwrap();
    let (status, body) = call(&router, "GET", &path, Some(TOKEN_A), None, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"], json!({"answer":42}));
    let (_, created) =
        post_task(&router, TOKEN_A, "cancel", request("researcher", json!({}))).await;
    let id: Uuid = created["taskId"].as_str().unwrap().parse().unwrap();
    let claim = journal.claim("worker", 60).await.unwrap().unwrap();
    assert_eq!(claim.task.id, id);
    let (status, body) = call(
        &router,
        "POST",
        &format!("/v1/tasks/{id}/cancel"),
        Some(TOKEN_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cancellationRequested"], true);
    let error = journal.validate_attempt(id, claim.fence).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<JournalError>(),
        Some(JournalError::Cancelled | JournalError::StaleFence)
    ));
    assert!(runtime.cancellations.lock().unwrap().contains(&id));
    journal.acknowledge_cancel(id, claim.fence).await.unwrap();
    let (status, body) = call(
        &router,
        "GET",
        &format!("/v1/tasks/{id}/result"),
        Some(TOKEN_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["phase"], "Cancelled");
    assert_eq!(body["result"], Value::Null);

    let empty = serde_json::to_vec(&request("researcher", json!(""))).unwrap();
    let exact = request("researcher", json!("x".repeat(65_536 - empty.len())));
    assert_eq!(serde_json::to_vec(&exact).unwrap().len(), 65_536);
    let (status, _) = post_task(&router, TOKEN_A, "exact-limit", exact).await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn research_input_is_explicitly_resolved_without_changing_other_inputs() {
    let (_schema, journal, _, router) = setup().await;
    for input in [
        json!({"workflow":"research-v1"}),
        json!({"workflow":"research-v1","question":" "}),
        json!({"workflow":"research-v1","question":"ok","secret":"not allowed"}),
        json!({"workflow":"research-v1","question":"bad\nquestion"}),
    ] {
        let (status, _) = post_task(
            &router,
            TOKEN_A,
            &Uuid::new_v4().to_string(),
            request("researcher", input),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    let (status, created) = post_task(
        &router,
        TOKEN_A,
        "research-opt-in",
        request(
            "researcher",
            json!({"workflow":"research-v1","question":"What is Wasm?"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = created["taskId"].as_str().unwrap().parse().unwrap();
    let reference = format!("app-task-v1:{id}");
    assert_eq!(
        wasmagenthq_control_plane::app_api::resolve_research_objective(&journal, id, &reference)
            .await
            .unwrap(),
        "What is Wasm?"
    );
    assert_eq!(
        wasmagenthq_control_plane::app_api::resolve_research_objective(&journal, id, "ordinary")
            .await
            .unwrap(),
        "ordinary"
    );

    let (status, other) = post_task(
        &router,
        TOKEN_A,
        "ordinary-input",
        request("researcher", json!({"question":"private"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = other["taskId"].as_str().unwrap().parse().unwrap();
    let reference = format!("app-task-v1:{id}");
    assert_eq!(
        wasmagenthq_control_plane::app_api::resolve_research_objective(&journal, id, &reference)
            .await
            .unwrap(),
        reference
    );
}

#[test]
fn caller_configuration_fails_closed() {
    for value in [
        json!([]),
        json!([{"appId":"Invalid","allowedAgents":["researcher"],"currentToken":TOKEN_A}]),
        json!([{"appId":"a","allowedAgents":[],"currentToken":TOKEN_A}]),
        json!([{"appId":"a","allowedAgents":["researcher"],"currentToken":"short"}]),
        json!([{"appId":"a","allowedAgents":["researcher"],"currentToken":TOKEN_A},
               {"appId":"b","allowedAgents":["researcher"],"currentToken":TOKEN_A}]),
        json!([{"appId":"a","allowedAgents":["researcher"],"currentToken":TOKEN_A},
               {"appId":"a","allowedAgents":["researcher"],"currentToken":TOKEN_B}]),
    ] {
        assert!(BearerTokenAuthenticator::from_json(&value.to_string()).is_err());
    }
}

async fn transition_call(
    router: &Router,
    token: &str,
    id: &str,
    body: Value,
) -> (StatusCode, Value) {
    call(
        router,
        "POST",
        &format!("/v1/tasks/{id}/transition"),
        Some(token),
        None,
        serde_json::to_vec(&body).unwrap(),
    )
    .await
}

async fn claimed_task(
    router: &Router,
    journal: &PostgresJournal,
    token: &str,
    key: &str,
) -> String {
    let (status, task) = post_task(router, token, key, request("researcher", json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = task["taskId"].as_str().unwrap().to_owned();
    let claim = journal.claim("worker", 60).await.unwrap().unwrap();
    assert_eq!(claim.task.id.to_string(), id);
    assert_eq!(claim.fence, 1);
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transition_lifecycle() {
    let (schema, journal, _, router) = setup().await;
    let id = claimed_task(&router, &journal, TOKEN_A, "lifecycle").await;
    let checkpoint = json!({"action":"checkpoint","idempotencyKey":"c","expectedCheckpointVersion":0,"expectedAttempt":1,"checkpoint":{"step":1}});
    let (status, first) = transition_call(&router, TOKEN_A, &id, checkpoint.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["checkpointVersion"], 1);
    assert_eq!(first["checkpoint"], json!({"step":1}));
    assert_eq!(
        transition_call(&router, TOKEN_A, &id, checkpoint).await,
        (status, first)
    );
    let waiting = json!({"action":"wait","idempotencyKey":"w","expectedCheckpointVersion":1,"expectedAttempt":1,"checkpoint":{"step":2}});
    let (status, response) = transition_call(&router, TOKEN_A, &id, waiting).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["phase"], "Waiting");
    assert_eq!(response["checkpointVersion"], 2);
    let id_uuid: Uuid = id.parse().unwrap();
    let leases: i64 = sqlx::query_scalar("SELECT count(*) FROM leases WHERE task_id=$1")
        .bind(id_uuid)
        .fetch_one(schema.pool.as_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(leases, 0);
    assert!(journal.validate_attempt(id_uuid, 1).await.is_err());
    let resume = json!({"action":"resume","idempotencyKey":"r","expectedCheckpointVersion":2,"expectedAttempt":1});
    let (status, response) = transition_call(&router, TOKEN_A, &id, resume).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["attempt"], 2);
    assert_eq!(response["checkpointVersion"], 2);
    let claim = journal.claim("worker", 60).await.unwrap().unwrap();
    assert_eq!(claim.fence, 2);
    let restored = journal.resume_context(id_uuid).await.unwrap().0.unwrap();
    assert_eq!(
        restored,
        json!({"revision":2,"schemaVersion":"v1","state":{"step":2}})
    );
    let restored: wasmagenthq_protocol::Checkpoint = serde_json::from_value(restored).unwrap();
    assert_eq!(restored.state, json!({"step":2}));
    let complete = json!({"action":"complete","idempotencyKey":"done","expectedCheckpointVersion":2,"expectedAttempt":2,"result":{"answer":42}});
    assert_eq!(
        transition_call(&router, TOKEN_B, &id, complete.clone())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, finished) = transition_call(&router, TOKEN_A, &id, complete.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(finished["phase"], "Completed");
    assert_eq!(
        transition_call(&router, TOKEN_A, &id, complete.clone()).await,
        (status, finished)
    );
    let mut changed = complete.clone();
    changed["result"] = json!({"answer":43});
    assert_eq!(
        transition_call(&router, TOKEN_A, &id, changed.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    changed["idempotencyKey"] = json!("other");
    assert_eq!(
        transition_call(&router, TOKEN_A, &id, changed).await.0,
        StatusCode::CONFLICT
    );
    let (status, result) = call(
        &router,
        "GET",
        &format!("/v1/tasks/{id}/result"),
        Some(TOKEN_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["result"], json!({"answer":42}));
    let (status, task) = call(
        &router,
        "GET",
        &format!("/v1/tasks/{id}"),
        Some(TOKEN_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(task["checkpoint"], json!({"step":2}));
    let leases: i64 = sqlx::query_scalar("SELECT count(*) FROM leases WHERE task_id=$1")
        .bind(id_uuid)
        .fetch_one(schema.pool.as_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(leases, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transition_stale_attempt() {
    let (_schema, journal, _, router) = setup().await;
    let id = claimed_task(&router, &journal, TOKEN_A, "stale").await;
    assert_eq!(transition_call(&router, TOKEN_A, &id,
            json!({"action":"wait","idempotencyKey":"w","expectedCheckpointVersion":0,"expectedAttempt":1})).await.0, StatusCode::OK);
    assert_eq!(transition_call(&router, TOKEN_A, &id,
            json!({"action":"resume","idempotencyKey":"r","expectedCheckpointVersion":0,"expectedAttempt":1})).await.0, StatusCode::OK);
    assert_eq!(transition_call(&router, TOKEN_A, &id,
            json!({"action":"complete","idempotencyKey":"stale","expectedCheckpointVersion":0,"expectedAttempt":1,"result":"bad"})).await.0, StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transition_checkpoint_version() {
    let (_schema, journal, _, router) = setup().await;
    let id = claimed_task(&router, &journal, TOKEN_A, "version").await;
    assert_eq!(transition_call(&router, TOKEN_A, &id,
            json!({"action":"checkpoint","idempotencyKey":"first","expectedCheckpointVersion":0,"expectedAttempt":1,"checkpoint":{"n":1}})).await.0, StatusCode::OK);
    assert_eq!(transition_call(&router, TOKEN_A, &id,
            json!({"action":"checkpoint","idempotencyKey":"stale","expectedCheckpointVersion":0,"expectedAttempt":1,"checkpoint":{"n":2}})).await.0, StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transition_validation_and_concurrency() {
    let (_schema, journal, _, router) = setup().await;
    let id = claimed_task(&router, &journal, TOKEN_A, "validation").await;
    let body = json!({"action":"checkpoint","idempotencyKey":"same","expectedCheckpointVersion":0,"expectedAttempt":1,"checkpoint":null});
    let (a, b) = tokio::join!(
        transition_call(&router, TOKEN_A, &id, body.clone()),
        transition_call(&router, TOKEN_A, &id, body)
    );
    assert_eq!(a.0, StatusCode::OK);
    assert_eq!(a, b);
    assert_eq!(a.1["checkpointVersion"], 1);
    for invalid in [
        json!({"action":"checkpoint","idempotencyKey":"a","expectedCheckpointVersion":1,"expectedAttempt":1}),
        json!({"action":"wait","idempotencyKey":"a","expectedCheckpointVersion":1,"expectedAttempt":1,"result":null}),
        json!({"action":"complete","idempotencyKey":"a","expectedCheckpointVersion":1,"expectedAttempt":1}),
        json!({"action":"wait","idempotencyKey":"","expectedCheckpointVersion":1,"expectedAttempt":1}),
        json!({"action":"wait","idempotencyKey":"a","expectedCheckpointVersion":-1,"expectedAttempt":1}),
        json!({"action":"wait","idempotencyKey":"a","expectedCheckpointVersion":1,"expectedAttempt":0}),
        json!({"action":"wait","idempotencyKey":"a","expectedCheckpointVersion":1,"expectedAttempt":1,"extra":true}),
    ] {
        assert_eq!(
            transition_call(&router, TOKEN_A, &id, invalid).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(transition_call(&router, TOKEN_A, &id,
        json!({"action":"checkpoint","idempotencyKey":"large","expectedCheckpointVersion":1,"expectedAttempt":1,"checkpoint":"x".repeat(16_384)})).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(transition_call(&router, TOKEN_A, &id,
        json!({"action":"complete","idempotencyKey":"large","expectedCheckpointVersion":1,"expectedAttempt":1,"result":"x".repeat(65_536)})).await.0, StatusCode::PAYLOAD_TOO_LARGE);
}

fn rsa_fixture() -> (Vec<u8>, Value) {
    let output = Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let mut child = Command::new("openssl")
        .args(["rsa", "-noout", "-modulus"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&output.stdout)
        .unwrap();
    let modulus = child.wait_with_output().unwrap();
    assert!(modulus.status.success());
    let text = std::str::from_utf8(&modulus.stdout)
        .unwrap()
        .trim()
        .strip_prefix("Modulus=")
        .unwrap();
    let bytes: Vec<_> = text
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    (
        output.stdout,
        json!({"kty":"RSA","kid":"test-key","alg":"RS256","n":URL_SAFE_NO_PAD.encode(bytes),"e":"AQAB"}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oidc_jwt_validation() {
    let (_schema, journal, runtime, _) = setup().await;
    let (private, jwk) = rsa_fixture();
    let config = json!({"issuer":"https://issuer.example.test","audience":"wasm-app",
            "jwks":{"keys":[jwk]},"subjectMappings":[{"subject":"system:serviceaccount:applications:orders-sa",
            "appId":"app-a","allowedAgents":["researcher"]}]}).to_string();
    let auth = BearerTokenAuthenticator::from_configs(
        Some(
            &json!([
                {"appId":"app-b","allowedAgents":["coordinator"],"currentToken":TOKEN_B}
            ])
            .to_string(),
        ),
        Some(&config),
    )
    .unwrap();
    let router = app_api_router(AppApiState {
        journal: journal.clone(),
        authenticator: auth,
        runtime,
    });
    let now = chrono::Utc::now().timestamp();
    let claims = json!({"iss":"https://issuer.example.test","aud":"wasm-app",
            "sub":"system:serviceaccount:applications:orders-sa","exp":now+300,"nbf":now-1});
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".into());
    let key = EncodingKey::from_rsa_pem(&private).unwrap();
    let sign = |claims: &Value| encode(&header, claims, &key).unwrap();
    let valid = sign(&claims);
    assert_eq!(
        call(&router, "GET", "/v1/agents", Some(&valid), None, vec![])
            .await
            .0,
        StatusCode::OK
    );
    let id = claimed_task(&router, &journal, &valid, "oidc").await;
    assert_eq!(transition_call(&router, &valid, &id,
            json!({"action":"checkpoint","idempotencyKey":"c","expectedCheckpointVersion":0,"expectedAttempt":1,"checkpoint":{}})).await.0, StatusCode::OK);
    assert_eq!(
        post_task(&router, &valid, "denied", request("coordinator", json!({})))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let mut bad = Vec::new();
    for (field, value) in [
        ("exp", json!(now - 1)),
        ("nbf", json!(now + 300)),
        ("aud", json!("wrong-audience")),
        ("iss", json!("https://wrong.example")),
        ("sub", json!("unmapped")),
    ] {
        let mut modified = claims.clone();
        modified[field] = value;
        bad.push(sign(&modified));
    }

    let mut missing_exp = claims.clone();
    missing_exp.as_object_mut().unwrap().remove("exp");
    bad.push(sign(&missing_exp));
    let pieces: Vec<_> = valid.split('.').collect();
    bad.push(format!(
        "{}.{}.{}",
        pieces[0],
        pieces[1],
        URL_SAFE_NO_PAD.encode(vec![0; 256])
    ));
    bad.push(format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(r#"{"alg":"none","kid":"test-key"}"#),
        pieces[1]
    ));
    let mut symmetric_header = Header::new(Algorithm::HS256);
    symmetric_header.kid = Some("test-key".into());
    bad.push(
        encode(
            &symmetric_header,
            &claims,
            &EncodingKey::from_secret(b"not-a-public-key"),
        )
        .unwrap(),
    );
    for token in bad {
        assert_eq!(
            call(&router, "GET", "/v1/agents", Some(&token), None, vec![])
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(BearerTokenAuthenticator::from_configs(None, None).is_err());
    assert!(BearerTokenAuthenticator::from_configs(None, Some("{}")).is_err());
    assert!(BearerTokenAuthenticator::from_configs(None, Some(&config)).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oidc_es256() {
    let (_schema, journal, runtime, _) = setup().await;
    let private = Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
        ])
        .output()
        .unwrap();
    assert!(private.status.success());
    let mut child = Command::new("openssl")
        .args(["pkey", "-pubout", "-outform", "DER"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&private.stdout)
        .unwrap();
    let public = child.wait_with_output().unwrap();
    assert!(public.status.success());
    let point = &public.stdout[public.stdout.len() - 65..];
    assert_eq!(point[0], 4);
    let jwk = json!({"kty":"EC","kid":"ec","alg":"ES256","crv":"P-256",
        "x":URL_SAFE_NO_PAD.encode(&point[1..33]),"y":URL_SAFE_NO_PAD.encode(&point[33..])});
    let config = json!({"issuer":"https://issuer.example.test","audience":"wasm-app",
        "jwks":{"keys":[jwk]},"subjectMappings":[{"subject":"sa","appId":"app-a","allowedAgents":["researcher"]}]}).to_string();
    let auth = BearerTokenAuthenticator::from_configs(None, Some(&config)).unwrap();
    let router = app_api_router(AppApiState {
        journal,
        authenticator: auth,
        runtime,
    });
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("ec".into());
    let token = encode(
        &header,
        &json!({"iss":"https://issuer.example.test","aud":"wasm-app",
        "sub":"sa","exp":chrono::Utc::now().timestamp()+300}),
        &EncodingKey::from_ec_pem(&private.stdout).unwrap(),
    )
    .unwrap();
    assert_eq!(
        call(&router, "GET", "/v1/agents", Some(&token), None, vec![])
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_wait_is_not_resumed_by_child_completion() {
    let (schema, journal, _, router) = setup().await;
    let parent = claimed_task(&router, &journal, TOKEN_A, "parent").await;
    let child = claimed_task(&router, &journal, TOKEN_A, "child").await;
    let parent_id: Uuid = parent.parse().unwrap();
    let child_id: Uuid = child.parse().unwrap();
    sqlx::query("INSERT INTO parent_child_links (parent_task_id, child_task_id, idempotency_key) VALUES ($1,$2,'child')")
        .bind(parent_id).bind(child_id).execute(schema.pool.as_ref().unwrap()).await.unwrap();
    assert_eq!(transition_call(&router, TOKEN_A, &parent,
        json!({"action":"wait","idempotencyKey":"wait","expectedCheckpointVersion":0,"expectedAttempt":1})).await.0,
        StatusCode::OK);
    journal
        .commit_result(child_id, 1, "result", &json!({}))
        .await
        .unwrap();
    let (status, task) = call(
        &router,
        "GET",
        &format!("/v1/tasks/{parent}"),
        Some(TOKEN_A),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(task["phase"], "Waiting");
    assert!(journal.claim("other-worker", 60).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_human_approval_hold_approve_duplicate_protection_and_reject() {
    let (_schema, journal, _, router) = setup().await;
    let task_id = claimed_task(&router, &journal, TOKEN_A, "approval-flow").await;

    // 1. Pause task in WaitingApproval with a prompt and checkpoint.
    let (status, held) = transition_call(
        &router,
        TOKEN_A,
        &task_id,
        json!({
            "action": "request_approval",
            "idempotencyKey": "hold-1",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvalPrompt": "Confirm sending owner PDF",
            "checkpoint": {"step": "pdf-drafted"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(held["phase"], "WaitingApproval");
    assert_eq!(held["approvalPrompt"], "Confirm sending owner PDF");
    assert_eq!(held["checkpointVersion"], 1);

    // Worker cannot claim a task while it is in WaitingApproval.
    assert!(
        journal
            .claim("worker-after-hold", 60)
            .await
            .unwrap()
            .is_none()
    );

    // Normal `resume` cannot bypass `WaitingApproval`.
    let (status, _) = transition_call(
        &router,
        TOKEN_A,
        &task_id,
        json!({
            "action": "resume",
            "idempotencyKey": "bypass-resume",
            "expectedCheckpointVersion": 1,
            "expectedAttempt": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 2. Approve the held task.
    let approve_body = json!({
        "action": "approve",
        "idempotencyKey": "approve-1",
        "expectedCheckpointVersion": 1,
        "expectedAttempt": 1,
        "approvedBy": "luke"
    });
    let (status, approved) =
        transition_call(&router, TOKEN_A, &task_id, approve_body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(approved["phase"], "Queued");
    assert_eq!(approved["attempt"], 2);
    assert_eq!(approved["approvalDecision"], "approved");
    assert_eq!(approved["approvedBy"], "luke");
    assert!(approved["decidedAt"].is_string());

    // Replaying the exact same approval with the same idempotencyKey is idempotent.
    let (status, replay) = transition_call(&router, TOKEN_A, &task_id, approve_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["attempt"], 2);

    // A second approval with a different key and stale attempt fails with 409 Conflict.
    let (status, _) = transition_call(
        &router,
        TOKEN_A,
        &task_id,
        json!({
            "action": "approve",
            "idempotencyKey": "approve-duplicate-2",
            "expectedCheckpointVersion": 1,
            "expectedAttempt": 1,
            "approvedBy": "luke"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Claiming after approval uses attempt fence 2 cleanly.
    let claimed = journal
        .claim("worker-after-approve", 60)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.task.id.to_string(), task_id);
    assert_eq!(claimed.fence, 2);

    // 3. Reject path cancels a held task cleanly and records audit metadata.
    let rejected_id = claimed_task(&router, &journal, TOKEN_A, "reject-flow").await;
    let (status, _) = transition_call(
        &router,
        TOKEN_A,
        &rejected_id,
        json!({
            "action": "request_approval",
            "idempotencyKey": "hold-r1",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvalPrompt": "Approve risky action"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, rejected) = transition_call(
        &router,
        TOKEN_A,
        &rejected_id,
        json!({
            "action": "reject",
            "idempotencyKey": "reject-r1",
            "expectedCheckpointVersion": 0,
            "expectedAttempt": 1,
            "approvedBy": "luke"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rejected["phase"], "Cancelled");
    assert_eq!(rejected["cancellationRequested"], true);
    assert_eq!(rejected["approvalDecision"], "rejected");
    assert_eq!(rejected["approvedBy"], "luke");
    assert!(
        journal
            .claim("worker-after-reject", 60)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the compiled TypeScript SDK; run explicitly"]
async fn typescript_sdk_live_contract() {
    let (_schema, journal, runtime, _) = setup().await;
    let (private, jwk) = rsa_fixture();
    let config = json!({
        "issuer": "https://issuer.example.test", "audience": "wasm-app",
        "jwks": {"keys": [jwk]},
        "subjectMappings": [{"subject": "sdk-test", "appId": "app-a", "allowedAgents": ["researcher"]}]
    })
    .to_string();
    let callers = json!([
        {"appId":"app-a","allowedAgents":["researcher"],"currentToken":TOKEN_A}
    ])
    .to_string();
    let authenticator =
        BearerTokenAuthenticator::from_configs(Some(&callers), Some(&config)).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".into());
    let token = encode(
        &header,
        &json!({"iss":"https://issuer.example.test","aud":"wasm-app",
            "sub":"sdk-test","exp":chrono::Utc::now().timestamp()+300}),
        &EncodingKey::from_rsa_pem(&private).unwrap(),
    )
    .unwrap();
    let app = app_api_router(AppApiState {
        journal: journal.clone(),
        authenticator,
        runtime,
    })
    .route(
        "/__contract/claim",
        post(move || async move {
            let claim = journal
                .claim("sdk-contract-worker", 60)
                .await
                .unwrap()
                .unwrap();
            Json(json!({"taskId": claim.task.id}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let status = Command::new("node")
        .args(["--test", "packages/client/test/e2e_contract.test.mjs"])
        .current_dir(root)
        .env("SDK_TEST_URL", format!("http://{address}"))
        .env("SDK_TEST_OIDC_TOKEN", token)
        .status()
        .expect("node must be available for the TypeScript SDK contract");
    server.abort();
    assert!(status.success(), "TypeScript SDK contract failed");
}
