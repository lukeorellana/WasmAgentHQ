use crate::api::{
    AgentTask, AgentTaskPhase, Condition, JournalProjection, WasmAgent, WasmAgentStatus,
    project_task_status, validate_wasm_agent,
};
use crate::journal::NewTask;
use crate::postgres::PostgresJournal;
use crate::runtime_spin::{SpinKubeConfig, SpinKubeRuntime};
use futures::StreamExt;
use kube::api::{DynamicObject, Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::watcher;
use kube::{Api, Client, ResourceExt};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
enum ReconcileError {
    #[error(transparent)]
    Kube(#[from] kube::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

#[derive(Clone)]
struct AgentContext {
    journal: PostgresJournal,
    runtime_config: SpinKubeConfig,
    client: Client,
    runtime: SpinKubeRuntime,
}

#[derive(Clone)]
struct TaskContext {
    client: Client,
    journal: PostgresJournal,
    runtime: SpinKubeRuntime,
}

pub fn controller_namespace(namespace: &str) -> Result<&str, &'static str> {
    let namespace = namespace.trim();
    if namespace.is_empty() {
        return Err("AGENT_NAMESPACE must not be empty");
    }
    Ok(namespace)
}

pub fn project_agent_runtime_status(
    agent_generation: Option<i64>,
    spin_app: &DynamicObject,
) -> WasmAgentStatus {
    let spin_generation = spin_app.metadata.generation;
    let ready_replicas = spin_app.data["status"]["readyReplicas"]
        .as_i64()
        .unwrap_or_default();
    let available = spin_app.data["status"]["conditions"]
        .as_array()
        .and_then(|conditions| {
            conditions
                .iter()
                .find(|condition| condition["type"] == "Available")
        });
    let available_at_current_generation = available.is_some_and(|condition| {
        let observed_generation = condition["observedGeneration"].as_i64();
        // Spin Operator 0.6.1 omits this optional condition field. Generation 1 is safe:
        // readiness cannot predate the SpinApp's initial spec; later generations fail closed.
        condition["status"] == "True"
            && (observed_generation == spin_generation
                || observed_generation.is_none() && spin_generation == Some(1))
    });
    let ready = spin_generation.is_some() && ready_replicas >= 1 && available_at_current_generation;
    let (status, reason, message) = if ready {
        (
            "True",
            "SpinAppReady",
            "SpinApp is ready at its current generation",
        )
    } else {
        (
            "False",
            "SpinAppProgressing",
            "waiting for the current SpinApp generation to become ready",
        )
    };
    WasmAgentStatus {
        observed_generation: agent_generation,
        ready,
        runtime_revision: spin_app
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get("wasmagenthq.io/runtime-revision"))
            .cloned(),
        runtime_service_name: spin_app.metadata.name.clone(),
        conditions: vec![Condition {
            type_: "Ready".into(),
            status: status.into(),
            reason: reason.into(),
            message: message.into(),
            last_transition_time: chrono::Utc::now().to_rfc3339(),
        }],
    }
}

pub fn agent_requeue_delay(ready: bool) -> Duration {
    Duration::from_secs(if ready { 300 } else { 5 })
}

async fn reconcile_agent(
    agent: Arc<WasmAgent>,
    context: Arc<AgentContext>,
) -> Result<Action, ReconcileError> {
    validate_wasm_agent(&agent).map_err(|error| ReconcileError::Other(error.into()))?;
    let namespace = agent
        .namespace()
        .ok_or_else(|| ReconcileError::Other("WasmAgent missing namespace".into()))?;
    let spin_app = context
        .runtime
        .ensure_agent(&namespace, &agent.name_any(), &agent.spec)
        .await
        .map_err(|error| ReconcileError::Other(error.to_string()))?;
    context
        .journal
        .observe_spin_admission(&spin_app)
        .await
        .map_err(|error| ReconcileError::Other(error.to_string()))?;
    context
        .journal
        .observe_agent_admission(&agent, &context.runtime_config)
        .await
        .map_err(|error| ReconcileError::Other(error.to_string()))?;
    let status = project_agent_runtime_status(agent.metadata.generation, &spin_app);
    let requeue_delay = agent_requeue_delay(status.ready);
    let api: Api<WasmAgent> = Api::namespaced(context.client.clone(), &namespace);
    api.patch_status(
        &agent.name_any(),
        &PatchParams::apply("wasmagenthq-controller"),
        &Patch::Merge(json!({"status": status})),
    )
    .await?;
    Ok(Action::requeue(requeue_delay))
}

fn agent_error_policy(
    _agent: Arc<WasmAgent>,
    error: &ReconcileError,
    _context: Arc<AgentContext>,
) -> Action {
    tracing::error!(error = %error, "WasmAgent reconciliation failed");
    Action::requeue(Duration::from_secs(10))
}

fn phase(value: &str) -> AgentTaskPhase {
    match value {
        "Running" => AgentTaskPhase::Running,
        "Waiting" => AgentTaskPhase::Waiting,
        "Completed" => AgentTaskPhase::Completed,
        "Failed" => AgentTaskPhase::Failed,
        "Cancelled" => AgentTaskPhase::Cancelled,
        _ => AgentTaskPhase::Queued,
    }
}

async fn fail_unsubmitted_task(
    client: Client,
    namespace: &str,
    task: &AgentTask,
    reason: &str,
    message: &str,
) -> Result<Action, ReconcileError> {
    let status = project_task_status(
        JournalProjection {
            phase: AgentTaskPhase::Failed,
            attempt: 0,
            reason: reason.into(),
            message: message.into(),
        },
        task.metadata.generation.unwrap_or_default(),
    );
    let tasks: Api<AgentTask> = Api::namespaced(client, namespace);
    tasks
        .patch_status(
            &task.name_any(),
            &PatchParams::apply("wasmagenthq-controller"),
            &Patch::Merge(json!({"status": status})),
        )
        .await?;
    Ok(Action::await_change())
}

async fn reconcile_task(
    task: Arc<AgentTask>,
    context: Arc<TaskContext>,
) -> Result<Action, ReconcileError> {
    let namespace = task
        .namespace()
        .ok_or_else(|| ReconcileError::Other("AgentTask missing namespace".into()))?;
    let submission_key = task
        .uid()
        .unwrap_or_else(|| format!("{namespace}/{}", task.name_any()));
    let durable = if let Some(existing) = context
        .journal
        .task_by_kubernetes_source(&task)
        .await
        .map_err(|error| ReconcileError::Other(error.to_string()))?
    {
        if existing.agent_name != task.spec.agent_ref.name
            || existing.objective != task.spec.objective
        {
            return Err(ReconcileError::Other(
                "durable task identity conflicts with AgentTask".into(),
            ));
        }
        if let (Some(bound_revision), Some(bound_service)) = (
            task.spec.agent_ref.runtime_revision.as_deref(),
            task.spec.agent_ref.runtime_service_name.as_deref(),
        ) {
            let (durable_revision, durable_service) = context
                .journal
                .runtime_identity_snapshot(existing.policy_snapshot_id)
                .await
                .map_err(|error| ReconcileError::Other(error.to_string()))?;
            if durable_revision != bound_revision || durable_service != bound_service {
                return Err(ReconcileError::Other(
                    "durable runtime identity conflicts with AgentTask source binding".into(),
                ));
            }
        }
        existing
    } else {
        if task.status.as_ref().is_some_and(|status| {
            status.phase == AgentTaskPhase::Failed
                && status.conditions.iter().any(|condition| {
                    matches!(
                        condition.reason.as_str(),
                        "RuntimeBindingRequired" | "BoundRuntimeUnavailable"
                    )
                })
        }) {
            return Ok(Action::await_change());
        }
        let (Some(runtime_revision), Some(runtime_service_name)) = (
            task.spec.agent_ref.runtime_revision.as_deref(),
            task.spec.agent_ref.runtime_service_name.as_deref(),
        ) else {
            return fail_unsubmitted_task(
                context.client.clone(),
                &namespace,
                &task,
                "RuntimeBindingRequired",
                "legacy AgentTask has no durable journal snapshot and cannot be bound safely",
            )
            .await;
        };
        let policy = match context
            .runtime
            .bound_agent_policy(
                &namespace,
                &task.spec.agent_ref.name,
                runtime_revision,
                runtime_service_name,
            )
            .await
        {
            Ok(policy) => policy,
            Err(error) => {
                return fail_unsubmitted_task(
                    context.client.clone(),
                    &namespace,
                    &task,
                    "BoundRuntimeUnavailable",
                    &error.to_string(),
                )
                .await;
            }
        };
        let new_task = NewTask {
            idempotency_key: submission_key.clone(),
            agent_name: task.spec.agent_ref.name.clone(),
            image_digest: policy.image.clone(),
            objective: task.spec.objective.clone(),
            capabilities: policy.capabilities.clone(),
            parent_id: None,
            runtime_revision: runtime_revision.into(),
            runtime_service_name: runtime_service_name.into(),
        };
        context
            .journal
            .submit_from_admission(
                &new_task,
                &new_task.runtime_service_name,
                &policy.allowed_delegate_agents,
                &serde_json::to_value(&policy.limits)?,
                &task,
            )
            .await
            .map_err(|error| ReconcileError::Other(error.to_string()))?
    };
    if task.spec.cancellation_requested && !durable.cancellation_requested {
        context
            .journal
            .request_cancel(durable.id)
            .await
            .map_err(|error| ReconcileError::Other(error.to_string()))?;
    }
    let durable = context
        .journal
        .task_by_kubernetes_source(&task)
        .await
        .map_err(|error| ReconcileError::Other(error.to_string()))?
        .ok_or_else(|| ReconcileError::Other("durable task disappeared".into()))?;
    let status = project_task_status(
        JournalProjection {
            phase: phase(&durable.phase),
            attempt: durable.current_fence,
            reason: "JournalProjection".into(),
            message: format!("durable task {}", durable.phase),
        },
        task.metadata.generation.unwrap_or_default(),
    );
    let tasks: Api<AgentTask> = Api::namespaced(context.client.clone(), &namespace);
    tasks
        .patch_status(
            &task.name_any(),
            &PatchParams::apply("wasmagenthq-controller"),
            &Patch::Merge(json!({"status": status})),
        )
        .await?;
    Ok(Action::requeue(Duration::from_secs(2)))
}

fn task_error_policy(
    _task: Arc<AgentTask>,
    error: &ReconcileError,
    _context: Arc<TaskContext>,
) -> Action {
    tracing::error!(error = %error, "AgentTask reconciliation failed");
    Action::requeue(Duration::from_secs(5))
}

pub async fn run_controllers(
    client: Client,
    journal: PostgresJournal,
    runtime_config: SpinKubeConfig,
    namespace: String,
) {
    let agents: Api<WasmAgent> = Api::namespaced(client.clone(), &namespace);
    let tasks: Api<AgentTask> = Api::namespaced(client.clone(), &namespace);
    let runtime = SpinKubeRuntime::new(client.clone(), runtime_config.clone());
    let agent_context = Arc::new(AgentContext {
        journal: journal.clone(),
        runtime_config,
        client: client.clone(),
        runtime: runtime.clone(),
    });
    let task_context = Arc::new(TaskContext {
        client,
        journal,
        runtime,
    });
    let agent_controller = Controller::new(agents, watcher::Config::default())
        .run(reconcile_agent, agent_error_policy, agent_context)
        .for_each(|result| async move {
            if let Err(error) = result {
                tracing::error!(error = %error, "WasmAgent controller stream error");
            }
        });
    let task_controller = Controller::new(tasks, watcher::Config::default())
        .run(reconcile_task, task_error_policy, task_context)
        .for_each(|result| async move {
            if let Err(error) = result {
                tracing::error!(error = %error, "AgentTask controller stream error");
            }
        });
    tokio::join!(agent_controller, task_controller);
}
