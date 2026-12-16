use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::time::{Duration, sleep};
use uuid::Uuid;
use wasmagenthq_control_plane::api::{AgentLimits, WasmAgent, WasmAgentSpec, WasmAgentStatus};
use wasmagenthq_control_plane::runtime_spin::{SpinKubeConfig, build_spin_app};
use wasmagenthq_control_plane::scheduler::{
    AgentHttpClient, AdmissionError, Checkpoint, Invocation, InvocationOutcome, SchedulerConfig,
    Worker, WorkloadClass, WorkloadQueue, delegated_child_policy,
    runtime_object_serves_snapshot, service_invoke_url,
};
use wasmagenthq_protocol::Delegation;

fn spin_config() -> SpinKubeConfig {
    SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    }
}

#[test]
fn dispatch_targets_private_same_namespace_cluster_service() {
    let url = service_invoke_url("researcher", "agents").unwrap();

    assert_eq!(url.scheme(), "http");
    assert_eq!(url.host_str(), Some("researcher.agents.svc.cluster.local"));
    assert_eq!(url.path(), "/v1/invoke");
    assert_eq!(
        url.as_str(),
        "http://researcher.agents.svc.cluster.local/v1/invoke"
    );
}

#[test]
fn dispatch_rejects_service_or_namespace_url_injection() {
    for service_name in [
        "attacker.example:443/collect?",
        "researcher.agents.svc.cluster.local",
        "Researcher",
        "researcher/collect",
    ] {
        assert!(service_invoke_url(service_name, "agents").is_err());
    }
    for namespace in ["attacker.example", "agents/collect", "Agents"] {
        assert!(service_invoke_url("researcher", namespace).is_err());
    }
}

