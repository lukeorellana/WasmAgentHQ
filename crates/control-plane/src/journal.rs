use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum TaskPhase {
    Queued,
    Running,
    Waiting,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NewTask {
    pub idempotency_key: String,
    pub agent_name: String,
    pub image_digest: String,
    pub objective: String,
    pub capabilities: Vec<String>,
    pub parent_id: Option<Uuid>,
    pub runtime_revision: String,
    pub runtime_service_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: Uuid,
    pub agent_name: String,
    pub image_digest: String,
    pub objective: String,
    pub capabilities: Vec<String>,
    pub parent_id: Option<Uuid>,
    pub runtime_revision: String,
    pub runtime_service_name: String,
    pub phase: TaskPhase,
    pub fence: i64,
    pub cancellation_requested: bool,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Claim {
    pub task: Task,
    pub fence: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResumeContext {
    pub checkpoint: Value,
    pub child_result: Value,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum JournalError {
    #[error("task not found")]
    NotFound,
    #[error("attempt fence is stale")]
    StaleFence,
    #[error("idempotency key was reused with different input")]
    IdempotencyConflict,
    #[error("task was cancelled")]
    Cancelled,
    #[error("task lease expired")]
    LeaseExpired,
    #[error("delegation target is not allowed by the parent policy snapshot")]
    DelegationDenied,
    #[error("invalid task transition")]
    InvalidTransition,
    #[error("operation is already in progress")]
    OperationInProgress,
    #[error("provider disabled by kill switch")]
    ProviderDisabled,
    #[error("{0} limit exceeded")]
    LimitExceeded(&'static str),
}

#[derive(Clone)]
struct Submission {
    request: NewTask,
    task_id: Uuid,
}

#[derive(Clone)]
struct Delegation {
    parent_id: Uuid,
    fence: i64,
    agent_name: String,
    objective: String,
    checkpoint: Value,
    child_id: Uuid,
}

#[derive(Default)]
struct State {
    tasks: HashMap<Uuid, Task>,
    order: Vec<Uuid>,
    submissions: HashMap<String, Submission>,
    checkpoints: HashMap<(Uuid, String), Value>,
    checkpoint_order: Vec<(Uuid, String)>,
    results: HashMap<Uuid, Value>,
    result_keys: HashMap<(Uuid, String), (i64, Value)>,
    delegations: HashMap<String, Delegation>,
}

#[derive(Default)]
pub struct InMemoryJournal {
    state: Mutex<State>,
}

impl InMemoryJournal {
    pub fn submit(&self, request: NewTask) -> Result<Task, JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        if let Some(existing) = state.submissions.get(&request.idempotency_key) {
            if existing.request.agent_name != request.agent_name
                || existing.request.objective != request.objective
                || existing.request.parent_id != request.parent_id
            {
                return Err(JournalError::IdempotencyConflict);
            }
            return Ok(state.tasks[&existing.task_id].clone());
        }
        let id = Uuid::new_v4();
        let task = Task {
            id,
            agent_name: request.agent_name.clone(),
            image_digest: request.image_digest.clone(),
            objective: request.objective.clone(),
            capabilities: request.capabilities.clone(),
            parent_id: request.parent_id,
            runtime_revision: request.runtime_revision.clone(),
            runtime_service_name: request.runtime_service_name.clone(),
            phase: TaskPhase::Queued,
            fence: 0,
            cancellation_requested: false,
            lease_owner: None,
            lease_expires_at: None,
        };
        state.submissions.insert(
            request.idempotency_key.clone(),
            Submission {
                request,
                task_id: id,
            },
        );
        state.order.push(id);
        state.tasks.insert(id, task.clone());
        Ok(task)
    }

    pub fn claim(
        &self,
        worker: &str,
        now: DateTime<Utc>,
        lease_duration: Duration,
    ) -> Result<Option<Claim>, JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        let selected = state.order.iter().copied().find(|id| {
            let task = &state.tasks[id];
            task.phase == TaskPhase::Queued
                || (task.phase == TaskPhase::Running
                    && task.lease_expires_at.is_some_and(|expiry| expiry <= now))
        });
        let Some(id) = selected else { return Ok(None) };
        let task = state.tasks.get_mut(&id).expect("ordered task exists");
        task.fence += 1;
        task.phase = TaskPhase::Running;
        task.lease_owner = Some(worker.to_owned());
        task.lease_expires_at = Some(now + lease_duration);
        Ok(Some(Claim {
            task: task.clone(),
            fence: task.fence,
        }))
    }

    fn ensure_active(task: &Task, fence: i64) -> Result<(), JournalError> {
        if task.fence != fence || task.phase != TaskPhase::Running {
            return Err(JournalError::StaleFence);
        }
        if task.cancellation_requested {
            return Err(JournalError::Cancelled);
        }
        Ok(())
    }

    pub fn checkpoint(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        value: Value,
    ) -> Result<Value, JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        let task = state.tasks.get(&task_id).ok_or(JournalError::NotFound)?;
        Self::ensure_active(task, fence)?;
        let key = (task_id, idempotency_key.to_owned());
        if let Some(existing) = state.checkpoints.get(&key) {
            return if existing == &value {
                Ok(existing.clone())
            } else {
                Err(JournalError::IdempotencyConflict)
            };
        }
        state.checkpoints.insert(key.clone(), value.clone());
        state.checkpoint_order.push(key);
        Ok(value)
    }

    pub fn commit_result(
        &self,
        task_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        value: Value,
    ) -> Result<Value, JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        let task = state.tasks.get(&task_id).ok_or(JournalError::NotFound)?;
        let key = (task_id, idempotency_key.to_owned());
        if let Some((committed_fence, existing)) = state.result_keys.get(&key) {
            return if *committed_fence != fence {
                Err(JournalError::StaleFence)
            } else if existing == &value {
                Ok(existing.clone())
            } else {
                Err(JournalError::IdempotencyConflict)
            };
        }
        Self::ensure_active(task, fence)?;
        state.result_keys.insert(key, (fence, value.clone()));
        state.results.insert(task_id, value.clone());
        let parent_id = state
            .tasks
            .get_mut(&task_id)
            .expect("task exists")
            .parent_id;
        let task = state.tasks.get_mut(&task_id).expect("task exists");
        task.phase = TaskPhase::Completed;
        task.lease_owner = None;
        task.lease_expires_at = None;
        if let Some(parent_id) = parent_id
            && let Some(parent) = state.tasks.get_mut(&parent_id)
            && parent.phase == TaskPhase::Waiting
            && !parent.cancellation_requested
        {
            parent.phase = TaskPhase::Queued;
        }
        Ok(value)
    }

    // sdlc-keep-reason: Delegation requires the parent fence, child identity, policy, and checkpoint together.
    #[allow(clippy::too_many_arguments)]
    pub fn delegate(
        &self,
        parent_id: Uuid,
        fence: i64,
        idempotency_key: &str,
        agent_name: &str,
        image_digest: String,
        runtime_revision: String,
        runtime_service_name: String,
        objective: &str,
        checkpoint: Value,
        capabilities: Vec<String>,
    ) -> Result<Task, JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        if let Some(existing) = state.delegations.get(idempotency_key) {
            let matches = existing.parent_id == parent_id
                && existing.fence == fence
                && existing.agent_name == agent_name
                && existing.objective == objective
                && existing.checkpoint == checkpoint;
            return if matches {
                Ok(state.tasks[&existing.child_id].clone())
            } else {
                Err(JournalError::IdempotencyConflict)
            };
        }
        let parent = state.tasks.get(&parent_id).ok_or(JournalError::NotFound)?;
        Self::ensure_active(parent, fence)?;
        let child_id = Uuid::new_v4();
        let child = Task {
            id: child_id,
            agent_name: agent_name.to_owned(),
            image_digest: image_digest.clone(),
            objective: objective.to_owned(),
            capabilities: capabilities.clone(),
            parent_id: Some(parent_id),
            runtime_revision: runtime_revision.clone(),
            runtime_service_name: runtime_service_name.clone(),
            phase: TaskPhase::Queued,
            fence: 0,
            cancellation_requested: false,
            lease_owner: None,
            lease_expires_at: None,
        };
        let checkpoint_key = (parent_id, format!("delegate:{idempotency_key}"));
        state
            .checkpoints
            .insert(checkpoint_key.clone(), checkpoint.clone());
        state.checkpoint_order.push(checkpoint_key);
        state
            .tasks
            .get_mut(&parent_id)
            .expect("parent exists")
            .phase = TaskPhase::Waiting;
        state.order.push(child_id);
        state.tasks.insert(child_id, child.clone());
        state.delegations.insert(
            idempotency_key.to_owned(),
            Delegation {
                parent_id,
                fence,
                agent_name: agent_name.to_owned(),
                objective: objective.to_owned(),
                checkpoint,
                child_id,
            },
        );
        Ok(child)
    }

    pub fn request_cancel(&self, task_id: Uuid) -> Result<(), JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        let task = state
            .tasks
            .get_mut(&task_id)
            .ok_or(JournalError::NotFound)?;
        task.cancellation_requested = true;
        if matches!(task.phase, TaskPhase::Queued | TaskPhase::Waiting) {
            task.phase = TaskPhase::Cancelled;
        }
        Ok(())
    }

    pub fn acknowledge_cancel(&self, task_id: Uuid, fence: i64) -> Result<(), JournalError> {
        let mut state = self.state.lock().expect("journal mutex poisoned");
        let task = state
            .tasks
            .get_mut(&task_id)
            .ok_or(JournalError::NotFound)?;
        if task.fence != fence || task.phase != TaskPhase::Running {
            return Err(JournalError::StaleFence);
        }
        if !task.cancellation_requested {
            return Err(JournalError::InvalidTransition);
        }
        task.phase = TaskPhase::Cancelled;
        task.lease_owner = None;
        task.lease_expires_at = None;
        Ok(())
    }

    pub fn get(&self, task_id: Uuid) -> Option<Task> {
        self.state
            .lock()
            .expect("journal mutex poisoned")
            .tasks
            .get(&task_id)
            .cloned()
    }

    pub fn task_count(&self) -> usize {
        self.state
            .lock()
            .expect("journal mutex poisoned")
            .tasks
            .len()
    }

    pub fn children(&self, parent_id: Uuid) -> Vec<Task> {
        self.state
            .lock()
            .expect("journal mutex poisoned")
            .tasks
            .values()
            .filter(|task| task.parent_id == Some(parent_id))
            .cloned()
            .collect()
    }

    pub fn latest_checkpoint(&self, task_id: Uuid) -> Option<Value> {
        let state = self.state.lock().expect("journal mutex poisoned");
        state
            .checkpoint_order
            .iter()
            .rev()
            .find(|(id, _)| *id == task_id)
            .and_then(|key| state.checkpoints.get(key))
            .cloned()
    }

    pub fn resume_context(&self, parent_id: Uuid) -> Option<ResumeContext> {
        let state = self.state.lock().expect("journal mutex poisoned");
        let checkpoint = state
            .checkpoint_order
            .iter()
            .rev()
            .find(|(id, _)| *id == parent_id)
            .and_then(|key| state.checkpoints.get(key))?
            .clone();
        let child_result = state
            .tasks
            .values()
            .filter(|task| task.parent_id == Some(parent_id) && task.phase == TaskPhase::Completed)
            .find_map(|task| state.results.get(&task.id))?
            .clone();
        Some(ResumeContext {
            checkpoint,
            child_result,
        })
    }
}
