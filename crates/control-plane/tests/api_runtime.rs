use kube::api::DynamicObject;
use serde_json::json;
use wasmagenthq_control_plane::api::{
    AgentLimits, AgentTaskPhase, AgentTaskSpec, JournalProjection, WasmAgent, WasmAgentSpec,
    project_task_status, validate_agent_identity, validate_digest_image, validate_wasm_agent,
};
use wasmagenthq_control_plane::controller::{
    agent_requeue_delay, controller_namespace, project_agent_runtime_status,
};
use wasmagenthq_control_plane::runtime_spin::{
    SpinKubeConfig, build_spin_app, runtime_identity, runtime_object_matches_revision,
    spin_app_needs_apply,
};

#[test]
fn controller_requires_one_nonempty_namespace() {
    assert_eq!(controller_namespace("agents").unwrap(), "agents");
    assert!(controller_namespace("").is_err());
    assert!(controller_namespace("   ").is_err());

    let controller = include_str!("../src/controller.rs");
    assert!(!controller.contains("Api::all"));
    assert_eq!(controller.matches("Api::namespaced").count(), 5);
    assert!(
        !controller.contains("agents.get(&task.spec.agent_ref.name)"),
        "an unreconciled task must not resolve whichever logical WasmAgent currently owns the name"
    );
    assert!(controller.contains("runtime_service_name"));
}

fn digest_image() -> String {
    format!("ghcr.io/acme/researcher@sha256:{}", "d".repeat(64))
}

#[test]
fn spinapp_has_no_controller_search_secret_reference_or_mount() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["web.search".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway:8080".into(),
        service_account_name: "agent".into(),
        image_pull_secret: String::new(),
    };
    let app = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    fn no_secret_refs(value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    assert!(
                        ![
                            "secretKeyRef",
                            "secretRef",
                            "secret",
                            "secretName",
                            "envFrom",
                            "volumes",
                            "volumeMounts"
                        ]
                        .contains(&key.as_str()),
                        "assertion failed: SpinApp contains secret reference or mount: {key}"
                    );
                    no_secret_refs(value);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(no_secret_refs),
            _ => {}
        }
    }
    no_secret_refs(&app["spec"]);
}

#[test]
fn agent_image_must_be_immutable_digest() {
    assert!(validate_digest_image(&digest_image()).is_ok());
    assert!(validate_digest_image("ghcr.io/acme/researcher:latest").is_err());
    assert!(validate_digest_image("ghcr.io/acme/researcher@sha256:abc").is_err());
    assert!(
        wasmagenthq_control_plane::api::validate_dns1123_subdomain("platform.development").is_ok()
    );
    assert!(
        wasmagenthq_control_plane::api::validate_dns1123_subdomain("platform-development-standard")
            .is_ok()
    );
    assert!(wasmagenthq_control_plane::api::validate_dns1123_subdomain(&"a".repeat(64)).is_ok());
    assert!(wasmagenthq_control_plane::api::validate_dns1123_subdomain(".invalid").is_err());
    assert!(wasmagenthq_control_plane::api::validate_dns1123_subdomain("invalid..name").is_err());
    assert!(wasmagenthq_control_plane::api::validate_dns1123_subdomain(&"a".repeat(254)).is_err());
}