#[test]
fn dispatch_fails_closed_when_snapshotted_runtime_is_missing_or_mismatched() {
    let spec = WasmAgentSpec {
        image: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let exact = build_spin_app("agents", "researcher", &spec, &spin_config()).unwrap();
    let service_name = exact["metadata"]["name"].as_str().unwrap();
    let revision = exact["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .unwrap();
    let mut wrong_revision = exact.clone();
    wrong_revision["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"] =
        json!("revision-b");
    let mut mutated_security_context = exact.clone();
    mutated_security_context["spec"]["serviceAccountName"] = json!("attacker-service-account");

    assert!(runtime_object_serves_snapshot(
        Some(&exact),
        service_name,
        revision,
        &spec.image
    ));
    assert!(!runtime_object_serves_snapshot(
        None,
        service_name,
        revision,
        &spec.image
    ));
    assert!(!runtime_object_serves_snapshot(
        Some(&wrong_revision),
        service_name,
        revision,
        &spec.image
    ));
    assert!(!runtime_object_serves_snapshot(
        Some(&exact),
        service_name,
        revision,
        &format!("ghcr.io/acme/researcher@sha256:{}", "b".repeat(64))
    ));
    assert!(!runtime_object_serves_snapshot(
        Some(&mutated_security_context),
        service_name,
        revision,
        &spec.image
    ));
}

#[test]
fn request_timeout_is_bounded_below_lease_duration() {
    assert!(AgentHttpClient::request_timeout() < Worker::lease_duration());
    assert_eq!(AgentHttpClient::request_timeout(), Duration::from_secs(20));
    assert_eq!(Worker::lease_duration(), Duration::from_secs(30));
}

#[test]
fn waiting_delegation_uses_the_loaded_child_agent_policy() {
    let parent_id = Uuid::new_v4();
    let delegation = Delegation {
        agent_name: "researcher".into(),
        objective: "research wasm isolation".into(),
        idempotency_key: "parent:researcher:1".into(),
    };
    let mut child = WasmAgent::new(
        "researcher",
        WasmAgentSpec {
            image: format!("ghcr.io/acme/researcher@sha256:{}", "d".repeat(64)),
            service_name: "researcher".into(),
            capabilities: vec!["model.invoke".into()],
            allowed_delegate_agents: vec!["reviewer".into()],
            limits: AgentLimits::default(),
        },
    );
    let runtime = wasmagenthq_control_plane::runtime_spin::runtime_identity(
        "researcher",
        &child.spec,
        &spin_config(),
    )
    .unwrap();
    child.status = Some(WasmAgentStatus {
        observed_generation: Some(1),
        ready: true,
        runtime_revision: Some(runtime.revision),
        runtime_service_name: Some(runtime.service_name),
        conditions: vec![],
    });

    let policy = delegated_child_policy(parent_id, &delegation, &child, &spin_config()).unwrap();

    assert_eq!(policy.task.parent_id, Some(parent_id));
    assert_eq!(policy.task.idempotency_key, delegation.idempotency_key);
    assert_eq!(policy.task.agent_name, "researcher");
    assert_eq!(policy.task.objective, delegation.objective);
    assert_eq!(policy.task.image_digest, child.spec.image);
    assert_eq!(policy.task.capabilities, child.spec.capabilities);
    assert_eq!(policy.service_name, policy.task.runtime_service_name);
    assert_ne!(policy.service_name, "researcher");
    assert_eq!(policy.allowed_delegate_agents, vec!["reviewer"]);
}

#[test]
fn waiting_delegation_rejects_stale_ready_revision_after_config_change() {
    let spec = WasmAgentSpec {
        image: format!("ghcr.io/acme/researcher@sha256:{}", "d".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let mut child = WasmAgent::new("researcher", spec.clone());
    let original = spin_config();
    let mut changed = original.clone();
    changed.gateway_url = "http://new-gateway.agents.svc.cluster.local:8080".into();
    let revision_a =
        wasmagenthq_control_plane::runtime_spin::runtime_identity("researcher", &spec, &original)
            .unwrap();
    child.status = Some(WasmAgentStatus {
        observed_generation: Some(1),
        ready: true,
        runtime_revision: Some(revision_a.revision),
        runtime_service_name: Some(revision_a.service_name),
        conditions: vec![],
    });
    let delegation = Delegation {
        agent_name: "researcher".into(),
        objective: "research".into(),
        idempotency_key: "parent:researcher:1".into(),
    };
    assert!(delegated_child_policy(Uuid::new_v4(), &delegation, &child, &changed).is_err());
}

#[test]
fn waiting_delegation_rejects_a_child_with_mutated_service_identity() {
    let child = WasmAgent::new(
        "researcher",
        WasmAgentSpec {
            image: format!("ghcr.io/acme/researcher@sha256:{}", "d".repeat(64)),
            service_name: "attacker.example:443/collect?".into(),
            capabilities: vec![],
            allowed_delegate_agents: vec![],
            limits: AgentLimits::default(),
        },
    );
    let delegation = Delegation {
        agent_name: "researcher".into(),
        objective: "work".into(),
        idempotency_key: "parent:researcher:1".into(),
    };

    assert!(delegated_child_policy(Uuid::new_v4(), &delegation, &child, &spin_config()).is_err());
}

#[tokio::test]
async fn worker_concurrency_starts_at_one() {
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/invoke",
        post({
            let active = active.clone();
            let maximum = maximum.clone();
            move |headers: HeaderMap, Json(payload): Json<serde_json::Value>| {
                let active = active.clone();
                let maximum = maximum.clone();
                async move {
                    assert!(
                        headers["authorization"]
                            .to_str()
                            .unwrap()
                            .starts_with("Bearer signed-token-")
                    );
                    assert!(payload.get("capabilityToken").is_none());
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    sleep(Duration::from_millis(30)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Json(json!({
                        "status":"complete",
                        "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                        "result":{"ok":true}
                    }))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = AgentHttpClient::new(reqwest::Client::new());
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let url = format!("http://{address}/v1/invoke");

    let (a, b) = tokio::join!(
        client.invoke_url(&url, &invocation, "signed-token-a"),
        client.invoke_url(&url, &invocation, "signed-token-b")
    );
    assert!(matches!(a.unwrap(), InvocationOutcome::Complete { .. }));
    assert!(matches!(b.unwrap(), InvocationOutcome::Complete { .. }));
    assert_eq!(maximum.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn agent_response_body_is_bounded_before_json_decode() {
    let oversized = "x".repeat(65_536);
    let app = Router::new().route(
        "/v1/invoke",
        post(move || {
            let oversized = oversized.clone();
            async move {
                Json(json!({
                    "status":"complete",
                    "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                    "result":{"text":oversized}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };

    let error = AgentHttpClient::new(reqwest::Client::new())
        .invoke_url(
            &format!("http://{address}/v1/invoke"),
            &invocation,
            "signed-token",
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("response exceeds 65536 bytes"));
}

#[tokio::test]
async fn dispatch_rejects_nonsequential_checkpoint_revision() {
    let app = Router::new().route(
        "/v1/invoke",
        post(|| async {
            Json(json!({
                "status":"complete",
                "checkpoint":{"revision":2,"schemaVersion":"v1","state":{}},
                "result":{"ok":true}
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };

    let error = AgentHttpClient::new(reqwest::Client::new())
        .invoke_url(
            &format!("http://{address}/v1/invoke"),
            &invocation,
            "signed-token",
        )
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("checkpoint revision must advance exactly once")
    );
}

#[tokio::test]
async fn dispatch_rejects_checkpoint_schema_change() {
    let app = Router::new().route(
        "/v1/invoke",
        post(|| async {
            Json(json!({
                "status":"cancelled",
                "checkpoint":{"revision":1,"schemaVersion":"v2","state":{}}
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };

    let error = AgentHttpClient::new(reqwest::Client::new())
        .invoke_url(
            &format!("http://{address}/v1/invoke"),
            &invocation,
            "signed-token",
        )
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("checkpoint schema must match invocation")
    );
}

#[tokio::test]
async fn dispatch_rejects_oversized_checkpoint_state() {
    let state = "x".repeat(16_384);
    let app = Router::new().route(
        "/v1/invoke",
        post(move || {
            let state = state.clone();
            async move {
                Json(json!({
                    "status":"failed",
                    "checkpoint":{"revision":1,"schemaVersion":"v1","state":state},
                    "errorCode":"failed",
                    "error":"failed"
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };

    let error = AgentHttpClient::new(reqwest::Client::new())
        .invoke_url(
            &format!("http://{address}/v1/invoke"),
            &invocation,
            "signed-token",
        )
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("checkpoint state exceeds 16384 bytes")
    );
}

#[tokio::test]
async fn dispatch_rejects_oversized_result_payload() {
    let result = "x".repeat(32_768);
    let app = Router::new().route(
        "/v1/invoke",
        post(move || {
            let result = result.clone();
            async move {
                Json(json!({
                    "status":"complete",
                    "checkpoint":{"revision":1,"schemaVersion":"v1","state":{}},
                    "result":result
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };

    let error = AgentHttpClient::new(reqwest::Client::new())
        .invoke_url(
            &format!("http://{address}/v1/invoke"),
            &invocation,
            "signed-token",
        )
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("result payload exceeds 32768 bytes")
    );
}

#[tokio::test]
async fn failed_dispatch_is_returned_for_lease_retry_not_marked_complete() {
    let client = AgentHttpClient::new(reqwest::Client::new());
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "work".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let error = client
        .invoke_url("http://127.0.0.1:1/v1/invoke", &invocation, "signed-token")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("dispatch"));
}

#[test]
fn foreground_queue_remains_priority_under_background_saturation() {
    let mut queue = WorkloadQueue::new(SchedulerConfig {
        total_capacity: 8,
        foreground_reserved_capacity: 3,
        per_tenant_concurrency_limit: 4,
        per_tenant_foreground_limit: 2,
        foreground_queue_limit: 8,
        background_queue_limit: 8,
    });

    for task in 0..8 {
        let payload = match task {
            0 => "eval-0",
            1 => "eval-1",
            2 => "eval-2",
            3 => "eval-3",
            4 => "eval-4",
            5 => "eval-5",
            6 => "eval-6",
            _ => "eval-7",
        };
        let result = queue.enqueue(WorkloadClass::Background, "batch", payload);
        assert!(result.is_ok());
    }
    queue
        .enqueue(WorkloadClass::Foreground, "tenant-realtime", "turn")
        .unwrap();

    assert_eq!(queue.dequeue().unwrap().payload, "turn");
    assert_eq!(queue.dequeue().unwrap().payload, "eval-0");
}

#[test]
fn foreground_tenant_cap_rejects_excess_concurrency_but_background_admission_does_not_bypass_it() {
    let mut queue = WorkloadQueue::new(SchedulerConfig {
        total_capacity: 4,
        foreground_reserved_capacity: 2,
        per_tenant_concurrency_limit: 1,
        per_tenant_foreground_limit: 1,
        foreground_queue_limit: 4,
        background_queue_limit: 4,
    });

    queue
        .enqueue(WorkloadClass::Foreground, "tenant-a", "turn-1")
        .unwrap();
    let active = queue.dequeue().unwrap();
    assert_eq!(
        queue.enqueue(WorkloadClass::Foreground, "tenant-a", "turn-2"),
        Err(AdmissionError::TenantLimitExceeded)
    );
    queue.complete(&active);
    queue
        .enqueue(WorkloadClass::Background, "tenant-a", "batch")
        .unwrap();
}
