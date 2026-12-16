use std::time::Duration as StdDuration;
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::Notify;
use tower::ServiceExt;
use wasmagenthq_control_plane::{
    gateway::{GatewayState, gateway_router},
    journal::{JournalError, NewTask},
    metrics::ControlPlaneMetrics,
    postgres::{OperationReservation, PgClaim, PostgresJournal},
    providers::{
        ModelProvider, ModelProviderOutput, OpenAiCompatibleModelProvider, ProviderError,
        ProviderSpendLimits, SearchResultItem, WebSearchProvider,
    },
    token::{TaskIdentity, TaskTokenSigner},
};
use wasmagenthq_protocol::ModelInvokeRequest;

struct TestSchema {
    url: String,
    name: String,
    pool: Option<PgPool>,
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let url = self.url.clone();
        let name = self.name.clone();
        let pool = self.pool.take();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                if let Some(pool) = pool {
                    pool.close().await;
                }
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&url)
                    .await
                    .unwrap();
                sqlx::query(&format!("DROP SCHEMA {name} CASCADE"))
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            });
        })
        .join()
        .expect("remove isolated test schema");
    }
}

async fn setup(limits: ProviderSpendLimits) -> (TestSchema, PgPool, PostgresJournal) {
    let (guard, pool, journal) = setup_schema(limits).await;
    journal.migrate().await.unwrap();
    (guard, pool, journal)
}

