use crate::api::{WasmAgentSpec, validate_agent_identity, validate_digest_image};
use anyhow::Context;
use kube::api::{ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams, PostParams};
use kube::{Api, Client};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const RECONCILE_HASH_ANNOTATION: &str = "wasmagenthq.io/reconcile-hash";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeIdentity {
    pub revision: String,
    pub service_name: String,
    pub runtime_spec_hash: String,
    pub agent_name: String,
    pub policy_snapshot: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpinKubeConfig {
    pub gateway_url: String,
    pub service_account_name: String,
    pub image_pull_secret: String,
}

fn runtime_spec(spec: &WasmAgentSpec, config: &SpinKubeConfig) -> anyhow::Result<Value> {
    if !(config.gateway_url.starts_with("http://") || config.gateway_url.starts_with("https://")) {
        anyhow::bail!("capability gateway URL must use http or https");
    }
    if config.service_account_name.is_empty() {
        anyhow::bail!("agent service account is required");
    }
    let mut runtime = json!({
        "image": spec.image,
        "replicas": 1,
        "enableAutoscaling": false,
        "executor": "containerd-shim-spin",
        "serviceAccountName": config.service_account_name,
        "resources": {
            "requests": {"cpu": "10m", "memory": "32Mi"},
            "limits": {"cpu": "250m", "memory": "256Mi"}
        },
        "podLabels": {
            "app.kubernetes.io/name": "wasmagenthq",
            "app.kubernetes.io/component": "agent",
            "app.kubernetes.io/managed-by": "wasmagenthq"
        },
        "variables": [{"name": "gateway_url", "value": config.gateway_url}],
        "runtimeConfig": {},
        "checks": {
            "readiness": {
                "httpGet": {"path": "/healthz", "httpHeaders": []},
                "periodSeconds": 5,
                "failureThreshold": 3,
                "initialDelaySeconds": 10,
                "successThreshold": 1,
                "timeoutSeconds": 1
            },
            "liveness": {
                "httpGet": {"path": "/healthz", "httpHeaders": []},
                "periodSeconds": 10,
                "failureThreshold": 3,
                "initialDelaySeconds": 10,
                "successThreshold": 1,
                "timeoutSeconds": 1
            }
        }
    });
    if !config.image_pull_secret.is_empty() {
        runtime["imagePullSecrets"] = json!([{"name": config.image_pull_secret}]);
    }
    Ok(runtime)
}

pub fn runtime_identity(
    agent_name: &str,
    spec: &WasmAgentSpec,
    config: &SpinKubeConfig,
) -> anyhow::Result<RuntimeIdentity> {
    validate_agent_identity(agent_name, &spec.service_name).map_err(anyhow::Error::msg)?;
    validate_digest_image(&spec.image).map_err(anyhow::Error::msg)?;
    let runtime_spec = runtime_spec(spec, config)?;
    let runtime_spec_hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&runtime_spec)?));
    let policy_snapshot = serde_json::to_string(spec)?;
    let encoded = serde_json::to_vec(&(agent_name, spec, runtime_spec))?;
    let revision = format!("{:x}", Sha256::digest(encoded));
    let service_name = format!("wa-{}", &revision[..48]);
    Ok(RuntimeIdentity {
        revision,
        service_name,
        runtime_spec_hash,
        agent_name: agent_name.into(),
        policy_snapshot,
    })
}

pub fn runtime_object_matches_revision(
    observed: &Value,
    identity: &RuntimeIdentity,
) -> anyhow::Result<()> {
    let observed_revision = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1runtime-revision")
        .and_then(Value::as_str);
    if observed_revision != Some(identity.revision.as_str()) {
        anyhow::bail!(
            "runtime service name collision for {}: expected full revision {}",
            identity.service_name,
            identity.revision
        );
    }
    let observed_spec_hash = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1reconcile-hash")
        .and_then(Value::as_str);
    let actual_spec_hash = observed
        .pointer("/spec")
        .map(|spec| {
            let mut normalized = spec.clone();
            // An empty list is the API's equivalent of an omitted keyless pull secret.
            // The resulting hash must still match the expected immutable spec.
            if normalized
                .get("imagePullSecrets")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
                && let Some(fields) = normalized.as_object_mut()
            {
                fields.remove("imagePullSecrets");
            }
            normalized
        })
        .and_then(|spec| serde_json::to_vec(&spec).ok())
        .map(|encoded| format!("{:x}", Sha256::digest(encoded)));
    if observed_spec_hash != Some(identity.runtime_spec_hash.as_str())
        || actual_spec_hash.as_deref() != Some(identity.runtime_spec_hash.as_str())
    {
        anyhow::bail!(
            "immutable runtime {} has a mismatched specification hash",
            identity.service_name
        );
    }
    let observed_agent = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1logical-agent")
        .and_then(Value::as_str);
    let observed_policy = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1policy-snapshot")
        .and_then(Value::as_str);
    if observed_agent != Some(identity.agent_name.as_str())
        || observed_policy != Some(identity.policy_snapshot.as_str())
    {
        anyhow::bail!(
            "immutable runtime {} has a mismatched policy identity",
            identity.service_name
        );
    }
    Ok(())
}

