use axum::body::Body;
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use std::sync::OnceLock;
use std::time::Duration as StdDuration;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;
use wasmagenthq_control_plane::gateway::{GatewayState, gateway_router};
use wasmagenthq_control_plane::journal::NewTask;
use wasmagenthq_control_plane::postgres::{OperationReservation, PostgresJournal};
use wasmagenthq_control_plane::token::{TaskIdentity, TaskTokenSigner};

static DATABASE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

async fn journal() -> Option<(MutexGuard<'static, ()>, PostgresJournal)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let guard = DATABASE_LOCK.get_or_init(|| Mutex::new(())).lock().await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect dedicated PostgreSQL test database");
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
        .execute(&pool)
        .await
        .expect("reset dedicated PostgreSQL test database");
    let journal = PostgresJournal::new(pool);
    journal.migrate().await.expect("migrate test database");
    Some((guard, journal))
}

fn task(key: &str, agent_name: &str, parent_id: Option<uuid::Uuid>) -> NewTask {
    NewTask {
        idempotency_key: key.into(),
        agent_name: agent_name.into(),
        image_digest: format!("ghcr.io/acme/{agent_name}@sha256:{}", "a".repeat(64)),
        objective: format!("objective for {agent_name}"),
        capabilities: vec!["model.invoke".into()],
        parent_id,
        runtime_revision: "c".repeat(64),
        runtime_service_name: agent_name.into(),
    }
}

fn limits(max_children: u32, max_duration: u32, max_tokens: u64) -> Value {
    json!({
        "maxChildTasks": max_children,
        "maxDurationSeconds": max_duration,
        "maxModelTokens": max_tokens
    })
}

fn signer() -> TaskTokenSigner {
    TaskTokenSigner::new(
        b"integration-secret-at-least-thirty-two-bytes",
        "capability-gateway",
        Duration::minutes(5),
    )
}

fn model_request(token: &str, key: &str, max_output_tokens: u32) -> axum::http::Request<Body> {
    axum::http::Request::post("/v1/capabilities/model.invoke")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "idempotencyKey": key,
                "profile": "reasoning",
                "messages": [{"role": "user", "content": "hello"}],
                "maxOutputTokens": max_output_tokens
            })
            .to_string(),
        ))
        .unwrap()
}

fn web_request(token: &str) -> axum::http::Request<Body> {
    axum::http::Request::post("/v1/capabilities/web.search")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({"query": "wasm"}).to_string()))
        .unwrap()
}

struct CountingSearch(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl wasmagenthq_control_plane::providers::WebSearchProvider for CountingSearch {
    async fn search(
        &self,
        _: &str,
        _: usize,
    ) -> Result<
        Vec<wasmagenthq_control_plane::providers::SearchResultItem>,
        wasmagenthq_control_plane::providers::ProviderError,
    > {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![
            wasmagenthq_control_plane::providers::SearchResultItem {
                title: "Found".into(),
                url: "https://example.org/".into(),
                snippet: "text".into(),
            },
        ])
    }
}

#[tokio::test]
async fn search_replay_is_persisted_and_actual_model_usage_consumes_budget() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut request_task = task("provider-journal", "researcher", None);
    request_task.capabilities = vec!["web.search".into(), "model.invoke".into()];
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 10))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    let provider = std::sync::Arc::new(CountingSearch(0.into()));
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_search_provider(provider.clone()),
    );
    let first = app.clone().oneshot(web_request(&token)).await.unwrap();
    assert_eq!(first.status(), 200);
    let first = first.into_body().collect().await.unwrap().to_bytes();
    let second = app.oneshot(web_request(&token)).await.unwrap();
    assert_eq!(second.status(), 200);
    assert_eq!(
        first,
        second.into_body().collect().await.unwrap().to_bytes()
    );
    assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "real-model",
            "model.invoke",
            &json!({"maxOutputTokens": 5, "reservedPromptTokens": 4}),
        )
        .await
        .unwrap();
    journal
        .complete_operation(
            task.id,
            claim.fence,
            "real-model",
            &json!({"result":{"usage":{"inputTokens":7,"outputTokens":2,"totalTokens":9}}}),
        )
        .await
        .unwrap();
    let error = journal
        .reserve_operation(
            task.id,
            claim.fence,
            "excess",
            "model.invoke",
            &json!({"maxOutputTokens":2}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
}

async fn response_json(response: axum::response::Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

async fn test_pool(max_connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .connect(&std::env::var("TEST_DATABASE_URL").unwrap())
        .await
        .expect("connect to the dedicated PostgreSQL test database")
}

async fn block_table_writes<'a>(pool: &'a PgPool, table: &str) -> Transaction<'a, Postgres> {
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query(&format!("LOCK TABLE {table} IN SHARE MODE"))
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker
}

async fn block_operation_writes(pool: &PgPool) -> Transaction<'_, Postgres> {
    block_table_writes(pool, "operations").await
}

async fn set_duration_to_expire_after_initial_check(pool: &PgPool, task_id: uuid::Uuid) {
    let affected = sqlx::query(
        "UPDATE tasks t SET created_at = clock_timestamp() \
           - ((p.limits->>'maxDurationSeconds')::bigint * interval '1 second') \
           + interval '2 seconds' FROM policy_snapshots p \
         WHERE t.id = $1 AND p.id = t.policy_snapshot_id",
    )
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);
}

async fn wait_for_table_write_blocked_before_duration_expiry(
    pool: &PgPool,
    table: &str,
    task_id: uuid::Uuid,
) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (blocked,): (bool,) = sqlx::query_as(
                "SELECT EXISTS ( \
                   SELECT 1 FROM pg_locks waiting \
                   JOIN pg_stat_activity activity ON activity.pid = waiting.pid \
                   WHERE waiting.locktype = 'relation' \
                     AND waiting.database = (SELECT oid FROM pg_database \
                                             WHERE datname = current_database()) \
                     AND waiting.relation = $1::regclass \
                     AND waiting.mode = 'RowExclusiveLock' \
                     AND waiting.granted = false \
                     AND activity.datname = current_database() \
                     AND activity.wait_event_type = 'Lock' \
                 )",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                let (within_duration,): (bool,) = sqlx::query_as(
                    "SELECT clock_timestamp() < t.created_at \
                       + ((p.limits->>'maxDurationSeconds')::bigint * interval '1 second') \
                     FROM tasks t JOIN policy_snapshots p ON p.id = t.policy_snapshot_id \
                     WHERE t.id = $1",
                )
                .bind(task_id)
                .fetch_one(pool)
                .await
                .unwrap();
                assert!(
                    within_duration,
                    "{table} DML was not observed blocked before database duration expiry"
                );
                break;
            }
            // sdlc-keep-reason: Pace lock observation within the five-second test timeout.
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("DML did not wait on the requested table SHARE lock");
}

async fn wait_for_database_duration_expiry(pool: &PgPool, task_id: uuid::Uuid) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (expired,): (bool,) = sqlx::query_as(
                "SELECT clock_timestamp() >= t.created_at \
                   + ((p.limits->>'maxDurationSeconds')::bigint * interval '1 second') \
                 FROM tasks t JOIN policy_snapshots p ON p.id = t.policy_snapshot_id \
                 WHERE t.id = $1",
            )
            .bind(task_id)
            .fetch_one(pool)
            .await
            .unwrap();
            if expired {
                break;
            }
            // sdlc-keep-reason: Pace database-clock observation within the five-second test timeout.
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("database clock did not cross the duration deadline");
}

async fn set_lease_to_expire_after_initial_check(pool: &PgPool, task_id: uuid::Uuid, fence: i64) {
    let affected = sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() + interval '2 seconds' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task_id)
    .bind(fence)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);
}

async fn wait_for_operation_write_blocked_before_expiry(
    pool: &PgPool,
    task_id: uuid::Uuid,
    fence: i64,
) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (blocked,): (bool,) = sqlx::query_as(
                "SELECT EXISTS ( \
                   SELECT 1 FROM pg_locks waiting \
                   JOIN pg_stat_activity activity ON activity.pid = waiting.pid \
                   WHERE waiting.locktype = 'relation' \
                     AND waiting.database = (SELECT oid FROM pg_database \
                                             WHERE datname = current_database()) \
                     AND waiting.relation = 'operations'::regclass \
                     AND waiting.mode = 'RowExclusiveLock' \
                     AND waiting.granted = false \
                     AND activity.datname = current_database() \
                     AND activity.wait_event_type = 'Lock' \
                     AND EXISTS (SELECT 1 FROM pg_locks blocker \
                                 WHERE blocker.relation = waiting.relation \
                                   AND blocker.mode = 'ShareLock' \
                                   AND blocker.granted = true) \
                 )",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                let (lease_is_active,): (bool,) = sqlx::query_as(
                    "SELECT expires_at > clock_timestamp() FROM leases \
                     WHERE task_id = $1 AND fence = $2",
                )
                .bind(task_id)
                .bind(fence)
                .fetch_one(pool)
                .await
                .unwrap();
                assert!(
                    lease_is_active,
                    "operation DML was not observed blocked before database lease expiry"
                );
                break;
            }
            // sdlc-keep-reason: Pace operation-lock observation within the five-second test timeout.
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("operation DML did not wait on the operations table SHARE lock");
}

async fn wait_for_database_lease_expiry(pool: &PgPool, task_id: uuid::Uuid, fence: i64) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let (expired,): (bool,) = sqlx::query_as(
                "SELECT expires_at <= clock_timestamp() FROM leases \
                 WHERE task_id = $1 AND fence = $2",
            )
            .bind(task_id)
            .bind(fence)
            .fetch_one(pool)
            .await
            .unwrap();
            if expired {
                break;
            }
            // sdlc-keep-reason: Pace lease-expiry observation within the five-second test timeout.
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("database clock did not cross the lease expiry");
}

#[tokio::test]
async fn expired_lease_precedes_cancellation_and_expired_duration_for_gateway_authorization() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut request_task = task("expired-cancelled-lease", "researcher", None);
    request_task.capabilities = vec!["web.search".into()];
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 100))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    journal.request_cancel(task.id).await.unwrap();

    let database_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    let affected = sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(claim.fence)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);
    let affected = sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '120 seconds' WHERE id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);

    let response = gateway_router(GatewayState::new(signer(), journal))
        .oneshot(web_request(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response_json(response).await,
        json!({"error": "lease_expired"})
    );
}

#[tokio::test]
async fn cancellation_precedes_expired_duration_when_lease_is_active() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut request_task = task("live-cancelled-lease", "researcher", None);
    request_task.capabilities = vec!["web.search".into()];
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 100))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    journal.request_cancel(task.id).await.unwrap();
    let pool = test_pool(1).await;
    let affected = sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '120 seconds' WHERE id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);

    let response = gateway_router(GatewayState::new(signer(), journal))
        .oneshot(web_request(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response_json(response).await,
        json!({"error": "operation_conflict"})
    );
}

#[tokio::test]
async fn operation_insert_rechecks_lease_expiry_after_initial_validation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("insert-expiry-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"query": "wasm"});
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_lease_to_expire_after_initial_check(&pool, task.id, first_claim.fence).await;

    let racing_journal = journal.clone();
    let racing_request = request.clone();
    let operation = tokio::spawn(async move {
        racing_journal
            .reserve_operation(
                task.id,
                first_claim.fence,
                "insert-expiry-race",
                "web.search",
                &racing_request,
            )
            .await
    });
    wait_for_operation_write_blocked_before_expiry(&pool, task.id, first_claim.fence).await;
    wait_for_database_lease_expiry(&pool, task.id, first_claim.fence).await;
    assert!(
        journal
            .claim("reclaim-while-insert-is-blocked", 30)
            .await
            .unwrap()
            .is_none(),
        "the locked task must be skipped while the expired writer still owns its row lock"
    );
    blocker.commit().await.unwrap();

    let error = operation.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "task lease expired");
    let (operation_count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM operations WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind("insert-expiry-race")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(operation_count, 0, "expired INSERT must roll back");

    let fresh_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(fresh_claim.fence > first_claim.fence);
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "insert-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let response = json!({"results": ["fresh fence"]});
    journal
        .complete_operation(task.id, fresh_claim.fence, "insert-expiry-race", &response)
        .await
        .unwrap();
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "insert-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Replay(response)
    );
}

#[tokio::test]
async fn operation_adoption_rechecks_lease_expiry_after_initial_validation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("adoption-expiry-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"query": "wasm"});
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                first_claim.fence,
                "adoption-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let pool = test_pool(5).await;
    sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(first_claim.fence)
    .execute(&pool)
    .await
    .unwrap();
    let second_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(second_claim.fence > first_claim.fence);

    let blocker = block_operation_writes(&pool).await;
    set_lease_to_expire_after_initial_check(&pool, task.id, second_claim.fence).await;
    let racing_journal = journal.clone();
    let racing_request = request.clone();
    let operation = tokio::spawn(async move {
        racing_journal
            .reserve_operation(
                task.id,
                second_claim.fence,
                "adoption-expiry-race",
                "web.search",
                &racing_request,
            )
            .await
    });
    wait_for_operation_write_blocked_before_expiry(&pool, task.id, second_claim.fence).await;
    wait_for_database_lease_expiry(&pool, task.id, second_claim.fence).await;
    assert!(
        journal
            .claim("reclaim-while-adoption-is-blocked", 30)
            .await
            .unwrap()
            .is_none()
    );
    blocker.commit().await.unwrap();

    let error = operation.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "task lease expired");
    let protected: (i64, String, Option<Value>) = sqlx::query_as(
        "SELECT fence, status, response FROM operations \
         WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind("adoption-expiry-race")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(protected, (first_claim.fence, "Started".into(), None));

    let fresh_claim = journal.claim("worker-c", 30).await.unwrap().unwrap();
    assert!(fresh_claim.fence > second_claim.fence);
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "adoption-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let response = json!({"results": ["adopted by fresh fence"]});
    journal
        .complete_operation(
            task.id,
            fresh_claim.fence,
            "adoption-expiry-race",
            &response,
        )
        .await
        .unwrap();
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "adoption-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Replay(response)
    );
}