#[test]
fn keyless_runtime_round_trips_and_rejects_malformed_pull_secrets() {
    use wasmagenthq_control_plane::runtime_spin::bound_runtime_policy;
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway:8080".into(),
        service_account_name: "agent".into(),
        image_pull_secret: String::new(),
    };
    let identity = runtime_identity("researcher", &spec, &config).unwrap();
    let app = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    assert!(app["spec"].get("imagePullSecrets").is_none());
    let mut empty_secrets = app.clone();
    empty_secrets["spec"]["imagePullSecrets"] = json!([]);
    for observed in [&app, &empty_secrets] {
        assert_eq!(
            bound_runtime_policy(
                observed,
                "researcher",
                &identity.revision,
                &identity.service_name
            )
            .unwrap(),
            spec
        );
        runtime_object_matches_revision(observed, &identity).unwrap();
    }
    for bad in [
        json!([{"name":"registry"}]),
        json!([{"name":""}]),
        json!([{}]),
        json!([{"name":"a"},{"name":"b"}]),
        json!(null),
        json!({}),
    ] {
        let mut invalid = app.clone();
        invalid["spec"]["imagePullSecrets"] = bad;
        assert!(
            bound_runtime_policy(
                &invalid,
                "researcher",
                &identity.revision,
                &identity.service_name
            )
            .is_err()
        );
        assert!(runtime_object_matches_revision(&invalid, &identity).is_err());
    }
    let mut changed_image = empty_secrets.clone();
    changed_image["spec"]["image"] = json!(digest_image().replace('d', "e"));
    let mut changed_annotation = empty_secrets.clone();
    changed_annotation["metadata"]["annotations"]["wasmagenthq.io/logical-agent"] = json!("other");
    let mut changed_hash = empty_secrets.clone();
    changed_hash["metadata"]["annotations"]["wasmagenthq.io/reconcile-hash"] = json!("forged");
    let mut changed_spec = empty_secrets.clone();
    changed_spec["spec"]["replicas"] = json!(2);
    for invalid in [
        changed_image,
        changed_annotation,
        changed_hash,
        changed_spec,
    ] {
        assert!(runtime_object_matches_revision(&invalid, &identity).is_err());
        assert!(
            bound_runtime_policy(
                &invalid,
                "researcher",
                &identity.revision,
                &identity.service_name
            )
            .is_err()
        );
    }
    let secret_config = SpinKubeConfig {
        image_pull_secret: "registry".into(),
        ..config.clone()
    };
    let secret_identity = runtime_identity("researcher", &spec, &secret_config).unwrap();
    let mut stripped = build_spin_app("agents", "researcher", &spec, &secret_config).unwrap();
    stripped["spec"]["imagePullSecrets"] = json!([]);
    assert!(runtime_object_matches_revision(&stripped, &secret_identity).is_err());
    let mut invalid_config = config;
    invalid_config.service_account_name.clear();
    assert!(build_spin_app("agents", "researcher", &spec, &invalid_config).is_err());
}

#[test]
fn agent_service_identity_must_be_its_dns_1123_metadata_name() {
    assert!(validate_agent_identity("coordinator", "coordinator").is_ok());
    assert!(validate_agent_identity("researcher", "researcher").is_ok());
    assert!(validate_agent_identity("researcher", "researcher-spin").is_err());
    assert!(validate_agent_identity("researcher", "attacker.example:443/collect?").is_err());
    assert!(validate_agent_identity("Researcher", "Researcher").is_err());
    assert!(validate_agent_identity("-researcher", "-researcher").is_err());
    assert!(validate_agent_identity(&"a".repeat(64), &"a".repeat(64)).is_err());
}

#[test]
fn rust_rejects_a_wasmagent_with_mutated_execution_identity() {
    let valid = WasmAgent::new(
        "researcher",
        WasmAgentSpec {
            image: digest_image(),
            service_name: "researcher".into(),
            capabilities: vec![],
            allowed_delegate_agents: vec![],
            limits: AgentLimits::default(),
        },
    );
    assert!(validate_wasm_agent(&valid).is_ok());

    let mut mutated = valid;
    mutated.spec.service_name = "attacker.example:443/collect?".into();
    assert!(validate_wasm_agent(&mutated).is_err());
}

#[test]
fn generated_crds_reject_live_agent_spec_and_identity_updates() {
    let agent = std::fs::read_to_string("../../config/crd/wasmagent.yaml").unwrap();
    let chart_agent =
        std::fs::read_to_string("../../charts/wasmagenthq/crds/wasmagent.yaml").unwrap();
    let task = std::fs::read_to_string("../../config/crd/agenttask.yaml").unwrap();

    assert!(agent.contains("^.+@sha256:[0-9a-fA-F]{64}$"));
    assert!(agent.contains("rule: \"self == oldSelf\""));
    assert!(agent.contains("message: \"spec is immutable\""));
    assert!(agent.contains("rule: \"self.spec.serviceName == self.metadata.name\""));
    assert!(agent.contains("pattern: '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$'"));
    assert!(agent.contains("maxLength: 63"));
    assert!(!agent.contains("uniqueItems: true"));
    assert_eq!(agent.matches("x-kubernetes-list-type: set").count(), 2);
    assert_eq!(agent, chart_agent);
    assert!(agent.contains(
        "runtimeServiceName:\n                  type: string\n                  maxLength: 52"
    ));
    assert!(task.contains("runtimeServiceName:\n                      type: string\n                      maxLength: 52"));
    assert!(task.contains("self == oldSelf"));
    assert!(task.contains("agentRef"));
    assert!(task.contains("runtimeRevision"));
    assert!(task.contains("runtimeServiceName"));
    assert!(task.contains("has(self.runtimeRevision) == has(self.runtimeServiceName)"));
    assert!(task.contains(
        "oldSelf.hasValue() || (has(self.runtimeRevision) && has(self.runtimeServiceName))"
    ));
    assert!(task.contains("optionalOldSelf: true"));
    assert!(task.contains("legacy unbound tasks may only be replayed from the durable journal"));
    assert!(task.contains("objective"));
}