pub fn bound_runtime_policy(
    observed: &Value,
    agent_name: &str,
    runtime_revision: &str,
    runtime_service_name: &str,
) -> anyhow::Result<WasmAgentSpec> {
    let observed_name = observed.pointer("/metadata/name").and_then(Value::as_str);
    let observed_agent = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1logical-agent")
        .and_then(Value::as_str);
    let observed_revision = observed
        .pointer("/metadata/annotations/wasmagenthq.io~1runtime-revision")
        .and_then(Value::as_str);
    if observed_name != Some(runtime_service_name)
        || observed_agent != Some(agent_name)
        || observed_revision != Some(runtime_revision)
    {
        anyhow::bail!("bound runtime identity is unavailable or mismatched");
    }
    let policy: WasmAgentSpec = serde_json::from_str(
        observed
            .pointer("/metadata/annotations/wasmagenthq.io~1policy-snapshot")
            .and_then(Value::as_str)
            .context("bound runtime is missing its immutable policy snapshot")?,
    )
    .context("decode bound runtime policy snapshot")?;
    // Resolve the immutable source configuration from the retained SpinApp.
    // A later controller rollout can change its own configuration without
    // changing the identity of an already accepted task.
    let image_pull_secret = match observed.pointer("/spec/imagePullSecrets") {
        None => "",
        Some(Value::Array(entries)) if entries.is_empty() => "",
        Some(Value::Array(entries)) if entries.len() == 1 => entries[0]
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .context("bound runtime has a malformed image pull secret")?,
        _ => anyhow::bail!("bound runtime has malformed image pull secrets"),
    };
    let bound_config = SpinKubeConfig {
        gateway_url: observed
            .pointer("/spec/variables")
            .and_then(Value::as_array)
            .and_then(|variables| {
                variables
                    .iter()
                    .find(|variable| variable["name"] == "gateway_url")
            })
            .and_then(|variable| variable["value"].as_str())
            .context("bound runtime is missing its gateway URL")?
            .into(),
        service_account_name: observed
            .pointer("/spec/serviceAccountName")
            .and_then(Value::as_str)
            .context("bound runtime is missing its service account")?
            .into(),
        image_pull_secret: image_pull_secret.into(),
    };
    let identity = runtime_identity(agent_name, &policy, &bound_config)?;
    if identity.revision != runtime_revision || identity.service_name != runtime_service_name {
        anyhow::bail!("bound runtime policy does not produce the requested identity");
    }
    runtime_object_matches_revision(observed, &identity)?;
    if observed.pointer("/spec/image").and_then(Value::as_str) != Some(policy.image.as_str()) {
        anyhow::bail!("bound runtime image does not match its policy snapshot");
    }
    Ok(policy)
}

pub fn build_spin_app(
    namespace: &str,
    name: &str,
    spec: &WasmAgentSpec,
    config: &SpinKubeConfig,
) -> anyhow::Result<Value> {
    validate_agent_identity(name, &spec.service_name).map_err(anyhow::Error::msg)?;
    validate_digest_image(&spec.image).map_err(anyhow::Error::msg)?;
    let desired_runtime_spec = runtime_spec(spec, config)?;
    let runtime = runtime_identity(name, spec, config)?;
    let policy_snapshot = serde_json::to_string(spec)?;
    let mut manifest = json!({
        "apiVersion": "core.spinkube.dev/v1alpha1",
        "kind": "SpinApp",
        "metadata": {
            "name": runtime.service_name,
            "namespace": namespace,
            "finalizers": ["wasmagenthq.io/runtime-retirement"],
            "labels": { "app.kubernetes.io/managed-by": "wasmagenthq" },
            "annotations": {
                "wasmagenthq.io/outbound-policy-source": "artifact",
                "wasmagenthq.io/service-exposure": "ClusterIP",
                "wasmagenthq.io/service-name": runtime.service_name,
                "wasmagenthq.io/logical-agent": name,
                "wasmagenthq.io/runtime-revision": runtime.revision,
                "wasmagenthq.io/policy-snapshot": policy_snapshot
            }
        },
        "spec": desired_runtime_spec
    });
    let encoded_spec = serde_json::to_vec(&manifest["spec"])?;
    let reconcile_hash = format!("{:x}", Sha256::digest(encoded_spec));
    manifest["metadata"]["annotations"][RECONCILE_HASH_ANNOTATION] = Value::String(reconcile_hash);
    Ok(manifest)
}