#[tokio::test]
async fn operation_completion_rechecks_lease_expiry_after_initial_validation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("completion-expiry-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"query": "wasm"});
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                first_claim.fence,
                "completion-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_lease_to_expire_after_initial_check(&pool, task.id, first_claim.fence).await;

    let racing_journal = journal.clone();
    let operation = tokio::spawn(async move {
        racing_journal
            .complete_operation(
                task.id,
                first_claim.fence,
                "completion-expiry-race",
                &json!({"results": ["must not persist"]}),
            )
            .await
    });
    wait_for_operation_write_blocked_before_expiry(&pool, task.id, first_claim.fence).await;
    wait_for_database_lease_expiry(&pool, task.id, first_claim.fence).await;
    assert!(
        journal
            .claim("reclaim-while-completion-is-blocked", 30)
            .await
            .unwrap()
            .is_none()
    );
    blocker.commit().await.unwrap();

    let error = operation.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "task lease expired");
    let protected: (i64, String, Option<Value>) = sqlx::query_as(
        "SELECT fence, status, response FROM operations \
         WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind("completion-expiry-race")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(protected, (first_claim.fence, "Started".into(), None));

    let fresh_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(fresh_claim.fence > first_claim.fence);
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "completion-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let response = json!({"results": ["fresh completion"]});
    journal
        .complete_operation(
            task.id,
            fresh_claim.fence,
            "completion-expiry-race",
            &response,
        )
        .await
        .unwrap();
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "completion-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Replay(response)
    );
}

#[tokio::test]
async fn operation_failure_rechecks_lease_expiry_after_initial_validation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("failure-expiry-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"query": "wasm"});
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                first_claim.fence,
                "failure-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_lease_to_expire_after_initial_check(&pool, task.id, first_claim.fence).await;

    let racing_journal = journal.clone();
    let operation = tokio::spawn(async move {
        racing_journal
            .fail_operation(
                task.id,
                first_claim.fence,
                "failure-expiry-race",
                &json!({"error": "must not persist"}),
            )
            .await
    });
    wait_for_operation_write_blocked_before_expiry(&pool, task.id, first_claim.fence).await;
    wait_for_database_lease_expiry(&pool, task.id, first_claim.fence).await;
    assert!(
        journal
            .claim("reclaim-while-failure-is-blocked", 30)
            .await
            .unwrap()
            .is_none()
    );
    blocker.commit().await.unwrap();

    let error = operation.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "task lease expired");
    let protected: (i64, String, Option<Value>) = sqlx::query_as(
        "SELECT fence, status, response FROM operations \
         WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind("failure-expiry-race")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(protected, (first_claim.fence, "Started".into(), None));

    let fresh_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(fresh_claim.fence > first_claim.fence);
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                fresh_claim.fence,
                "failure-expiry-race",
                "web.search",
                &request,
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let response = json!({"error": "fresh failure"});
    journal
        .fail_operation(task.id, fresh_claim.fence, "failure-expiry-race", &response)
        .await
        .unwrap();
    let failed: (i64, String, Option<Value>) = sqlx::query_as(
        "SELECT fence, status, response FROM operations \
         WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind("failure-expiry-race")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failed, (fresh_claim.fence, "Failed".into(), Some(response)));
    journal
        .validate_attempt(task.id, fresh_claim.fence)
        .await
        .unwrap();
}

#[tokio::test]
async fn expired_lease_rejects_capabilities_and_operation_mutations_before_reclaim() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut request_task = task("lease-expiry", "researcher", None);
    request_task.capabilities = vec!["model.invoke".into(), "web.search".into()];
    let mut immediate_request = task("immediate-lease-expiry", "researcher", None);
    immediate_request.capabilities = vec!["model.invoke".into(), "web.search".into()];
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 100))
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let first_token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name.clone(),
                image_digest: task.image_digest.clone(),
                attempt_fence: first_claim.fence,
                capabilities: request_task.capabilities.clone(),
            },
            Utc::now(),
        )
        .unwrap();
    let app = gateway_router(GatewayState::new(signer(), journal.clone()));

    assert_eq!(
        app.clone()
            .oneshot(web_request(&first_token))
            .await
            .unwrap()
            .status(),
        200,
        "web.search must succeed before lease expiry"
    );
    assert_eq!(
        app.clone()
            .oneshot(model_request(&first_token, "completed-before-expiry", 5))
            .await
            .unwrap()
            .status(),
        200,
        "model.invoke must reserve and complete before lease expiry"
    );
    let operation_request = json!({"probe": true});
    for key in ["complete-after-expiry", "fail-after-expiry"] {
        assert_eq!(
            journal
                .reserve_operation(
                    task.id,
                    first_claim.fence,
                    key,
                    "web.search",
                    &operation_request,
                )
                .await
                .unwrap(),
            wasmagenthq_control_plane::postgres::OperationReservation::Reserved
        );
    }

    let database_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let inspection_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to inspect the dedicated PostgreSQL test database");
    let affected = sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(first_claim.fence)
    .execute(&inspection_pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);

    for response in [
        app.clone()
            .oneshot(web_request(&first_token))
            .await
            .unwrap(),
        app.clone()
            .oneshot(model_request(&first_token, "expired-new-operation", 5))
            .await
            .unwrap(),
        app.clone()
            .oneshot(model_request(&first_token, "completed-before-expiry", 5))
            .await
            .unwrap(),
    ] {
        assert_eq!(response.status(), 401);
        assert_eq!(
            response_json(response).await,
            json!({"error": "lease_expired"})
        );
    }

    for error in [
        journal
            .complete_operation(
                task.id,
                first_claim.fence,
                "complete-after-expiry",
                &json!({"ok": true}),
            )
            .await
            .unwrap_err(),
        journal
            .fail_operation(
                task.id,
                first_claim.fence,
                "fail-after-expiry",
                &json!({"error": "provider_error"}),
            )
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.to_string(), "task lease expired");
    }

    let (expired_operation_count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM operations WHERE task_id = $1 \
         AND idempotency_key = 'expired-new-operation'",
    )
    .bind(task.id)
    .fetch_one(&inspection_pool)
    .await
    .unwrap();
    assert_eq!(expired_operation_count, 0);
    let protected_operations: Vec<(String, String, Option<Value>)> = sqlx::query_as(
        "SELECT idempotency_key, status, response FROM operations WHERE task_id = $1 \
         AND idempotency_key IN ('complete-after-expiry', 'fail-after-expiry') \
         ORDER BY idempotency_key",
    )
    .bind(task.id)
    .fetch_all(&inspection_pool)
    .await
    .unwrap();
    assert_eq!(
        protected_operations,
        vec![
            ("complete-after-expiry".into(), "Started".into(), None),
            ("fail-after-expiry".into(), "Started".into(), None),
        ]
    );
    let (current_fence,): (i64,) = sqlx::query_as("SELECT current_fence FROM tasks WHERE id = $1")
        .bind(task.id)
        .fetch_one(&inspection_pool)
        .await
        .unwrap();
    assert_eq!(current_fence, first_claim.fence);

    let second_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(second_claim.fence > first_claim.fence);
    let second_token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: second_claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(web_request(&second_token))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.clone()
            .oneshot(model_request(&second_token, "new-fence-operation", 5))
            .await
            .unwrap()
            .status(),
        200
    );

    let immediate_task = journal
        .submit(&immediate_request, "researcher", &[], &limits(0, 120, 100))
        .await
        .unwrap();
    let immediate_claim = journal.claim("worker-c", 0).await.unwrap().unwrap();
    assert_eq!(immediate_claim.task.id, immediate_task.id);
    let immediate_token = signer()
        .issue(
            &TaskIdentity {
                task_uid: immediate_task.id.to_string(),
                agent_name: immediate_task.agent_name,
                image_digest: immediate_task.image_digest,
                attempt_fence: immediate_claim.fence,
                capabilities: vec!["model.invoke".into(), "web.search".into()],
            },
            Utc::now(),
        )
        .unwrap();
    for response in [
        app.clone()
            .oneshot(web_request(&immediate_token))
            .await
            .unwrap(),
        app.oneshot(model_request(&immediate_token, "immediate-expired", 5))
            .await
            .unwrap(),
    ] {
        assert_eq!(response.status(), 401);
        assert_eq!(
            response_json(response).await,
            json!({"error": "lease_expired"})
        );
    }
    let (immediate_operation_count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM operations WHERE task_id = $1 \
         AND idempotency_key = 'immediate-expired'",
    )
    .bind(immediate_task.id)
    .fetch_one(&inspection_pool)
    .await
    .unwrap();
    assert_eq!(immediate_operation_count, 0);
}

#[tokio::test]
async fn newer_fence_adopts_exact_started_operation_only() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("operation-adoption", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"maxOutputTokens": 5, "profile": "reasoning", "messages": []});
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                first_claim.fence,
                "operation-key",
                "model.invoke",
                &request,
            )
            .await
            .unwrap(),
        wasmagenthq_control_plane::postgres::OperationReservation::Reserved
    );
    let database_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(first_claim.fence)
    .execute(&pool)
    .await
    .unwrap();
    let second_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(second_claim.fence > first_claim.fence);

    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                second_claim.fence,
                "operation-key",
                "model.invoke",
                &request,
            )
            .await
            .unwrap(),
        wasmagenthq_control_plane::postgres::OperationReservation::Reserved
    );
    let stale = journal
        .reserve_operation(
            task.id,
            first_claim.fence,
            "stale-key",
            "model.invoke",
            &request,
        )
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("fence is stale"), "{stale:#}");
    let conflict = journal
        .reserve_operation(
            task.id,
            second_claim.fence,
            "operation-key",
            "model.invoke",
            &json!({"maxOutputTokens": 4, "profile": "reasoning", "messages": []}),
        )
        .await
        .unwrap_err();
    assert!(
        conflict.to_string().contains("different input"),
        "{conflict:#}"
    );
    journal
        .complete_operation(
            task.id,
            second_claim.fence,
            "operation-key",
            &json!({"result": {"text": "adopted", "usage": {"outputTokens": 1}}}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_child_atomically_fails_waiting_parent() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("failed-parent", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 120, 100),
        )
        .await
        .unwrap();
    let parent_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let child = journal
        .delegate(
            parent.id,
            parent_claim.fence,
            "failed-child",
            &task("failed-child", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 1, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let child_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    assert_eq!(child_claim.task.id, child.id);

    journal
        .mark_failed(child.id, child_claim.fence, "child failed")
        .await
        .unwrap();

    let parent = journal
        .task_by_submission_key("failed-parent")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent.phase, "Failed");
}

#[tokio::test]
async fn cancelled_running_child_atomically_cancels_waiting_parent() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("cancelled-parent", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 120, 100),
        )
        .await
        .unwrap();
    let parent_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let child = journal
        .delegate(
            parent.id,
            parent_claim.fence,
            "cancelled-child",
            &task("cancelled-child", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 1, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let child_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    assert_eq!(child_claim.task.id, child.id);

    journal.request_cancel(child.id).await.unwrap();
    journal
        .acknowledge_cancel(child.id, child_claim.fence)
        .await
        .unwrap();

    let parent = journal
        .task_by_submission_key("cancelled-parent")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent.phase, "Cancelled");
}

#[tokio::test]
async fn crashed_cancelled_child_is_finalized_after_lease_expiry() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("crashed-cancel-parent", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 120, 100),
        )
        .await
        .unwrap();
    let parent_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let child = journal
        .delegate(
            parent.id,
            parent_claim.fence,
            "crashed-cancel-child",
            &task("crashed-cancel-child", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 1, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let child_claim = journal.claim("worker", 0).await.unwrap().unwrap();
    assert_eq!(child_claim.task.id, child.id);
    journal.request_cancel(child.id).await.unwrap();

    assert!(
        journal
            .claim("recovery-worker", 30)
            .await
            .unwrap()
            .is_none()
    );
    let parent = journal
        .task_by_submission_key("crashed-cancel-parent")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent.phase, "Cancelled");
}

#[tokio::test]
async fn duration_exhausted_child_atomically_fails_waiting_parent() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("duration-parent", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 120, 100),
        )
        .await
        .unwrap();
    let parent_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .delegate(
            parent.id,
            parent_claim.fence,
            "duration-child",
            &task("duration-child", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 1, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 0, 100),
        )
        .await
        .unwrap();

    assert!(journal.claim("worker", 30).await.unwrap().is_none());
    let parent = journal
        .task_by_submission_key("duration-parent")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent.phase, "Failed");
}