async fn setup_schema(limits: ProviderSpendLimits) -> (TestSchema, PgPool, PostgresJournal) {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for provider spend tests");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&admin)
        .await
        .unwrap();
    assert!(
        database.starts_with("wahq_") || database == "wasmagenthq_ci",
        "refusing to use non-isolated database {database}"
    );
    let name = format!("wahq_spend_test_{}", uuid::Uuid::new_v4().simple());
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
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .after_connect(move |connection, _| {
            let query = format!("SET search_path TO {name}");
            Box::pin(async move {
                sqlx::query(&query).execute(connection).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let journal = PostgresJournal::new(pool.clone()).with_spend_limits(limits);
    guard.pool = Some(pool.clone());
    (guard, pool, journal)
}

async fn claim(journal: &PostgresJournal, key: &str) -> PgClaim {
    let task = NewTask {
        idempotency_key: key.into(),
        agent_name: "researcher".into(),
        image_digest: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
        objective: "research".into(),
        capabilities: vec!["model.invoke".into(), "web.search".into()],
        parent_id: None,
        runtime_revision: "c".repeat(64),
        runtime_service_name: "researcher".into(),
    };
    journal
        .submit(
            &task,
            "researcher",
            &[],
            &json!({"maxChildTasks":0,"maxDurationSeconds":120,"maxModelTokens":1000}),
        )
        .await
        .unwrap();
    journal.claim(key, 30).await.unwrap().unwrap()
}

fn signer() -> TaskTokenSigner {
    TaskTokenSigner::new(
        b"integration-secret-at-least-thirty-two-bytes",
        "capability-gateway",
        Duration::minutes(5),
    )
}

fn token(claim: &PgClaim) -> String {
    signer()
        .issue(
            &TaskIdentity {
                task_uid: claim.task.id.to_string(),
                agent_name: claim.task.agent_name.clone(),
                image_digest: claim.task.image_digest.clone(),
                attempt_fence: claim.fence,
                capabilities: vec!["model.invoke".into(), "web.search".into()],
            },
            Utc::now(),
        )
        .unwrap()
}

fn request(claim: &PgClaim, path: &str, body: Value) -> Request<Body> {
    Request::post(format!("/v1/capabilities/{path}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", token(claim)))
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn model_request(key: &str) -> Value {
    json!({"idempotencyKey": key, "profile":"fast", "messages":[{"role":"user","content":"hello"}], "maxOutputTokens":5})
}

fn assert_spend_error(error: anyhow::Error) {
    assert!(
        matches!(
            error.downcast_ref::<JournalError>(),
            Some(JournalError::LimitExceeded("providerSpend"))
        ),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_hourly_limit_serializes_and_reconciles() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits {
        model_hourly_tokens: Some(150),
        ..Default::default()
    })
    .await;
    let a = claim(&journal, "a").await;
    let b = claim(&journal, "b").await;
    let request = model_request("one");
    let (a_result, b_result) = tokio::join!(
        journal.reserve_model_with_budget(a.task.id, a.fence, "one", &request, 100),
        journal.reserve_model_with_budget(b.task.id, b.fence, "one", &request, 100)
    );
    assert_ne!(a_result.is_ok(), b_result.is_ok());
    let (winner, loser, err) = match (a_result, b_result) {
        (Ok(_), Err(error)) => (&a, &b, error),
        (Err(error), Ok(_)) => (&b, &a, error),
        _ => unreachable!("exactly one reservation succeeds"),
    };
    assert_spend_error(err);
    journal
        .finish_reserved_model(
            winner.task.id,
            winner.fence,
            "one",
            &json!({"result":{"usage":{"totalTokens":20}}}),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        journal
            .reserve_model_with_budget(loser.task.id, loser.fence, "one", &request, 100)
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    assert_spend_error(
        journal
            .reserve_model_with_budget(winner.task.id, winner.fence, "two", &request, 50)
            .await
            .unwrap_err(),
    );
    sqlx::query(
        "UPDATE operations SET created_at=clock_timestamp()-interval '61 minutes' WHERE task_id=$1",
    )
    .bind(loser.task.id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        journal
            .reserve_model_with_budget(winner.task.id, winner.fence, "two", &request, 50)
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paid_search_hourly_limit_and_non_reexecution() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits {
        search_hourly_calls: Some(1),
        ..Default::default()
    })
    .await;
    let a = claim(&journal, "a").await;
    let b = claim(&journal, "b").await;
    let request = json!({"query":"hello", "maxResults":5});
    journal
        .reserve_paid_search(a.task.id, a.fence, "one", None, &request)
        .await
        .unwrap();
    let excess = journal
        .reserve_paid_search(b.task.id, b.fence, "two", None, &request)
        .await;
    assert!(excess.is_err());
    assert_spend_error(excess.unwrap_err());
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(a.task.id)
    .execute(&pool)
    .await
    .unwrap();
    let second = journal.claim("new-worker", 30).await.unwrap().unwrap();
    assert_eq!(second.task.id, a.task.id);
    let result = journal
        .reserve_paid_search(a.task.id, second.fence, "one", None, &request)
        .await;
    assert!(matches!(
        result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<JournalError>()),
        Some(JournalError::OperationInProgress),
    ));
    assert_spend_error(
        journal
            .reserve_paid_search(b.task.id, b.fence, "two", None, &request)
            .await
            .unwrap_err(),
    );
}

struct BlockingProvider {
    started: Notify,
    calls: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

struct DropSignal(Arc<AtomicUsize>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl BlockingProvider {
    fn new() -> Self {
        Self {
            started: Notify::new(),
            calls: AtomicUsize::new(0),
            dropped: Arc::new(AtomicUsize::new(0)),
        }
    }

    async fn wait(&self) {
        let _drop = DropSignal(self.dropped.clone());
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        std::future::pending::<()>().await;
    }
}

#[async_trait::async_trait]
impl ModelProvider for BlockingProvider {
    async fn invoke(&self, _: &ModelInvokeRequest) -> Result<ModelProviderOutput, ProviderError> {
        self.wait().await;
        Err(ProviderError::Failed)
    }
}

#[async_trait::async_trait]
impl WebSearchProvider for BlockingProvider {
    async fn search(&self, _: &str, _: usize) -> Result<Vec<SearchResultItem>, ProviderError> {
        self.wait().await;
        Err(ProviderError::Failed)
    }
}

#[derive(Default)]
struct FailingProvider(AtomicUsize);

#[async_trait::async_trait]
impl ModelProvider for FailingProvider {
    async fn invoke(&self, _: &ModelInvokeRequest) -> Result<ModelProviderOutput, ProviderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Failed)
    }
}

#[async_trait::async_trait]
impl WebSearchProvider for FailingProvider {
    async fn search(&self, _: &str, _: usize) -> Result<Vec<SearchResultItem>, ProviderError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Failed)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spend_limit_denials_precede_provider_dispatch() {
    let limits = ProviderSpendLimits {
        model_hourly_tokens: Some(200),
        search_hourly_calls: Some(1),
        ..Default::default()
    };
    let (_guard, _pool, journal) = setup(limits).await;
    let a = claim(&journal, "first").await;
    let b = claim(&journal, "second").await;
    let provider = Arc::new(FailingProvider::default());
    let metrics = Arc::new(ControlPlaneMetrics::default());
    let app = gateway_router(
        GatewayState::new(signer(), journal)
            .with_spend_limits(limits)
            .with_metrics(metrics.clone())
            .with_model_provider(provider.clone())
            .with_search_provider(provider.clone()),
    );
    for (capability, body) in [
        ("model.invoke", model_request("one")),
        ("web.search", json!({"query":"hello"})),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(&a, capability, body.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_GATEWAY
        );
        let response = app
            .clone()
            .oneshot(request(&b, capability, body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
            "spend_limit_exceeded"
        );
        assert!(metrics.render().contains(&format!(
            "capability=\"{capability}\",reason=\"limit_exceeded\"}} 1"
        )));
    }
    assert_eq!(provider.0.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_limit_serializes_distinct_tasks() {
    let limits = ProviderSpendLimits {
        search_hourly_calls: Some(1),
        ..Default::default()
    };
    let (_guard, _pool, journal) = setup(limits).await;
    let a = claim(&journal, "first").await;
    let b = claim(&journal, "second").await;
    let request = json!({"query":"hello", "maxResults":5});
    let (a_result, b_result) = tokio::join!(
        journal.reserve_paid_search(a.task.id, a.fence, "one", None, &request),
        journal.reserve_paid_search(b.task.id, b.fence, "one", None, &request)
    );
    assert_ne!(a_result.is_ok(), b_result.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn advisory_lock_serializes_contending_reservations() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits {
        search_hourly_calls: Some(1),
        ..Default::default()
    })
    .await;
    let a = claim(&journal, "lock-a").await;
    let b = claim(&journal, "lock-b").await;
    let mut blocker = pool.begin().await.unwrap();
    let (pid,): (i32,) = sqlx::query_as("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()), $1)")
        .bind(2_i32)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for claim in [a, b] {
        let journal = journal.clone();
        tasks.push(tokio::spawn(async move {
            journal
                .reserve_paid_search(
                    claim.task.id,
                    claim.fence,
                    "key",
                    None,
                    &json!({"query":"hello","maxResults":5}),
                )
                .await
        }));
    }
    let blocked = tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 2 \
                 AND classid = hashtext(current_schema())::oid AND objid = 2::oid \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                 AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await
            .unwrap();
            if count == 2 {
                break count;
            }
            if tasks.iter().any(|task| task.is_finished()) {
                break count;
            }
            // sdlc-keep-reason: bounded 10ms pg_stat_activity poll under 5s timeout waiting for PostgreSQL backend lock-queue visibility
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(blocked, 2, "both reservations must wait for the spend lock");
    blocker.commit().await.unwrap();
    let first = tasks.remove(0).await.unwrap();
    let second = tasks.remove(0).await.unwrap();
    assert_ne!(first.is_ok(), second.is_ok());
    assert_spend_error(first.err().or_else(|| second.err()).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_index_build_does_not_block_journal_writes() {
    let (_guard, pool, journal) = setup_schema(ProviderSpendLimits::default()).await;
    let migrations = sqlx::migrate!("../../migrations");
    let base = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            migrations
                .iter()
                .filter(|migration| migration.version <= 8)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let mut migration_connection = pool.acquire().await.unwrap();
    tokio::time::timeout(StdDuration::from_secs(60), async {
        loop {
            let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(72945308140116)")
                .fetch_one(&mut *migration_connection)
                .await
                .unwrap();
            if locked {
                break;
            }
            // sdlc-keep-reason: bounded 10ms advisory-lock poll without an active snapshot during concurrent index creation
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    base.run_direct(&mut *migration_connection).await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock(72945308140116)")
        .execute(&mut *migration_connection)
        .await
        .unwrap();
    drop(migration_connection);
    // Seed an old-version writer before the application API tables exist.
    let task = journal
        .submit(
            &NewTask {
                idempotency_key: "migration-writer".into(),
                agent_name: "researcher".into(),
                image_digest: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
                objective: "research".into(),
                capabilities: vec!["web.search".into()],
                parent_id: None,
                runtime_revision: "c".repeat(64),
                runtime_service_name: "researcher".into(),
            },
            "researcher",
            &[],
            &json!({"maxChildTasks":0,"maxDurationSeconds":120,"maxModelTokens":1000}),
        )
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attempts (task_id, fence, worker_id) VALUES ($1,1,'migration-writer')",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    let operation = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO operations (id, task_id, fence, idempotency_key, capability, request, status) \
         VALUES ($1, $2, $3, 'migration-test', 'web.search', '{}'::jsonb, 'Started')",
    )
    .bind(operation)
    .bind(task.id)
    .bind(1_i64)
    .execute(&pool)
    .await
    .unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE operations SET status = status WHERE id = $1")
        .bind(operation)
        .execute(&mut *writer)
        .await
        .unwrap();
    let (pid,): (i32,) = sqlx::query_as("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let build = tokio::spawn(async move { journal.migrate().await });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (waiting,): (bool,) = sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE $1 = ANY(pg_blocking_pids(pid)) \
                 AND query LIKE '%CREATE INDEX CONCURRENTLY%')",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(!build.is_finished(), "index build must wait for the writer");
            // sdlc-keep-reason: bounded 10ms pg_stat_activity poll under 5s timeout waiting for CREATE INDEX CONCURRENTLY phase visibility
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(
        StdDuration::from_secs(3),
        sqlx::query("UPDATE operations SET status = status WHERE false").execute(&pool),
    )
    .await
    .expect("index build blocked a journal writer")
    .unwrap();
    writer.commit().await.unwrap();
    tokio::time::timeout(StdDuration::from_secs(5), build)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(versions, (1..=14).collect::<Vec<_>>());
    let (valid, policy_rows): (bool, i64) = sqlx::query_as(
        "SELECT (SELECT indisvalid FROM pg_index \
         WHERE indexrelid = 'operations_capability_created_at_idx'::regclass), \
         (SELECT count(*) FROM provider_runtime_policy WHERE id)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(valid);
    assert_eq!(policy_rows, 1);
}

#[tokio::test]
async fn hourly_spend_window_is_an_index_range() {
    let (_guard, pool, _journal) = setup(ProviderSpendLimits::default()).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut plans = Vec::new();
    for capability in ["web.search", "model.invoke"] {
        plans.push(
            sqlx::query_scalar::<_, Value>(
                "EXPLAIN (FORMAT JSON) SELECT count(*) FROM operations \
             WHERE capability = $1 AND created_at >= statement_timestamp() - interval '1 hour'",
            )
            .bind(capability)
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        );
    }
    tx.rollback().await.unwrap();
    fn has_window_index(plan: &Value) -> bool {
        if plan["Index Name"] == "operations_capability_created_at_idx"
            && plan["Index Cond"].as_str().is_some_and(|condition| {
                condition.contains("capability") && condition.contains("created_at")
            })
        {
            return true;
        }
        plan["Plans"]
            .as_array()
            .is_some_and(|plans| plans.iter().any(has_window_index))
    }
    for plan in plans {
        assert!(has_window_index(&plan[0]["Plan"]), "{plan}");
    }
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_policy_updates_apply_to_live_replicas() {
    let (_guard, _pool, journal) = setup(ProviderSpendLimits::default()).await;
    let a = claim(&journal, "policy-a").await;
    let b = claim(&journal, "policy-b").await;
    let stricter = journal.clone().with_spend_limits(ProviderSpendLimits {
        model_hourly_tokens: Some(100),
        search_hourly_calls: Some(1),
        ..Default::default()
    });
    stricter.sync_provider_policy().await.unwrap();
    assert_spend_error(
        journal
            .reserve_model_with_budget(
                a.task.id,
                a.fence,
                "too-large",
                &model_request("too-large"),
                101,
            )
            .await
            .unwrap_err(),
    );
    journal
        .reserve_paid_search(a.task.id, a.fence, "first", None, &json!({"query":"a"}))
        .await
        .unwrap();
    assert_spend_error(
        journal
            .reserve_paid_search(b.task.id, b.fence, "second", None, &json!({"query":"b"}))
            .await
            .unwrap_err(),
    );

    journal
        .set_provider_runtime_policy(ProviderSpendLimits {
            model_kill_switch: true,
            search_kill_switch: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let provider = Arc::new(FailingProvider::default());
    let metrics = Arc::new(ControlPlaneMetrics::default());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone())
            .with_metrics(metrics.clone())
            .with_model_provider(provider.clone())
            .with_search_provider(provider.clone()),
    );
    for (capability, body) in [
        ("model.invoke", model_request("blocked")),
        ("web.search", json!({"query":"blocked"})),
    ] {
        let response = app
            .clone()
            .oneshot(request(&b, capability, body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
            "provider_disabled_by_kill_switch"
        );
        assert!(metrics.render().contains(&format!(
            "capability=\"{capability}\",reason=\"kill_switch\"}} 1"
        )));
    }
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    journal
        .set_provider_runtime_policy(ProviderSpendLimits {
            model_hourly_tokens: Some(50),
            search_hourly_calls: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_spend_error(
        journal
            .reserve_model_with_budget(b.task.id, b.fence, "lowered", &model_request("lowered"), 51)
            .await
            .unwrap_err(),
    );
    assert_spend_error(
        journal
            .reserve_paid_search(b.task.id, b.fence, "lowered", None, &json!({"query":"b"}))
            .await
            .unwrap_err(),
    );
    journal
        .set_provider_runtime_policy(ProviderSpendLimits::default())
        .await
        .unwrap();
    assert_spend_error(
        stricter
            .reserve_model_with_budget(b.task.id, b.fence, "local", &model_request("local"), 101)
            .await
            .unwrap_err(),
    );
    assert_spend_error(
        stricter
            .reserve_paid_search(b.task.id, b.fence, "local", None, &json!({"query":"b"}))
            .await
            .unwrap_err(),
    );
    let local_kill = journal.clone().with_spend_limits(ProviderSpendLimits {
        model_kill_switch: true,
        search_kill_switch: true,
        ..Default::default()
    });
    assert!(matches!(
        local_kill
            .reserve_model_with_budget(
                b.task.id,
                b.fence,
                "local-kill",
                &model_request("local-kill"),
                10
            )
            .await
            .unwrap_err()
            .downcast_ref::<JournalError>(),
        Some(JournalError::ProviderDisabled)
    ));
    assert!(matches!(
        local_kill
            .reserve_paid_search(
                b.task.id,
                b.fence,
                "local-kill",
                None,
                &json!({"query":"b"})
            )
            .await
            .unwrap_err()
            .downcast_ref::<JournalError>(),
        Some(JournalError::ProviderDisabled)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hourly_windows_include_legacy_operations() {
    let limits = ProviderSpendLimits {
        model_hourly_tokens: Some(100),
        search_hourly_calls: Some(1),
        ..Default::default()
    };
    let (_guard, _pool, journal) = setup(limits).await;
    let a = claim(&journal, "legacy").await;
    let b = claim(&journal, "new").await;
    journal
        .reserve_operation(
            a.task.id,
            a.fence,
            "old-model",
            "model.invoke",
            &json!({"maxOutputTokens":50}),
        )
        .await
        .unwrap();
    journal
        .reserve_operation(
            a.task.id,
            a.fence,
            "old-search",
            "web.search",
            &json!({"query":"old","maxResults":5}),
        )
        .await
        .unwrap();
    let error = journal
        .reserve_model_with_budget(
            b.task.id,
            b.fence,
            "new-model",
            &model_request("new-model"),
            51,
        )
        .await
        .unwrap_err();
    assert_spend_error(error);
    let error = journal
        .reserve_paid_search(
            b.task.id,
            b.fence,
            "new-search",
            None,
            &json!({"query":"new","maxResults":5}),
        )
        .await
        .unwrap_err();
    assert_spend_error(error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hourly_model_aggregation_counts_failed_usage_and_rejects_bad_history() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits {
        model_hourly_tokens: Some(100),
        ..Default::default()
    })
    .await;
    let a = claim(&journal, "history").await;
    let b = claim(&journal, "candidate").await;
    journal
        .reserve_model_with_budget(a.task.id, a.fence, "old", &model_request("old"), 20)
        .await
        .unwrap();
    for (status, response) in [
        ("Failed", r#"{"usage":{"totalTokens":99}}"#),
        ("Completed", r#"{"result":{"usage":{"totalTokens":"1"}}}"#),
        (
            "Completed",
            r#"{"result":{"usage":{"totalTokens":999999999999999999999999999999}}}"#,
        ),
        ("Completed", r#"{}"#),
    ] {
        sqlx::query("UPDATE operations SET status = $1, response = $2::jsonb WHERE task_id = $3")
            .bind(status)
            .bind(response)
            .bind(a.task.id)
            .execute(&pool)
            .await
            .unwrap();
        assert_spend_error(
            journal
                .reserve_model_with_budget(
                    b.task.id,
                    b.fence,
                    "candidate",
                    &model_request("candidate"),
                    10,
                )
                .await
                .unwrap_err(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_switches_block_before_provider_or_reservation() {
    let limits = ProviderSpendLimits {
        model_kill_switch: true,
        search_kill_switch: true,
        ..Default::default()
    };
    let (_guard, pool, journal) = setup(limits).await;
    let claim = claim(&journal, "kill").await;
    let provider = Arc::new(BlockingProvider::new());
    let metrics = Arc::new(ControlPlaneMetrics::default());
    let app = gateway_router(
        GatewayState::new(signer(), journal)
            .with_spend_limits(limits)
            .with_metrics(metrics.clone())
            .with_model_provider(provider.clone())
            .with_search_provider(provider.clone()),
    );
    for (capability, body) in [
        ("model.invoke", model_request("key")),
        ("web.search", json!({"query":"hello"})),
    ] {
        let response = app
            .clone()
            .oneshot(request(&claim, capability, body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"],
            "provider_disabled_by_kill_switch"
        );
        assert!(metrics.render().contains(&format!(
            "capability=\"{capability}\",reason=\"kill_switch\"}} 1"
        )));
    }
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM operations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_aborts_provider_and_preserves_reservation() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    let claim = claim(&journal, "cancel").await;
    let provider = Arc::new(BlockingProvider::new());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_search_provider(provider.clone()),
    );
    let task = tokio::spawn(app.oneshot(request(
        &claim,
        "web.search",
        json!({"query":"hello", "idempotencyKey":"paid"}),
    )));
    tokio::time::timeout(StdDuration::from_secs(3), provider.started.notified())
        .await
        .unwrap();
    journal.request_cancel(claim.task.id).await.unwrap();
    let response = tokio::time::timeout(StdDuration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(provider.dropped.load(Ordering::SeqCst), 1);
    let (status,): (String,) = sqlx::query_as("SELECT status FROM operations WHERE task_id=$1")
        .bind(claim.task.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "Started");
    assert!(
        journal
            .complete_operation(claim.task.id, claim.fence, "paid", &json!({}))
            .await
            .is_err()
    );
    assert!(
        journal
            .fail_operation(claim.task.id, claim.fence, "paid", &json!({}))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_expiry_aborts_inflight_model() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    let claim = claim(&journal, "expire-model").await;
    let provider = Arc::new(BlockingProvider::new());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_model_provider(provider.clone()),
    );
    let task = tokio::spawn(app.oneshot(request(&claim, "model.invoke", model_request("paid"))));
    tokio::time::timeout(StdDuration::from_secs(3), provider.started.notified())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(claim.task.id)
    .execute(&pool)
    .await
    .unwrap();
    let response = tokio::time::timeout(StdDuration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(provider.dropped.load(Ordering::SeqCst), 1);
    let (status,): (String,) = sqlx::query_as("SELECT status FROM operations WHERE task_id=$1")
        .bind(claim.task.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "Started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_model_finalization_never_commits() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    let claim = claim(&journal, "model").await;
    journal
        .reserve_model_with_budget(
            claim.task.id,
            claim.fence,
            "paid",
            &model_request("paid"),
            100,
        )
        .await
        .unwrap();
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(claim.task.id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        journal
            .finish_reserved_model(
                claim.task.id,
                claim.fence,
                "paid",
                &json!({"result":{"usage":{"totalTokens":10}}}),
                false
            )
            .await
            .is_err()
    );
    let (status,): (String,) = sqlx::query_as("SELECT status FROM operations WHERE task_id=$1")
        .bind(claim.task.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "Started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_cancellation_and_dropped_handler_preserve_paid_reservations() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    let a = claim(&journal, "cancel-model").await;
    let b = claim(&journal, "drop-model").await;
    let provider = Arc::new(BlockingProvider::new());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_model_provider(provider.clone()),
    );
    let task = tokio::spawn(app.clone().oneshot(request(
        &a,
        "model.invoke",
        model_request("cancel"),
    )));
    tokio::time::timeout(StdDuration::from_secs(3), provider.started.notified())
        .await
        .unwrap();
    journal.request_cancel(a.task.id).await.unwrap();
    assert_eq!(
        tokio::time::timeout(StdDuration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert!(
        journal
            .finish_reserved_model(
                a.task.id,
                a.fence,
                "cancel",
                &json!({"result":{"usage":{"totalTokens":1}}}),
                false
            )
            .await
            .is_err()
    );
    let task = tokio::spawn(app.oneshot(request(&b, "model.invoke", model_request("drop"))));
    tokio::time::timeout(StdDuration::from_secs(3), provider.started.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(provider.dropped.load(Ordering::SeqCst), 2);
    let statuses: Vec<(String,)> =
        sqlx::query_as("SELECT status FROM operations ORDER BY idempotency_key")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(statuses, vec![("Started".into(),), ("Started".into(),)]);
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(b.task.id)
    .execute(&pool)
    .await
    .unwrap();
    let second = journal.claim("new-worker", 30).await.unwrap().unwrap();
    assert_eq!(second.task.id, b.task.id);
    assert!(matches!(
        journal
            .reserve_model_with_budget(b.task.id, second.fence, "drop", &model_request("drop"), 100)
            .await
            .unwrap_err()
            .downcast_ref::<JournalError>(),
        Some(JournalError::OperationInProgress)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_search_is_failed_accounted_and_not_reexecuted() {
    let limits = ProviderSpendLimits {
        search_hourly_calls: Some(1),
        ..Default::default()
    };
    let (_guard, pool, journal) = setup(limits).await;
    let a = claim(&journal, "timeout").await;
    let b = claim(&journal, "other").await;
    let provider = Arc::new(BlockingProvider::new());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_search_provider(provider.clone()),
    );
    let body = json!({"query":"hello", "idempotencyKey":"paid"});
    let response = tokio::time::timeout(
        StdDuration::from_secs(12),
        app.clone().oneshot(request(&a, "web.search", body.clone())),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(provider.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(
        app.oneshot(request(&a, "web.search", body))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_spend_error(
        journal
            .reserve_paid_search(
                b.task.id,
                b.fence,
                "other",
                None,
                &json!({"query":"other","maxResults":5}),
            )
            .await
            .unwrap_err(),
    );
    let (status,): (String,) = sqlx::query_as("SELECT status FROM operations WHERE task_id=$1")
        .bind(a.task.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "Failed");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

async fn compatible_server(
    block: bool,
) -> (
    String,
    Arc<AtomicUsize>,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let observed_calls = calls.clone();
    let observed_start = started.clone();
    let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(
        move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let calls = observed_calls.clone();
            let started = observed_start.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer controller-only-key");
                assert_eq!(body["model"], "fast");
                calls.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                if block {
                    std::future::pending::<()>().await;
                }
                axum::Json(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"answer"}}],
                    "usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}))
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls, started, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compatible_enforces_spend_and_runtime_policy() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    journal
        .set_provider_runtime_policy(ProviderSpendLimits {
            model_hourly_tokens: Some(155),
            ..Default::default()
        })
        .await
        .unwrap();
    let first = claim(&journal, "compatible-first").await;
    let second = claim(&journal, "compatible-second").await;
    let (endpoint, calls, _, server) = compatible_server(false).await;
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        &endpoint,
        "controller-only-key",
        "reason",
        "fast",
        StdDuration::from_secs(3),
    )
    .unwrap();
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_model_provider(Arc::new(provider)),
    );
    assert_eq!(
        app.clone()
            .oneshot(request(&first, "model.invoke", model_request("one")))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let reserved: i64 =
        sqlx::query_scalar("SELECT reserved_model_tokens FROM operations WHERE task_id=$1")
            .bind(first.task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, 142);
    let response = app
        .clone()
        .oneshot(request(&second, "model.invoke", model_request("two")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "spend_limit_exceeded"
    );
    journal
        .set_provider_runtime_policy(ProviderSpendLimits {
            model_kill_switch: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let response = app
        .oneshot(request(&second, "model.invoke", model_request("blocked")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "provider_disabled_by_kill_switch"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compatible_lost_lease_never_reexecutes_paid_call() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    let first = claim(&journal, "compatible-lease").await;
    let (endpoint, calls, started, server) = compatible_server(true).await;
    let provider = OpenAiCompatibleModelProvider::with_test_transport(
        &endpoint,
        "controller-only-key",
        "reason",
        "fast",
        StdDuration::from_secs(5),
    )
    .unwrap();
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_model_provider(Arc::new(provider)),
    );
    let call = tokio::spawn(app.clone().oneshot(request(
        &first,
        "model.invoke",
        model_request("paid"),
    )));
    tokio::time::timeout(StdDuration::from_secs(3), started.notified())
        .await
        .unwrap();
    let reserved: i64 =
        sqlx::query_scalar("SELECT reserved_model_tokens FROM operations WHERE task_id=$1")
            .bind(first.task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, 142);
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(first.task.id)
    .execute(&pool)
    .await
    .unwrap();
    let response = tokio::time::timeout(StdDuration::from_secs(3), call)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let next = journal
        .claim("compatible-new-worker", 30)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.task.id, first.task.id);
    let response = app
        .oneshot(request(&next, "model.invoke", model_request("paid")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let status: String = sqlx::query_scalar("SELECT status FROM operations WHERE task_id=$1")
        .bind(first.task.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "Started");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_parallel_spend_reservations_never_overshoot_hourly_cap() {
    let (_guard, _pool, journal) = setup(ProviderSpendLimits {
        model_hourly_tokens: Some(1_000),
        search_hourly_calls: None,
        model_kill_switch: false,
        search_kill_switch: false,
    })
    .await;
    journal.sync_provider_policy().await.unwrap();

    // Launch 20 parallel 200-token reservations against a strict 1,000-token hourly cap.
    // Exactly 5 must succeed and 15 must be rejected with LimitExceeded, never overshooting 1,000.
    let mut handles = Vec::new();
    for idx in 0..20usize {
        let j = journal.clone();
        handles.push(tokio::spawn(async move {
            let claimed = claim(&j, &format!("race-{idx}")).await;
            let req = model_request(&format!("race-prompt-{idx}"));
            j.reserve_model_with_budget(
                claimed.task.id,
                claimed.fence,
                &format!("race-op-{idx}"),
                &req,
                200,
            )
            .await
        }));
    }

    let mut allowed = 0usize;
    let mut rejected = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(OperationReservation::Reserved) => allowed += 1,
            Err(err)
                if err
                    .downcast_ref::<JournalError>()
                    .is_some_and(|e| matches!(e, JournalError::LimitExceeded(_))) =>
            {
                rejected += 1;
            }
            other => panic!("unexpected concurrent spend reservation result: {other:?}"),
        }
    }
    assert_eq!(
        allowed, 5,
        "hourly cap of 1,000 tokens allows exactly 5 x 200-token calls"
    );
    assert_eq!(rejected, 15, "remaining 15 racing calls must be rejected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twenty_parallel_per_tenant_reservations_never_overshoot_hourly_cap() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    journal
        .set_tenant_spend_policy(
            "tenant-a",
            ProviderSpendLimits {
                model_hourly_tokens: Some(1_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut claimed_tasks = Vec::with_capacity(20);
    for idx in 0..20usize {
        let claimed = claim(&journal, &format!("tenant-race-{idx}")).await;
        sqlx::query(
            "INSERT INTO app_task_submissions (task_id, app_id, tenant_id, idempotency_key, request_hash, input_payload) \
             VALUES ($1, 'test-app', 'tenant-a', $2, 'hash', '{}'::jsonb)",
        )
        .bind(claimed.task.id)
        .bind(format!("tenant-race-{idx}"))
        .execute(&pool)
        .await
        .unwrap();
        claimed_tasks.push((idx, claimed));
    }

    let mut handles = Vec::new();
    for (idx, claimed) in claimed_tasks {
        let j = journal.clone();
        handles.push(tokio::spawn(async move {
            j.reserve_model_with_budget(
                claimed.task.id,
                claimed.fence,
                &format!("tenant-race-op-{idx}"),
                &model_request(&format!("tenant-race-prompt-{idx}")),
                200,
            )
            .await
        }));
    }

    let mut allowed = 0usize;
    let mut rejected = 0usize;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(OperationReservation::Reserved) => allowed += 1,
            Err(err)
                if err
                    .downcast_ref::<JournalError>()
                    .is_some_and(|e| matches!(e, JournalError::LimitExceeded(_))) =>
            {
                rejected += 1;
            }
            other => panic!("unexpected per-tenant spend reservation result: {other:?}"),
        }
    }
    assert_eq!(allowed, 5);
    assert_eq!(rejected, 15);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_tenant_kill_switch_blocks_before_reservation() {
    let (_guard, pool, journal) = setup(ProviderSpendLimits::default()).await;
    journal
        .set_tenant_spend_policy(
            "tenant-a",
            ProviderSpendLimits {
                model_kill_switch: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let claimed = claim(&journal, "tenant-kill").await;
    sqlx::query(
        "INSERT INTO app_task_submissions (task_id, app_id, tenant_id, idempotency_key, request_hash, input_payload) \
         VALUES ($1, 'test-app', 'tenant-a', 'tenant-kill', 'hash', '{}'::jsonb)",
    )
    .bind(claimed.task.id)
    .execute(&pool)
    .await
    .unwrap();

    assert!(matches!(
        journal
            .reserve_model_with_budget(
                claimed.task.id,
                claimed.fence,
                "tenant-kill-op",
                &model_request("tenant-kill-prompt"),
                10,
            )
            .await
            .unwrap_err()
            .downcast_ref::<JournalError>(),
        Some(JournalError::ProviderDisabled)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_token_replay_after_completion_and_cancellation_is_rejected() {
    let (_guard, _pool, journal) = setup(ProviderSpendLimits::default()).await;
    let claimed = claim(&journal, "token-replay-complete").await;
    let app = gateway_router(GatewayState::new(signer(), journal.clone()));

    // First call succeeds while attempt 1 is active.
    let first_resp = app
        .clone()
        .oneshot(request(
            &claimed,
            "model.invoke",
            model_request("valid-call"),
        ))
        .await
        .unwrap();
    assert_eq!(first_resp.status(), StatusCode::OK);

    // Complete the task; replaying the exact same signed capability JWT must fail closed (401/409).
    journal
        .commit_result(claimed.task.id, claimed.fence, "done", &json!({"ok": true}))
        .await
        .unwrap();
    let replay_after_complete = app
        .clone()
        .oneshot(request(
            &claimed,
            "model.invoke",
            model_request("replayed-after-complete"),
        ))
        .await
        .unwrap();
    assert!(matches!(
        replay_after_complete.status(),
        StatusCode::UNAUTHORIZED | StatusCode::CONFLICT
    ));

    // Cancel a second active task; replaying its capability JWT must also fail closed (401/409).
    let cancelled = claim(&journal, "token-replay-cancel").await;
    journal.request_cancel(cancelled.task.id).await.unwrap();
    let replay_after_cancel = app
        .oneshot(request(
            &cancelled,
            "model.invoke",
            model_request("replayed-after-cancel"),
        ))
        .await
        .unwrap();
    assert!(matches!(
        replay_after_cancel.status(),
        StatusCode::UNAUTHORIZED | StatusCode::CONFLICT
    ));
}