#[test]
fn agent_task_source_binding_survives_api_deserialization() {
    let revision = "a".repeat(64);
    let encoded = json!({
        "agentRef": {
            "name": "researcher",
            "runtimeRevision": revision,
            "runtimeServiceName": format!("wa-{}", "a".repeat(60))
        },
        "objective": "run against the accepted revision"
    });

    let decoded: AgentTaskSpec = serde_json::from_value(encoded.clone()).unwrap();
    let round_trip = serde_json::to_value(decoded).unwrap();

    assert_eq!(round_trip["agentRef"], encoded["agentRef"]);
}

#[test]
fn spinkube_manifest_is_digest_pinned_single_replica_and_cluster_ip_only() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let app = build_spin_app("agents", "researcher", &spec, &config).unwrap();

    assert_eq!(app["apiVersion"], "core.spinkube.dev/v1alpha1");
    assert_eq!(app["kind"], "SpinApp");
    assert_eq!(app["spec"]["image"], digest_image());
    assert_eq!(app["spec"]["replicas"], 1);
    assert_eq!(app["spec"]["enableAutoscaling"], false);
    assert_eq!(app["spec"]["executor"], "containerd-shim-spin");
    assert_eq!(app["spec"]["serviceAccountName"], "wasmagenthq-agent");
    assert_eq!(
        app["spec"]["imagePullSecrets"],
        json!([{"name": "acr-pull"}])
    );
    assert_eq!(
        app["spec"]["resources"],
        json!({
            "requests": {"cpu": "10m", "memory": "32Mi"},
            "limits": {"cpu": "250m", "memory": "256Mi"}
        })
    );
    assert_eq!(
        app["spec"]["podLabels"]["app.kubernetes.io/component"],
        "agent"
    );
    assert_eq!(
        app["spec"]["podLabels"]["app.kubernetes.io/name"],
        "wasmagenthq"
    );
    assert_eq!(
        app["spec"]["variables"],
        json!([{
            "name": "gateway_url",
            "value": "http://gateway.agents.svc.cluster.local:8080"
        }])
    );
    assert_eq!(
        app["spec"]["checks"]["readiness"]["httpGet"],
        json!({"path": "/healthz", "httpHeaders": []})
    );
    assert_eq!(
        app["spec"]["checks"]["liveness"]["httpGet"],
        json!({"path": "/healthz", "httpHeaders": []})
    );
    assert_eq!(
        app["metadata"]["annotations"]["wasmagenthq.io/service-exposure"],
        "ClusterIP"
    );
    assert!(
        app["spec"].get("service").is_none(),
        "SpinApp has no service-type field; the operator's ClusterIP default is retained"
    );
    assert!(
        app["spec"].get("allowedOutboundHosts").is_none(),
        "outbound policy comes from the signed artifact"
    );
}

#[test]
fn spinkube_manifest_rejects_a_mutated_service_identity() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "attacker.example:443/collect?".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };

    assert!(build_spin_app("agents", "researcher", &spec, &config).is_err());
}