#[tokio::test]
async fn checkpoint_rejects_work_after_database_duration_boundary() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("checkpoint-duration-boundary", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let pool = test_pool(1).await;
    sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '10 seconds' WHERE id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();

    let error = journal
        .checkpoint(
            task.id,
            claim.fence,
            "expired-checkpoint",
            &json!({"step": 1}),
        )
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (checkpoint_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM checkpoints WHERE task_id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(checkpoint_count, 0);
}

#[tokio::test]
async fn checkpoint_rechecks_duration_after_initial_validation_before_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("checkpoint-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let pool = test_pool(5).await;
    let blocker = block_table_writes(&pool, "checkpoints").await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;

    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .checkpoint(
                task.id,
                claim.fence,
                "duration-race-checkpoint",
                &json!({"step": 1}),
            )
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "checkpoints", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (checkpoint_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM checkpoints WHERE task_id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(checkpoint_count, 0, "expired checkpoint must roll back");
}

#[tokio::test]
async fn delegation_rechecks_duration_before_new_child_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("delegation-duration-race", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let pool = test_pool(5).await;
    let blocker = block_table_writes(&pool, "checkpoints").await;
    set_duration_to_expire_after_initial_check(&pool, parent.id).await;
    let racing_journal = journal.clone();
    let child_request = task("duration-race-child", "researcher", Some(parent.id));
    let write = tokio::spawn(async move {
        racing_journal
            .delegate(
                parent.id,
                claim.fence,
                "duration-race-child",
                &child_request,
                "researcher",
                &json!({"revision": 1}),
                &[],
                &limits(0, 10, 100),
            )
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "checkpoints", parent.id).await;
    wait_for_database_duration_expiry(&pool, parent.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (children,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM parent_child_links WHERE parent_task_id = $1")
            .bind(parent.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(children, 0, "expired delegation must roll back atomically");
}

#[tokio::test]
async fn model_reservation_rechecks_duration_before_operation_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("model-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;
    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .reserve_operation(
                task.id,
                claim.fence,
                "duration-race-model",
                "model.invoke",
                &json!({"maxOutputTokens": 10}),
            )
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "operations", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (operation_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM operations WHERE task_id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(operation_count, 0, "expired reservation must roll back");
}

#[tokio::test]
async fn model_adoption_rechecks_duration_before_fence_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("model-adoption-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"maxOutputTokens": 10});
    journal
        .reserve_operation(
            task.id,
            first_claim.fence,
            "duration-race-adoption",
            "model.invoke",
            &request,
        )
        .await
        .unwrap();
    let pool = test_pool(5).await;
    sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(first_claim.fence)
    .execute(&pool)
    .await
    .unwrap();
    let second_claim = journal.claim("worker-b", 30).await.unwrap().unwrap();
    let blocker = block_operation_writes(&pool).await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;
    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .reserve_operation(
                task.id,
                second_claim.fence,
                "duration-race-adoption",
                "model.invoke",
                &request,
            )
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "operations", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (persisted_fence,): (i64,) = sqlx::query_as(
        "SELECT fence FROM operations WHERE task_id = $1 AND idempotency_key = 'duration-race-adoption'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(persisted_fence, first_claim.fence);
}

#[tokio::test]
async fn operation_completion_rechecks_duration_before_response_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("completion-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(task.id, claim.fence, "completion", "web.search", &json!({}))
        .await
        .unwrap();
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;
    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .complete_operation(task.id, claim.fence, "completion", &json!({"ok": true}))
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "operations", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (status, response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status, response FROM operations WHERE task_id = $1 AND idempotency_key = 'completion'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), response), ("Started", None));
}

#[tokio::test]
async fn operation_failure_rechecks_duration_before_response_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("failure-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(task.id, claim.fence, "failure", "web.search", &json!({}))
        .await
        .unwrap();
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;
    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .fail_operation(
                task.id,
                claim.fence,
                "failure",
                &json!({"error": "provider"}),
            )
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "operations", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (status, response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status, response FROM operations WHERE task_id = $1 AND idempotency_key = 'failure'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), response), ("Started", None));
}

#[tokio::test]
async fn terminal_result_rechecks_duration_before_task_commit() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("terminal-duration-race", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let pool = test_pool(5).await;
    let blocker = block_table_writes(&pool, "results").await;
    set_duration_to_expire_after_initial_check(&pool, task.id).await;
    let racing_journal = journal.clone();
    let write = tokio::spawn(async move {
        racing_journal
            .commit_result(task.id, claim.fence, "terminal", &json!({"ok": true}))
            .await
    });
    wait_for_table_write_blocked_before_duration_expiry(&pool, "results", task.id).await;
    wait_for_database_duration_expiry(&pool, task.id).await;
    blocker.commit().await.unwrap();

    let error = write.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "maxDurationSeconds limit exceeded");
    let (result_count, phase): (i64, String) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM results WHERE task_id = $1), phase FROM tasks WHERE id = $1",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((result_count, phase.as_str()), (0, "Running"));
}

#[tokio::test]
async fn gateway_enforces_cumulative_snapshotted_max_model_tokens() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("model-budget", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: vec!["model.invoke".into()],
            },
            Utc::now(),
        )
        .unwrap();
    let app = gateway_router(GatewayState::new(signer(), journal));

    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "first", 6))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "second", 6))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.oneshot(model_request(&token, "third", 9))
            .await
            .unwrap()
            .status(),
        403
    );
}

struct CountingModel(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl wasmagenthq_control_plane::providers::ModelProvider for CountingModel {
    async fn invoke(
        &self,
        _: &wasmagenthq_protocol::ModelInvokeRequest,
    ) -> Result<
        wasmagenthq_control_plane::providers::ModelProviderOutput,
        wasmagenthq_control_plane::providers::ProviderError,
    > {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(wasmagenthq_control_plane::providers::ModelProviderOutput {
            text: "answer".into(),
            profile: "reasoning".into(),
            prompt_tokens: 7,
            completion_tokens: 2,
            total_tokens: 9,
        })
    }
}

#[tokio::test]
async fn real_model_reserves_prompt_before_invocation_and_reconciles_actual_usage() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("real-model-budget", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 155),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: vec!["model.invoke".into()],
            },
            Utc::now(),
        )
        .unwrap();
    let provider = std::sync::Arc::new(CountingModel(0.into()));
    let metrics =
        std::sync::Arc::new(wasmagenthq_control_plane::metrics::ControlPlaneMetrics::default());
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone())
            .with_model_provider(provider.clone())
            .with_metrics(metrics.clone()),
    );
    let oversized_prompt = axum::http::Request::post("/v1/capabilities/model.invoke")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({"idempotencyKey":"large","profile":"reasoning","messages":[{"role":"user","content":"x".repeat(200)}],"maxOutputTokens":1}).to_string())).unwrap();
    assert_eq!(
        app.clone()
            .oneshot(oversized_prompt)
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "first", 5))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "second", 5))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.oneshot(model_request(&token, "third", 5))
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(metrics.render().contains(
        "wasmagenthq_capability_denied_total{capability=\"model.invoke\",reason=\"limit_exceeded\"} 2\n"
    ));
}

#[tokio::test]
async fn total_usage_above_prompt_and_output_reservation_is_rejected() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("total-overuse", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 20),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "first",
            "model.invoke",
            &json!({"maxOutputTokens":5,"reservedPromptTokens":5}),
        )
        .await
        .unwrap();
    let error = journal
        .complete_operation(
            task.id,
            claim.fence,
            "first",
            &json!({"result":{"usage":{"inputTokens":9,"outputTokens":2,"totalTokens":11}}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
    let pool = test_pool(1).await;
    let (status, response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status, response FROM operations WHERE task_id=$1 AND idempotency_key='first'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), response), ("Started", None));
}

struct OverusingModel(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl wasmagenthq_control_plane::providers::ModelProvider for OverusingModel {
    async fn invoke(
        &self,
        _: &wasmagenthq_protocol::ModelInvokeRequest,
    ) -> Result<
        wasmagenthq_control_plane::providers::ModelProviderOutput,
        wasmagenthq_control_plane::providers::ProviderError,
    > {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(wasmagenthq_control_plane::providers::ModelProviderOutput {
            text: "answer".into(),
            profile: "reasoning".into(),
            prompt_tokens: 298,
            completion_tokens: 2,
            total_tokens: 300,
        })
    }
}

#[tokio::test]
async fn real_model_overage_is_failed_accounted_and_never_reexecuted() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("actual-overage", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 200),
        )
        .await
        .unwrap();
    let first = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let issue = |fence| {
        signer()
            .issue(
                &TaskIdentity {
                    task_uid: task.id.to_string(),
                    agent_name: task.agent_name.clone(),
                    image_digest: task.image_digest.clone(),
                    attempt_fence: fence,
                    capabilities: vec!["model.invoke".into()],
                },
                Utc::now(),
            )
            .unwrap()
    };
    let provider = std::sync::Arc::new(OverusingModel(0.into()));
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone()).with_model_provider(provider.clone()),
    );
    let first_token = issue(first.fence);
    assert_eq!(
        app.clone()
            .oneshot(model_request(&first_token, "paid", 5))
            .await
            .unwrap()
            .status(),
        403
    );
    let pool = test_pool(2).await;
    let (request, status, response, reserved): (Value, String, Value, i64) = sqlx::query_as(
        "SELECT request, status, response, reserved_model_tokens FROM operations WHERE task_id=$1 AND idempotency_key='paid'"
    ).bind(task.id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        request,
        json!({"idempotencyKey":"paid","profile":"reasoning","messages":[{"role":"user","content":"hello"}],"maxOutputTokens":5})
    );
    assert_eq!(status, "Failed");
    assert_eq!(response["usage"]["totalTokens"], 300);
    assert!(reserved < 200);
    assert_eq!(
        app.clone()
            .oneshot(model_request(&first_token, "other", 1))
            .await
            .unwrap()
            .status(),
        403
    );
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    let second = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert_eq!(
        app.oneshot(model_request(&issue(second.fence), "paid", 5))
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reserved_paid_work_is_counted_and_not_adopted_after_fence_change() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("pending-paid", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 200),
        )
        .await
        .unwrap();
    let first = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = json!({"idempotencyKey":"paid","profile":"reasoning","messages":[{"role":"user","content":"hello"}],"maxOutputTokens":5});
    journal
        .reserve_model_with_budget(task.id, first.fence, "paid", &request, 142)
        .await
        .unwrap();
    assert!(
        journal
            .reserve_model_with_budget(task.id, first.fence, "other", &request, 100)
            .await
            .is_err()
    );
    let pool = test_pool(2).await;
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    let second = journal.claim("worker-b", 30).await.unwrap().unwrap();
    assert!(
        journal
            .reserve_model_with_budget(task.id, second.fence, "paid", &request, 142)
            .await
            .is_err()
    );
    let failure = json!({"error":"limit_exceeded","usage":{"totalTokens":300}});
    assert!(
        journal
            .finish_reserved_model(task.id, first.fence, "paid", &failure, true)
            .await
            .is_err()
    );
    let (status, response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status,response FROM operations WHERE task_id=$1 AND idempotency_key='paid'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status, response), ("Started".into(), None));
    assert!(
        journal
            .reserve_model_with_budget(task.id, second.fence, "other", &request, 100)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn legacy_records_replay_and_uncertain_paid_search_is_not_adopted() {
    use sha2::{Digest, Sha256};
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut definition = task("legacy-provider-operations", "researcher", None);
    definition.capabilities = vec!["model.invoke".into(), "web.search".into()];
    let task = journal
        .submit(&definition, "researcher", &[], &limits(0, 120, 1000))
        .await
        .unwrap();
    let first = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let request = |key| json!({"idempotencyKey":key,"profile":"reasoning","messages":[{"role":"user","content":"hello"}],"maxOutputTokens":5});
    let old_model_response = json!({"result":{"text":"old","usage":{"outputTokens":2}}});
    journal
        .reserve_operation(
            task.id,
            first.fence,
            "model-completed",
            "model.invoke",
            &request("model-completed"),
        )
        .await
        .unwrap();
    journal
        .complete_operation(task.id, first.fence, "model-completed", &old_model_response)
        .await
        .unwrap();
    let mut previous_revision = request("model-with-reservation");
    previous_revision["reservedPromptTokens"] = json!(137);
    journal
        .reserve_operation(
            task.id,
            first.fence,
            "model-with-reservation",
            "model.invoke",
            &previous_revision,
        )
        .await
        .unwrap();
    journal
        .complete_operation(
            task.id,
            first.fence,
            "model-with-reservation",
            &old_model_response,
        )
        .await
        .unwrap();
    journal
        .reserve_operation(
            task.id,
            first.fence,
            "model-started",
            "model.invoke",
            &request("model-started"),
        )
        .await
        .unwrap();
    let normalized = json!({"query":"wasm","maxResults":5});
    let old_key = format!(
        "{}:web.search:{:x}",
        task.id,
        Sha256::digest(normalized.to_string().as_bytes())
    );
    let old_search_response = json!({"taskUid":task.id.to_string(),"query":"wasm","results":[{"title":"old","url":"https://example.org/","snippet":"old"}]});
    journal
        .reserve_operation(task.id, first.fence, &old_key, "web.search", &normalized)
        .await
        .unwrap();
    journal
        .complete_operation(task.id, first.fence, &old_key, &old_search_response)
        .await
        .unwrap();
    let pending = json!({"query":"pending","maxResults":5});
    let pending_key = format!(
        "{}:web.search:{:x}",
        task.id,
        Sha256::digest(pending.to_string().as_bytes())
    );
    journal
        .reserve_operation(task.id, first.fence, &pending_key, "web.search", &pending)
        .await
        .unwrap();
    let pool = test_pool(2).await;
    sqlx::query(
        "UPDATE leases SET expires_at=clock_timestamp()-interval '1 second' WHERE task_id=$1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    let second = journal.claim("worker-b", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name.clone(),
                image_digest: task.image_digest.clone(),
                attempt_fence: second.fence,
                capabilities: definition.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    let model = std::sync::Arc::new(CountingModel(0.into()));
    let search = std::sync::Arc::new(CountingSearch(0.into()));
    let app = gateway_router(
        GatewayState::new(signer(), journal.clone())
            .with_model_provider(model.clone())
            .with_search_provider(search.clone()),
    );
    let replay = app
        .clone()
        .oneshot(model_request(&token, "model-completed", 5))
        .await
        .unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(response_json(replay).await, old_model_response);
    let replay = app
        .clone()
        .oneshot(model_request(&token, "model-with-reservation", 5))
        .await
        .unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(response_json(replay).await, old_model_response);
    let replay = app.clone().oneshot(web_request(&token)).await.unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(response_json(replay).await, old_search_response);
    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "model-started", 5))
            .await
            .unwrap()
            .status(),
        200
    );
    let pending_request = axum::http::Request::post("/v1/capabilities/web.search")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({"query":"pending"}).to_string()))
        .unwrap();
    assert_eq!(app.oneshot(pending_request).await.unwrap().status(), 409);
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(search.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let records: Vec<(String, Value)> = sqlx::query_as(
        "SELECT idempotency_key,request FROM operations WHERE task_id=$1 ORDER BY idempotency_key",
    )
    .bind(task.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(records.len(), 5);
    assert!(records.contains(&("model-started".into(), request("model-started"))));
    assert!(records.contains(&("model-with-reservation".into(), previous_revision)));
    assert!(records.contains(&(pending_key, pending)));
}

#[tokio::test]
async fn web_search_rejects_expired_task_duration_from_database_clock() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut request_task = task("web-duration", "researcher", None);
    request_task.capabilities = vec!["web.search".into()];
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 10, 100))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    let pool = test_pool(1).await;
    sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '10 seconds' WHERE id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();

    let response = gateway_router(GatewayState::new(signer(), journal))
        .oneshot(web_request(&token))
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert_eq!(
        response_json(response).await,
        json!({"error": "limit_exceeded"})
    );
}

