use crate::postgres::PostgresJournal;
fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

impl PostgresJournal {
    pub async fn begin_runtime_retirement(
        &self,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::lock_runtime(&mut tx, revision, service).await?;
        sqlx::query("UPDATE runtime_lifecycle SET state = 'Retiring' WHERE runtime_revision = $1 AND service_name = $2 AND state = 'Active'")
            .bind(revision).bind(service).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn runtime_delete_ready(
        &self,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let state = Self::lock_runtime(&mut tx, revision, service).await?;
        anyhow::ensure!(state != "Active", "runtime retirement has not started");
        let blocked = Self::runtime_blocked_tx(&mut tx, revision, service).await?;
        tx.commit().await?;
        Ok(!blocked)
    }
}

impl PostgresJournal {
    pub async fn runtime_accepts_new_reference(
        &self,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<()> {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM runtime_lifecycle WHERE runtime_revision=$1 AND service_name=$2",
        )
        .bind(revision)
        .bind(service)
        .fetch_optional(&self.pool)
        .await?;
        anyhow::ensure!(
            state.as_deref().unwrap_or("Active") == "Active",
            "runtime is retiring or retired"
        );
        Ok(())
    }
    pub async fn reserve_runtime_admission(
        &self,
        reference: &crate::admission::AdmissionReference,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::require_runtime_active(&mut tx, &reference.revision, &reference.service).await?;
        let prior:Option<(String,String,String,String,String,serde_json::Value)>=sqlx::query_as("SELECT runtime_revision,service_name,object_kind,namespace,object_name,object_spec FROM runtime_admissions WHERE admission_uid=$1")
            .bind(reference.uid).fetch_optional(&mut *tx).await?;
        let expected = (
            reference.revision.clone(),
            reference.service.clone(),
            reference.kind.clone(),
            reference.namespace.clone(),
            reference.name.clone(),
            reference.spec.clone(),
        );
        if let Some(prior) = prior {
            anyhow::ensure!(prior == expected, "conflicting admission retry");
        } else {
            sqlx::query("INSERT INTO runtime_admissions (admission_uid,runtime_revision,service_name,object_kind,namespace,object_name,object_spec) VALUES ($1,$2,$3,$4,$5,$6,$7)")
                .bind(reference.uid).bind(&reference.revision).bind(&reference.service).bind(&reference.kind).bind(&reference.namespace).bind(&reference.name).bind(&reference.spec)
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl PostgresJournal {
    pub(crate) async fn check_admission_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        reference: &crate::admission::AdmissionReference,
    ) -> anyhow::Result<()> {
        let row:(String,String,String,String,String,serde_json::Value)=sqlx::query_as("SELECT runtime_revision,service_name,object_kind,namespace,object_name,object_spec FROM runtime_admissions WHERE admission_uid=$1")
            .bind(reference.uid).fetch_one(&mut **tx).await?;
        anyhow::ensure!(
            row == (
                reference.revision.clone(),
                reference.service.clone(),
                reference.kind.clone(),
                reference.namespace.clone(),
                reference.name.clone(),
                reference.spec.clone()
            ),
            "admission reservation does not match object"
        );
        Ok(())
    }
    pub async fn check_runtime_admission(
        &self,
        reference: &crate::admission::AdmissionReference,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let state = Self::lock_runtime(&mut tx, &reference.revision, &reference.service).await?;
        anyhow::ensure!(
            state == "Active" || state == "Retiring",
            "runtime deletion started"
        );
        Self::check_admission_tx(&mut tx, reference).await?;
        tx.commit().await?;
        Ok(())
    }
}

impl PostgresJournal {
    pub(crate) async fn observe_admission_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        uid: uuid::Uuid,
        object_uid: &str,
    ) -> anyhow::Result<()> {
        let count=sqlx::query("UPDATE runtime_admissions SET observed_uid=$2 WHERE admission_uid=$1 AND (observed_uid IS NULL OR observed_uid=$2)")
            .bind(uid).bind(object_uid).execute(&mut **tx).await?.rows_affected();
        anyhow::ensure!(
            count == 1,
            "admission already belongs to a different Kubernetes object"
        );
        Ok(())
    }
    pub async fn observe_agent_admission(
        &self,
        agent: &crate::api::WasmAgent,
        config: &crate::runtime_spin::SpinKubeConfig,
    ) -> anyhow::Result<()> {
        use kube::ResourceExt;
        if let Some(uid) = agent
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(crate::admission::ADMISSION_ANNOTATION))
        {
            let reference = crate::admission::agent_reference(
                uid.parse()?,
                &serde_json::to_value(agent)?,
                config,
            )?;
            let object_uid = agent
                .uid()
                .ok_or_else(|| anyhow::anyhow!("observed agent has no UID"))?;
            let mut tx = self.pool.begin().await?;
            let state =
                Self::lock_runtime(&mut tx, &reference.revision, &reference.service).await?;
            anyhow::ensure!(
                state == "Active" || state == "Retiring",
                "runtime deletion started"
            );
            Self::check_admission_tx(&mut tx, &reference).await?;
            Self::observe_admission_tx(&mut tx, reference.uid, &object_uid).await?;
            sqlx::query("UPDATE runtime_admissions SET source_released=false, source_generation=source_generation+1 WHERE admission_uid=$1")
                .bind(reference.uid).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        Ok(())
    }
}

pub const RUNTIME_FINALIZER: &str = "wasmagenthq.io/runtime-retirement";
impl PostgresJournal {
    pub async fn runtime_state(
        &self,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT state FROM runtime_lifecycle WHERE runtime_revision=$1 AND service_name=$2",
        )
        .bind(revision)
        .bind(service)
        .fetch_optional(&self.pool)
        .await?)
    }
}