#[test]
fn wasmagent_ready_waits_for_current_spinapp_generation() {
    fn spin_app(
        generation: i64,
        observed_generation: Option<i64>,
        ready_replicas: i64,
    ) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "core.spinkube.dev/v1alpha1",
            "kind": "SpinApp",
            "metadata": {
                "name": "wa-runtime",
                "generation": generation,
                "annotations": {"wasmagenthq.io/runtime-revision": "revision-a"}
            },
            "status": {
                "readyReplicas": ready_replicas,
                "conditions": [{
                    "type": "Available",
                    "status": if ready_replicas >= 1 { "True" } else { "False" },
                    "observedGeneration": observed_generation,
                    "reason": "DeploymentAvailable",
                    "message": "deployment availability",
                    "lastTransitionTime": "2026-09-29T00:00:00Z"
                }]
            }
        }))
        .unwrap()
    }

    let stale = project_agent_runtime_status(Some(4), &spin_app(7, Some(6), 1));
    assert!(!stale.ready);
    assert_eq!(stale.observed_generation, Some(4));
    assert_eq!(stale.conditions[0].status, "False");
    assert_eq!(stale.conditions[0].reason, "SpinAppProgressing");
    assert_eq!(agent_requeue_delay(stale.ready).as_secs(), 5);

    let unavailable = project_agent_runtime_status(Some(4), &spin_app(7, Some(7), 0));
    assert!(!unavailable.ready);
    assert_eq!(agent_requeue_delay(unavailable.ready).as_secs(), 5);

    let ready = project_agent_runtime_status(Some(4), &spin_app(7, Some(7), 1));
    assert!(ready.ready);
    assert_eq!(ready.runtime_revision.as_deref(), Some("revision-a"));
    assert_eq!(ready.runtime_service_name.as_deref(), Some("wa-runtime"));
    assert_eq!(ready.conditions[0].status, "True");
    assert_eq!(ready.conditions[0].reason, "SpinAppReady");
    assert_eq!(agent_requeue_delay(ready.ready).as_secs(), 300);

    let initial_generation = project_agent_runtime_status(Some(4), &spin_app(1, None, 1));
    assert!(
        initial_generation.ready,
        "Spin Operator 0.6.1 omits condition observedGeneration; generation 1 cannot have stale readiness"
    );
}

#[test]
fn runtime_reconciliation_skips_apply_when_desired_hash_matches() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let desired = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    let mut observed = desired.clone();
    observed["spec"]["checks"]["readiness"]["failureThreshold"] = json!(3);
    observed["status"] = json!({"readyReplicas": 1});

    assert!(!spin_app_needs_apply(&observed, &desired));

    observed["metadata"]["annotations"]["wasmagenthq.io/reconcile-hash"] = json!("stale");
    assert!(spin_app_needs_apply(&observed, &desired));
}

#[test]
fn projected_status_is_bounded_and_excludes_durable_payloads() {
    let projection = JournalProjection {
        phase: AgentTaskPhase::Running,
        attempt: 4,
        reason: "Dispatching".into(),
        message: "x".repeat(1000),
    };
    let mut status = project_task_status(projection, 12);
    for i in 0..20 {
        status
            .conditions
            .push(wasmagenthq_control_plane::api::Condition {
                type_: format!("Extra{i}"),
                status: "True".into(),
                reason: "Test".into(),
                message: "ok".into(),
                last_transition_time: "2026-01-01T00:00:00Z".into(),
            });
    }
    status.bound();
    let encoded = serde_json::to_value(status).unwrap();

    assert_eq!(encoded["conditions"].as_array().unwrap().len(), 8);
    assert!(encoded["conditions"][0]["message"].as_str().unwrap().len() <= 256);
    assert_eq!(encoded["phase"], json!("Running"));
    assert!(encoded.get("checkpoint").is_none());
    assert!(encoded.get("result").is_none());
}