#[tokio::test]
async fn exact_delegation_replay_survives_waiting_and_duration_expiry() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("delegation-replay-duration", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 10, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let child_request = task("delegation-replay-child", "researcher", Some(parent.id));
    let checkpoint = json!({"revision": 1});
    let child = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegation-replay",
            &child_request,
            "researcher",
            &checkpoint,
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let pool = test_pool(1).await;
    sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '10 seconds' WHERE id = $1",
    )
    .bind(parent.id)
    .execute(&pool)
    .await
    .unwrap();

    let replay = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegation-replay",
            &child_request,
            "researcher",
            &checkpoint,
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    assert_eq!(replay.id, child.id);
}

#[tokio::test]
async fn gateway_rejects_nonpositive_model_budgets_before_provider_work() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let request_task = task("gateway-nonpositive", "researcher", None);
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 10))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    let app = gateway_router(GatewayState::new(signer(), journal));
    assert_eq!(
        app.clone()
            .oneshot(model_request(&token, "zero", 0))
            .await
            .unwrap()
            .status(),
        403
    );
    let negative = axum::http::Request::post("/v1/capabilities/model.invoke")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "idempotencyKey": "negative",
                "profile": "reasoning",
                "messages": [],
                "maxOutputTokens": -1
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(app.oneshot(negative).await.unwrap().status(), 422);
    let pool = test_pool(1).await;
    let (operation_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM operations WHERE task_id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(operation_count, 0);
}

#[tokio::test]
async fn completed_model_invoke_replay_neither_recharges_nor_reinvokes() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let request_task = task("completed-model-replay", "researcher", None);
    let task = journal
        .submit(&request_task, "researcher", &[], &limits(0, 120, 10))
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let token = signer()
        .issue(
            &TaskIdentity {
                task_uid: task.id.to_string(),
                agent_name: task.agent_name,
                image_digest: task.image_digest,
                attempt_fence: claim.fence,
                capabilities: request_task.capabilities,
            },
            Utc::now(),
        )
        .unwrap();
    let app = gateway_router(GatewayState::new(signer(), journal.clone()));

    let first = app
        .clone()
        .oneshot(model_request(&token, "completed-replay", 5))
        .await
        .unwrap();
    assert_eq!(first.status(), 200);

    let persisted_replay =
        json!({"result": {"text": "persisted-only", "usage": {"outputTokens": 1}}});
    let pool = test_pool(1).await;
    let affected = sqlx::query(
        "UPDATE operations SET response = $3 WHERE task_id = $1 AND idempotency_key = $2 \
         AND status = 'Completed'",
    )
    .bind(task.id)
    .bind("completed-replay")
    .bind(&persisted_replay)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(affected, 1);

    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "budget-fill",
            "model.invoke",
            &json!({"maxOutputTokens": 8}),
        )
        .await
        .unwrap();

    let replay = app
        .oneshot(model_request(&token, "completed-replay", 5))
        .await
        .unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(
        response_json(replay).await,
        persisted_replay,
        "replay must return the persisted response rather than invoke the deterministic provider"
    );
    let (operation_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM operations WHERE task_id = $1")
            .bind(task.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        operation_count, 2,
        "replay must not create another charged operation"
    );
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                claim.fence,
                "exact-remainder-after-replay",
                "model.invoke",
                &json!({"maxOutputTokens": 1}),
            )
            .await
            .unwrap(),
        OperationReservation::Reserved,
        "replay must not consume the one-token remainder"
    );
}

#[tokio::test]
async fn model_reservations_reject_nonpositive_and_enforce_exact_budget() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("model-budget-boundaries", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    for (key, requested) in [("zero", json!(0)), ("negative", json!(-1))] {
        let error = journal
            .reserve_operation(
                task.id,
                claim.fence,
                key,
                "model.invoke",
                &json!({"maxOutputTokens": requested}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
    }
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                claim.fence,
                "exact",
                "model.invoke",
                &json!({"maxOutputTokens": 10}),
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    let error = journal
        .reserve_operation(
            task.id,
            claim.fence,
            "over",
            "model.invoke",
            &json!({"maxOutputTokens": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
}

#[tokio::test]
async fn failed_model_operation_retains_its_reserved_budget() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("failed-model-budget", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "failed",
            "model.invoke",
            &json!({"maxOutputTokens": 6}),
        )
        .await
        .unwrap();
    journal
        .fail_operation(
            task.id,
            claim.fence,
            "failed",
            &json!({"error": "provider_error"}),
        )
        .await
        .unwrap();
    let pool = test_pool(1).await;
    let (status,): (String,) = sqlx::query_as(
        "SELECT status FROM operations WHERE task_id = $1 AND idempotency_key = 'failed'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "Failed");

    let error = journal
        .reserve_operation(
            task.id,
            claim.fence,
            "would-exceed",
            "model.invoke",
            &json!({"maxOutputTokens": 5}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "maxModelTokens limit exceeded",
        "a Failed model operation must retain its six-token reservation"
    );
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                claim.fence,
                "exact-remainder",
                "model.invoke",
                &json!({"maxOutputTokens": 4}),
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
}

#[tokio::test]
async fn completed_model_usage_reconciles_without_cumulative_budget_bypass() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("model-usage-reconcile", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "first",
            "model.invoke",
            &json!({"maxOutputTokens": 10}),
        )
        .await
        .unwrap();
    journal
        .complete_operation(
            task.id,
            claim.fence,
            "first",
            &json!({"result": {"usage": {"outputTokens": 1}}}),
        )
        .await
        .unwrap();
    assert_eq!(
        journal
            .reserve_operation(
                task.id,
                claim.fence,
                "second",
                "model.invoke",
                &json!({"maxOutputTokens": 9}),
            )
            .await
            .unwrap(),
        OperationReservation::Reserved
    );
    journal
        .complete_operation(
            task.id,
            claim.fence,
            "second",
            &json!({"result": {"usage": {"outputTokens": 9}}}),
        )
        .await
        .unwrap();
    let error = journal
        .reserve_operation(
            task.id,
            claim.fence,
            "third",
            "model.invoke",
            &json!({"maxOutputTokens": 1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
}

#[tokio::test]
async fn provider_usage_above_reserved_max_is_rejected_without_completion() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("provider-overuse", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            "provider-overuse",
            "model.invoke",
            &json!({"maxOutputTokens": 5}),
        )
        .await
        .unwrap();
    let error = journal
        .complete_operation(
            task.id,
            claim.fence,
            "provider-overuse",
            &json!({"result": {"usage": {"outputTokens": 6}}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "maxModelTokens limit exceeded");
    let pool = test_pool(1).await;
    let (status, response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status, response FROM operations WHERE task_id = $1 AND idempotency_key = 'provider-overuse'",
    )
    .bind(task.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), response), ("Started", None));
}

async fn assert_malformed_provider_usage_is_fail_closed(key: &str, response: Value) {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task(
                &format!("malformed-provider-usage-{key}"),
                "researcher",
                None,
            ),
            "researcher",
            &[],
            &limits(0, 120, 5),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            task.id,
            claim.fence,
            key,
            "model.invoke",
            &json!({"maxOutputTokens": 5}),
        )
        .await
        .unwrap();

    let error = journal
        .complete_operation(task.id, claim.fence, key, &response)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid task transition",
        "malformed {key} usage must fail closed"
    );

    let pool = test_pool(1).await;
    let (status, persisted_response): (String, Option<Value>) = sqlx::query_as(
        "SELECT status, response FROM operations WHERE task_id = $1 AND idempotency_key = $2",
    )
    .bind(task.id)
    .bind(key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), persisted_response),
        ("Started", None),
        "malformed {key} usage must not finalize the operation"
    );
}

#[tokio::test]
async fn missing_provider_usage_is_fail_closed_and_leaves_operation_started() {
    assert_malformed_provider_usage_is_fail_closed("missing", json!({"result": {"usage": {}}}))
        .await;
}

#[tokio::test]
async fn string_provider_usage_is_fail_closed_and_leaves_operation_started() {
    assert_malformed_provider_usage_is_fail_closed(
        "string",
        json!({"result": {"usage": {"outputTokens": "1"}}}),
    )
    .await;
}

#[tokio::test]
async fn negative_provider_usage_is_fail_closed_and_leaves_operation_started() {
    assert_malformed_provider_usage_is_fail_closed(
        "negative",
        json!({"result": {"usage": {"outputTokens": -1}}}),
    )
    .await;
}

#[tokio::test]
async fn fractional_provider_usage_is_fail_closed_and_leaves_operation_started() {
    assert_malformed_provider_usage_is_fail_closed(
        "fractional",
        json!({"result": {"usage": {"outputTokens": 1.5}}}),
    )
    .await;
}

#[tokio::test]
async fn concurrent_distinct_model_keys_serialize_on_task_budget() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("concurrent-model-budget", "researcher", None),
            "researcher",
            &[],
            &limits(0, 120, 10),
        )
        .await
        .unwrap();
    let claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let a = journal.clone();
    let b = journal.clone();
    let request = json!({"maxOutputTokens": 6});
    let pool = test_pool(5).await;
    let blocker = block_operation_writes(&pool).await;
    let left_request = request.clone();
    let left = tokio::spawn(async move {
        a.reserve_operation(task.id, claim.fence, "left", "model.invoke", &left_request)
            .await
    });
    let right = tokio::spawn(async move {
        b.reserve_operation(task.id, claim.fence, "right", "model.invoke", &request)
            .await
    });
    wait_for_operation_write_blocked_before_expiry(&pool, task.id, claim.fence).await;
    // sdlc-keep-reason: Give the competing reservation 100 milliseconds to reach the held lock.
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    blocker.commit().await.unwrap();
    let outcomes = [left.await.unwrap(), right.await.unwrap()];
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter_map(|outcome| outcome.as_ref().err())
            .next()
            .unwrap()
            .to_string(),
        "maxModelTokens limit exceeded"
    );
}

#[tokio::test]
async fn retry_does_not_reset_task_created_at_duration_budget() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let task = journal
        .submit(
            &task("retry-duration", "researcher", None),
            "researcher",
            &[],
            &limits(0, 10, 100),
        )
        .await
        .unwrap();
    let first_claim = journal.claim("worker-a", 30).await.unwrap().unwrap();
    let pool = test_pool(1).await;
    sqlx::query(
        "UPDATE tasks SET created_at = clock_timestamp() - interval '10 seconds' WHERE id = $1",
    )
    .bind(task.id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE leases SET expires_at = clock_timestamp() - interval '1 millisecond' \
         WHERE task_id = $1 AND fence = $2",
    )
    .bind(task.id)
    .bind(first_claim.fence)
    .execute(&pool)
    .await
    .unwrap();

    assert!(journal.claim("worker-b", 30).await.unwrap().is_none());
    let persisted = journal
        .task_by_submission_key("retry-duration")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.phase, "Failed");
    assert_eq!(persisted.current_fence, first_claim.fence);
}

#[tokio::test]
async fn claim_fails_task_when_snapshotted_duration_is_exhausted() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    journal
        .submit(
            &task("duration-zero", "researcher", None),
            "researcher",
            &[],
            &limits(0, 0, 100),
        )
        .await
        .unwrap();

    assert!(journal.claim("worker", 30).await.unwrap().is_none());
    let task = journal
        .task_by_submission_key("duration-zero")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.phase, "Failed");
}

