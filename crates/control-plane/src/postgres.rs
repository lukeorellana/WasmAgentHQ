use crate::journal::{JournalError, NewTask};
use crate::providers::ProviderSpendLimits;
use anyhow::Context;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Clone)]
pub struct PostgresJournal {
    pub(crate) pool: PgPool,
    spend_limits: ProviderSpendLimits,
}

#[derive(Clone, Debug, FromRow)]
pub struct PgTask {
    pub id: Uuid,
    pub agent_name: String,
    pub image_digest: String,
    pub objective: String,
    pub phase: String,
    pub current_fence: i64,
    pub cancellation_requested: bool,
    pub policy_snapshot_id: Uuid,
}

#[derive(Clone, Debug)]
pub struct PgClaim {
    pub task: PgTask,
    pub fence: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OperationRecord {
    pub capability: String,
    pub request: Value,
    pub response: Option<Value>,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OperationReservation {
    Reserved,
    Replay(Value),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyLimits {
    max_duration_seconds: u32,
    max_child_tasks: u32,
    max_model_tokens: u64,
}

fn decode_policy_limits(value: Value) -> Result<PolicyLimits, JournalError> {
    serde_json::from_value(value).map_err(|_| JournalError::InvalidTransition)
}

fn duration_exhausted(
    created_at: chrono::DateTime<chrono::Utc>,
    database_now: chrono::DateTime<chrono::Utc>,
    max_duration_seconds: u32,
) -> bool {
    database_now >= created_at + chrono::Duration::seconds(i64::from(max_duration_seconds))
}

fn requested_model_tokens(request: &Value) -> Result<u64, JournalError> {
    let output = request
        .get("maxOutputTokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .ok_or(JournalError::LimitExceeded("maxModelTokens"))?;
    let prompt = match request.get("reservedPromptTokens") {
        Some(value) => value
            .as_u64()
            .ok_or(JournalError::LimitExceeded("maxModelTokens"))?,
        None => 0,
    };
    output
        .checked_add(prompt)
        .ok_or(JournalError::LimitExceeded("maxModelTokens"))
}

fn completed_model_tokens(response: &Value) -> Result<u64, JournalError> {
    response
        .pointer("/result/usage/totalTokens")
        .or_else(|| response.pointer("/result/usage/outputTokens"))
        .and_then(Value::as_u64)
        .ok_or(JournalError::InvalidTransition)
}

fn accounted_model_tokens(
    request: &Value,
    response: Option<&Value>,
    status: &str,
    reserved: Option<i64>,
) -> Result<u64, JournalError> {
    if status == "Completed" {
        completed_model_tokens(response.ok_or(JournalError::InvalidTransition)?)
    } else {
        let reservation = requested_model_tokens(request)?.max(
            reserved
                .map(u64::try_from)
                .transpose()
                .map_err(|_| JournalError::InvalidTransition)?
                .unwrap_or(0),
        );
        let usage = if status == "Failed" {
            response
                .and_then(|value| value.pointer("/usage/totalTokens"))
                .map(|value| value.as_u64().ok_or(JournalError::InvalidTransition))
                .transpose()?
                .unwrap_or(0)
        } else {
            0
        };
        Ok(reservation.max(usage))
    }
}

pub fn classify_operation(
    existing: &OperationRecord,
    capability: &str,
    request: &Value,
) -> Result<OperationReservation, JournalError> {
    if existing.capability != capability
        || !operation_requests_match(capability, &existing.request, request)
    {
        return Err(JournalError::IdempotencyConflict);
    }
    if existing.status == "Completed" {
        return existing
            .response
            .clone()
            .map(OperationReservation::Replay)
            .ok_or(JournalError::InvalidTransition);
    }
    Err(JournalError::OperationInProgress)
}

fn operation_requests_match(capability: &str, persisted: &Value, request: &Value) -> bool {
    if persisted == request {
        return true;
    }
    if capability != "model.invoke" || request.get("reservedPromptTokens").is_some() {
        return false;
    }
    let mut legacy = persisted.clone();
    let Some(fields) = legacy.as_object_mut() else {
        return false;
    };
    if fields
        .get("reservedPromptTokens")
        .is_none_or(|value| value.as_u64().is_none())
    {
        return false;
    }
    fields.remove("reservedPromptTokens");
    legacy == *request
}

struct OperationReserveSpec<'a> {
    task_id: Uuid,
    fence: i64,
    key: &'a str,
    capability: &'a str,
    request: &'a Value,
    budget: Option<u64>,
    legacy_key: Option<&'a str>,
    paid_search: bool,
    general_model: bool,
}

impl PostgresJournal {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            spend_limits: ProviderSpendLimits::default(),
        }
    }

    pub fn with_spend_limits(mut self, limits: ProviderSpendLimits) -> Self {
        self.spend_limits = limits;
        self
    }

    pub async fn migrate(&self) -> anyhow::Result<()> {
        // Serialize migrations across startups without holding a waiting query snapshot.
        let mut connection = self.pool.acquire().await?;
        connection.close_on_drop();
        // Waiting in pg_advisory_lock holds a query snapshot that can itself block
        // CREATE INDEX CONCURRENTLY. Poll without leaving a waiting SQL statement.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let migration_lock_key = 72945308140116_i64;
            let (locked,): (bool,) = sqlx::query_as("SELECT pg_try_advisory_lock($1)")
                .bind(migration_lock_key)
                .fetch_one(&mut *connection)
                .await?;
            if locked {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "timed out after 60s waiting for migration advisory lock"
            );
            // sdlc-keep-reason: bounded 100ms DB advisory-lock poll up to 60s without holding an active SQL snapshot that would block CREATE INDEX CONCURRENTLY
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let migration_result = async {
            sqlx::migrate!("../../migrations")
                .run_direct(&mut *connection)
                .await
                .context("run control-plane migrations")?;
            let valid: (bool,) = sqlx::query_as(
                "SELECT COALESCE((SELECT indisvalid FROM pg_index \
                 WHERE indexrelid = to_regclass('operations_capability_created_at_idx')), false)",
            )
            .fetch_one(&mut *connection)
            .await?;
            anyhow::ensure!(
                valid.0,
                "provider spend index is invalid; drop it concurrently and restart"
            );
            Ok::<(), anyhow::Error>(())
        }
        .await;
        sqlx::query("SELECT pg_advisory_unlock(72945308140116)")
            .execute(&mut *connection)
            .await?;
        migration_result.context("migrate and validate provider spend index")?;
        drop(connection);
        Ok(())
    }

    pub async fn sync_provider_policy(&self) -> anyhow::Result<()> {
        let model = self
            .spend_limits
            .model_hourly_tokens
            .map(i64::try_from)
            .transpose()?;
        let search = self
            .spend_limits
            .search_hourly_calls
            .map(i64::try_from)
            .transpose()?;
        let result = sqlx::query(
            "UPDATE provider_runtime_policy SET \
             model_kill_switch = model_kill_switch OR $1, \
             search_kill_switch = search_kill_switch OR $2, \
             max_hourly_model_tokens = LEAST(max_hourly_model_tokens, $3), \
             max_hourly_web_searches = LEAST(max_hourly_web_searches, $4), \
             policy_epoch = policy_epoch + 1, updated_at = clock_timestamp() WHERE id",
        )
        .bind(self.spend_limits.model_kill_switch)
        .bind(self.spend_limits.search_kill_switch)
        .bind(model)
        .bind(search)
        .execute(&self.pool)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "provider runtime policy missing"
        );
        Ok(())
    }