pub async fn retire_runtime(
    client: kube::Client,
    journal: &PostgresJournal,
    config: &crate::runtime_spin::SpinKubeConfig,
    namespace: &str,
    service: &str,
    configuration: &str,
) -> anyhow::Result<()> {
    use kube::api::{
        ApiResource, DeleteParams, DynamicObject, GroupVersionKind, Patch, PatchParams,
        Preconditions, PropagationPolicy,
    };
    use kube::{Api, ResourceExt};
    use serde_json::json;
    anyhow::ensure!(
        !namespace.is_empty()
            && service.len() == 51
            && service.starts_with("wa-")
            && service[3..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "an exact revision-named runtime is required"
    );
    verify_live_admission(client.clone(), namespace, configuration).await?;
    let resource = ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("core.spinkube.dev", "v1alpha1", "SpinApp"),
        "spinapps",
    );
    let apps: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &resource);
    let mut object = apps.get_opt(service).await?;
    let revision = if let Some(object) = object.as_ref() {
        let value = serde_json::to_value(object)?;
        let revision = object
            .annotations()
            .get("wasmagenthq.io/runtime-revision")
            .ok_or_else(|| anyhow::anyhow!("runtime has no full revision"))?;
        let agent = object
            .annotations()
            .get("wasmagenthq.io/logical-agent")
            .ok_or_else(|| anyhow::anyhow!("runtime has no agent identity"))?;
        crate::runtime_spin::bound_runtime_policy(&value, agent, revision, service)?;
        anyhow::ensure!(
            object
                .labels()
                .get("app.kubernetes.io/managed-by")
                .is_some_and(|v| v == "wasmagenthq"),
            "runtime is not managed by WasmAgentHQ"
        );
        revision.clone()
    } else {
        let rows:Vec<(String,String)>=sqlx::query_as("SELECT runtime_revision,state FROM runtime_lifecycle WHERE service_name=$1 AND state IN ('Deleting','Retired')")
            .bind(service).fetch_all(&journal.pool).await?;
        anyhow::ensure!(
            rows.len() == 1,
            "missing runtime has no unique deletion tombstone"
        );
        rows[0].0.clone()
    };
    if let Some(observed) = object.as_ref() {
        let state = journal.runtime_state(&revision, service).await?;
        if state.as_deref() != Some("Deleting")
            && state.as_deref() != Some("Retired")
            && let Some(patch) = crate::runtime_spin::runtime_finalizer_patch(observed)?
        {
            object = Some(
                apps.patch(service, &PatchParams::default(), &Patch::Merge(patch))
                    .await?,
            );
        }
    }
    if let Some(object) = object.as_ref() {
        journal.observe_spin_admission(object).await?;
    }
    // Check before fencing so a known-current runtime is not needlessly paused.
    check_kubernetes_references(
        client.clone(),
        journal,
        config,
        namespace,
        &revision,
        service,
    )
    .await?;
    journal.begin_runtime_retirement(&revision, service).await?;
    let phase = journal.runtime_state(&revision, service).await?;
    let proof_object = if phase.as_deref() == Some("Retiring") {
        object.as_ref()
    } else {
        None
    };
    prove_live_admission(client.clone(), namespace, &revision, service, proof_object).await?;
    // The admission fence now prevents new references; prior in-flight admissions remain durable blockers.
    check_kubernetes_references(
        client.clone(),
        journal,
        config,
        namespace,
        &revision,
        service,
    )
    .await?;
    anyhow::ensure!(
        journal.runtime_delete_ready(&revision, service).await?,
        "runtime still has durable or admission references"
    );
    journal
        .authorize_runtime_deletion(&revision, service)
        .await?;
    if let Some(mut object) = object {
        let uid = object
            .uid()
            .ok_or_else(|| anyhow::anyhow!("runtime has no UID"))?;
        let rv = object
            .resource_version()
            .ok_or_else(|| anyhow::anyhow!("runtime has no resourceVersion"))?;
        let finalizers = object.metadata.finalizers.clone().unwrap_or_default();
        let retained: Vec<_> = finalizers
            .into_iter()
            .filter(|f| f != RUNTIME_FINALIZER)
            .collect();
        if object
            .metadata
            .finalizers
            .as_ref()
            .is_some_and(|f| f.iter().any(|v| v == RUNTIME_FINALIZER))
        {
            object = apps
                .patch(
                    service,
                    &PatchParams::default(),
                    &Patch::Merge(
                        json!({"metadata":{"uid":uid,"resourceVersion":rv,"finalizers":retained}}),
                    ),
                )
                .await?;
            anyhow::ensure!(
                object.uid().as_deref() == Some(uid.as_str()),
                "runtime UID changed during finalizer removal"
            );
        }
        let deletion = DeleteParams {
            preconditions: Some(Preconditions {
                uid: Some(uid),
                resource_version: object.resource_version(),
            }),
            propagation_policy: Some(PropagationPolicy::Foreground),
            ..Default::default()
        };
        apps.delete(service, &deletion).await?;
    }
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, namespace);
    tokio::time::timeout(std::time::Duration::from_secs(90), async {
        loop {
            let pod_list = pods
                .list(
                    &kube::api::ListParams::default()
                        .labels(&format!("core.spinkube.dev/app-name={service}")),
                )
                .await?;
            anyhow::ensure!(
                pod_list
                    .metadata
                    .continue_
                    .as_deref()
                    .unwrap_or("")
                    .is_empty(),
                "incomplete runtime Pod readback"
            );
            if apps.get_opt(service).await?.is_none() && pod_list.items.is_empty() {
                break;
            }
            // sdlc-keep-reason: Pace Pod deletion checks within the 90-second retirement timeout.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    journal
        .finish_runtime_retirement(&revision, service)
        .await?;
    Ok(())
}

impl PostgresJournal {
    async fn runtime_blocked_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<bool> {
        let blocked: bool = sqlx::query_scalar("SELECT EXISTS (
            SELECT 1 FROM tasks t JOIN policy_snapshots p ON p.id = t.policy_snapshot_id
            WHERE p.runtime_revision = $1 AND p.service_name = $2
              AND (t.phase NOT IN ('Completed','Failed','Cancelled')
                   OR EXISTS (SELECT 1 FROM leases l WHERE l.task_id = t.id)
                   OR EXISTS (SELECT 1 FROM operations o WHERE o.task_id = t.id AND o.status = 'Started')))
            OR EXISTS (SELECT 1 FROM runtime_admissions a WHERE a.runtime_revision = $1 AND a.service_name = $2 AND (a.observed_uid IS NULL OR (a.object_kind = 'WasmAgent' AND NOT a.source_released)))")
            .bind(revision).bind(service).fetch_one(&mut **tx).await?;
        if blocked {
            return Ok(true);
        }
        // Historical installations can have additional durable runtime references.
        let references: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT format('%I.%I', n.nspname, r.relname), a.attname::text, b.attname::text
             FROM pg_constraint c
             JOIN pg_class r ON r.oid = c.conrelid
             JOIN pg_namespace n ON n.oid = r.relnamespace
             JOIN pg_attribute a ON a.attrelid = r.oid AND a.attnum = c.conkey[1]
             JOIN pg_attribute b ON b.attrelid = r.oid AND b.attnum = c.conkey[2]
             WHERE c.contype = 'f' AND c.confrelid = 'runtime_lifecycle'::regclass
               AND c.conrelid <> 'runtime_admissions'::regclass
               AND cardinality(c.conkey) = 2 AND cardinality(c.confkey) = 2
               AND c.confkey = ARRAY[
                   (SELECT attnum FROM pg_attribute WHERE attrelid = c.confrelid AND attname = 'runtime_revision'),
                   (SELECT attnum FROM pg_attribute WHERE attrelid = c.confrelid AND attname = 'service_name')
               ]::smallint[]",
        )
        .fetch_all(&mut **tx)
        .await?;
        for (table, revision_column, service_column) in references {
            let query = format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE {} = $1 AND {} = $2)",
                quote_identifier(&revision_column),
                quote_identifier(&service_column),
            );
            if sqlx::query_scalar(&query)
                .bind(revision)
                .bind(service)
                .fetch_one(&mut **tx)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub async fn authorize_runtime_deletion(
        &self,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let state = Self::lock_runtime(&mut tx, revision, service).await?;
        anyhow::ensure!(state != "Active", "runtime retirement has not started");
        anyhow::ensure!(
            !Self::runtime_blocked_tx(&mut tx, revision, service).await?,
            "runtime still has durable or admission references"
        );
        sqlx::query("UPDATE runtime_lifecycle SET state='Deleting' WHERE runtime_revision=$1 AND service_name=$2 AND state='Retiring'")
            .bind(revision).bind(service).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn finish_runtime_retirement(&self, revision: &str, service: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let state = Self::lock_runtime(&mut tx, revision, service).await?;
        anyhow::ensure!(
            state == "Deleting" || state == "Retired",
            "runtime deletion has not started"
        );
        anyhow::ensure!(
            !Self::runtime_blocked_tx(&mut tx, revision, service).await?,
            "runtime regained a reference"
        );
        sqlx::query("UPDATE runtime_lifecycle SET state='Retired' WHERE runtime_revision=$1 AND service_name=$2")
            .bind(revision).bind(service).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn check_kubernetes_references(
    client: kube::Client,
    journal: &PostgresJournal,
    config: &crate::runtime_spin::SpinKubeConfig,
    namespace: &str,
    revision: &str,
    service: &str,
) -> anyhow::Result<()> {
    use kube::{Api, ResourceExt};
    // Snapshot only already-observed source references before the consistent Kubernetes list.
    // Late observers cannot join this candidate set; their durable source reference remains.
    let candidates = journal
        .observed_agent_references(namespace, revision, service)
        .await?;
    let agents: Api<crate::api::WasmAgent> = Api::namespaced(client.clone(), namespace);
    let sources = agents.list(&kube::api::ListParams::default()).await?;
    anyhow::ensure!(
        sources
            .metadata
            .continue_
            .as_deref()
            .unwrap_or("")
            .is_empty(),
        "incomplete WasmAgent reference read"
    );
    let mut present_uids = Vec::new();
    for agent in sources.items {
        present_uids.push(
            agent
                .uid()
                .ok_or_else(|| anyhow::anyhow!("WasmAgent has no UID"))?,
        );
        let desired =
            crate::runtime_spin::runtime_identity(&agent.name_any(), &agent.spec, config)?;
        let current = agent
            .status
            .as_ref()
            .and_then(|s| s.runtime_revision.as_deref());
        anyhow::ensure!(
            desired.revision != revision && current != Some(revision),
            "runtime remains a current or desired WasmAgent revision"
        );
    }
    let tasks: Api<crate::api::AgentTask> = Api::namespaced(client, namespace);
    let sources = tasks.list(&kube::api::ListParams::default()).await?;
    anyhow::ensure!(
        sources
            .metadata
            .continue_
            .as_deref()
            .unwrap_or("")
            .is_empty(),
        "incomplete AgentTask reference read"
    );
    for task in sources.items {
        if task.spec.agent_ref.runtime_revision.as_deref() == Some(revision)
            || task.spec.agent_ref.runtime_service_name.as_deref() == Some(service)
        {
            task.uid()
                .ok_or_else(|| anyhow::anyhow!("AgentTask has no UID"))?;
            let durable = journal
                .task_by_kubernetes_source(&task)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("runtime has an accepted but unjournaled AgentTask")
                })?;
            let bound = journal
                .runtime_identity_snapshot(durable.policy_snapshot_id)
                .await?;
            anyhow::ensure!(
                bound == (revision.to_owned(), service.to_owned()),
                "Kubernetes and durable runtime references disagree"
            );
            anyhow::ensure!(
                matches!(durable.phase.as_str(), "Completed" | "Failed" | "Cancelled"),
                "runtime has a nonterminal AgentTask"
            );
        }
    }
    // The immutable UID and observation generation bind releases to the pre-list snapshot.
    journal
        .release_absent_agent_references(namespace, revision, service, &candidates, &present_uids)
        .await?;
    Ok(())
}

pub fn verify_admission_configuration(
    value: &serde_json::Value,
    namespace: &str,
    name: &str,
    validating: bool,
) -> anyhow::Result<()> {
    use serde_json::json;
    anyhow::ensure!(
        value["metadata"]["name"] == name,
        "wrong admission configuration"
    );
    let webhooks = value["webhooks"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing admission webhooks"))?;
    anyhow::ensure!(
        webhooks.len() == 1 || (!validating && webhooks.len() == 2),
        "unexpected admission webhook count"
    );
    let webhook = &webhooks[0];
    let prefix = name
        .strip_suffix("-runtime-admission")
        .ok_or_else(|| anyhow::anyhow!("unexpected admission configuration name"))?;
    let service = if let Some(explicit_svc) = value["metadata"]["annotations"]
        .get("wasmagenthq.io/controller-service")
        .and_then(|v| v.as_str())
    {
        let expected_prefix = explicit_svc
            .strip_suffix("-controller")
            .ok_or_else(|| anyhow::anyhow!("unexpected controller service annotation"))?;
        anyhow::ensure!(
            prefix == format!("{expected_prefix}-{namespace}"),
            "namespaced admission configuration name does not match controller service"
        );
        explicit_svc.to_owned()
    } else {
        format!("{prefix}-controller")
    };
    anyhow::ensure!(
        webhook["failurePolicy"] == "Fail"
            && webhook["matchPolicy"] == "Equivalent"
            && webhook["sideEffects"] == "NoneOnDryRun"
            && webhook["admissionReviewVersions"] == json!(["v1"]),
        "admission is not fail closed"
    );
    anyhow::ensure!(
        webhook["timeoutSeconds"] == 10
            && webhook["matchConditions"]
                == json!([{"name":"managed-namespace","expression":format!("request.namespace == '{namespace}'")}]),
        "admission scope changed"
    );
    for field in ["objectSelector", "namespaceSelector"] {
        anyhow::ensure!(
            webhook[field].is_null() || webhook[field] == json!({}),
            "admission selectors can bypass protection"
        );
    }
    anyhow::ensure!(
        webhook["clientConfig"]["service"]
            == json!({"namespace":namespace,"name":service,"port":8443,"path":if validating{"/validate"}else{"/mutate"}})
            && webhook["clientConfig"]["url"].is_null(),
        "unexpected admission endpoint"
    );
    anyhow::ensure!(
        webhook["clientConfig"]["caBundle"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "admission TLS CA is unavailable"
    );
    let mut expected = vec![
        json!({"apiGroups":["agents.wasmagenthq.io"],"apiVersions":["v1alpha1"],"resources":["agenttasks","wasmagents"],"operations":["CREATE","UPDATE"],"scope":"Namespaced"}),
    ];
    expected.push(json!({"apiGroups":["core.spinkube.dev"],"apiVersions":["v1alpha1"],"resources":["spinapps"],"operations":if validating {vec!["CREATE","UPDATE","DELETE"]}else{vec!["CREATE"]},"scope":"Namespaced"}));
    anyhow::ensure!(
        webhook["rules"] == json!(expected),
        "admission rules changed or protection is incomplete"
    );
    if webhooks.len() == 2 {
        let pod = &webhooks[1];
        anyhow::ensure!(
            pod["name"] == "mutate-pods.runtime.wasmagenthq.io"
                && pod["failurePolicy"] == "Fail"
                && pod["matchPolicy"] == "Equivalent"
                && pod["sideEffects"] == "NoneOnDryRun"
                && pod["admissionReviewVersions"] == json!(["v1"])
                && pod["timeoutSeconds"] == 10
                && pod["matchConditions"] == webhook["matchConditions"]
                && (pod["namespaceSelector"].is_null() || pod["namespaceSelector"] == json!({}))
                && pod["objectSelector"]
                    == json!({"matchExpressions":[{"key":"core.spinkube.dev/app-name","operator":"Exists"}]})
                && pod["clientConfig"]["service"]
                    == json!({"namespace":namespace,"name":service,"port":8443,"path":"/mutate-pod"})
                && pod["clientConfig"]["url"].is_null()
                && pod["clientConfig"]["caBundle"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                && pod["rules"]
                    == json!([{"apiGroups":[""],"apiVersions":["v1"],"resources":["pods"],"operations":["CREATE"],"scope":"Namespaced"}]),
            "unexpected pod admission webhook"
        );
    }
    Ok(())
}
async fn verify_live_admission(
    client: kube::Client,
    namespace: &str,
    name: &str,
) -> anyhow::Result<()> {
    use kube::{
        Api,
        api::{ApiResource, DynamicObject, GroupVersionKind},
    };
    for (kind, plural, validating) in [
        (
            "MutatingWebhookConfiguration",
            "mutatingwebhookconfigurations",
            false,
        ),
        (
            "ValidatingWebhookConfiguration",
            "validatingwebhookconfigurations",
            true,
        ),
    ] {
        let resource = ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("admissionregistration.k8s.io", "v1", kind),
            plural,
        );
        let api: Api<DynamicObject> = Api::all_with(client.clone(), &resource);
        let object = api.get(name).await?;
        verify_admission_configuration(
            &serde_json::to_value(object)?,
            namespace,
            name,
            validating,
        )?;
    }
    Ok(())
}

pub fn retirement_command(args: &[String]) -> anyhow::Result<Option<&str>> {
    if args.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        args.len() == 2 && args[0] == "--retire-runtime",
        "usage: wasmagenthq-control-plane [--retire-runtime wa-<48 hex characters>]"
    );
    Ok(Some(&args[1]))
}

fn admission_denied(error: kube::Error, webhook: &str) -> anyhow::Result<()> {
    match error {
        kube::Error::Api(response)
            if response.code == 403
                && response
                    .message
                    .contains(&format!("admission webhook \"{webhook}\""))
                && response.message.contains("runtime admission refused") =>
        {
            Ok(())
        }
        error => Err(error.into()),
    }
}
async fn prove_live_admission(
    client: kube::Client,
    namespace: &str,
    revision: &str,
    service: &str,
    object: Option<&kube::api::DynamicObject>,
) -> anyhow::Result<()> {
    use kube::{
        Api,
        api::{ApiResource, DeleteParams, DynamicObject, GroupVersionKind, PostParams},
    };
    let name = format!("retirement-probe-{}", uuid::Uuid::new_v4());
    let mut task = crate::api::AgentTask::new(
        &name,
        crate::api::AgentTaskSpec {
            agent_ref: crate::api::AgentReference {
                name: "retirement-probe".into(),
                runtime_revision: Some(revision.into()),
                runtime_service_name: Some(service.into()),
            },
            objective: "dry-run retirement admission proof".into(),
            cancellation_requested: false,
        },
    );
    task.metadata.namespace = Some(namespace.into());
    let api: Api<crate::api::AgentTask> = Api::namespaced(client.clone(), namespace);
    match api
        .create(
            &PostParams {
                dry_run: true,
                ..Default::default()
            },
            &task,
        )
        .await
    {
        Ok(_) => anyhow::bail!("task admission accepted a retiring runtime"),
        Err(error) => admission_denied(error, "mutate.runtime.wasmagenthq.io")?,
    }
    if object.is_some() {
        let resource = ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("core.spinkube.dev", "v1alpha1", "SpinApp"),
            "spinapps",
        );
        let api: Api<DynamicObject> = Api::namespaced_with(client, namespace, &resource);
        match api
            .delete(
                service,
                &DeleteParams {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => anyhow::bail!("SpinApp deletion bypassed runtime admission"),
            Err(error) => admission_denied(error, "validate.runtime.wasmagenthq.io")?,
        }
    }
    Ok(())
}

impl PostgresJournal {
    pub async fn observe_spin_admission(
        &self,
        object: &kube::api::DynamicObject,
    ) -> anyhow::Result<()> {
        use kube::ResourceExt;
        if let Some(uid) = object
            .annotations()
            .get(crate::admission::ADMISSION_ANNOTATION)
        {
            let reference =
                crate::admission::spin_reference(uid.parse()?, &serde_json::to_value(object)?)?;
            let object_uid = object
                .uid()
                .ok_or_else(|| anyhow::anyhow!("SpinApp has no UID"))?;
            let mut tx = self.pool.begin().await?;
            Self::lock_runtime(&mut tx, &reference.revision, &reference.service).await?;
            Self::check_admission_tx(&mut tx, &reference).await?;
            Self::observe_admission_tx(&mut tx, reference.uid, &object_uid).await?;
            tx.commit().await?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ObservedAgentReference {
    pub admission_uid: uuid::Uuid,
    pub observed_uid: String,
    pub source_generation: i64,
}
impl PostgresJournal {
    pub async fn observed_agent_references(
        &self,
        namespace: &str,
        revision: &str,
        service: &str,
    ) -> anyhow::Result<Vec<ObservedAgentReference>> {
        Ok(sqlx::query_as("SELECT admission_uid,observed_uid,source_generation FROM runtime_admissions WHERE namespace=$1 AND runtime_revision=$2 AND service_name=$3 AND object_kind='WasmAgent' AND observed_uid IS NOT NULL AND NOT source_released")
            .bind(namespace).bind(revision).bind(service).fetch_all(&self.pool).await?)
    }
    pub async fn release_absent_agent_references(
        &self,
        namespace: &str,
        revision: &str,
        service: &str,
        candidates: &[ObservedAgentReference],
        present_uids: &[String],
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::lock_runtime(&mut tx, revision, service).await?;
        for candidate in candidates {
            if !present_uids.contains(&candidate.observed_uid) {
                sqlx::query("UPDATE runtime_admissions SET source_released=true WHERE admission_uid=$1 AND observed_uid=$2 AND source_generation=$3 AND namespace=$4 AND runtime_revision=$5 AND service_name=$6 AND object_kind='WasmAgent'")
                    .bind(candidate.admission_uid).bind(&candidate.observed_uid).bind(candidate.source_generation).bind(namespace).bind(revision).bind(service).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}