#[tokio::test]
async fn delegation_enforces_snapshotted_max_child_tasks() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = journal
        .submit(
            &task("parent", "coordinator", None),
            "coordinator",
            &["researcher".into()],
            &limits(1, 120, 100),
        )
        .await
        .unwrap();
    let first_parent_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    let first_child = journal
        .delegate(
            parent.id,
            first_parent_claim.fence,
            "first",
            &task("first", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 1, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let child_claim = journal.claim("worker", 30).await.unwrap().unwrap();
    assert_eq!(child_claim.task.id, first_child.id);
    journal
        .commit_result(
            first_child.id,
            child_claim.fence,
            "first-result",
            &json!({"ok": true}),
        )
        .await
        .unwrap();
    let resumed_parent = journal.claim("worker", 30).await.unwrap().unwrap();
    assert_eq!(resumed_parent.task.id, parent.id);

    let error = journal
        .delegate(
            parent.id,
            resumed_parent.fence,
            "second",
            &task("second", "researcher", Some(parent.id)),
            "researcher",
            &json!({"revision": 2, "schemaVersion": "v1", "state": {}}),
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("maxChildTasks"), "{error:#}");
}

#[tokio::test]
async fn postgres_reconcile_after_agent_recreation_preserves_runtime_snapshot() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut revision_a = task("recreated-agent-task", "researcher", None);
    revision_a.runtime_revision = "a".repeat(64);
    revision_a.runtime_service_name = format!("wa-{}", "a".repeat(60));
    let original = journal
        .submit(
            &revision_a,
            &revision_a.runtime_service_name,
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();

    let mut revision_b = task("recreated-agent-task", "researcher", None);
    revision_b.image_digest = format!("ghcr.io/acme/researcher@sha256:{}", "b".repeat(64));
    revision_b.runtime_revision = "b".repeat(64);
    revision_b.runtime_service_name = format!("wa-{}", "b".repeat(60));
    let replay = journal
        .submit(
            &revision_b,
            &revision_b.runtime_service_name,
            &["reviewer".into()],
            &limits(1, 240, 200),
        )
        .await
        .unwrap();

    assert_eq!(replay.id, original.id);
    assert_eq!(replay.image_digest, revision_a.image_digest);
    assert_eq!(
        journal
            .runtime_identity_snapshot(replay.policy_snapshot_id)
            .await
            .unwrap(),
        (revision_a.runtime_revision, revision_a.runtime_service_name)
    );
}

#[tokio::test]
async fn legacy_policy_snapshot_migrates_to_fail_closed_runtime_identity() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let _guard = DATABASE_LOCK.get_or_init(|| Mutex::new(())).lock().await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect dedicated PostgreSQL test database");
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../migrations/0001_control_plane.sql"))
        .execute(&pool)
        .await
        .unwrap();
    let policy_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO policy_snapshots \
         (id, agent_name, service_name, image_digest, capabilities, allowed_delegate_agents, limits) \
         VALUES ($1, 'researcher', 'researcher', $2, '[]', '[]', $3)",
    )
    .bind(policy_id)
    .bind(format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)))
    .bind(limits(0, 120, 100))
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!(
        "../../../migrations/0002_runtime_revision.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let (revision, service_name): (String, String) =
        sqlx::query_as("SELECT runtime_revision, service_name FROM policy_snapshots WHERE id = $1")
            .bind(policy_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_eq!(revision.len(), 64);
    assert!(revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(service_name, "researcher");
}

#[tokio::test]
async fn retirement_fence_rejects_new_database_submission() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let pool = test_pool(2).await;
    // The fixture describes the durable fence before the production migration exists.
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS runtime_lifecycle (
        runtime_revision text NOT NULL, service_name text NOT NULL,
        state text NOT NULL DEFAULT 'Active',
        PRIMARY KEY (runtime_revision, service_name))",
    )
    .execute(&pool)
    .await
    .unwrap();
    let request = task("retired-new", "researcher", None);
    sqlx::query("INSERT INTO runtime_lifecycle VALUES ($1, $2, 'Retiring')")
        .bind(&request.runtime_revision)
        .bind(&request.runtime_service_name)
        .execute(&pool)
        .await
        .unwrap();
    let result = journal
        .submit(
            &request,
            &request.runtime_service_name,
            &[],
            &limits(0, 120, 100),
        )
        .await;
    assert!(
        result.is_err(),
        "a retiring runtime must reject a new durable task"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "refused submission must not create history");
}

#[tokio::test]
async fn retirement_refuses_nonterminal_tasks_and_preserves_completed_history() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let request = task("retire-blocked", "researcher", None);
    let saved = journal
        .submit(
            &request,
            &request.runtime_service_name,
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    journal
        .begin_runtime_retirement(&request.runtime_revision, &request.runtime_service_name)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap(),
        "a queued task must block runtime deletion"
    );
    let claim = journal.claim("retirement-test", 30).await.unwrap().unwrap();
    assert_eq!(saved.id, claim.task.id);
    journal
        .commit_result(saved.id, claim.fence, "finish", &json!({"done":true}))
        .await
        .unwrap();
    assert!(
        journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap()
    );
    assert_eq!(
        journal
            .task_by_submission_key("retire-blocked")
            .await
            .unwrap()
            .unwrap()
            .phase,
        "Completed"
    );
}

#[tokio::test]
async fn retirement_refuses_terminal_tasks_with_inflight_operations_or_leases() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let request = task("retire-inflight", "researcher", None);
    journal
        .submit(
            &request,
            &request.runtime_service_name,
            &[],
            &limits(0, 120, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("retirement-test", 30).await.unwrap().unwrap();
    journal
        .reserve_operation(
            claim.task.id,
            claim.fence,
            "call",
            "model.invoke",
            &json!({"maxOutputTokens":10}),
        )
        .await
        .unwrap();
    let pool = test_pool(2).await;
    sqlx::query("UPDATE tasks SET phase = 'Failed'")
        .execute(&pool)
        .await
        .unwrap();
    journal
        .begin_runtime_retirement(&request.runtime_revision, &request.runtime_service_name)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap(),
        "terminal status must not hide an execution lease or in-flight operation"
    );
    sqlx::query("DELETE FROM leases")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap(),
        "a started capability operation must block deletion after lease removal"
    );
    sqlx::query("UPDATE operations SET status = 'Failed'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn retirement_fence_rejects_new_delegated_children() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let parent = task("retire-parent", "coordinator", None);
    let saved = journal
        .submit(
            &parent,
            &parent.runtime_service_name,
            &["researcher".into()],
            &limits(4, 120, 100),
        )
        .await
        .unwrap();
    let claim = journal.claim("retirement-test", 30).await.unwrap().unwrap();
    let child = task("retire-child", "researcher", Some(saved.id));
    journal
        .begin_runtime_retirement(&child.runtime_revision, &child.runtime_service_name)
        .await
        .unwrap();
    let result = journal
        .delegate(
            saved.id,
            claim.fence,
            "delegation",
            &child,
            &child.runtime_service_name,
            &json!({"step":1}),
            &[],
            &limits(0, 120, 100),
        )
        .await;
    assert!(
        result.is_err(),
        "delegation must not create a child on a retiring runtime"
    );
    assert_eq!(
        journal
            .task_by_submission_key("retire-parent")
            .await
            .unwrap()
            .unwrap()
            .phase,
        "Running"
    );
    let pool = test_pool(2).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM checkpoints")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "rejected delegation must roll back the checkpoint"
    );
}

#[tokio::test]
async fn retirement_refuses_unobserved_admission_reservations() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let pool = test_pool(2).await;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS runtime_admissions (
        admission_uid uuid PRIMARY KEY, runtime_revision text NOT NULL, service_name text NOT NULL,
        object_kind text NOT NULL, namespace text NOT NULL, object_name text NOT NULL,
        object_spec jsonb NOT NULL, observed_uid text,
        created_at timestamptz NOT NULL DEFAULT clock_timestamp())",
    )
    .execute(&pool)
    .await
    .unwrap();
    let request = task("retire-admission", "researcher", None);
    journal
        .begin_runtime_retirement(&request.runtime_revision, &request.runtime_service_name)
        .await
        .unwrap();
    sqlx::query("INSERT INTO runtime_admissions (admission_uid, runtime_revision, service_name, object_kind, namespace, object_name, object_spec) VALUES ($1,$2,$3,'AgentTask','test','pending','{}')")
        .bind(uuid::Uuid::new_v4()).bind(&request.runtime_revision).bind(&request.runtime_service_name).execute(&pool).await.unwrap();
    journal
        .begin_runtime_retirement(&request.runtime_revision, &request.runtime_service_name)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&request.runtime_revision, &request.runtime_service_name)
            .await
            .unwrap(),
        "an admitted but unobserved task must block deletion"
    );
}

fn admission_config() -> wasmagenthq_control_plane::runtime_spin::SpinKubeConfig {
    wasmagenthq_control_plane::runtime_spin::SpinKubeConfig {
        gateway_url: "http://gateway:8080".into(),
        service_account_name: "agent".into(),
        image_pull_secret: "acr-pull".into(),
    }
}
fn admission_review(uid: uuid::Uuid, operation: &str, object: Value) -> Value {
    let kind = object["kind"].as_str().unwrap();
    let resource = match kind {
        "AgentTask" => "agenttasks",
        "WasmAgent" => "wasmagents",
        _ => "spinapps",
    };
    let group = if kind == "SpinApp" {
        "core.spinkube.dev"
    } else {
        "agents.wasmagenthq.io"
    };
    json!({"apiVersion":"admission.k8s.io/v1", "kind":"AdmissionReview", "request":{
        "uid":uid,"operation":operation,"namespace":"test","name":object["metadata"]["name"],
        "kind":{"group":group,"version":"v1alpha1","kind":kind},
        "resource":{"group":group,"version":"v1alpha1","resource":resource},"object":object,"dryRun":false
    }})
}
async fn call_admission(journal: &PostgresJournal, path: &str, body: Value) -> Value {
    use wasmagenthq_control_plane::admission::{AdmissionState, admission_router};
    let router = admission_router(AdmissionState {
        pod_priority_class: None,
        journal: journal.clone(),
        namespace: "test".into(),
        runtime_config: admission_config(),
    });
    let response = router
        .oneshot(
            axum::http::Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    response_json(response).await
}
fn admission_task_object(name: &str, revision: &str) -> Value {
    json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"AgentTask", "metadata":{"name":name,"namespace":"test"},
        "spec":{"agentRef":{"name":"researcher","runtimeRevision":revision,"runtimeServiceName":format!("wa-{}",&revision[..48])},"objective":"research"}})
}
#[tokio::test]
async fn admission_records_reference_before_allowing_task_creation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let uid = uuid::Uuid::new_v4();
    let revision = "a".repeat(64);
    let service = format!("wa-{}", &revision[..48]);
    let response = call_admission(
        &journal,
        "/mutate",
        admission_review(uid, "CREATE", admission_task_object("pending", &revision)),
    )
    .await;
    assert_eq!(
        response["response"]["allowed"], true,
        "admission must allow a valid task and retain its reference"
    );
    assert_eq!(response["response"]["uid"], uid.to_string());
    journal
        .begin_runtime_retirement(&revision, &service)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&revision, &service)
            .await
            .unwrap(),
        "allowed admission must block retirement before controller observation"
    );
}

#[tokio::test]
async fn admission_protects_desired_agent_revisions() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let agent:wasmagenthq_control_plane::api::WasmAgent=serde_json::from_value(json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"WasmAgent","metadata":{"name":"researcher","namespace":"test"},
        "spec":{"image":format!("registry.invalid/agent@sha256:{}","b".repeat(64)),"serviceName":"researcher"}})).unwrap();
    let identity = wasmagenthq_control_plane::runtime_spin::runtime_identity(
        "researcher",
        &agent.spec,
        &admission_config(),
    )
    .unwrap();
    let mut object = serde_json::to_value(agent).unwrap();
    let reservation_uid = uuid::Uuid::new_v4();
    let response = call_admission(
        &journal,
        "/mutate",
        admission_review(reservation_uid, "CREATE", object.clone()),
    )
    .await;
    assert_eq!(
        response["response"]["allowed"], true,
        "a valid agent specification must reserve its desired revision"
    );
    object["metadata"]["annotations"] = json!({"wasmagenthq.io/admission-id": reservation_uid});
    let validation_uid = uuid::Uuid::new_v4();
    let validated = call_admission(
        &journal,
        "/validate",
        admission_review(validation_uid, "CREATE", object.clone()),
    )
    .await;
    assert_eq!(validated["response"]["uid"], validation_uid.to_string());
    assert_eq!(
        validated["response"]["allowed"], true,
        "WasmAgent validation must bind the stored token, not its new request UID"
    );
    let mut forged = object.clone();
    forged["metadata"]["annotations"]["wasmagenthq.io/admission-id"] = json!(uuid::Uuid::new_v4());
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uuid::Uuid::new_v4(), "CREATE", forged)
        )
        .await["response"]["allowed"],
        false
    );
    let mut changed = object.clone();
    changed["spec"]["image"] = json!(format!("registry.invalid/agent@sha256:{}", "c".repeat(64)));
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uuid::Uuid::new_v4(), "CREATE", changed)
        )
        .await["response"]["allowed"],
        false
    );
    journal
        .begin_runtime_retirement(&identity.revision, &identity.service_name)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&identity.revision, &identity.service_name)
            .await
            .unwrap()
    );
    let denied = call_admission(
        &journal,
        "/mutate",
        admission_review(uuid::Uuid::new_v4(), "CREATE", object),
    )
    .await;
    assert_eq!(denied["response"]["allowed"], false);
}