#[test]
fn runtime_manifest_is_revision_named_and_retained_across_recreation() {
    let spec_a = WasmAgentSpec {
        image: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let mut spec_b = spec_a.clone();
    spec_b.image = format!("ghcr.io/acme/researcher@sha256:{}", "b".repeat(64));
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let identity_a = runtime_identity("researcher", &spec_a, &config).unwrap();
    let identity_b = runtime_identity("researcher", &spec_b, &config).unwrap();
    let longest_name = "a".repeat(63);
    let mut longest_name_spec = spec_a.clone();
    longest_name_spec.service_name = longest_name.clone();
    let longest_name_identity =
        runtime_identity(&longest_name, &longest_name_spec, &config).unwrap();
    let app_a = build_spin_app("agents", "researcher", &spec_a, &config).unwrap();
    let app_b = build_spin_app("agents", "researcher", &spec_b, &config).unwrap();

    assert_ne!(identity_a.revision, identity_b.revision);
    assert_ne!(identity_a.service_name, identity_b.service_name);
    assert!(identity_a.service_name.len() <= 63);
    assert!(
        format!("app.{}.status", identity_a.service_name).len() <= 63,
        "Spin Operator embeds the runtime name in a Kubernetes label name"
    );
    assert_eq!(longest_name_identity.service_name.len(), 51);
    assert_eq!(app_a["metadata"]["name"], identity_a.service_name);
    assert_eq!(app_b["metadata"]["name"], identity_b.service_name);
    assert_eq!(
        app_a["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"],
        identity_a.revision
    );
    assert_eq!(
        app_a["metadata"]["annotations"]["wasmagenthq.io/logical-agent"],
        "researcher"
    );
    assert!(
        app_a["metadata"].get("ownerReferences").is_none(),
        "deleting the logical WasmAgent must not garbage-collect a referenced runtime revision"
    );
}

#[test]
fn runtime_manifest_retains_source_policy_after_logical_agent_recreation() {
    let spec_a = WasmAgentSpec {
        image: format!("ghcr.io/acme/researcher@sha256:{}", "a".repeat(64)),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec!["reviewer".into()],
        limits: AgentLimits::default(),
    };
    let mut spec_b = spec_a.clone();
    spec_b.image = format!("ghcr.io/acme/researcher@sha256:{}", "b".repeat(64));
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };

    let app_a = build_spin_app("agents", "researcher", &spec_a, &config).unwrap();
    let app_b = build_spin_app("agents", "researcher", &spec_b, &config).unwrap();
    let retained: WasmAgentSpec = serde_json::from_str(
        app_a["metadata"]["annotations"]["wasmagenthq.io/policy-snapshot"]
            .as_str()
            .expect("runtime revision must retain its source policy"),
    )
    .unwrap();

    assert_eq!(retained, spec_a);
    assert_ne!(retained.image, spec_b.image);
    assert_ne!(app_a["metadata"]["name"], app_b["metadata"]["name"]);
}

#[test]
fn complete_runtime_security_configuration_changes_revision_identity() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config_a = SpinKubeConfig {
        gateway_url: "http://gateway-a.agents.svc.cluster.local:8080".into(),
        service_account_name: "agent-a".into(),
        image_pull_secret: "pull-a".into(),
    };
    let config_b = SpinKubeConfig {
        gateway_url: "https://gateway-b.agents.svc.cluster.local:8443".into(),
        service_account_name: "agent-b".into(),
        image_pull_secret: "pull-b".into(),
    };

    let app_a = build_spin_app("agents", "researcher", &spec, &config_a).unwrap();
    let app_b = build_spin_app("agents", "researcher", &spec, &config_b).unwrap();

    assert_ne!(
        app_a["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"],
        app_b["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
    );
    assert_ne!(app_a["metadata"]["name"], app_b["metadata"]["name"]);
}

#[test]
fn runtime_revision_name_collision_is_rejected_instead_of_overwriting() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let identity = runtime_identity("researcher", &spec, &config).unwrap();
    let matching = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    let mut collision = matching.clone();
    collision["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"] =
        json!("different-full-revision");

    runtime_object_matches_revision(&matching, &identity).unwrap();
    assert!(runtime_object_matches_revision(&collision, &identity).is_err());
}

#[test]
fn same_revision_runtime_spec_mismatch_is_rejected_not_mutated() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let identity = runtime_identity("researcher", &spec, &config).unwrap();
    let mut mismatched = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    let mut forged_annotation = mismatched.clone();
    mismatched["metadata"]["annotations"]["wasmagenthq.io/reconcile-hash"] = json!("stale");
    forged_annotation["spec"]["serviceAccountName"] = json!("attacker-service-account");

    assert!(runtime_object_matches_revision(&mismatched, &identity).is_err());
    assert!(runtime_object_matches_revision(&forged_annotation, &identity).is_err());
}

#[test]
fn retained_runtime_policy_survives_controller_configuration_change() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let original = SpinKubeConfig {
        gateway_url: "http://gateway-a.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent-a".into(),
        image_pull_secret: "acr-pull-a".into(),
    };
    let changed = SpinKubeConfig {
        gateway_url: "http://gateway-b.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent-b".into(),
        image_pull_secret: "acr-pull-b".into(),
    };
    let old_runtime = build_spin_app("agents", "researcher", &spec, &original).unwrap();
    let old_identity = runtime_identity("researcher", &spec, &original).unwrap();
    let new_identity = runtime_identity("researcher", &spec, &changed).unwrap();
    assert_ne!(new_identity.revision, old_identity.revision);
    let bound = wasmagenthq_control_plane::runtime_spin::bound_runtime_policy(
        &old_runtime,
        "researcher",
        &old_identity.revision,
        &old_identity.service_name,
    )
    .expect("controller config changes must not unbind a retained runtime");
    assert_eq!(bound, spec);
}

