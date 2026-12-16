use chrono::{Duration, TimeZone, Utc};
use serde_json::json;
use wasmagenthq_control_plane::api::{AgentLimits, WasmAgentSpec};
use wasmagenthq_control_plane::journal::{InMemoryJournal, JournalError, NewTask, TaskPhase};
use wasmagenthq_control_plane::runtime_spin::{
    SpinKubeConfig, bound_runtime_policy, build_spin_app, runtime_identity,
};
use wasmagenthq_control_plane::scheduler::{DispatchTarget, runtime_object_serves_snapshot};

fn spin_config() -> SpinKubeConfig {
    SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    }
}

fn new_task(key: &str) -> NewTask {
    NewTask {
        idempotency_key: key.into(),
        agent_name: "coordinator".into(),
        image_digest: format!("sha256:{}", "b".repeat(64)),
        objective: "coordinate".into(),
        capabilities: vec!["task.delegate".into()],
        parent_id: None,
        runtime_revision: "coordinator-revision".into(),
        runtime_service_name: "coordinator-runtime".into(),
    }
}

fn revision_task(key: &str, image_marker: char) -> NewTask {
    let spec = WasmAgentSpec {
        image: format!(
            "ghcr.io/acme/researcher@sha256:{}",
            image_marker.to_string().repeat(64)
        ),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let runtime = runtime_identity("researcher", &spec, &spin_config()).unwrap();
    NewTask {
        idempotency_key: key.into(),
        agent_name: "researcher".into(),
        image_digest: spec.image,
        objective: "research runtime identity".into(),
        capabilities: spec.capabilities,
        parent_id: None,
        runtime_revision: runtime.revision,
        runtime_service_name: runtime.service_name,
    }
}

#[test]
fn deletion_recreation_never_routes_old_task_to_new_runtime() {
    let journal = InMemoryJournal::default();
    let old_request = revision_task("old-task-uid", 'a');
    let runtime_a = old_request.runtime_service_name.clone();
    let old = journal.submit(old_request).unwrap();

    // The logical WasmAgent is deleted and recreated with a different immutable spec.
    let recreated_request = revision_task("old-task-uid", 'b');
    let runtime_b = recreated_request.runtime_service_name.clone();
    let reconciled_old = journal.submit(recreated_request).unwrap();
    let new = journal.submit(revision_task("new-task-uid", 'b')).unwrap();

    assert_ne!(
        reconciled_old.runtime_service_name, runtime_b,
        "old task must never route to recreated runtime"
    );
    assert_ne!(
        runtime_a, runtime_b,
        "runtime revisions must have unique service targets"
    );
    assert_eq!(reconciled_old.runtime_service_name, runtime_a);
    assert_eq!(old.runtime_revision, reconciled_old.runtime_revision);
    assert_eq!(new.runtime_service_name, runtime_b);
    assert_ne!(old.runtime_revision, new.runtime_revision);
}

#[test]
fn task_created_for_a_before_first_reconcile_never_dispatches_to_b() {
    let journal = InMemoryJournal::default();
    let spec_a = WasmAgentSpec {
        image: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let mut spec_b = spec_a.clone();
    spec_b.image = format!("ghcr.io/acme/researcher@sha256:{}", "b".repeat(64));
    let config = spin_config();
    let app_a = build_spin_app("agents", "researcher", &spec_a, &config).unwrap();
    let app_b = build_spin_app("agents", "researcher", &spec_b, &config).unwrap();
    let revision_a = app_a["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let service_a = app_a["metadata"]["name"].as_str().unwrap();

    // Reconciliation begins only after the logical name has been recreated as B.
    let retained_a = bound_runtime_policy(&app_a, "researcher", revision_a, service_a).unwrap();
    assert_eq!(retained_a, spec_a);
    let task = journal
        .submit(NewTask {
            idempotency_key: "created-while-a-current".into(),
            agent_name: "researcher".into(),
            image_digest: retained_a.image.clone(),
            objective: "run exactly A".into(),
            capabilities: retained_a.capabilities,
            parent_id: None,
            runtime_revision: revision_a.into(),
            runtime_service_name: service_a.into(),
        })
        .unwrap();

    assert!(runtime_object_serves_snapshot(
        Some(&app_a),
        &task.runtime_service_name,
        &task.runtime_revision,
        &task.image_digest,
    ));
    assert!(!runtime_object_serves_snapshot(
        Some(&app_b),
        &task.runtime_service_name,
        &task.runtime_revision,
        &task.image_digest,
    ));
    let verified_a = DispatchTarget::for_snapshot(
        Some(&app_a),
        &task.runtime_service_name,
        &task.runtime_revision,
        &task.image_digest,
    );
    assert_eq!(verified_a.unwrap().service_name(), service_a);
    assert!(
        DispatchTarget::for_snapshot(
            Some(&app_b),
            &task.runtime_service_name,
            &task.runtime_revision,
            &task.image_digest,
        )
        .is_none(),
        "revision B must not create a dispatch target for task A"
    );
}

#[test]
fn task_creation_replay_returns_original_task() {
    let journal = InMemoryJournal::default();
    let first = journal.submit(new_task("submission-1")).unwrap();
    let replay = journal.submit(new_task("submission-1")).unwrap();

    assert_eq!(first.id, replay.id);
    assert_eq!(journal.task_count(), 1);
}

#[test]
fn claim_uses_monotonic_fences_and_expired_lease_is_reclaimable() {
    let journal = InMemoryJournal::default();
    let task = journal.submit(new_task("submission-1")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let first = journal
        .claim("worker-a", now, Duration::seconds(30))
        .unwrap()
        .unwrap();
    assert_eq!(first.task.id, task.id);
    assert_eq!(first.fence, 1);
    assert!(
        journal
            .claim("worker-b", now, Duration::seconds(30))
            .unwrap()
            .is_none()
    );

    let second = journal
        .claim(
            "worker-b",
            now + Duration::seconds(31),
            Duration::seconds(30),
        )
        .unwrap()
        .unwrap();
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.fence, 2);
}

#[test]
fn stale_fence_cannot_checkpoint_or_commit_result() {
    let journal = InMemoryJournal::default();
    let task = journal.submit(new_task("submission-1")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    journal
        .claim("worker-a", now, Duration::seconds(1))
        .unwrap();
    journal
        .claim(
            "worker-b",
            now + Duration::seconds(2),
            Duration::seconds(30),
        )
        .unwrap();

    assert_eq!(
        journal.checkpoint(task.id, 1, "cp-1", json!({"step": 1})),
        Err(JournalError::StaleFence)
    );
    assert_eq!(
        journal.commit_result(task.id, 1, "result-1", json!({"ok": true})),
        Err(JournalError::StaleFence)
    );
}

#[test]
fn committed_result_replay_is_zero_duplicate_transition_after_restart() {
    let journal = InMemoryJournal::default();
    let task = journal.submit(new_task("restore-approval-task")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker-a", now, Duration::seconds(30))
        .unwrap()
        .unwrap();

    let first = journal
        .commit_result(
            task.id,
            claim.fence,
            "done-after-restore",
            json!({"answer": 42}),
        )
        .unwrap();
    let replay = journal
        .commit_result(
            task.id,
            claim.fence,
            "done-after-restore",
            json!({"answer": 42}),
        )
        .unwrap();

    assert_eq!(first, replay);
    assert_eq!(journal.get(task.id).unwrap().phase, TaskPhase::Completed);
    assert_eq!(
        journal.commit_result(
            task.id,
            claim.fence,
            "done-after-restore",
            json!({"answer": 43}),
        ),
        Err(JournalError::IdempotencyConflict)
    );
}

#[test]
fn stale_fence_cannot_replay_a_newer_committed_result() {
    let journal = InMemoryJournal::default();
    let task = journal
        .submit(new_task("stale-result-replay-task"))
        .unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    journal
        .claim("worker-a", now, Duration::seconds(30))
        .unwrap();
    let reclaimed = journal
        .claim(
            "worker-b",
            now + Duration::seconds(31),
            Duration::seconds(30),
        )
        .unwrap()
        .unwrap();
    journal
        .commit_result(
            task.id,
            reclaimed.fence,
            "done-by-new-worker",
            json!({"answer": 42}),
        )
        .unwrap();

    assert_eq!(
        journal.commit_result(task.id, 1, "done-by-new-worker", json!({"answer": 42}),),
        Err(JournalError::StaleFence)
    );
}

#[test]
fn expired_approval_is_rejected_by_stale_attempt_after_restore() {
    let journal = InMemoryJournal::default();
    let task = journal.submit(new_task("approval-restore-task")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let original = journal
        .claim("worker-a", now, Duration::seconds(30))
        .unwrap()
        .unwrap();

    let reclaimed = journal
        .claim(
            "worker-b",
            now + Duration::seconds(31),
            Duration::seconds(30),
        )
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.task.id, task.id);
    assert_ne!(reclaimed.fence, original.fence);
    assert_eq!(
        journal.commit_result(
            task.id,
            original.fence,
            "expired-approval",
            json!({"approved": true})
        ),
        Err(JournalError::StaleFence)
    );
}

#[test]
fn checkpoint_replay_is_idempotent_but_conflicting_payload_is_rejected() {
    let journal = InMemoryJournal::default();
    let task = journal.submit(new_task("submission-1")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();

    let first = journal
        .checkpoint(task.id, claim.fence, "cp-1", json!({"step": 1}))
        .unwrap();
    let replay = journal
        .checkpoint(task.id, claim.fence, "cp-1", json!({"step": 1}))
        .unwrap();
    assert_eq!(first, replay);
    assert_eq!(
        journal.checkpoint(task.id, claim.fence, "cp-1", json!({"step": 2})),
        Err(JournalError::IdempotencyConflict)
    );
}

#[test]
fn delegation_atomically_checkpoints_creates_unique_child_and_waits() {
    let journal = InMemoryJournal::default();
    let parent = journal.submit(new_task("submission-1")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();

    let child = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegate-1",
            "researcher",
            format!("sha256:{}", "c".repeat(64)),
            "researcher-revision".into(),
            "researcher-runtime".into(),
            "research",
            json!({"cursor": 9}),
            vec!["model.invoke".into()],
        )
        .unwrap();
    let replay = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegate-1",
            "researcher",
            format!("sha256:{}", "c".repeat(64)),
            "researcher-revision".into(),
            "researcher-runtime".into(),
            "research",
            json!({"cursor": 9}),
            vec!["model.invoke".into()],
        )
        .unwrap();

    assert_eq!(child.id, replay.id);
    assert_eq!(journal.get(parent.id).unwrap().phase, TaskPhase::Waiting);
    assert_eq!(journal.children(parent.id).len(), 1);
    assert_eq!(
        journal.latest_checkpoint(parent.id).unwrap(),
        json!({"cursor": 9})
    );
}

#[test]
fn delegated_child_replay_keeps_snapshotted_runtime_after_agent_recreation() {
    let journal = InMemoryJournal::default();
    let parent = journal.submit(new_task("delegating-parent")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();
    let checkpoint = json!({"cursor": 9});
    let child_a = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegate-replay",
            "researcher",
            format!("sha256:{}", "a".repeat(64)),
            "revision-a".into(),
            "runtime-a".into(),
            "research",
            checkpoint.clone(),
            vec!["model.invoke".into()],
        )
        .unwrap();

    let replay_after_recreation = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegate-replay",
            "researcher",
            format!("sha256:{}", "b".repeat(64)),
            "revision-b".into(),
            "runtime-b".into(),
            "research",
            checkpoint,
            vec!["model.invoke".into(), "web.search".into()],
        )
        .unwrap();

    assert_eq!(replay_after_recreation.id, child_a.id);
    assert_eq!(replay_after_recreation.runtime_revision, "revision-a");
    assert_eq!(replay_after_recreation.runtime_service_name, "runtime-a");
}

#[test]
fn child_completion_requeues_parent_with_checkpoint_and_child_result() {
    let journal = InMemoryJournal::default();
    let parent = journal.submit(new_task("submission-1")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();
    let child = journal
        .delegate(
            parent.id,
            claim.fence,
            "delegate-1",
            "researcher",
            format!("sha256:{}", "c".repeat(64)),
            "researcher-revision".into(),
            "researcher-runtime".into(),
            "research",
            json!({"cursor": 9}),
            vec![],
        )
        .unwrap();
    let child_claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();
    journal
        .commit_result(
            child.id,
            child_claim.fence,
            "child-result",
            json!({"answer": 42}),
        )
        .unwrap();

    assert_eq!(journal.get(parent.id).unwrap().phase, TaskPhase::Queued);
    let resume = journal.resume_context(parent.id).unwrap();
    assert_eq!(resume.checkpoint, json!({"cursor": 9}));
    assert_eq!(resume.child_result, json!({"answer": 42}));
}

#[test]
fn cancellation_prevents_queued_dispatch_and_stops_running_commit() {
    let journal = InMemoryJournal::default();
    let queued = journal.submit(new_task("queued")).unwrap();
    journal.request_cancel(queued.id).unwrap();
    assert_eq!(journal.get(queued.id).unwrap().phase, TaskPhase::Cancelled);

    let running = journal.submit(new_task("running")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let claim = journal
        .claim("worker", now, Duration::seconds(30))
        .unwrap()
        .unwrap();
    assert_eq!(claim.task.id, running.id);
    journal.request_cancel(running.id).unwrap();
    assert_eq!(
        journal.commit_result(running.id, claim.fence, "result", json!({})),
        Err(JournalError::Cancelled)
    );
    journal.acknowledge_cancel(running.id, claim.fence).unwrap();
    assert_eq!(journal.get(running.id).unwrap().phase, TaskPhase::Cancelled);
}