#[tokio::test]
async fn admission_allows_cancellation_but_rejects_runtime_rebinding_and_token_forgery() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let revision = "a".repeat(64);
    let old = admission_task_object("existing", &revision);
    let mut new = old.clone();
    new["spec"]["cancellationRequested"] = json!(true);
    let mut review = admission_review(uuid::Uuid::new_v4(), "UPDATE", new);
    review["request"]["oldObject"] = old.clone();
    let response = call_admission(&journal, "/mutate", review.clone()).await;
    assert_eq!(
        response["response"]["allowed"], true,
        "cancellation must remain available during retirement"
    );
    review["request"]["object"]["spec"]["agentRef"]["runtimeRevision"] = json!("b".repeat(64));
    review["request"]["object"]["spec"]["agentRef"]["runtimeServiceName"] =
        json!(format!("wa-{}", "b".repeat(48)));
    assert_eq!(
        call_admission(&journal, "/mutate", review).await["response"]["allowed"],
        false
    );
    let mut forged = admission_review(uuid::Uuid::new_v4(), "UPDATE", old.clone());
    forged["request"]["oldObject"] = old;
    forged["request"]["object"]["metadata"]["annotations"] =
        json!({"wasmagenthq.io/admission-id":uuid::Uuid::new_v4().to_string()});
    assert_eq!(
        call_admission(&journal, "/mutate", forged).await["response"]["allowed"],
        false
    );
}

#[tokio::test]
async fn admission_validation_binds_the_final_object_to_its_exact_reservation() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let uid = uuid::Uuid::new_v4();
    let revision = "a".repeat(64);
    let mut object = admission_task_object("final", &revision);
    let mut request = admission_review(uid, "CREATE", object.clone());
    assert_eq!(
        call_admission(&journal, "/mutate", request.clone()).await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"] = json!({"wasmagenthq.io/admission-id":uid.to_string()});
    request["request"]["object"] = object;
    // Kubernetes creates a fresh request UID for each webhook invocation.
    let validation_uid = uuid::Uuid::new_v4();
    request["request"]["uid"] = json!(validation_uid);
    let validated = call_admission(&journal, "/validate", request.clone()).await;
    assert_eq!(validated["response"]["uid"], validation_uid.to_string());
    assert_eq!(
        validated["response"]["allowed"], true,
        "the final admitted object must match its reservation across distinct webhook UIDs"
    );
    request["request"]["object"]["spec"]["objective"] = json!("changed by a later webhook");
    assert_eq!(
        call_admission(&journal, "/validate", request.clone()).await["response"]["allowed"],
        false
    );
    request["request"]["object"]["spec"]["objective"] = json!("research");
    request["request"]["object"]["metadata"]["annotations"]["wasmagenthq.io/admission-id"] =
        json!(uuid::Uuid::new_v4().to_string());
    assert_eq!(
        call_admission(&journal, "/validate", request).await["response"]["allowed"],
        false
    );
}

#[tokio::test]
async fn admitted_task_can_enter_the_journal_after_retirement_starts() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let uid = uuid::Uuid::new_v4();
    let revision = "a".repeat(64);
    let service = format!("wa-{}", &revision[..48]);
    let mut object = admission_task_object("accepted", &revision);
    assert_eq!(
        call_admission(
            &journal,
            "/mutate",
            admission_review(uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"] = json!({"wasmagenthq.io/admission-id":uid.to_string()});
    let object_uid = uuid::Uuid::new_v4().to_string();
    object["metadata"]["uid"] = json!(object_uid);
    let source: wasmagenthq_control_plane::api::AgentTask = serde_json::from_value(object).unwrap();
    journal
        .begin_runtime_retirement(&revision, &service)
        .await
        .unwrap();
    let mut request = task(&object_uid, "researcher", None);
    request.runtime_revision = revision.clone();
    request.runtime_service_name = service.clone();
    request.objective = "research".into();
    let result = journal
        .submit_from_admission(&request, &service, &[], &limits(0, 120, 100), &source)
        .await;
    assert!(
        result.is_ok(),
        "already admitted tasks must retain their right to execute while retiring"
    );
    let pool = test_pool(2).await;
    let observed: String =
        sqlx::query_scalar("SELECT observed_uid FROM runtime_admissions WHERE admission_uid=$1")
            .bind(uid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(observed, object_uid);
    assert!(
        !journal
            .runtime_delete_ready(&revision, &service)
            .await
            .unwrap(),
        "the queued durable task replaces the admission reservation"
    );
    let claim = journal
        .claim("after-retirement", 30)
        .await
        .unwrap()
        .unwrap();
    journal
        .commit_result(claim.task.id, claim.fence, "done", &json!({"done":true}))
        .await
        .unwrap();
    assert!(
        journal
            .runtime_delete_ready(&revision, &service)
            .await
            .unwrap()
    );
    assert!(
        journal
            .submit_from_admission(&request, &service, &[], &limits(0, 120, 100), &source)
            .await
            .is_ok(),
        "exact replay must survive retirement"
    );
}

fn admission_spin_object() -> Value {
    let spec:wasmagenthq_control_plane::api::WasmAgentSpec=serde_json::from_value(json!({"image":format!("registry.invalid/agent@sha256:{}","b".repeat(64)),"serviceName":"researcher"})).unwrap();
    wasmagenthq_control_plane::runtime_spin::build_spin_app(
        "test",
        "researcher",
        &spec,
        &admission_config(),
    )
    .unwrap()
}
#[tokio::test]
async fn spin_admission_blocks_recreation_and_finalizer_removal_during_retirement() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut object = admission_spin_object();
    let creation_uid = uuid::Uuid::new_v4();
    assert_eq!(
        call_admission(
            &journal,
            "/mutate",
            admission_review(creation_uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"]["wasmagenthq.io/admission-id"] =
        json!(creation_uid.to_string());
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uuid::Uuid::new_v4(), "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true,
        "a valid managed runtime must pass admission across distinct webhook UIDs"
    );
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    journal
        .begin_runtime_retirement(revision, service)
        .await
        .unwrap();
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uuid::Uuid::new_v4(), "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true,
        "a pre-fence reservation remains valid and blocks deletion"
    );
    assert!(
        !journal
            .runtime_delete_ready(revision, service)
            .await
            .unwrap()
    );
    let mut recreated = object.clone();
    recreated["metadata"]["annotations"]["wasmagenthq.io/admission-id"] =
        json!(uuid::Uuid::new_v4());
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uuid::Uuid::new_v4(), "CREATE", recreated)
        )
        .await["response"]["allowed"],
        false,
        "a new unreserved runtime creation must remain refused"
    );
    let mut update = admission_review(uuid::Uuid::new_v4(), "UPDATE", object.clone());
    update["request"]["oldObject"] = object.clone();
    update["request"]["object"]["metadata"]["finalizers"] = json!([]);
    assert_eq!(
        call_admission(&journal, "/validate", update).await["response"]["allowed"],
        false
    );
    let mut delete = admission_review(uuid::Uuid::new_v4(), "DELETE", object.clone());
    delete["request"]["oldObject"] = object;
    assert_eq!(
        call_admission(&journal, "/validate", delete).await["response"]["allowed"],
        false
    );
}

#[derive(Clone)]
struct RetirementApiState {
    object: std::sync::Arc<Mutex<Option<Value>>>,
    agents: std::sync::Arc<Mutex<Vec<Value>>>,
    tasks: std::sync::Arc<Mutex<Vec<Value>>>,
    requests: std::sync::Arc<Mutex<Vec<(String, String, Value)>>>,
    fail_delete: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fail_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fail_pod_read: std::sync::Arc<std::sync::atomic::AtomicBool>,
    api_url: String,
    task_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    late_agent:
        std::sync::Arc<Mutex<Option<(PostgresJournal, wasmagenthq_control_plane::api::WasmAgent)>>>,
}
fn webhook_fixture(kind: &str) -> Value {
    let source_rule = json!({"apiGroups":["agents.wasmagenthq.io"],"apiVersions":["v1alpha1"],"resources":["agenttasks","wasmagents"],"operations":["CREATE","UPDATE"],"scope":"Namespaced"});
    let mut rules = vec![source_rule];
    rules.push(json!({"apiGroups":["core.spinkube.dev"],"apiVersions":["v1alpha1"],"resources":["spinapps"],"operations":if kind=="ValidatingWebhookConfiguration"{vec!["CREATE","UPDATE","DELETE"]}else{vec!["CREATE"]},"scope":"Namespaced"}));
    json!({"apiVersion":"admissionregistration.k8s.io/v1","kind":kind,"metadata":{"name":"test-runtime-admission"},"webhooks":[{
        "name":if kind=="ValidatingWebhookConfiguration" {"validate.runtime.wasmagenthq.io"}else{"mutate.runtime.wasmagenthq.io"},
        "admissionReviewVersions":["v1"],"failurePolicy":"Fail","matchPolicy":"Equivalent","sideEffects":"NoneOnDryRun","timeoutSeconds":10,
        "matchConditions":[{"name":"managed-namespace","expression":"request.namespace == 'test'"}],
        "clientConfig":{"caBundle":"dGVzdC1jYQ==","service":{"namespace":"test","name":"test-controller","port":8443,"path":if kind=="ValidatingWebhookConfiguration"{"/validate"}else{"/mutate"}}},"rules":rules
    }]})
}
async fn retirement_api_handler(
    axum::extract::State(state): axum::extract::State<RetirementApiState>,
    request: axum::http::Request<Body>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let bytes = request.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    state
        .requests
        .lock()
        .await
        .push((method.clone(), path.clone(), body.clone()));
    if state.fail_read.load(std::sync::atomic::Ordering::SeqCst) && method == "GET" {
        return (axum::http::StatusCode::FORBIDDEN,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Forbidden","code":403}))).into_response();
    }
    if path.contains("mutatingwebhookconfigurations/") {
        return axum::Json(webhook_fixture("MutatingWebhookConfiguration")).into_response();
    }
    if path.contains("validatingwebhookconfigurations/") {
        return axum::Json(webhook_fixture("ValidatingWebhookConfiguration")).into_response();
    }
    if path.ends_with("/wasmagents") {
        return axum::Json(json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"WasmAgentList","metadata":{"resourceVersion":"10"},"items":*state.agents.lock().await})).into_response();
    }
    if path.ends_with("/agenttasks") && method == "POST" {
        return (axum::http::StatusCode::FORBIDDEN,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Forbidden","code":403,"message":"admission webhook \"mutate.runtime.wasmagenthq.io\" denied the request: runtime admission refused"}))).into_response();
    }
    if method == "DELETE" && body["dryRun"] == json!(["All"]) {
        return (axum::http::StatusCode::FORBIDDEN,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Forbidden","code":403,"message":"admission webhook \"validate.runtime.wasmagenthq.io\" denied the request: runtime admission refused"}))).into_response();
    }
    if path.ends_with("/agenttasks") {
        if state
            .task_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 1
            && let Some((journal, agent)) = state.late_agent.lock().await.take()
        {
            state
                .agents
                .lock()
                .await
                .push(serde_json::to_value(&agent).unwrap());
            journal
                .observe_agent_admission(&agent, &admission_config())
                .await
                .unwrap();
        }
        return axum::Json(json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"AgentTaskList","metadata":{"resourceVersion":"10"},"items":*state.tasks.lock().await})).into_response();
    }
    if path.ends_with("/pods")
        && state
            .fail_pod_read
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        return (axum::http::StatusCode::FORBIDDEN,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Forbidden","code":403}))).into_response();
    }
    if path.ends_with("/pods") {
        return axum::Json(json!({"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10"},"items":[]})).into_response();
    }
    let mut object = state.object.lock().await;
    if let Some(current) = object.as_mut() {
        if method == "PATCH" {
            assert_eq!(body["metadata"]["uid"], current["metadata"]["uid"]);
            assert_eq!(
                body["metadata"]["resourceVersion"],
                current["metadata"]["resourceVersion"]
            );
            current["metadata"]["finalizers"] = body["metadata"]["finalizers"].clone();
            current["metadata"]["resourceVersion"] = json!(
                current["metadata"]["resourceVersion"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    + 1
            );
            current["metadata"]["resourceVersion"] =
                json!(current["metadata"]["resourceVersion"].to_string());
            return axum::Json(current.clone()).into_response();
        }
        if method == "DELETE" {
            if state.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return (axum::http::StatusCode::FORBIDDEN,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Forbidden","code":403}))).into_response();
            }
            assert_eq!(body["preconditions"]["uid"], current["metadata"]["uid"]);
            assert_eq!(
                body["preconditions"]["resourceVersion"],
                current["metadata"]["resourceVersion"]
            );
            assert!(
                current["metadata"]["finalizers"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            *object = None;
            return axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Success"}))
                .into_response();
        }
        return axum::Json(current.clone()).into_response();
    }
    (axum::http::StatusCode::NOT_FOUND,axum::Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}))).into_response()
}
async fn retirement_api() -> (
    kube::Client,
    RetirementApiState,
    tokio::task::JoinHandle<()>,
) {
    let mut object = admission_spin_object();
    object["metadata"]["uid"] = json!(uuid::Uuid::new_v4().to_string());
    object["metadata"]["resourceVersion"] = json!("1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = RetirementApiState {
        api_url: format!("http://{address}"),
        task_reads: Default::default(),
        late_agent: Default::default(),
        fail_pod_read: Default::default(),
        object: std::sync::Arc::new(Mutex::new(Some(object))),
        agents: Default::default(),
        tasks: Default::default(),
        requests: Default::default(),
        fail_delete: Default::default(),
        fail_read: Default::default(),
    };
    let router = axum::Router::new()
        .fallback(retirement_api_handler)
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = kube::Client::try_from(kube::Config::new(
        format!("http://{address}").parse().unwrap(),
    ))
    .unwrap();
    (client, state, server)
}

