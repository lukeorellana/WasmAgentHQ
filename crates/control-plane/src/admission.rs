use crate::api::{AgentTask, WasmAgent, validate_wasm_agent};
use crate::postgres::PostgresJournal;
use crate::runtime_spin::SpinKubeConfig;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use kube::ResourceExt;
use serde_json::{Value, json};
use uuid::Uuid;

pub const ADMISSION_ANNOTATION: &str = "wasmagenthq.io/admission-id";
#[derive(Clone)]
pub struct AdmissionState {
    pub journal: PostgresJournal,
    pub namespace: String,
    pub runtime_config: SpinKubeConfig,
    pub pod_priority_class: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AdmissionReference {
    pub uid: Uuid,
    pub revision: String,
    pub service: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub spec: Value,
}

pub fn task_reference(uid: Uuid, object: &Value) -> anyhow::Result<AdmissionReference> {
    let task: AgentTask = serde_json::from_value(object.clone())?;
    let revision = task
        .spec
        .agent_ref
        .runtime_revision
        .clone()
        .ok_or_else(|| anyhow::anyhow!("task runtime revision is required"))?;
    let service = task
        .spec
        .agent_ref
        .runtime_service_name
        .clone()
        .ok_or_else(|| anyhow::anyhow!("task runtime service is required"))?;
    anyhow::ensure!(
        revision.len() == 64
            && revision
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid runtime revision"
    );
    anyhow::ensure!(
        service == format!("wa-{}", &revision[..48]),
        "runtime service does not match revision"
    );
    Ok(AdmissionReference {
        uid,
        revision,
        service,
        kind: "AgentTask".into(),
        namespace: task
            .namespace()
            .ok_or_else(|| anyhow::anyhow!("namespace is required"))?,
        name: task.name_any(),
        spec: json!({"agentRef":task.spec.agent_ref,"objective":task.spec.objective}),
    })
}

pub fn agent_reference(
    uid: Uuid,
    object: &Value,
    config: &SpinKubeConfig,
) -> anyhow::Result<AdmissionReference> {
    let agent: WasmAgent = serde_json::from_value(object.clone())?;
    validate_wasm_agent(&agent).map_err(anyhow::Error::msg)?;
    let identity = crate::runtime_spin::runtime_identity(&agent.name_any(), &agent.spec, config)?;
    Ok(AdmissionReference {
        uid,
        revision: identity.revision,
        service: identity.service_name,
        kind: "WasmAgent".into(),
        namespace: agent
            .namespace()
            .ok_or_else(|| anyhow::anyhow!("namespace is required"))?,
        name: agent.name_any(),
        spec: serde_json::to_value(agent.spec)?,
    })
}

pub fn admission_router(state: AdmissionState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/mutate", post(mutate))
        .route("/mutate-pod", post(mutate_pod))
        .route("/validate", post(validate))
        .with_state(state)
}

async fn mutate_pod(State(state): State<AdmissionState>, Json(review): Json<Value>) -> Json<Value> {
    let uid = review["request"]["uid"].clone();
    let response = match pod_patch(
        &state.namespace,
        state.pod_priority_class.as_deref(),
        &review,
    ) {
        Ok(patch) => {
            json!({"uid":uid,"allowed":true,"patchType":"JSONPatch","patch":STANDARD.encode(serde_json::to_vec(&patch).expect("encode patch"))})
        }
        Err(message) => json!({"uid":uid,"allowed":false,"status":{"code":403,"message":message}}),
    };
    Json(json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","response":response}))
}

fn pod_patch(
    namespace: &str,
    priority: Option<&str>,
    review: &Value,
) -> Result<Value, &'static str> {
    let request = &review["request"];
    if review["apiVersion"] != "admission.k8s.io/v1"
        || review["kind"] != "AdmissionReview"
        || request["operation"] != "CREATE"
        || request["resource"]["group"] != ""
        || request["resource"]["version"] != "v1"
        || request["resource"]["resource"] != "pods"
        || request["namespace"] != namespace
    {
        return Err("wrong pod admission scope");
    }
    let object = &request["object"];
    let Some(priority) = priority else {
        return Ok(json!([]));
    };
    if object
        .pointer("/metadata/labels")
        .and_then(Value::as_object)
        .is_none_or(|labels| !labels.contains_key("core.spinkube.dev/app-name"))
    {
        return Ok(json!([]));
    }
    let spec = object["spec"].as_object().ok_or("missing pod spec")?;
    if let Some(current) = spec.get("priorityClassName") {
        let current = current.as_str().ok_or("invalid pod priorityClassName")?;
        if current == priority {
            return Ok(json!([]));
        }
        if !current.is_empty() {
            return Err("conflicting pod priorityClassName");
        }
    }
    let mut patch = Vec::new();
    if spec.contains_key("priority") {
        patch.push(json!({"op":"remove","path":"/spec/priority"}));
    }
    if spec.contains_key("preemptionPolicy") {
        patch.push(json!({"op":"remove","path":"/spec/preemptionPolicy"}));
    }
    patch.push(json!({"op":"add","path":"/spec/priorityClassName","value":priority}));
    Ok(json!(patch))
}
async fn mutate(State(state): State<AdmissionState>, Json(review): Json<Value>) -> Json<Value> {
    let uid = review["request"]["uid"].clone();
    let result = mutate_request(&state, &review, true).await;
    let response = match result {
        Ok(patch) => {
            json!({"uid":uid,"allowed":true,"patchType":"JSONPatch","patch":STANDARD.encode(serde_json::to_vec(&patch).expect("encode patch"))})
        }
        Err(error) => {
            tracing::warn!(error=%error,"runtime admission refused");
            json!({"uid":uid,"allowed":false,"status":{"code":403,"message":"runtime admission refused"}})
        }
    };
    Json(json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","response":response}))
}
async fn mutate_request(
    state: &AdmissionState,
    review: &Value,
    reserve: bool,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        review["apiVersion"] == "admission.k8s.io/v1" && review["kind"] == "AdmissionReview",
        "unsupported admission review"
    );
    let request = &review["request"];
    if request["resource"]["resource"] == "spinapps" {
        if reserve {
            anyhow::ensure!(
                request["operation"] == "CREATE",
                "unexpected SpinApp mutation"
            );
            let object = &request["object"];
            if !managed_spin(object) {
                return Ok(json!([]));
            }
            let uid: Uuid = request["uid"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing request UID"))?
                .parse()?;
            let reference = spin_reference(uid, object)?;
            anyhow::ensure!(
                request["namespace"] == state.namespace
                    && reference.namespace == state.namespace
                    && request["name"] == reference.name
                    && request["resource"]["group"] == "core.spinkube.dev"
                    && request["resource"]["version"] == "v1alpha1",
                "wrong SpinApp admission scope"
            );
            if request["dryRun"] == true {
                state
                    .journal
                    .runtime_accepts_new_reference(&reference.revision, &reference.service)
                    .await?;
            } else {
                state.journal.reserve_runtime_admission(&reference).await?;
            }
            return Ok(admission_patch(object, uid));
        }
        validate_spin_request(state, request).await?;
        return Ok(json!([]));
    }
    anyhow::ensure!(
        (request["operation"] == "CREATE" || request["operation"] == "UPDATE"),
        "unsupported admission operation"
    );
    anyhow::ensure!(
        request["resource"]["group"] == "agents.wasmagenthq.io"
            && request["resource"]["version"] == "v1alpha1"
            && (request["resource"]["resource"] == "agenttasks"
                || request["resource"]["resource"] == "wasmagents"),
        "unexpected admission resource"
    );
    let uid: Uuid = request["uid"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing request UID"))?
        .parse()?;
    let object = &request["object"];
    if request["operation"] == "UPDATE" && request["resource"]["resource"] == "agenttasks" {
        let previous: &Value = &request["oldObject"];
        let current: AgentTask = serde_json::from_value(object.clone())?;
        let old: AgentTask = serde_json::from_value(previous.clone())?;
        anyhow::ensure!(
            object["kind"] == "AgentTask"
                && object["apiVersion"] == "agents.wasmagenthq.io/v1alpha1"
                && request["kind"]["kind"] == "AgentTask"
                && previous["kind"] == "AgentTask",
            "wrong legacy task type"
        );
        anyhow::ensure!(
            current.namespace().as_deref() == Some(state.namespace.as_str())
                && old.namespace() == current.namespace()
                && request["namespace"] == state.namespace
                && request["name"] == current.name_any()
                && old.name_any() == current.name_any(),
            "wrong task update scope"
        );
        anyhow::ensure!(
            old.spec.agent_ref == current.spec.agent_ref
                && old.spec.objective == current.spec.objective,
            "task binding and objective are immutable"
        );
        anyhow::ensure!(
            previous["metadata"]["annotations"][ADMISSION_ANNOTATION]
                == object["metadata"]["annotations"][ADMISSION_ANNOTATION],
            "admission reference is immutable"
        );
        return Ok(json!([]));
    }
    // Each webhook invocation has its own correlation UID. The mutating
    // webhook's annotation identifies the durable reservation for validation.
    let reservation_uid =
        if !reserve && request["operation"] == "CREATE" && request["dryRun"] != true {
            object["metadata"]["annotations"][ADMISSION_ANNOTATION]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing admission reservation"))?
                .parse::<Uuid>()?
        } else {
            uid
        };
    let reference = match request["resource"]["resource"].as_str() {
        Some("agenttasks") => task_reference(reservation_uid, object)?,
        Some("wasmagents") => agent_reference(reservation_uid, object, &state.runtime_config)?,
        _ => anyhow::bail!("unexpected resource"),
    };
    anyhow::ensure!(
        reference.namespace == state.namespace
            && request["namespace"] == state.namespace
            && request["name"] == reference.name
            && !reference.name.is_empty(),
        "wrong admission scope"
    );
    anyhow::ensure!(
        object["kind"] == reference.kind
            && object["apiVersion"] == "agents.wasmagenthq.io/v1alpha1"
            && request["kind"]["kind"] == reference.kind,
        "wrong object type"
    );
    anyhow::ensure!(
        request["subResource"].as_str().unwrap_or("").is_empty()
            || request["subResource"] == "status",
        "unexpected subresource"
    );
    if request["operation"] == "UPDATE" {
        let old = &request["oldObject"];
        let previous = if reference.kind == "AgentTask" {
            task_reference(uid, old)?
        } else {
            agent_reference(uid, old, &state.runtime_config)?
        };
        if previous.spec == reference.spec {
            anyhow::ensure!(
                old["metadata"]["annotations"][ADMISSION_ANNOTATION]
                    == object["metadata"]["annotations"][ADMISSION_ANNOTATION],
                "admission reference is immutable"
            );
            return Ok(json!([]));
        }
        anyhow::bail!("agent specifications and task runtime bindings are immutable");
    }
    if request["dryRun"] == true {
        state
            .journal
            .runtime_accepts_new_reference(&reference.revision, &reference.service)
            .await?;
    } else if reserve {
        state.journal.reserve_runtime_admission(&reference).await?;
    } else {
        state.journal.check_runtime_admission(&reference).await?;
    }
    Ok(admission_patch(object, uid))
}

async fn validate(State(state): State<AdmissionState>, Json(review): Json<Value>) -> Json<Value> {
    let allowed = mutate_request(&state, &review, false).await.is_ok();
    Json(
        json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","response":{"uid":review["request"]["uid"],"allowed":allowed,"status":if allowed {json!({"code":200})} else {json!({"code":403,"message":"runtime admission refused"})}}}),
    )
}

async fn validate_spin_request(state: &AdmissionState, request: &Value) -> anyhow::Result<()> {
    anyhow::ensure!(
        request["resource"]["group"] == "core.spinkube.dev"
            && request["resource"]["version"] == "v1alpha1"
            && request["namespace"] == state.namespace,
        "wrong SpinApp scope"
    );
    let operation = request["operation"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing operation"))?;
    let old = &request["oldObject"];
    let object = if operation == "DELETE" {
        old
    } else {
        &request["object"]
    };
    if !managed_spin(object) && !managed_spin(old) {
        return Ok(());
    }
    anyhow::ensure!(
        object["kind"] == "SpinApp"
            && object["apiVersion"] == "core.spinkube.dev/v1alpha1"
            && object["metadata"]["namespace"] == state.namespace,
        "wrong runtime type"
    );
    let revision = object["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing runtime revision"))?;
    let service = object["metadata"]["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing runtime name"))?;
    let agent = object["metadata"]["annotations"]["wasmagenthq.io/logical-agent"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing logical agent"))?;
    anyhow::ensure!(request["name"] == service, "wrong runtime target");
    crate::runtime_spin::bound_runtime_policy(object, agent, revision, service)?;
    let retained = |v: &Value| {
        v["metadata"]["finalizers"]
            .as_array()
            .is_some_and(|a| a.iter().any(|f| f == crate::retirement::RUNTIME_FINALIZER))
    };
    match operation {
        "CREATE" => {
            anyhow::ensure!(retained(object), "managed runtime requires finalizer");
            if request["dryRun"] == true {
                state
                    .journal
                    .runtime_accepts_new_reference(revision, service)
                    .await?;
            } else {
                let uid: Uuid = object["metadata"]["annotations"][ADMISSION_ANNOTATION]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing runtime admission reservation"))?
                    .parse()?;
                state
                    .journal
                    .check_runtime_admission(&spin_reference(uid, object)?)
                    .await?;
            }
        }
        "DELETE" => {
            anyhow::ensure!(
                state
                    .journal
                    .runtime_state(revision, service)
                    .await?
                    .as_deref()
                    == Some("Deleting"),
                "coordinated retirement must authorize deletion"
            );
        }
        "UPDATE" => {
            anyhow::ensure!(
                old["spec"] == object["spec"]
                    && old["metadata"]["annotations"] == object["metadata"]["annotations"],
                "runtime identity is immutable"
            );
            if retained(old) && !retained(object) {
                anyhow::ensure!(
                    state
                        .journal
                        .runtime_state(revision, service)
                        .await?
                        .as_deref()
                        == Some("Deleting"),
                    "finalizer removal requires coordinated deletion"
                );
            }
        }
        _ => anyhow::bail!("unexpected runtime operation"),
    }
    Ok(())
}

fn admission_patch(object: &Value, uid: Uuid) -> Value {
    if object["metadata"]["annotations"].is_object() {
        json!([{"op":"add","path":"/metadata/annotations/wasmagenthq.io~1admission-id","value":uid.to_string()}])
    } else {
        json!([{"op":"add","path":"/metadata/annotations","value":{ADMISSION_ANNOTATION:uid.to_string()}}])
    }
}
fn managed_spin(v: &Value) -> bool {
    v["metadata"]["labels"]["app.kubernetes.io/managed-by"] == "wasmagenthq"
        || !v["metadata"]["annotations"]["wasmagenthq.io/runtime-revision"].is_null()
}
pub fn spin_reference(uid: Uuid, object: &Value) -> anyhow::Result<AdmissionReference> {
    let field = |key: &str| {
        object["metadata"]["annotations"][key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("missing runtime identity"))
    };
    let revision = field("wasmagenthq.io/runtime-revision")?;
    let agent = field("wasmagenthq.io/logical-agent")?;
    let name = object["metadata"]["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("runtime name is required"))?
        .to_owned();
    crate::runtime_spin::bound_runtime_policy(object, &agent, &revision, &name)?;
    anyhow::ensure!(
        object["kind"] == "SpinApp" && object["apiVersion"] == "core.spinkube.dev/v1alpha1",
        "wrong runtime type"
    );
    Ok(AdmissionReference {
        uid,
        revision,
        service: name.clone(),
        kind: "SpinApp".into(),
        namespace: object["metadata"]["namespace"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("namespace is required"))?
            .into(),
        name,
        spec: json!({"spec":object["spec"],"logicalAgent":agent,"policySnapshot":field("wasmagenthq.io/policy-snapshot")?,"specHash":field("wasmagenthq.io/reconcile-hash")?}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    fn review(spec: Value, labeled: bool) -> Value {
        let labels = if labeled {
            json!({"core.spinkube.dev/app-name":"direct-spin-gate"})
        } else {
            json!({})
        };
        json!({"apiVersion":"admission.k8s.io/v1","kind":"AdmissionReview","request":{
            "uid":"uid","operation":"CREATE","namespace":"agents",
            "resource":{"group":"","version":"v1","resource":"pods"},
            "object":{"metadata":{"labels":labels},"spec":spec}
        }})
    }

    #[test]
    fn pod_priority_mutation_is_scoped_and_conflicts_are_denied() {
        let request = review(json!({}), true);
        assert_eq!(
            pod_patch("agents", Some("critical"), &request).unwrap(),
            json!([{"op":"add","path":"/spec/priorityClassName","value":"critical"}])
        );
        assert_eq!(pod_patch("agents", None, &request).unwrap(), json!([]));
        assert_eq!(
            pod_patch("agents", Some("critical"), &review(json!({}), false)).unwrap(),
            json!([])
        );
        assert_eq!(
            pod_patch(
                "agents",
                Some("critical"),
                &review(json!({"priorityClassName":"critical"}), true)
            )
            .unwrap(),
            json!([])
        );
        assert_eq!(
            pod_patch(
                "agents",
                Some("critical"),
                &review(
                    json!({"priorityClassName":"","priority":0,"preemptionPolicy":"PreemptLowerPriority"}),
                    true
                )
            )
            .unwrap(),
            json!([
                {"op":"remove","path":"/spec/priority"},
                {"op":"remove","path":"/spec/preemptionPolicy"},
                {"op":"add","path":"/spec/priorityClassName","value":"critical"}
            ])
        );
        assert_eq!(
            pod_patch(
                "agents",
                Some("critical"),
                &review(json!({"priorityClassName":"other"}), true)
            ),
            Err("conflicting pod priorityClassName")
        );
        assert!(pod_patch("other", Some("critical"), &request).is_err());
        let mut wrong = request;
        wrong["request"]["operation"] = json!("UPDATE");
        assert!(pod_patch("agents", Some("critical"), &wrong).is_err());
    }

    async fn route_pod_review(request: Value) -> Value {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        let router = admission_router(AdmissionState {
            journal: PostgresJournal::new(pool),
            namespace: "agents".into(),
            runtime_config: SpinKubeConfig {
                gateway_url: "http://gateway".into(),
                service_account_name: "agent".into(),
                image_pull_secret: String::new(),
            },
            pod_priority_class: Some("critical".into()),
        });
        let response = router
            .oneshot(
                Request::post("/mutate-pod")
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let review: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(review["apiVersion"], "admission.k8s.io/v1");
        assert_eq!(review["kind"], "AdmissionReview");
        assert_eq!(review["response"]["uid"], request["request"]["uid"]);
        review["response"].clone()
    }

    fn decoded_patch(response: &Value) -> Value {
        assert_eq!(response["allowed"], true);
        assert_eq!(response["patchType"], "JSONPatch");
        let bytes = STANDARD
            .decode(response["patch"].as_str().unwrap())
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn pod_admission_route_returns_scoped_json_patches_and_denials() {
        let response = route_pod_review(review(
            json!({"priority":0,"preemptionPolicy":"PreemptLowerPriority"}),
            true,
        ))
        .await;
        assert_eq!(
            decoded_patch(&response),
            json!([
                {"op":"remove","path":"/spec/priority"},
                {"op":"remove","path":"/spec/preemptionPolicy"},
                {"op":"add","path":"/spec/priorityClassName","value":"critical"}
            ])
        );
        let response = route_pod_review(review(json!({}), false)).await;
        assert_eq!(decoded_patch(&response), json!([]));

        let mut wrong_namespace = review(json!({}), true);
        wrong_namespace["request"]["namespace"] = json!("elsewhere");
        let response = route_pod_review(wrong_namespace).await;
        assert_eq!(response["allowed"], false);
        assert_eq!(response["status"]["message"], "wrong pod admission scope");

        let response = route_pod_review(review(json!({"priorityClassName":"other"}), true)).await;
        assert_eq!(response["allowed"], false);
        assert_eq!(
            response["status"]["message"],
            "conflicting pod priorityClassName"
        );
    }
}