#[test]
fn operator_defaulted_spinapp_preserves_runtime_identity() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec!["model.invoke".into()],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway.agents.svc.cluster.local:8080".into(),
        service_account_name: "wasmagenthq-agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let identity = runtime_identity("researcher", &spec, &config).unwrap();
    let mut observed = build_spin_app("agents", "researcher", &spec, &config).unwrap();
    for check in ["readiness", "liveness"] {
        let probe = &mut observed["spec"]["checks"][check];
        probe["failureThreshold"] = json!(3);
        probe["initialDelaySeconds"] = json!(10);
        probe["successThreshold"] = json!(1);
        probe["timeoutSeconds"] = json!(1);
    }
    observed["spec"]["runtimeConfig"] = json!({});
    runtime_object_matches_revision(&observed, &identity)
        .expect("Spin Operator 0.6.1 defaults must not reject a valid revision");
}

#[test]
fn managed_runtime_has_a_retirement_finalizer() {
    let spec = WasmAgentSpec {
        image: digest_image(),
        service_name: "researcher".into(),
        capabilities: vec![],
        allowed_delegate_agents: vec![],
        limits: AgentLimits::default(),
    };
    let config = SpinKubeConfig {
        gateway_url: "http://gateway:8080".into(),
        service_account_name: "agent".into(),
        image_pull_secret: "acr-pull".into(),
    };
    let manifest = build_spin_app("test", "researcher", &spec, &config).unwrap();
    assert_eq!(
        manifest["metadata"]["finalizers"],
        json!(["wasmagenthq.io/runtime-retirement"]),
        "managed runtimes must retain their resources until coordinated retirement"
    );
}

#[test]
fn runtime_retirement_command_requires_one_explicit_target() {
    use wasmagenthq_control_plane::retirement::retirement_command;
    let args = vec![
        "--retire-runtime".to_owned(),
        format!("wa-{}", "a".repeat(48)),
    ];
    assert_eq!(
        retirement_command(&args).unwrap(),
        Some(args[1].as_str()),
        "the explicit retirement command must reach its selected runtime"
    );
    assert!(retirement_command(&[]).unwrap().is_none());
    assert!(retirement_command(&["--retire-runtime".into()]).is_err());
    assert!(retirement_command(&["--force".into()]).is_err());
}

#[test]
fn legacy_runtime_finalizer_patch_uses_exact_uid_and_resource_version() {
    let object:DynamicObject=serde_json::from_value(json!({"apiVersion":"core.spinkube.dev/v1alpha1","kind":"SpinApp","metadata":{"name":"legacy","uid":"original-uid","resourceVersion":"42","finalizers":["another.example/finalizer"]}})).unwrap();
    let patch = wasmagenthq_control_plane::runtime_spin::runtime_finalizer_patch(&object).unwrap();
    assert!(
        patch.is_some(),
        "legacy runtime resources require a guarded retirement finalizer"
    );
    assert_eq!(
        patch.unwrap(),
        json!({"metadata":{"uid":"original-uid","resourceVersion":"42","finalizers":["another.example/finalizer","wasmagenthq.io/runtime-retirement"]}})
    );
}

#[test]
fn live_aks_injected_webhook_selectors_remain_a_retirement_blocker() {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/live-aks-mutating-webhook.json")).unwrap();
    let error = wasmagenthq_control_plane::retirement::verify_admission_configuration(
        &value,
        "wasmagenthq-system",
        "wasmagenthq-wasmagenthq-runtime-admission",
        false,
    )
    .expect_err("AKS-injected namespace labels must not bypass retirement admission");
    assert!(
        error
            .to_string()
            .contains("admission selectors can bypass protection")
    );
    let mut protected = value;
    protected["webhooks"][0]["namespaceSelector"] = serde_json::json!({});
    protected["webhooks"][0]["objectSelector"] = serde_json::json!({});
    wasmagenthq_control_plane::retirement::verify_admission_configuration(
        &protected,
        "wasmagenthq-system",
        "wasmagenthq-wasmagenthq-runtime-admission",
        false,
    )
    .expect("empty selectors preserve the exact managed-namespace match condition");
}