#[tokio::test]
async fn retirement_removes_only_an_unreferenced_exact_runtime_and_keeps_a_tombstone() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &journal,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(
        result.is_ok(),
        "an unreferenced exact runtime must retire: {result:?}"
    );
    assert!(state.object.lock().await.is_none());
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Retired")
    );
    assert!(
        journal
            .runtime_accepts_new_reference(revision, service)
            .await
            .is_err()
    );
    let requests = state.requests.lock().await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.0 == "DELETE" && r.2["dryRun"] != json!(["All"]))
            .count(),
        1
    );
    assert!(
        requests
            .iter()
            .filter(|r| r.0 == "DELETE")
            .all(|r| r.1.contains("/spinapps/"))
    );
}

#[tokio::test]
async fn retirement_verifies_real_admission_denials_before_destructive_writes() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &journal,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(result.is_ok(), "{result:?}");
    let requests = state.requests.lock().await;
    assert!(
        requests
            .iter()
            .any(|r| r.0 == "POST" && r.1.ends_with("/agenttasks")),
        "the collector must prove the API server rejects a new task on the retiring revision"
    );
    assert!(
        requests
            .iter()
            .any(|r| r.0 == "DELETE" && r.2["dryRun"] == json!(["All"])),
        "the collector must prove unmanaged deletion cannot bypass admission"
    );
}

#[tokio::test]
async fn retirement_refuses_current_agents_unjournaled_tasks_and_failed_reads() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    for scenario in [
        "current-agent",
        "unjournaled-task",
        "read-failure",
        "durable-task",
        "admission-reference",
    ] {
        let (client, state, server) = retirement_api().await;
        let object = state.object.lock().await.clone().unwrap();
        let service = object["metadata"]["name"].as_str().unwrap();
        let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
            .as_str()
            .unwrap();
        let pool = test_pool(2).await;
        sqlx::query("DELETE FROM runtime_admissions")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM tasks")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM policy_snapshots")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM runtime_lifecycle")
            .execute(&pool)
            .await
            .unwrap();
        match scenario {
            "current-agent" => {
                let policy = wasmagenthq_control_plane::runtime_spin::bound_runtime_policy(
                    &object,
                    "researcher",
                    revision,
                    service,
                )
                .unwrap();
                let mut agent =
                    wasmagenthq_control_plane::api::WasmAgent::new("researcher", policy);
                agent.metadata.namespace = Some("test".into());
                agent.metadata.uid = Some("current-agent-source".into());
                state
                    .agents
                    .lock()
                    .await
                    .push(serde_json::to_value(agent).unwrap());
            }
            "unjournaled-task" => {
                let mut task = admission_task_object("accepted-before-controller", revision);
                task["metadata"]["uid"] = json!(uuid::Uuid::new_v4());
                state.tasks.lock().await.push(task);
            }
            "read-failure" => state
                .fail_read
                .store(true, std::sync::atomic::Ordering::SeqCst),
            "durable-task" => {
                let mut task = task("collector-blocked", "researcher", None);
                task.runtime_revision = revision.into();
                task.runtime_service_name = service.into();
                journal
                    .submit(&task, service, &[], &limits(0, 120, 100))
                    .await
                    .unwrap();
            }
            "admission-reference" => {
                let uid = uuid::Uuid::new_v4();
                let value = admission_task_object("not-yet-observed", revision);
                let reference =
                    wasmagenthq_control_plane::admission::task_reference(uid, &value).unwrap();
                journal.reserve_runtime_admission(&reference).await.unwrap();
            }
            _ => unreachable!(),
        }
        let result = wasmagenthq_control_plane::retirement::retire_runtime(
            client,
            &journal,
            &admission_config(),
            "test",
            service,
            "test-runtime-admission",
        )
        .await;
        server.abort();
        assert!(result.is_err(), "{scenario} must prevent runtime deletion");
        assert!(
            state.object.lock().await.is_some(),
            "{scenario} must preserve the SpinApp"
        );
        assert!(
            !state
                .requests
                .lock()
                .await
                .iter()
                .any(|r| (r.0 == "DELETE" && r.2["dryRun"] != json!(["All"])) || r.0 == "PATCH"),
            "{scenario} must not remove a finalizer or request real deletion"
        );
    }
}
#[tokio::test]
async fn retirement_recovers_after_finalizer_removal_and_failed_delete() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    state
        .fail_delete
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client.clone(),
        &journal,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    assert!(result.is_err());
    assert!(state.object.lock().await.is_some());
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Deleting")
    );
    state
        .fail_delete
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let fresh = PostgresJournal::new(test_pool(2).await);
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &fresh,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(
        result.is_ok(),
        "a new process must resume a failed deletion: {result:?}"
    );
    assert_eq!(
        fresh
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Retired")
    );
}
#[tokio::test]
async fn retirement_preserves_historical_runtime_references() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let pool = test_pool(2).await;
    let revision = "a".repeat(64);
    let service = "historic-runtime";
    journal
        .begin_runtime_retirement(&revision, service)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE historic_runtime_refs (
            revision text NOT NULL, service text NOT NULL,
            FOREIGN KEY (revision, service) REFERENCES runtime_lifecycle(runtime_revision, service_name)
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO historic_runtime_refs VALUES ($1, $2)")
        .bind(&revision)
        .bind(service)
        .execute(&pool)
        .await
        .unwrap();
    let error = journal
        .authorize_runtime_deletion(&revision, service)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("runtime still has durable or admission references")
    );
}

async fn wait_for_runtime_lock(pool: &PgPool) {
    tokio::time::timeout(StdDuration::from_secs(5),async {
        loop {
            let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%runtime_lifecycle%')").fetch_one(pool).await.unwrap();
            if waiting {break;}
            // sdlc-keep-reason: Pace runtime-lock observation within the five-second test timeout.
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    }).await.expect("runtime writer must block on the held database fence");
}
#[tokio::test]
async fn retirement_wins_against_a_blocked_database_submission() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let request = task("retirement-race", "researcher", None);
    let pool = test_pool(3).await;
    journal
        .begin_runtime_retirement(&request.runtime_revision, &request.runtime_service_name)
        .await
        .unwrap();
    sqlx::query("UPDATE runtime_lifecycle SET state='Active'")
        .execute(&pool)
        .await
        .unwrap();
    let mut fence = pool.begin().await.unwrap();
    sqlx::query("SELECT state FROM runtime_lifecycle FOR UPDATE")
        .fetch_all(&mut *fence)
        .await
        .unwrap();
    let writer = journal.clone();
    let submitted = request.clone();
    let handle = tokio::spawn(async move {
        writer
            .submit(
                &submitted,
                &submitted.runtime_service_name,
                &[],
                &limits(0, 120, 100),
            )
            .await
    });
    wait_for_runtime_lock(&pool).await;
    sqlx::query("UPDATE runtime_lifecycle SET state='Retiring'")
        .execute(&mut *fence)
        .await
        .unwrap();
    fence.commit().await.unwrap();
    assert!(
        handle.await.unwrap().is_err(),
        "the blocked writer must observe the committed retirement fence"
    );
    assert!(
        journal
            .task_by_submission_key("retirement-race")
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn retirement_wins_against_a_blocked_kubernetes_admission() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let revision = "a".repeat(64);
    let service = format!("wa-{}", &revision[..48]);
    let pool = test_pool(3).await;
    journal
        .begin_runtime_retirement(&revision, &service)
        .await
        .unwrap();
    sqlx::query("UPDATE runtime_lifecycle SET state='Active'")
        .execute(&pool)
        .await
        .unwrap();
    let mut fence = pool.begin().await.unwrap();
    sqlx::query("SELECT state FROM runtime_lifecycle FOR UPDATE")
        .fetch_all(&mut *fence)
        .await
        .unwrap();
    let writer = journal.clone();
    let review = admission_review(
        uuid::Uuid::new_v4(),
        "CREATE",
        admission_task_object("race", &revision),
    );
    let handle = tokio::spawn(async move { call_admission(&writer, "/mutate", review).await });
    wait_for_runtime_lock(&pool).await;
    sqlx::query("UPDATE runtime_lifecycle SET state='Retiring'")
        .execute(&mut *fence)
        .await
        .unwrap();
    fence.commit().await.unwrap();
    assert_eq!(
        handle.await.unwrap()["response"]["allowed"],
        false,
        "the blocked admission must observe the retirement fence"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM runtime_admissions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
#[tokio::test]
async fn admission_dry_runs_and_database_failure_do_not_permit_unsafe_references() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let revision = "a".repeat(64);
    let service = format!("wa-{}", &revision[..48]);
    let pool = test_pool(2).await;
    let mut review = admission_review(
        uuid::Uuid::new_v4(),
        "CREATE",
        admission_task_object("dry-run", &revision),
    );
    review["request"]["dryRun"] = json!(true);
    assert_eq!(
        call_admission(&journal, "/mutate", review.clone()).await["response"]["allowed"],
        true
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM runtime_admissions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    journal
        .begin_runtime_retirement(&revision, &service)
        .await
        .unwrap();
    assert_eq!(
        call_admission(&journal, "/mutate", review.clone()).await["response"]["allowed"],
        false
    );
    sqlx::query("DROP TABLE runtime_lifecycle CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    review["request"]["dryRun"] = json!(false);
    assert_eq!(
        call_admission(&journal, "/mutate", review).await["response"]["allowed"],
        false,
        "database failure must reject task admission"
    );
}

#[tokio::test]
async fn spin_creation_admission_retains_an_inflight_runtime_reference() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut object = admission_spin_object();
    let uid = uuid::Uuid::new_v4();
    assert_eq!(
        call_admission(
            &journal,
            "/mutate",
            admission_review(uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"]["wasmagenthq.io/admission-id"] = json!(uid.to_string());
    assert_eq!(
        call_admission(
            &journal,
            "/validate",
            admission_review(uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    journal
        .begin_runtime_retirement(revision, service)
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(revision, service)
            .await
            .unwrap(),
        "an in-flight SpinApp creation must block deletion and late recreation"
    );
}

#[tokio::test]
async fn admission_tls_serves_the_real_router_with_a_verified_certificate() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let directory = std::env::temp_dir().join(format!("wasmagenthq-tls-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let cert = directory.join("tls.crt");
    let key = directory.join("tls.key");
    let output = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-addext",
            "extendedKeyUsage=serverAuth",
            "-keyout",
        ])
        .arg(&key)
        .arg("-out")
        .arg(&cert)
        .output()
        .unwrap();
    assert!(output.status.success());
    // rustls 0.23.48 deprecated ring::default_provider in favor of aws-lc-rs,
    // but control-plane intentionally pins the ring feature without aws-lc-rs.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
        .await
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let state = wasmagenthq_control_plane::admission::AdmissionState {
        pod_priority_class: None,
        journal: journal.clone(),
        namespace: "test".into(),
        runtime_config: admission_config(),
    };
    let router = wasmagenthq_control_plane::admission::admission_router(state);
    let server = tokio::spawn(
        axum_server::from_tcp_rustls(listener, tls.clone()).serve(router.into_make_service()),
    );
    let client = reqwest::Client::builder()
        .add_root_certificate(
            reqwest::Certificate::from_pem(&std::fs::read(&cert).unwrap()).unwrap(),
        )
        .build()
        .unwrap();
    let mut review = admission_review(
        uuid::Uuid::new_v4(),
        "CREATE",
        admission_task_object("tls-proof", &"a".repeat(64)),
    );
    review["request"]["dryRun"] = json!(true);
    let response = client
        .post(format!("https://{address}/mutate"))
        .json(&review)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["response"]["allowed"], true);
    assert!(
        reqwest::Client::new()
            .post(format!("https://{address}/mutate"))
            .json(&review)
            .send()
            .await
            .is_err(),
        "an untrusted certificate must not establish the webhook connection"
    );
    std::fs::write(&key, b"not a certificate key").unwrap();
    assert!(tls.reload_from_pem_file(&cert, &key).await.is_err());
    let body: Value = client
        .post(format!("https://{address}/mutate"))
        .json(&review)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body["response"]["allowed"], true,
        "a failed renewal read must retain the last valid TLS configuration"
    );
    server.abort();
    std::fs::remove_dir_all(&directory).unwrap();
}
#[tokio::test]
async fn spin_admission_observation_uses_the_exact_kubernetes_uid() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let mut object = admission_spin_object();
    let uid = uuid::Uuid::new_v4();
    assert_eq!(
        call_admission(
            &journal,
            "/mutate",
            admission_review(uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"]["wasmagenthq.io/admission-id"] = json!(uid.to_string());
    object["metadata"]["uid"] = json!("accepted-object");
    let observed: kube::api::DynamicObject = serde_json::from_value(object.clone()).unwrap();
    journal.observe_spin_admission(&observed).await.unwrap();
    object["metadata"]["uid"] = json!("another-object");
    let forged: kube::api::DynamicObject = serde_json::from_value(object).unwrap();
    assert!(
        journal.observe_spin_admission(&forged).await.is_err(),
        "a different object cannot consume the same admission reservation"
    );
    journal.observe_spin_admission(&observed).await.unwrap();
}
#[tokio::test]
async fn malformed_admission_requests_fail_closed() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let baseline = admission_review(
        uuid::Uuid::new_v4(),
        "CREATE",
        admission_task_object("valid", &"a".repeat(64)),
    );
    for field in ["namespace", "uid", "resource", "kind", "apiVersion"] {
        let mut invalid = baseline.clone();
        match field {
            "namespace" => invalid["request"]["namespace"] = json!("other"),
            "uid" => invalid["request"]["uid"] = json!("bad-uid"),
            "resource" => invalid["request"]["resource"]["group"] = json!("other"),
            "kind" => invalid["request"]["object"]["kind"] = json!("WasmAgent"),
            _ => invalid["apiVersion"] = json!("admission.k8s.io/v0"),
        }
        assert_eq!(
            call_admission(&journal, "/mutate", invalid).await["response"]["allowed"],
            false,
            "malformed {field} must fail closed"
        );
    }
}

#[tokio::test]
async fn retirement_recovers_after_deletion_and_failed_pod_readback() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    state
        .fail_pod_read
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        wasmagenthq_control_plane::retirement::retire_runtime(
            client.clone(),
            &journal,
            &admission_config(),
            "test",
            service,
            "test-runtime-admission"
        )
        .await
        .is_err()
    );
    assert!(state.object.lock().await.is_none());
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Deleting"),
        "failed resource readback must not claim retirement completion"
    );
    state
        .fail_pod_read
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let fresh = PostgresJournal::new(test_pool(2).await);
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &fresh,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(
        result.is_ok(),
        "readback recovery must finish without another deletion: {result:?}"
    );
    assert_eq!(
        fresh
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Retired")
    );
}
async fn run_retirement_binary(api_url: String, service: String) -> std::process::Output {
    let database_url = std::env::var("TEST_DATABASE_URL").unwrap();
    tokio::task::spawn_blocking(move|| {
        let path=std::env::temp_dir().join(format!("wasmagenthq-kubeconfig-{}.yaml",uuid::Uuid::new_v4()));
        std::fs::write(&path,format!("apiVersion: v1\nkind: Config\ncurrent-context: test\nclusters:\n- name: test\n  cluster:\n    server: {api_url}\ncontexts:\n- name: test\n  context:\n    cluster: test\n    user: test\nusers:\n- name: test\n  user: {{}}\n")).unwrap();
        let result=std::process::Command::new(env!("CARGO_BIN_EXE_wasmagenthq-control-plane"))
            .args(["--retire-runtime",&service]).env_clear().env("KUBECONFIG",&path).env("DATABASE_URL",database_url)
            .env("TASK_TOKEN_SECRET","a-synthetic-test-token-secret-with-32-bytes")
            .env("AGENT_NAMESPACE","test").env("AGENT_SERVICE_ACCOUNT","agent").env("AGENT_IMAGE_PULL_SECRET","acr-pull")
            .env("CAPABILITY_GATEWAY_URL","http://gateway:8080").env("RUNTIME_ADMISSION_CONFIGURATION","test-runtime-admission")
            .env("RUST_LOG","info").output().unwrap();
        std::fs::remove_file(path).unwrap();result
    }).await.unwrap()
}
#[tokio::test]
async fn retirement_binary_reports_failure_then_resumes_from_a_new_process() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (_client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    state
        .fail_delete
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = run_retirement_binary(state.api_url.clone(), service.into()).await;
    assert!(
        !failed.status.success(),
        "the real binary must report a rejected Kubernetes deletion"
    );
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Deleting")
    );
    state
        .fail_delete
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let completed = run_retirement_binary(state.api_url.clone(), service.into()).await;
    server.abort();
    assert!(
        completed.status.success(),
        "the new binary process must resume retirement: {}",
        String::from_utf8_lossy(&completed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&completed.stdout)
            .contains("runtime retired; SpinApp and Pods absent; history retained")
    );
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Retired")
    );
}

#[tokio::test]
async fn admitted_replay_rejects_a_forged_reservation_even_when_the_task_exists() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let admission_uid = uuid::Uuid::new_v4();
    let revision = "a".repeat(64);
    let service = format!("wa-{}", &revision[..48]);
    let mut object = admission_task_object("replay", &revision);
    assert_eq!(
        call_admission(
            &journal,
            "/mutate",
            admission_review(admission_uid, "CREATE", object.clone())
        )
        .await["response"]["allowed"],
        true
    );
    object["metadata"]["annotations"] =
        json!({"wasmagenthq.io/admission-id":admission_uid.to_string()});
    let uid = uuid::Uuid::new_v4().to_string();
    object["metadata"]["uid"] = json!(uid);
    let mut request = task(&uid, "researcher", None);
    request.runtime_revision = revision;
    request.runtime_service_name = service.clone();
    request.objective = "research".into();
    let source: wasmagenthq_control_plane::api::AgentTask =
        serde_json::from_value(object.clone()).unwrap();
    journal
        .submit_from_admission(&request, &service, &[], &limits(0, 120, 100), &source)
        .await
        .unwrap();
    object["metadata"]["annotations"]["wasmagenthq.io/admission-id"] =
        json!(uuid::Uuid::new_v4().to_string());
    let forged: wasmagenthq_control_plane::api::AgentTask = serde_json::from_value(object).unwrap();
    assert!(
        journal
            .submit_from_admission(&request, &service, &[], &limits(0, 120, 100), &forged)
            .await
            .is_err(),
        "existing task replay must not bypass exact admission validation"
    );
}