    pub async fn set_provider_runtime_policy(
        &self,
        policy: ProviderSpendLimits,
    ) -> anyhow::Result<()> {
        let model = policy.model_hourly_tokens.map(i64::try_from).transpose()?;
        let search = policy.search_hourly_calls.map(i64::try_from).transpose()?;
        let result = sqlx::query(
            "UPDATE provider_runtime_policy SET model_kill_switch = $1, search_kill_switch = $2, \
             max_hourly_model_tokens = $3, max_hourly_web_searches = $4, \
             policy_epoch = policy_epoch + 1, updated_at = clock_timestamp() WHERE id",
        )
        .bind(policy.model_kill_switch)
        .bind(policy.search_kill_switch)
        .bind(model)
        .bind(search)
        .execute(&self.pool)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "provider runtime policy missing"
        );
        Ok(())
    }

    pub async fn set_tenant_spend_policy(
        &self,
        tenant_id: &str,
        policy: ProviderSpendLimits,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !tenant_id.is_empty()
                && tenant_id.len() <= 128
                && tenant_id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
            "invalid tenant_id"
        );
        sqlx::query(
            "INSERT INTO tenant_spend_policy \
             (tenant_id, model_kill_switch, search_kill_switch, max_hourly_model_tokens, max_hourly_web_searches, policy_epoch, updated_at) \
             VALUES ($1,$2,$3,$4,$5,1,clock_timestamp()) \
             ON CONFLICT (tenant_id) DO UPDATE SET \
              model_kill_switch=EXCLUDED.model_kill_switch, \
              search_kill_switch=EXCLUDED.search_kill_switch, \
              max_hourly_model_tokens=EXCLUDED.max_hourly_model_tokens, \
              max_hourly_web_searches=EXCLUDED.max_hourly_web_searches, \
              policy_epoch=tenant_spend_policy.policy_epoch+1, \
              updated_at=clock_timestamp()",
        )
        .bind(tenant_id)
        .bind(policy.model_kill_switch)
        .bind(policy.search_kill_switch)
        .bind(policy.model_hourly_tokens.map(i64::try_from).transpose()?)
        .bind(policy.search_hourly_calls.map(i64::try_from).transpose()?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn tenant_for_task(&self, task_id: Uuid) -> anyhow::Result<Option<String>> {
        let tenant: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM app_task_submissions WHERE task_id=$1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(tenant.filter(|tenant| !tenant.is_empty()))
    }

    async fn load_task(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> anyhow::Result<PgTask> {
        sqlx::query_as::<_, PgTask>(
            "SELECT id, agent_name, image_digest, objective, phase, current_fence, \
             cancellation_requested, policy_snapshot_id FROM tasks WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .context("load task")
    }

    async fn ensure_within_duration(
        tx: &mut Transaction<'_, Postgres>,
        task_id: Uuid,
    ) -> anyhow::Result<()> {
        let (limits, created_at, database_now): (
            Value,
            chrono::DateTime<chrono::Utc>,
            chrono::DateTime<chrono::Utc>,
        ) = sqlx::query_as(
            "SELECT p.limits, t.created_at, clock_timestamp() FROM tasks t \
         JOIN policy_snapshots p ON p.id = t.policy_snapshot_id WHERE t.id = $1",
        )
        .bind(task_id)
        .fetch_one(&mut **tx)
        .await?;
        let max_duration = decode_policy_limits(limits)?.max_duration_seconds;
        if duration_exhausted(created_at, database_now, max_duration) {
            return Err(JournalError::LimitExceeded("maxDurationSeconds").into());
        }
        Ok(())
    }

    pub async fn submit_from_admission(
        &self,
        request: &NewTask,
        service_name: &str,
        allowed_delegate_agents: &[String],
        limits: &Value,
        source: &crate::api::AgentTask,
    ) -> anyhow::Result<PgTask> {
        use kube::ResourceExt;
        let reference = source
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(crate::admission::ADMISSION_ANNOTATION))
            .map(|uid| -> anyhow::Result<_> {
                crate::admission::task_reference(uid.parse()?, &serde_json::to_value(source)?)
            })
            .transpose()?;
        if let Some(reference) = reference.as_ref() {
            anyhow::ensure!(
                source.uid().as_deref() == Some(request.idempotency_key.as_str())
                    && reference.revision == request.runtime_revision
                    && reference.service == service_name
                    && source.spec.agent_ref.name == request.agent_name
                    && source.spec.objective == request.objective,
                "admitted task identity mismatch"
            );
        }
        self.submit_registered(
            request,
            service_name,
            allowed_delegate_agents,
            limits,
            reference.as_ref(),
        )
        .await
    }

    pub async fn submit(
        &self,
        request: &NewTask,
        service_name: &str,
        allowed_delegate_agents: &[String],
        limits: &Value,
    ) -> anyhow::Result<PgTask> {
        self.submit_registered(request, service_name, allowed_delegate_agents, limits, None)
            .await
    }

    async fn submit_registered(
        &self,
        request: &NewTask,
        service_name: &str,
        allowed_delegate_agents: &[String],
        limits: &Value,
        admission: Option<&crate::admission::AdmissionReference>,
    ) -> anyhow::Result<PgTask> {
        if service_name != request.runtime_service_name {
            return Err(JournalError::InvalidTransition.into());
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&request.idempotency_key)
            .execute(&mut *tx)
            .await?;
        if let Some(existing) = sqlx::query_as::<_, PgTask>(
            "SELECT id, agent_name, image_digest, objective, phase, current_fence, \
             cancellation_requested, policy_snapshot_id FROM tasks WHERE submission_key = $1",
        )
        .bind(&request.idempotency_key)
        .fetch_optional(&mut *tx)
        .await?
        {
            if existing.agent_name != request.agent_name || existing.objective != request.objective
            {
                return Err(JournalError::IdempotencyConflict.into());
            }
            if let Some(reference) = admission {
                Self::lock_runtime(&mut tx, &reference.revision, &reference.service).await?;
                Self::check_admission_tx(&mut tx, reference).await?;
                let bound: (String, String) = sqlx::query_as(
                    "SELECT runtime_revision,service_name FROM policy_snapshots WHERE id=$1",
                )
                .bind(existing.policy_snapshot_id)
                .fetch_one(&mut *tx)
                .await?;
                anyhow::ensure!(
                    bound == (reference.revision.clone(), reference.service.clone()),
                    "admission replay changed the durable runtime binding"
                );
                Self::observe_admission_tx(&mut tx, reference.uid, &request.idempotency_key)
                    .await?;
            }
            tx.commit().await?;
            return Ok(existing);
        }

        if let Some(reference) = admission {
            let state =
                Self::lock_runtime(&mut tx, &request.runtime_revision, service_name).await?;
            anyhow::ensure!(
                state == "Active" || state == "Retiring",
                "runtime deletion started"
            );
            Self::check_admission_tx(&mut tx, reference).await?;
            Self::observe_admission_tx(&mut tx, reference.uid, &request.idempotency_key).await?;
        } else {
            Self::require_runtime_active(&mut tx, &request.runtime_revision, service_name).await?;
        }
        let policy_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO policy_snapshots \
             (id, agent_name, runtime_revision, service_name, image_digest, capabilities, allowed_delegate_agents, limits) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(policy_id)
        .bind(&request.agent_name)
        .bind(&request.runtime_revision)
        .bind(service_name)
        .bind(&request.image_digest)
        .bind(serde_json::to_value(&request.capabilities)?)
        .bind(serde_json::to_value(allowed_delegate_agents)?)
        .bind(limits)
        .execute(&mut *tx)
        .await?;
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tasks \
             (id, submission_key, agent_name, image_digest, objective, phase, policy_snapshot_id) \
             VALUES ($1, $2, $3, $4, $5, 'Queued', $6)",
        )
        .bind(id)
        .bind(&request.idempotency_key)
        .bind(&request.agent_name)
        .bind(&request.image_digest)
        .bind(&request.objective)
        .bind(policy_id)
        .execute(&mut *tx)
        .await?;
        let task = Self::load_task(&mut tx, id).await?;
        tx.commit().await?;
        Ok(task)
    }

    pub(crate) async fn require_runtime_active(
        tx: &mut Transaction<'_, Postgres>,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<()> {
        let state = Self::lock_runtime(tx, revision, service).await?;
        anyhow::ensure!(state == "Active", "runtime is retiring or retired");
        Ok(())
    }

    pub(crate) async fn lock_runtime(
        tx: &mut Transaction<'_, Postgres>,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<String> {
        sqlx::query("INSERT INTO runtime_lifecycle (runtime_revision, service_name) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(revision).bind(service).execute(&mut **tx).await?;
        Ok(sqlx::query_scalar("SELECT state FROM runtime_lifecycle WHERE runtime_revision = $1 AND service_name = $2 FOR UPDATE")
            .bind(revision).bind(service).fetch_one(&mut **tx).await?)
    }

    pub async fn claim(
        &self,
        worker_id: &str,
        lease_seconds: i64,
    ) -> anyhow::Result<Option<PgClaim>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE tasks t SET phase = 'Cancelled', updated_at = clock_timestamp() \
             FROM leases l WHERE t.id = l.task_id AND t.phase = 'Running' \
             AND t.cancellation_requested = true AND l.expires_at <= clock_timestamp()",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks p SET phase = 'Cancelled', cancellation_requested = true, \
             updated_at = clock_timestamp() FROM parent_child_links l JOIN tasks c \
             ON c.id = l.child_task_id WHERE p.id = l.parent_task_id AND p.phase = 'Waiting' \
             AND c.phase = 'Cancelled' AND c.cancellation_requested = true",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM leases l USING tasks t WHERE t.id = l.task_id AND t.phase = 'Cancelled'",
        )
        .execute(&mut *tx)
        .await?;
        let id = loop {
            let candidate: Option<(Uuid, Value, chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
                "SELECT t.id, p.limits, t.created_at, clock_timestamp() FROM tasks t \
                 JOIN policy_snapshots p ON p.id = t.policy_snapshot_id \
                 LEFT JOIN leases l ON l.task_id = t.id \
                 WHERE t.cancellation_requested = false AND \
                   (t.phase = 'Queued' OR (t.phase = 'Running' AND l.expires_at <= clock_timestamp())) \
                 ORDER BY t.created_at FOR UPDATE OF t SKIP LOCKED LIMIT 1",
            )
            .fetch_optional(&mut *tx)
            .await?;
            let Some((id, limits, created_at, database_now)) = candidate else {
                tx.commit().await?;
                return Ok(None);
            };
            let duration = decode_policy_limits(limits)
                .ok()
                .map(|limits| limits.max_duration_seconds);
            let exhausted = duration
                .is_none_or(|seconds| duration_exhausted(created_at, database_now, seconds));
            if exhausted {
                sqlx::query(
                    "UPDATE tasks SET phase = 'Failed', updated_at = clock_timestamp() WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE tasks p SET phase = 'Failed', updated_at = clock_timestamp() \
                     FROM parent_child_links l WHERE l.child_task_id = $1 \
                     AND p.id = l.parent_task_id AND p.phase = 'Waiting'",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                sqlx::query("DELETE FROM leases WHERE task_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                continue;
            }
            break id;
        };
        let reserved: Option<i64> = sqlx::query_scalar(
            "UPDATE app_task_transition_state SET reserved_fence=NULL \
             WHERE task_id=$1 AND reserved_fence=(SELECT current_fence FROM tasks WHERE id=$1) \
             RETURNING (SELECT current_fence FROM tasks WHERE id=$1)",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let task = sqlx::query_as::<_, PgTask>(
            "UPDATE tasks SET phase = 'Running', current_fence = current_fence + $2, \
             updated_at = clock_timestamp() WHERE id = $1 \
             RETURNING id, agent_name, image_digest, objective, phase, current_fence, \
             cancellation_requested, policy_snapshot_id",
        )
        .bind(id)
        .bind(if reserved.is_some() { 0_i64 } else { 1_i64 })
        .fetch_one(&mut *tx)
        .await?;
        if reserved.is_some() {
            sqlx::query("UPDATE attempts SET worker_id=$3, started_at=clock_timestamp() WHERE task_id=$1 AND fence=$2")
                .bind(id).bind(task.current_fence).bind(worker_id).execute(&mut *tx).await?;
        } else {
            sqlx::query("INSERT INTO attempts (task_id, fence, worker_id) VALUES ($1, $2, $3)")
                .bind(id)
                .bind(task.current_fence)
                .bind(worker_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO leases (task_id, fence, owner, expires_at) \
             VALUES ($1, $2, $3, clock_timestamp() + ($4 * interval '1 second')) \
             ON CONFLICT (task_id) DO UPDATE SET fence = EXCLUDED.fence, owner = EXCLUDED.owner, \
             expires_at = EXCLUDED.expires_at, updated_at = clock_timestamp()",
        )
        .bind(id)
        .bind(task.current_fence)
        .bind(worker_id)
        .bind(lease_seconds)
        .execute(&mut *tx)
        .await?;
        let fence = task.current_fence;
        tx.commit().await?;
        Ok(Some(PgClaim { task, fence }))
    }

    async fn ensure_active(
        tx: &mut Transaction<'_, Postgres>,
        task_id: Uuid,
        fence: i64,
    ) -> anyhow::Result<()> {
        Self::ensure_active_allow_cancel(tx, task_id, fence, false).await
    }

    async fn ensure_active_allow_cancel(
        tx: &mut Transaction<'_, Postgres>,
        task_id: Uuid,
        fence: i64,
        allow_cancel: bool,
    ) -> anyhow::Result<()> {
        let state: Option<(i64, String, bool)> = sqlx::query_as(
            "SELECT current_fence, phase, cancellation_requested FROM tasks \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((current, phase, cancelled)) = state else {
            return Err(JournalError::NotFound.into());
        };
        if current != fence || phase != "Running" {
            return Err(JournalError::StaleFence.into());
        }

        let active_lease: Option<(bool,)> = sqlx::query_as(
            "SELECT true FROM leases WHERE task_id = $1 AND fence = $2 \
             AND expires_at > clock_timestamp() FOR UPDATE",
        )
        .bind(task_id)
        .bind(fence)
        .fetch_optional(&mut **tx)
        .await?;
        if active_lease.is_some() {
            if cancelled && !allow_cancel {
                return Err(JournalError::Cancelled.into());
            }
            Self::ensure_within_duration(tx, task_id).await?;
            return Ok(());
        }
        let matching_lease: Option<(bool,)> =
            sqlx::query_as("SELECT true FROM leases WHERE task_id = $1 AND fence = $2 FOR UPDATE")
                .bind(task_id)
                .bind(fence)
                .fetch_optional(&mut **tx)
                .await?;
        if matching_lease.is_some() {
            return Err(JournalError::LeaseExpired.into());
        }
        Err(JournalError::StaleFence.into())
    }

    pub async fn validate_attempt(&self, task_id: Uuid, fence: i64) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn checkpoint(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        payload: &Value,
    ) -> anyhow::Result<Value> {
        self.checkpoint_inner(task_id, fence, idempotency_key, payload, false)
            .await
    }

    pub async fn cancellation_checkpoint(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        payload: &Value,
    ) -> anyhow::Result<Value> {
        self.checkpoint_inner(task_id, fence, idempotency_key, payload, true)
            .await
    }

    async fn checkpoint_inner(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        payload: &Value,
        allow_cancel: bool,
    ) -> anyhow::Result<Value> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active_allow_cancel(&mut tx, task_id, fence, allow_cancel).await?;
        if let Some((existing,)) = sqlx::query_as::<_, (Value,)>(
            "SELECT payload FROM checkpoints WHERE task_id = $1 AND idempotency_key = $2",
        )
        .bind(task_id)
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?
        {
            if &existing != payload {
                return Err(JournalError::IdempotencyConflict.into());
            }
            tx.commit().await?;
            return Ok(existing);
        }
        sqlx::query(
            "INSERT INTO checkpoints (id, task_id, fence, idempotency_key, payload) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
        Self::ensure_within_duration(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(payload.clone())
    }

    pub async fn commit_result(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        payload: &Value,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if let Some((existing_payload, committed_fence)) = sqlx::query_as::<_, (Value, i64)>(
            "SELECT payload, fence FROM results \
                 WHERE task_id = $1 AND idempotency_key = $2",
        )
        .bind(task_id)
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?
        {
            if committed_fence != fence {
                return Err(JournalError::StaleFence.into());
            }
            if &existing_payload != payload {
                return Err(JournalError::IdempotencyConflict.into());
            }
            tx.commit().await?;
            return Ok(());
        }
        Self::ensure_active(&mut tx, task_id, fence).await?;
        sqlx::query(
            "INSERT INTO results (id, task_id, fence, idempotency_key, payload) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks SET phase = 'Completed', updated_at = clock_timestamp() \
             WHERE id = $1 AND current_fence = $2 AND phase = 'Running'",
        )
        .bind(task_id)
        .bind(fence)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM leases WHERE task_id = $1 AND fence = $2")
            .bind(task_id)
            .bind(fence)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE tasks p SET phase = 'Queued', updated_at = clock_timestamp() \
             FROM parent_child_links l WHERE l.child_task_id = $1 AND p.id = l.parent_task_id \
             AND p.phase = 'Waiting' AND p.cancellation_requested = false \
             AND NOT EXISTS (SELECT 1 FROM app_task_transition_state a WHERE a.task_id=p.id AND a.waiting_by_app)",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        Self::ensure_within_duration(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(())
    }

    // sdlc-keep-reason: Delegation atomically validates the parent fence, child, policy, and checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate(
        &self,
        parent_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        child: &NewTask,
        child_service_name: &str,
        checkpoint: &Value,
        allowed_delegate_agents: &[String],
        limits: &Value,
    ) -> anyhow::Result<PgTask> {
        if child_service_name != child.runtime_service_name {
            return Err(JournalError::InvalidTransition.into());
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{parent_id}:{idempotency_key}"))
            .execute(&mut *tx)
            .await?;
        if let Some((child_id, persisted_checkpoint, persisted_fence)) =
            sqlx::query_as::<_, (Uuid, Value, i64)>(
                "SELECT l.child_task_id, c.payload, c.fence FROM parent_child_links l \
                 JOIN checkpoints c ON c.task_id = l.parent_task_id \
                   AND c.idempotency_key = ('delegate:' || l.idempotency_key) \
                 WHERE l.parent_task_id = $1 AND l.idempotency_key = $2",
            )
            .bind(parent_id)
            .bind(idempotency_key)
            .fetch_optional(&mut *tx)
            .await?
        {
            let task = Self::load_task(&mut tx, child_id).await?;
            if persisted_fence != fence
                || persisted_checkpoint != *checkpoint
                || task.agent_name != child.agent_name
                || task.objective != child.objective
            {
                return Err(JournalError::IdempotencyConflict.into());
            }
            tx.commit().await?;
            return Ok(task);
        }
        Self::require_runtime_active(&mut tx, &child.runtime_revision, child_service_name).await?;
        Self::ensure_active(&mut tx, parent_id, fence).await?;
        let (allowed_value, parent_limits): (Value, Value) = sqlx::query_as(
            "SELECT p.allowed_delegate_agents, p.limits FROM tasks t \
             JOIN policy_snapshots p ON p.id = t.policy_snapshot_id WHERE t.id = $1",
        )
        .bind(parent_id)
        .fetch_one(&mut *tx)
        .await?;
        let allowed: Vec<String> = serde_json::from_value(allowed_value)?;
        if !allowed.iter().any(|name| name == &child.agent_name) {
            return Err(JournalError::DelegationDenied.into());
        }
        let parent_limits = decode_policy_limits(parent_limits)?;
        let (child_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM parent_child_links WHERE parent_task_id = $1")
                .bind(parent_id)
                .fetch_one(&mut *tx)
                .await?;
        if child_count >= i64::from(parent_limits.max_child_tasks) {
            return Err(JournalError::LimitExceeded("maxChildTasks").into());
        }
        sqlx::query(
            "INSERT INTO checkpoints (id, task_id, fence, idempotency_key, payload) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(parent_id)
        .bind(fence)
        .bind(format!("delegate:{idempotency_key}"))
        .bind(checkpoint)
        .execute(&mut *tx)
        .await?;
        let policy_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO policy_snapshots \
             (id, agent_name, runtime_revision, service_name, image_digest, capabilities, allowed_delegate_agents, limits) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(policy_id)
        .bind(&child.agent_name)
        .bind(&child.runtime_revision)
        .bind(child_service_name)
        .bind(&child.image_digest)
        .bind(serde_json::to_value(&child.capabilities)?)
        .bind(serde_json::to_value(allowed_delegate_agents)?)
        .bind(limits)
        .execute(&mut *tx)
        .await?;
        let child_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tasks \
             (id, submission_key, agent_name, image_digest, objective, phase, policy_snapshot_id) \
             VALUES ($1, $2, $3, $4, $5, 'Queued', $6)",
        )
        .bind(child_id)
        .bind(format!("child:{parent_id}:{idempotency_key}"))
        .bind(&child.agent_name)
        .bind(&child.image_digest)
        .bind(&child.objective)
        .bind(policy_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO parent_child_links \
             (parent_task_id, child_task_id, idempotency_key) VALUES ($1, $2, $3)",
        )
        .bind(parent_id)
        .bind(child_id)
        .bind(idempotency_key)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks SET phase = 'Waiting', updated_at = clock_timestamp() \
             WHERE id = $1 AND current_fence = $2",
        )
        .bind(parent_id)
        .bind(fence)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM leases WHERE task_id = $1 AND fence = $2")
            .bind(parent_id)
            .bind(fence)
            .execute(&mut *tx)
            .await?;
        Self::ensure_within_duration(&mut tx, parent_id).await?;
        let task = Self::load_task(&mut tx, child_id).await?;
        tx.commit().await?;
        Ok(task)
    }

    pub async fn reserve_operation(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        capability: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        Ok(self
            .reserve_operation_inner(OperationReserveSpec {
                task_id,
                fence,
                key: idempotency_key,
                capability,
                request,
                budget: None,
                legacy_key: None,
                paid_search: false,
                general_model: false,
            })
            .await?
            .1)
    }

    pub async fn reserve_general_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        request: &Value,
    ) -> anyhow::Result<OperationReservation> {
        Ok(self
            .reserve_operation_inner(OperationReserveSpec {
                task_id,
                fence,
                key,
                capability: "model.invoke",
                request,
                budget: None,
                legacy_key: None,
                paid_search: false,
                general_model: true,
            })
            .await?
            .1)
    }

    pub async fn reserve_model_with_budget(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        request: &Value,
        budget: u64,
    ) -> anyhow::Result<OperationReservation> {
        Ok(self
            .reserve_operation_inner(OperationReserveSpec {
                task_id,
                fence,
                key: idempotency_key,
                capability: "model.invoke",
                request,
                budget: Some(budget),
                legacy_key: None,
                paid_search: false,
                general_model: true,
            })
            .await?
            .1)
    }

    pub async fn reserve_search_with_legacy_key(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: &str,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        self.reserve_operation_inner(OperationReserveSpec {
            task_id,
            fence,
            key,
            capability: "web.search",
            request,
            budget: None,
            legacy_key: Some(legacy_key),
            paid_search: false,
            general_model: false,
        })
        .await
    }

    pub async fn reserve_paid_search(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        legacy_key: Option<&str>,
        request: &Value,
    ) -> anyhow::Result<(String, OperationReservation)> {
        self.reserve_operation_inner(OperationReserveSpec {
            task_id,
            fence,
            key,
            capability: "web.search",
            request,
            budget: None,
            legacy_key,
            paid_search: true,
            general_model: false,
        })
        .await
    }

    async fn reserve_operation_inner(
        &self,
        spec: OperationReserveSpec<'_>,
    ) -> anyhow::Result<(String, OperationReservation)> {
        let OperationReserveSpec {
            task_id,
            fence,
            key,
            capability,
            request,
            budget,
            legacy_key,
            paid_search,
            general_model,
        } = spec;
        let mut tx = self.pool.begin().await?;
        let tenant_id: String =
            sqlx::query_scalar("SELECT tenant_id FROM app_task_submissions WHERE task_id=$1")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or_else(|| "".to_owned());
        let spend_lock_id = match capability {
            "model.invoke" => Some(1_i32),
            "web.search" => Some(2_i32),
            _ => None,
        };
        if let Some(lock_id) = spend_lock_id {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()), $1)")
                .bind(lock_id)
                .execute(&mut *tx)
                .await?;
        }
        let policy: (bool, bool, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT model_kill_switch, search_kill_switch, max_hourly_model_tokens, \
             max_hourly_web_searches FROM provider_runtime_policy WHERE id FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let tenant_policy: Option<(bool, bool, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT model_kill_switch, search_kill_switch, max_hourly_model_tokens, \
             max_hourly_web_searches FROM tenant_spend_policy WHERE tenant_id=$1",
        )
        .bind(&tenant_id)
        .fetch_optional(&mut *tx)
        .await?;
        let tenant_policy = tenant_policy.unwrap_or((false, false, None, None));
        if (general_model && (self.spend_limits.model_kill_switch || policy.0 || tenant_policy.0))
            || (capability == "web.search"
                && (self.spend_limits.search_kill_switch || policy.1 || tenant_policy.1))
        {
            return Err(JournalError::ProviderDisabled.into());
        }
        let strictest = |local: Option<u64>, shared: Option<i64>| -> anyhow::Result<Option<u64>> {
            let shared = shared.map(u64::try_from).transpose()?;
            Ok(match (local, shared) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            })
        };
        let hourly_limit = if capability == "model.invoke" && budget.is_some() {
            let limit = strictest(self.spend_limits.model_hourly_tokens, policy.2)?;
            strictest(limit, tenant_policy.2)?
        } else if paid_search {
            let limit = strictest(self.spend_limits.search_hourly_calls, policy.3)?;
            strictest(limit, tenant_policy.3)?
        } else {
            None
        };
        if let Some(legacy) = legacy_key.filter(|legacy| *legacy != key) {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("operation:{task_id}:{legacy}"))
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("operation:{task_id}:{key}"))
            .execute(&mut *tx)
            .await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        let idempotency_key = if let Some(legacy) = legacy_key {
            let exists: (bool,) = sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE task_id = $1 AND idempotency_key = $2)",
            )
            .bind(task_id)
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
            if exists.0 { key } else { legacy }
        } else {
            key
        };
        let existing =
            sqlx::query_as::<_, (i64, String, Value, Option<Value>, String, Option<i64>)>(
                "SELECT fence, capability, request, response, status, reserved_model_tokens FROM operations \
                 WHERE task_id = $1 AND idempotency_key = $2",
            )
            .bind(task_id)
            .bind(idempotency_key)
            .fetch_optional(&mut *tx)
            .await?;
        let idempotency_key = if existing.is_none() {
            key
        } else {
            idempotency_key
        };
        if let Some((
            persisted_fence,
            persisted_capability,
            persisted_request,
            response,
            status,
            persisted_budget,
        )) = existing
        {
            if persisted_fence < fence
                && status == "Started"
                && persisted_capability == capability
                && operation_requests_match(capability, &persisted_request, request)
                && persisted_budget.is_none()
                && !paid_search
            {
                let budget = budget
                    .map(|budget| {
                        requested_model_tokens(&persisted_request)
                            .map(|previous| budget.max(previous))
                    })
                    .transpose()?;
                if let Some(budget) = budget {
                    Self::check_model_budget(
                        &mut tx,
                        task_id,
                        request,
                        Some(budget),
                        Some(idempotency_key),
                    )
                    .await?;
                }
                if let Some(limit) = hourly_limit {
                    Self::check_hourly_spend(
                        &mut tx,
                        task_id,
                        capability,
                        paid_search,
                        budget,
                        limit,
                        Some((task_id, idempotency_key)),
                    )
                    .await?;
                }
                let budget = budget
                    .or(paid_search.then_some(1))
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| JournalError::LimitExceeded("maxModelTokens"))?;
                let affected = sqlx::query(
                    "UPDATE operations SET fence = $3, reserved_model_tokens = $5, updated_at = clock_timestamp(), \
                     created_at = CASE WHEN $5::bigint IS NOT NULL THEN clock_timestamp() ELSE created_at END \
                     WHERE task_id = $1 AND idempotency_key = $2 AND fence = $4 \
                     AND status = 'Started' AND EXISTS (SELECT 1 FROM leases \
                     WHERE task_id = $1 AND fence = $3 AND expires_at > clock_timestamp())",
                )
                .bind(task_id)
                .bind(idempotency_key)
                .bind(fence)
                .bind(persisted_fence)
                .bind(budget)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if affected != 1 {
                    Self::ensure_active(&mut tx, task_id, fence).await?;
                    return Err(JournalError::StaleFence.into());
                }
                Self::ensure_within_duration(&mut tx, task_id).await?;
                tx.commit().await?;
                return Ok((idempotency_key.to_owned(), OperationReservation::Reserved));
            }
            let reservation = classify_operation(
                &OperationRecord {
                    capability: persisted_capability,
                    request: persisted_request,
                    response,
                    status,
                },
                capability,
                request,
            )?;
            Self::ensure_active(&mut tx, task_id, fence).await?;
            tx.commit().await?;
            return Ok((idempotency_key.to_owned(), reservation));
        }
        if capability == "model.invoke" {
            Self::check_model_budget(&mut tx, task_id, request, budget, None).await?;
        }
        if let Some(limit) = hourly_limit {
            Self::check_hourly_spend(
                &mut tx,
                task_id,
                capability,
                paid_search,
                budget,
                limit,
                None,
            )
            .await?;
        }
        let budget = budget
            .or(paid_search.then_some(1))
            .map(i64::try_from)
            .transpose()
            .map_err(|_| JournalError::LimitExceeded("maxModelTokens"))?;
        let affected = sqlx::query(
            "INSERT INTO operations \
             (id, task_id, fence, idempotency_key, capability, request, status, reserved_model_tokens, tenant_id) \
             SELECT $1, $2, $3, $4, $5, $6, 'Started', $7, $8 FROM leases \
             WHERE task_id = $2 AND fence = $3 AND expires_at > clock_timestamp()",
        )
        .bind(Uuid::new_v4())
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .bind(capability)
        .bind(request)
        .bind(budget)
        .bind(&tenant_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            Self::ensure_active(&mut tx, task_id, fence).await?;
            return Err(JournalError::StaleFence.into());
        }
        Self::ensure_within_duration(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok((idempotency_key.to_owned(), OperationReservation::Reserved))
    }

    async fn check_hourly_spend(
        tx: &mut Transaction<'_, Postgres>,
        task_id: Uuid,
        capability: &str,
        paid_search: bool,
        budget: Option<u64>,
        limit: u64,
        exclude: Option<(Uuid, &str)>,
    ) -> anyhow::Result<()> {
        let requested = if paid_search { 1 } else { budget.unwrap_or(0) };
        let tenant_id: String =
            sqlx::query_scalar("SELECT tenant_id FROM app_task_submissions WHERE task_id=$1")
                .bind(task_id)
                .fetch_optional(&mut **tx)
                .await?
                .unwrap_or_else(|| "".to_owned());
        let query = if paid_search {
            "SELECT count(*)::numeric + $5::numeric > $4::numeric FROM operations \
             WHERE capability = $1 AND created_at >= statement_timestamp() - interval '1 hour' \
             AND tenant_id=$6 AND ($2::uuid IS NULL OR task_id <> $2 OR idempotency_key <> $3)"
        } else {
            // Invalid or out-of-range historical accounting fails closed, without bigint
            // casts that can overflow on untrusted JSON. Aggregate in PostgreSQL.
            "SELECT COALESCE(SUM(CASE WHEN status = 'Completed' THEN completed \
             ELSE GREATEST(output + prompt, COALESCE(reserved_model_tokens, 0), failed) END), 0) \
             + $5::numeric > $4::numeric FROM operations \
             CROSS JOIN LATERAL (SELECT \
               CASE WHEN jsonb_typeof(request->'maxOutputTokens') = 'number' \
                 AND request->>'maxOutputTokens' ~ '^[0-9]+$' \
                 AND length(request->>'maxOutputTokens') <= 20 \
                 THEN CASE WHEN (request->>'maxOutputTokens')::numeric BETWEEN 1 AND 18446744073709551615 \
                   THEN (request->>'maxOutputTokens')::numeric ELSE 18446744073709551616 END \
                 ELSE 18446744073709551616 END AS output, \
               CASE WHEN NOT (request ? 'reservedPromptTokens') THEN 0 \
                 WHEN jsonb_typeof(request->'reservedPromptTokens') = 'number' \
                 AND request->>'reservedPromptTokens' ~ '^[0-9]+$' \
                 AND length(request->>'reservedPromptTokens') <= 20 \
                 THEN LEAST((request->>'reservedPromptTokens')::numeric, 18446744073709551616) \
                 ELSE 18446744073709551616 END AS prompt, \
               COALESCE(response->'result'->'usage'->'totalTokens', \
                        response->'result'->'usage'->'outputTokens') AS completed_json, \
               response->'usage'->'totalTokens' AS failed_json \
             ) raw \
             CROSS JOIN LATERAL (SELECT \
               CASE WHEN jsonb_typeof(completed_json) = 'number' \
                 AND completed_json #>> '{}' ~ '^[0-9]+$' AND length(completed_json #>> '{}') <= 20 \
                 THEN LEAST((completed_json #>> '{}')::numeric, 18446744073709551616) \
                 ELSE 18446744073709551616 END AS completed, \
               CASE WHEN status <> 'Failed' OR failed_json IS NULL THEN 0 \
                 WHEN jsonb_typeof(failed_json) = 'number' \
                 AND failed_json #>> '{}' ~ '^[0-9]+$' AND length(failed_json #>> '{}') <= 20 \
                 THEN LEAST((failed_json #>> '{}')::numeric, 18446744073709551616) \
                 ELSE 18446744073709551616 END AS failed \
             ) tokens \
             WHERE capability = $1 AND created_at >= statement_timestamp() - interval '1 hour' \
             AND tenant_id=$6 AND ($2::uuid IS NULL OR task_id <> $2 OR idempotency_key <> $3)"
        };
        let (exceeded,): (bool,) = sqlx::query_as(query)
            .bind(capability)
            .bind(exclude.map(|entry| entry.0))
            .bind(exclude.map(|entry| entry.1))
            .bind(limit.to_string())
            .bind(requested.to_string())
            .bind(&tenant_id)
            .fetch_one(&mut **tx)
            .await?;
        if exceeded {
            return Err(JournalError::LimitExceeded("providerSpend").into());
        }
        Ok(())
    }

    async fn check_model_budget(
        tx: &mut Transaction<'_, Postgres>,
        task_id: Uuid,
        request: &Value,
        budget: Option<u64>,
        exclude_key: Option<&str>,
    ) -> anyhow::Result<()> {
        let requested_tokens = requested_model_tokens(request)?.max(budget.unwrap_or(0));
        let (limits,): (Value,) = sqlx::query_as(
            "SELECT p.limits FROM tasks t JOIN policy_snapshots p \
                 ON p.id = t.policy_snapshot_id WHERE t.id = $1",
        )
        .bind(task_id)
        .fetch_one(&mut **tx)
        .await?;
        let max_tokens = decode_policy_limits(limits)?.max_model_tokens;
        let prior_operations: Vec<(Value, Option<Value>, String, Option<i64>)> = sqlx::query_as(
                "SELECT request, response, status, reserved_model_tokens FROM operations \
                 WHERE task_id = $1 AND capability = 'model.invoke' AND ($2::text IS NULL OR idempotency_key <> $2)",
            )
            .bind(task_id)
            .bind(exclude_key)
            .fetch_all(&mut **tx)
            .await?;
        let used_tokens = prior_operations.into_iter().try_fold(
            0_u64,
            |used, (request, response, status, reserved)| {
                accounted_model_tokens(&request, response.as_ref(), &status, reserved)
                    .ok()
                    .and_then(|tokens| used.checked_add(tokens))
                    .ok_or(JournalError::LimitExceeded("maxModelTokens"))
            },
        )?;
        if used_tokens
            .checked_add(requested_tokens)
            .is_none_or(|total| total > max_tokens)
        {
            return Err(JournalError::LimitExceeded("maxModelTokens").into());
        }
        Ok(())
    }

    pub async fn complete_operation(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        let operation: Option<(String, Value, Option<i64>)> = sqlx::query_as(
            "SELECT capability, request, reserved_model_tokens FROM operations WHERE task_id = $1 AND fence = $2 \
             AND idempotency_key = $3 AND status = 'Started'",
        )
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((capability, request, budget)) = operation
            && capability == "model.invoke"
        {
            let reserved = requested_model_tokens(&request)?.max(budget.unwrap_or(0) as u64);
            let used = completed_model_tokens(response)?;
            if used > reserved {
                return Err(JournalError::LimitExceeded("maxModelTokens").into());
            }
        }
        let affected = sqlx::query(
            "UPDATE operations o SET response = $4, status = 'Completed', \
             updated_at = clock_timestamp() FROM tasks t, leases l \
             WHERE o.task_id = $1 AND o.fence = $2 AND o.idempotency_key = $3 \
             AND o.status = 'Started' AND t.id = o.task_id \
             AND t.current_fence = $2 AND t.phase = 'Running' \
             AND l.task_id = t.id AND l.fence = $2 \
             AND l.expires_at > clock_timestamp()",
        )
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .bind(response)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            Self::ensure_active(&mut tx, task_id, fence).await?;
            return Err(JournalError::StaleFence.into());
        }
        Self::ensure_within_duration(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn finish_reserved_model(
        &self,
        task_id: Uuid,
        fence: i64,
        key: &str,
        response: &Value,
        failed: bool,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        let affected = sqlx::query(
            "UPDATE operations SET status = $4, response = $5, updated_at = clock_timestamp() \
             WHERE task_id = $1 AND fence = $2 AND idempotency_key = $3 \
             AND status = 'Started' AND capability = 'model.invoke' AND reserved_model_tokens IS NOT NULL",
        )
        .bind(task_id)
        .bind(fence)
        .bind(key)
        .bind(if failed { "Failed" } else { "Completed" })
        .bind(response)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(JournalError::StaleFence.into());
        }
        Self::ensure_active(&mut tx, task_id, fence).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn fail_operation(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        response: &Value,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        let affected = sqlx::query(
            "UPDATE operations o SET response = $4, status = 'Failed', \
             updated_at = clock_timestamp() FROM tasks t, leases l \
             WHERE o.task_id = $1 AND o.fence = $2 AND o.idempotency_key = $3 \
             AND o.status = 'Started' AND t.id = o.task_id \
             AND t.current_fence = $2 AND t.phase = 'Running' \
             AND l.task_id = t.id AND l.fence = $2 \
             AND l.expires_at > clock_timestamp()",
        )
        .bind(task_id)
        .bind(fence)
        .bind(idempotency_key)
        .bind(response)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            Self::ensure_active(&mut tx, task_id, fence).await?;
            return Err(JournalError::StaleFence.into());
        }
        Self::ensure_within_duration(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn request_cancel(&self, task_id: Uuid) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let affected = sqlx::query(
            "UPDATE tasks SET cancellation_requested = true, \
             phase = CASE WHEN phase IN ('Queued','Waiting') THEN 'Cancelled' ELSE phase END, \
             updated_at = clock_timestamp() WHERE id = $1 \
             AND phase IN ('Queued','Running','Waiting')",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected == 0 {
            let exists: (bool,) =
                sqlx::query_as("SELECT EXISTS(SELECT 1 FROM tasks WHERE id = $1)")
                    .bind(task_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if !exists.0 {
                return Err(JournalError::NotFound.into());
            }
        }
        sqlx::query(
            "UPDATE tasks p SET phase = 'Cancelled', cancellation_requested = true, \
             updated_at = clock_timestamp() FROM parent_child_links l JOIN tasks c \
             ON c.id = l.child_task_id WHERE l.child_task_id = $1 \
             AND p.id = l.parent_task_id AND p.phase = 'Waiting' AND c.phase = 'Cancelled'",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM leases l USING tasks t WHERE l.task_id = $1 \
             AND t.id = l.task_id AND t.phase = 'Cancelled'",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn task_by_submission_key(&self, key: &str) -> anyhow::Result<Option<PgTask>> {
        sqlx::query_as::<_, PgTask>(
            "SELECT id, agent_name, image_digest, objective, phase, current_fence, \
             cancellation_requested, policy_snapshot_id FROM tasks WHERE submission_key = $1",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .context("load task by submission key")
    }

    pub async fn task_by_kubernetes_source(
        &self,
        source: &crate::api::AgentTask,
    ) -> anyhow::Result<Option<PgTask>> {
        use kube::ResourceExt;
        let name = source.name_any();
        let id = name
            .strip_prefix("app-task-")
            .and_then(|value| value.parse::<Uuid>().ok())
            .filter(|id| name == format!("app-task-{id}"));
        let Some(id) = id else {
            let key = source
                .uid()
                .unwrap_or_else(|| format!("{}/{}", source.namespace().unwrap_or_default(), name));
            return self.task_by_submission_key(&key).await;
        };
        anyhow::ensure!(
            source.spec.objective == format!("app-task-v1:{id}"),
            "invalid application task projection"
        );
        let mut tx = self.pool.begin().await?;
        let task = sqlx::query_as::<_, PgTask>(
            "SELECT t.id, t.agent_name, t.image_digest, t.objective, t.phase, t.current_fence, \
             t.cancellation_requested, t.policy_snapshot_id FROM tasks t \
             JOIN app_task_submissions s ON s.task_id=t.id WHERE t.id=$1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("application task projection has no durable submission")?;
        let binding: (String, String) = sqlx::query_as(
            "SELECT runtime_revision, service_name FROM policy_snapshots WHERE id=$1",
        )
        .bind(task.policy_snapshot_id)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(
            task.agent_name == source.spec.agent_ref.name
                && task.objective == source.spec.objective
                && source.spec.agent_ref.runtime_revision.as_deref() == Some(binding.0.as_str())
                && source.spec.agent_ref.runtime_service_name.as_deref()
                    == Some(binding.1.as_str()),
            "application task projection conflicts with journal"
        );
        if let Some(annotation) = source
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(crate::admission::ADMISSION_ANNOTATION))
        {
            let reference = crate::admission::task_reference(
                annotation.parse()?,
                &serde_json::to_value(source)?,
            )?;
            Self::lock_runtime(&mut tx, &binding.0, &binding.1).await?;
            Self::check_admission_tx(&mut tx, &reference).await?;
            let uid = source.uid().context("application task UID missing")?;
            Self::observe_admission_tx(&mut tx, reference.uid, &uid).await?;
        }
        tx.commit().await?;
        Ok(Some(task))
    }

    pub async fn capability_snapshot(&self, policy_id: Uuid) -> anyhow::Result<Vec<String>> {
        let (value,): (Value,) =
            sqlx::query_as("SELECT capabilities FROM policy_snapshots WHERE id = $1")
                .bind(policy_id)
                .fetch_one(&self.pool)
                .await?;
        serde_json::from_value(value).context("decode capability snapshot")
    }

    pub async fn runtime_service_name(&self, policy_id: Uuid) -> anyhow::Result<String> {
        let (service_name,): (String,) =
            sqlx::query_as("SELECT service_name FROM policy_snapshots WHERE id = $1")
                .bind(policy_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(service_name)
    }

    pub async fn runtime_identity_snapshot(
        &self,
        policy_id: Uuid,
    ) -> anyhow::Result<(String, String)> {
        sqlx::query_as("SELECT runtime_revision, service_name FROM policy_snapshots WHERE id = $1")
            .bind(policy_id)
            .fetch_one(&self.pool)
            .await
            .context("load runtime identity snapshot")
    }

    pub async fn resume_context(
        &self,
        parent_id: Uuid,
    ) -> anyhow::Result<(Option<Value>, Option<Value>)> {
        let checkpoint = sqlx::query_as::<_, (Value,)>(
            "SELECT payload FROM (\
               SELECT payload, created_at FROM checkpoints WHERE task_id=$1 \
               UNION ALL \
               SELECT jsonb_build_object('revision', checkpoint_version + (SELECT count(*) FROM checkpoints WHERE task_id=$1), \
                 'schemaVersion', 'v1', 'state', checkpoint) AS payload, checkpoint_updated_at AS created_at \
               FROM app_task_transition_state WHERE task_id=$1 AND checkpoint_updated_at IS NOT NULL\
             ) snapshots ORDER BY created_at DESC LIMIT 1",
        )
        .bind(parent_id)
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.0);
        let child_result = sqlx::query_as::<_, (Value,)>(
            "SELECT r.payload FROM parent_child_links l JOIN results r ON r.task_id = l.child_task_id \
             WHERE l.parent_task_id = $1 ORDER BY r.created_at DESC LIMIT 1",
        )
        .bind(parent_id)
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.0);
        Ok((checkpoint, child_result))
    }

    pub async fn mark_failed(&self, task_id: Uuid, fence: i64, error: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_active(&mut tx, task_id, fence).await?;
        sqlx::query(
            "UPDATE attempts SET finished_at = clock_timestamp(), error = $3 \
             WHERE task_id = $1 AND fence = $2",
        )
        .bind(task_id)
        .bind(fence)
        .bind(error)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks SET phase = 'Failed', updated_at = clock_timestamp() \
             WHERE id = $1 AND current_fence = $2",
        )
        .bind(task_id)
        .bind(fence)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks p SET phase = 'Failed', updated_at = clock_timestamp() \
             FROM parent_child_links l WHERE l.child_task_id = $1 \
             AND p.id = l.parent_task_id AND p.phase = 'Waiting'",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM leases WHERE task_id = $1 AND fence = $2")
            .bind(task_id)
            .bind(fence)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn acknowledge_cancel(&self, task_id: Uuid, fence: i64) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let affected = sqlx::query(
            "UPDATE tasks SET phase = 'Cancelled', updated_at = clock_timestamp() \
             WHERE id = $1 AND current_fence = $2 AND phase = 'Running' \
             AND cancellation_requested = true",
        )
        .bind(task_id)
        .bind(fence)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(JournalError::StaleFence.into());
        }
        sqlx::query(
            "UPDATE tasks p SET phase = 'Cancelled', cancellation_requested = true, \
             updated_at = clock_timestamp() FROM parent_child_links l \
             WHERE l.child_task_id = $1 AND p.id = l.parent_task_id AND p.phase = 'Waiting'",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM leases WHERE task_id = $1 AND fence = $2")
            .bind(task_id)
            .bind(fence)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::duration_exhausted;
    use chrono::{Duration, TimeZone, Utc};

    #[test]
    fn duration_is_exhausted_at_exact_deadline() {
        let created_at = Utc.with_ymd_and_hms(2026, 10, 1, 2, 0, 0).unwrap();
        let deadline = created_at + Duration::seconds(10);

        assert!(!duration_exhausted(
            created_at,
            deadline - Duration::nanoseconds(1),
            10
        ));
        assert!(
            duration_exhausted(created_at, deadline, 10),
            "the exact deadline must be exhausted"
        );
    }
}