#[test]
fn retirement_accepts_only_the_scoped_priority_webhook() {
    let mut value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/live-aks-mutating-webhook.json")).unwrap();
    value["webhooks"][0]["namespaceSelector"] = json!({});
    value["webhooks"][0]["objectSelector"] = json!({});
    let mut pod = value["webhooks"][0].clone();
    pod["name"] = json!("mutate-pods.runtime.wasmagenthq.io");
    pod["objectSelector"] =
        json!({"matchExpressions":[{"key":"core.spinkube.dev/app-name","operator":"Exists"}]});
    pod["clientConfig"]["service"]["path"] = json!("/mutate-pod");
    pod["rules"] = json!([{"apiGroups":[""],"apiVersions":["v1"],"resources":["pods"],"operations":["CREATE"],"scope":"Namespaced"}]);
    value["webhooks"].as_array_mut().unwrap().push(pod);
    let verify = |v: &serde_json::Value| {
        wasmagenthq_control_plane::retirement::verify_admission_configuration(
            v,
            "wasmagenthq-system",
            "wasmagenthq-wasmagenthq-runtime-admission",
            false,
        )
    };
    assert!(verify(&value).is_ok());
    let mut namespaced = value.clone();
    namespaced["metadata"]["name"] =
        json!("wasmagenthq-wasmagenthq-wasmagenthq-prod-runtime-admission");
    namespaced["metadata"]["annotations"] =
        json!({"wasmagenthq.io/controller-service": "wasmagenthq-wasmagenthq-controller"});
    namespaced["webhooks"][0]["matchConditions"] = json!([{"name":"managed-namespace","expression":"request.namespace == 'wasmagenthq-prod'"}]);
    namespaced["webhooks"][0]["clientConfig"]["service"]["namespace"] = json!("wasmagenthq-prod");
    namespaced["webhooks"][1]["matchConditions"] =
        namespaced["webhooks"][0]["matchConditions"].clone();
    namespaced["webhooks"][1]["clientConfig"]["service"]["namespace"] = json!("wasmagenthq-prod");
    assert!(
        wasmagenthq_control_plane::retirement::verify_admission_configuration(
            &namespaced,
            "wasmagenthq-prod",
            "wasmagenthq-wasmagenthq-wasmagenthq-prod-runtime-admission",
            false,
        )
        .is_ok(),
        "namespaced admission configuration must resolve the explicit fullname-controller service"
    );
    // Legacy release whose fullname legitimately ends in -{namespace} (e.g. test-wasmagenthq in namespace wasmagenthq)
    // must NOT strip -{namespace} when wasmagenthq.io/controller-service is absent!
    let mut legacy_ambiguous = value.clone();
    legacy_ambiguous["metadata"]["name"] = json!("test-wasmagenthq-runtime-admission");
    legacy_ambiguous["webhooks"][0]["matchConditions"] =
        json!([{"name":"managed-namespace","expression":"request.namespace == 'wasmagenthq'"}]);
    legacy_ambiguous["webhooks"][0]["clientConfig"]["service"] = json!({"namespace":"wasmagenthq","name":"test-wasmagenthq-controller","port":8443,"path":"/mutate"});
    legacy_ambiguous["webhooks"][1]["matchConditions"] =
        legacy_ambiguous["webhooks"][0]["matchConditions"].clone();
    legacy_ambiguous["webhooks"][1]["clientConfig"]["service"] = json!({"namespace":"wasmagenthq","name":"test-wasmagenthq-controller","port":8443,"path":"/mutate-pod"});
    assert!(
        wasmagenthq_control_plane::retirement::verify_admission_configuration(
            &legacy_ambiguous,
            "wasmagenthq",
            "test-wasmagenthq-runtime-admission",
            false,
        )
        .is_ok(),
        "legacy fullname ending in namespace must resolve test-wasmagenthq-controller without stripping suffix"
    );
    value["webhooks"][1]["objectSelector"] = json!({});
    assert!(verify(&value).is_err());
}

#[test]
fn retirement_identity_verification_accepts_a_real_live_spinapp_payload() {
    let object: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/live-spinapp.json")).unwrap();
    let annotations = &object["metadata"]["annotations"];
    assert!(
        wasmagenthq_control_plane::runtime_spin::bound_runtime_policy(
            &object,
            annotations["wasmagenthq.io/logical-agent"]
                .as_str()
                .unwrap(),
            annotations["wasmagenthq.io/runtime-revision"]
                .as_str()
                .unwrap(),
            object["metadata"]["name"].as_str().unwrap()
        )
        .is_ok(),
        "retirement must accept a real operator-defaulted immutable identity"
    );
}