#[tokio::test]
async fn legacy_task_cancellation_does_not_require_a_new_runtime_binding() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let old = json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"AgentTask","metadata":{"name":"legacy","namespace":"test"},"spec":{"agentRef":{"name":"researcher"},"objective":"old durable task"}});
    let mut object = old.clone();
    object["spec"]["cancellationRequested"] = json!(true);
    let mut request = admission_review(uuid::Uuid::new_v4(), "UPDATE", object);
    request["request"]["oldObject"] = old;
    assert_eq!(
        call_admission(&journal, "/mutate", request).await["response"]["allowed"],
        true,
        "legacy cancellation must not require a new runtime reference"
    );
}

#[tokio::test]
async fn late_agent_observation_remains_a_retirement_blocker() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let uid = uuid::Uuid::new_v4();
    let mut agent:wasmagenthq_control_plane::api::WasmAgent=serde_json::from_value(json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"WasmAgent","metadata":{"name":"researcher","namespace":"test"},"spec":{"image":format!("registry.invalid/agent@sha256:{}","b".repeat(64)),"serviceName":"researcher"}})).unwrap();
    let reference = wasmagenthq_control_plane::admission::agent_reference(
        uid,
        &serde_json::to_value(&agent).unwrap(),
        &admission_config(),
    )
    .unwrap();
    journal.reserve_runtime_admission(&reference).await.unwrap();
    journal
        .begin_runtime_retirement(&reference.revision, &reference.service)
        .await
        .unwrap();
    agent.metadata.uid = Some("late-accepted-agent".into());
    agent.metadata.annotations = Some(std::collections::BTreeMap::from([(
        "wasmagenthq.io/admission-id".into(),
        uid.to_string(),
    )]));
    journal
        .observe_agent_admission(&agent, &admission_config())
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&reference.revision, &reference.service)
            .await
            .unwrap(),
        "a late observed WasmAgent must retain its durable source reference"
    );
    assert!(
        journal
            .authorize_runtime_deletion(&reference.revision, &reference.service)
            .await
            .is_err()
    );
}

async fn admitted_agent(
    journal: &PostgresJournal,
    object_uid: &str,
) -> wasmagenthq_control_plane::api::WasmAgent {
    let admission_uid = uuid::Uuid::new_v4();
    let mut agent:wasmagenthq_control_plane::api::WasmAgent=serde_json::from_value(json!({"apiVersion":"agents.wasmagenthq.io/v1alpha1","kind":"WasmAgent","metadata":{"name":"researcher","namespace":"test"},"spec":{"image":format!("registry.invalid/agent@sha256:{}","b".repeat(64)),"serviceName":"researcher"}})).unwrap();
    let reference = wasmagenthq_control_plane::admission::agent_reference(
        admission_uid,
        &serde_json::to_value(&agent).unwrap(),
        &admission_config(),
    )
    .unwrap();
    journal.reserve_runtime_admission(&reference).await.unwrap();
    agent.metadata.uid = Some(object_uid.into());
    agent.metadata.annotations = Some(std::collections::BTreeMap::from([(
        "wasmagenthq.io/admission-id".into(),
        admission_uid.to_string(),
    )]));
    agent
}
#[tokio::test]
async fn retirement_releases_only_absent_previously_observed_agent_sources() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let agent = admitted_agent(&journal, "deleted-agent").await;
    journal
        .observe_agent_admission(&agent, &admission_config())
        .await
        .unwrap();
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &journal,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(
        result.is_ok(),
        "a completed source-deletion read must release an old observed agent reference: {result:?}"
    );
    assert_eq!(
        journal
            .runtime_state(revision, service)
            .await
            .unwrap()
            .as_deref(),
        Some("Retired")
    );
    let pool = test_pool(2).await;
    let released: bool = sqlx::query_scalar(
        "SELECT source_released FROM runtime_admissions WHERE object_kind='WasmAgent'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        released,
        "the source release must remain as durable evidence"
    );
}

#[tokio::test]
async fn agent_reference_release_rejects_late_observers_and_stale_generations() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let agent = admitted_agent(&journal, "late-after-list").await;
    let id = agent.metadata.annotations.as_ref().unwrap()["wasmagenthq.io/admission-id"]
        .parse()
        .unwrap();
    let reference = wasmagenthq_control_plane::admission::agent_reference(
        id,
        &serde_json::to_value(&agent).unwrap(),
        &admission_config(),
    )
    .unwrap();
    journal
        .begin_runtime_retirement(&reference.revision, &reference.service)
        .await
        .unwrap();
    let before = journal
        .observed_agent_references("test", &reference.revision, &reference.service)
        .await
        .unwrap();
    assert!(before.is_empty());
    journal
        .observe_agent_admission(&agent, &admission_config())
        .await
        .unwrap();
    journal
        .release_absent_agent_references(
            "test",
            &reference.revision,
            &reference.service,
            &before,
            &[],
        )
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&reference.revision, &reference.service)
            .await
            .unwrap(),
        "an observer after the pre-list snapshot cannot be released"
    );
    let before = journal
        .observed_agent_references("test", &reference.revision, &reference.service)
        .await
        .unwrap();
    assert_eq!(before.len(), 1);
    journal
        .observe_agent_admission(&agent, &admission_config())
        .await
        .unwrap();
    journal
        .release_absent_agent_references(
            "test",
            &reference.revision,
            &reference.service,
            &before,
            &[],
        )
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&reference.revision, &reference.service)
            .await
            .unwrap(),
        "a stale observation generation cannot release a renewed reference"
    );
    let before = journal
        .observed_agent_references("test", &reference.revision, &reference.service)
        .await
        .unwrap();
    journal
        .release_absent_agent_references(
            "test",
            &reference.revision,
            &reference.service,
            &before,
            &["late-after-list".into()],
        )
        .await
        .unwrap();
    assert!(
        !journal
            .runtime_delete_ready(&reference.revision, &reference.service)
            .await
            .unwrap(),
        "a present immutable source UID must remain referenced"
    );
    journal
        .release_absent_agent_references(
            "test",
            &reference.revision,
            &reference.service,
            &before,
            &[],
        )
        .await
        .unwrap();
    assert!(
        journal
            .runtime_delete_ready(&reference.revision, &reference.service)
            .await
            .unwrap(),
        "an unchanged observed source confirmed absent can be released"
    );
}

#[tokio::test]
async fn collector_refuses_an_agent_that_appears_after_its_final_source_list() {
    let Some((_guard, journal)) = journal().await else {
        return;
    };
    let (client, state, server) = retirement_api().await;
    let agent = admitted_agent(&journal, "late-after-final-source-read").await;
    *state.late_agent.lock().await = Some((journal.clone(), agent));
    let object = state.object.lock().await.clone().unwrap();
    let service = object["metadata"]["name"].as_str().unwrap();
    let result = wasmagenthq_control_plane::retirement::retire_runtime(
        client,
        &journal,
        &admission_config(),
        "test",
        service,
        "test-runtime-admission",
    )
    .await;
    server.abort();
    assert!(
        result.is_err(),
        "a source accepted after the final list must prevent deletion"
    );
    assert_eq!(
        state.task_reads.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the reproduction must reach the second authoritative source scan"
    );
    assert_eq!(state.agents.lock().await.len(), 1);
    assert_eq!(
        state.object.lock().await.as_ref().unwrap()["metadata"]["finalizers"],
        json!(["wasmagenthq.io/runtime-retirement"])
    );
    assert!(
        !state
            .requests
            .lock()
            .await
            .iter()
            .any(|r| r.0 == "DELETE" && r.2["dryRun"] != json!(["All"]))
    );
}