fn reconcile_hash(object: &Value) -> Option<&str> {
    object
        .pointer("/metadata/annotations/wasmagenthq.io~1reconcile-hash")
        .and_then(Value::as_str)
}

pub fn spin_app_needs_apply(observed: &Value, desired: &Value) -> bool {
    reconcile_hash(observed) != reconcile_hash(desired) || reconcile_hash(desired).is_none()
}

#[derive(Clone)]
pub struct SpinKubeRuntime {
    client: Client,
    config: SpinKubeConfig,
}

impl SpinKubeRuntime {
    pub fn new(client: Client, config: SpinKubeConfig) -> Self {
        Self { client, config }
    }

    pub async fn bound_agent_policy(
        &self,
        namespace: &str,
        agent_name: &str,
        runtime_revision: &str,
        runtime_service_name: &str,
    ) -> anyhow::Result<WasmAgentSpec> {
        let gvk = GroupVersionKind::gvk("core.spinkube.dev", "v1alpha1", "SpinApp");
        let resource = ApiResource::from_gvk_with_plural(&gvk, "spinapps");
        let api: Api<DynamicObject> =
            Api::namespaced_with(self.client.clone(), namespace, &resource);
        let observed = api
            .get(runtime_service_name)
            .await
            .context("read task-bound SpinApp runtime revision")?;
        bound_runtime_policy(
            &serde_json::to_value(observed)?,
            agent_name,
            runtime_revision,
            runtime_service_name,
        )
    }

    pub async fn ensure_agent(
        &self,
        namespace: &str,
        agent_name: &str,
        spec: &WasmAgentSpec,
    ) -> anyhow::Result<DynamicObject> {
        let gvk = GroupVersionKind::gvk("core.spinkube.dev", "v1alpha1", "SpinApp");
        let resource = ApiResource::from_gvk_with_plural(&gvk, "spinapps");
        let api: Api<DynamicObject> =
            Api::namespaced_with(self.client.clone(), namespace, &resource);
        let manifest = build_spin_app(namespace, agent_name, spec, &self.config)?;
        let identity = runtime_identity(agent_name, spec, &self.config)?;
        if let Some(observed) = api
            .get_opt(&identity.service_name)
            .await
            .context("read existing SpinApp")?
        {
            let observed_value = serde_json::to_value(&observed)?;
            runtime_object_matches_revision(&observed_value, &identity)?;
            if let Some(patch) = runtime_finalizer_patch(&observed)? {
                return Ok(api
                    .patch(
                        &identity.service_name,
                        &PatchParams::default(),
                        &Patch::Merge(patch),
                    )
                    .await?);
            }
            return Ok(observed);
        }
        let desired: DynamicObject = serde_json::from_value(manifest)?;
        match api.create(&PostParams::default(), &desired).await {
            Ok(created) => Ok(created),
            Err(kube::Error::Api(response)) if response.code == 409 => {
                let raced = api
                    .get(&identity.service_name)
                    .await
                    .context("read concurrently created SpinApp")?;
                runtime_object_matches_revision(&serde_json::to_value(&raced)?, &identity)?;
                if let Some(patch) = runtime_finalizer_patch(&raced)? {
                    return Ok(api
                        .patch(
                            &identity.service_name,
                            &PatchParams::default(),
                            &Patch::Merge(patch),
                        )
                        .await?);
                }
                Ok(raced)
            }
            Err(error) => Err(error).context("create immutable SpinApp runtime revision"),
        }
    }
}

pub fn runtime_finalizer_patch(object: &DynamicObject) -> anyhow::Result<Option<Value>> {
    anyhow::ensure!(
        object.metadata.deletion_timestamp.is_none(),
        "runtime deletion is already pending"
    );
    let mut finalizers = object.metadata.finalizers.clone().unwrap_or_default();
    if finalizers
        .iter()
        .any(|v| v == crate::retirement::RUNTIME_FINALIZER)
    {
        return Ok(None);
    }
    let uid = object
        .metadata
        .uid
        .as_deref()
        .context("runtime UID is required")?;
    let rv = object
        .metadata
        .resource_version
        .as_deref()
        .context("runtime resourceVersion is required")?;
    finalizers.push(crate::retirement::RUNTIME_FINALIZER.into());
    Ok(Some(
        json!({"metadata":{"uid":uid,"resourceVersion":rv,"finalizers":finalizers}}),
    ))
}
