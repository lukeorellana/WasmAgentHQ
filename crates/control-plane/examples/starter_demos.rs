use anyhow::{Context, ensure};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration as StdDuration,
};
use uuid::Uuid;
use wasmagenthq_control_plane::{
    api::AgentLimits,
    app_api::{
        AgentSummary, AppApiState, AppTaskRuntime, BearerTokenAuthenticator, app_api_router,
    },
    gateway::{GatewayState, gateway_router},
    journal::NewTask,
    postgres::{PgClaim, PostgresJournal},
    providers::{OpenAiCompatibleModelProvider, ProviderSpendLimits},
    token::{TaskIdentity, TaskTokenSigner},
};
use wasmagenthq_protocol::{Checkpoint, Invocation, InvocationOutcome};

const QUESTION: &str = "What is WebAssembly?";

struct DemoRuntime;

#[async_trait]
impl AppTaskRuntime for DemoRuntime {
    async fn list_agents(&self) -> anyhow::Result<Vec<AgentSummary>> {
        Ok(["coordinator", "researcher"]
            .into_iter()
            .map(|name| AgentSummary {
                name: name.into(),
                ready: true,
                runtime_revision: Some("a".repeat(64)),
                runtime_service_name: Some(name.into()),
                image_digest: format!("example.invalid/{name}@sha256:{}", "b".repeat(64)),
                capabilities: if name == "coordinator" {
                    vec!["task.delegate".into()]
                } else {
                    vec!["web.search".into(), "model.invoke".into()]
                },
                limits: AgentLimits::default(),
                allowed_delegate_agents: if name == "coordinator" {
                    vec!["researcher".into()]
                } else {
                    vec![]
                },
            })
            .collect())
    }

    async fn ensure_task_crd(&self, _: Uuid, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn request_crd_cancellation(&self, _: Uuid) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Spin(Child);

impl Drop for Spin {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn signer() -> anyhow::Result<TaskTokenSigner> {
    let secret =
        std::env::var("WAHQ_DEMO_SIGNING_SECRET").context("demo signing secret required")?;
    Ok(TaskTokenSigner::new(
        secret.as_bytes(),
        "capability-gateway",
        Duration::minutes(5),
    ))
}

fn demo_limits() -> anyhow::Result<ProviderSpendLimits> {
    match std::env::var("WAHQ_DEMO_MODE").as_deref() {
        Ok("zero-key") => Ok(ProviderSpendLimits::default()),
        Ok("openai-compatible") => {
            let limits = ProviderSpendLimits::from_lookup(|key| std::env::var(key).ok())?;
            ensure!(
                limits.model_hourly_tokens.is_some(),
                "model hourly token limit required"
            );
            Ok(limits)
        }
        _ => anyhow::bail!("explicit demo mode required"),
    }
}

fn gateway_state(journal: PostgresJournal) -> anyhow::Result<GatewayState> {
    let gateway = GatewayState::new(signer()?, journal).with_spend_limits(demo_limits()?);
    match std::env::var("WAHQ_DEMO_MODE").as_deref() {
        Ok("zero-key") => Ok(gateway),
        Ok("openai-compatible") => {
            let endpoint = std::env::var("GENERAL_MODEL_ENDPOINT")?;
            let lower = endpoint.to_ascii_lowercase();
            ensure!(
                !lower.contains('%')
                    && !["aks", "azure", "shared-platform"]
                        .iter()
                        .any(|value| lower.contains(value)),
                "protected or invalid model endpoint"
            );
            let key = std::env::var("GENERAL_MODEL_API_KEY")?;
            let reasoning = std::env::var("GENERAL_MODEL_REASONING_MODEL")?;
            let fast = std::env::var("GENERAL_MODEL_FAST_MODEL")?;
            Ok(
                gateway.with_model_provider(Arc::new(OpenAiCompatibleModelProvider::new(
                    &endpoint, &key, &reasoning, &fast,
                )?)),
            )
        }
        _ => anyhow::bail!("explicit demo mode required"),
    }
}

async fn scoped_pool(url: &str, schema: &str) -> anyhow::Result<PgPool> {
    let schema = schema.to_owned();
    Ok(PgPoolOptions::new()
        .max_connections(8)
        .after_connect(move |conn, _| {
            let query = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(&query).execute(conn).await?;
                Ok(())
            })
        })
        .connect(url)
        .await?)
}

async fn server(router: axum::Router) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("demo server failed: {error}");
        }
    });
    Ok((format!("http://{address}"), task))
}

async fn spin(
    directory: &Path,
    name: &str,
    artifact: &Path,
    gateway: &str,
    allowed: &str,
    http: &reqwest::Client,
) -> anyhow::Result<(Spin, String)> {
    let socket = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = socket.local_addr()?;
    drop(socket);
    let manifest = directory.join(format!("{name}.toml"));
    let log_path = directory.join(format!("{name}.log"));
    let artifact = serde_json::to_string(artifact.to_str().context("non-UTF8 artifact path")?)?;
    let gateway = serde_json::to_string(gateway)?;
    let allowed = serde_json::to_string(allowed)?;
    let mut manifest_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&manifest)?;
    write!(
        manifest_file,
        "spin_manifest_version = 2\n[application]\nname = \"demo-{name}\"\nversion = \"0.1.0\"\n\
             [variables]\ngateway_url = {{ default = {gateway} }}\n\
             [[trigger.http]]\nroute = \"/...\"\ncomponent = \"agent\"\n\
             [component.agent]\nsource = {artifact}\nallowed_outbound_hosts = [{allowed}]\n\
             [component.agent.variables]\ngateway_url = \"{{{{ gateway_url }}}}\"\n"
    )?;
    let log_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&log_path)?;
    let process = Spin(
        Command::new("spin")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", directory)
            .args(["up", "--from"])
            .arg(manifest)
            .args(["--state-dir", "", "--listen"])
            .arg(address.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .context("start Spin")?,
    );
    let base = format!("http://{address}");
    for _ in 0..600 {
        if http
            .get(format!("{base}/healthz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            return Ok((process, base));
        }
        // sdlc-keep-reason: bounded poll interval waiting for local Spin server readiness and task completion in demo harness
        tokio::time::sleep(StdDuration::from_millis(100)).await;
    }
    let detail = std::fs::read_to_string(log_path)?;
    anyhow::bail!("Spin agent did not become ready: {detail}")
}

fn task(key: &str, agent: &str, objective: &str, capabilities: Vec<String>) -> NewTask {
    NewTask {
        idempotency_key: key.into(),
        agent_name: agent.into(),
        image_digest: format!("example.invalid/{agent}@sha256:{}", "b".repeat(64)),
        objective: objective.into(),
        capabilities,
        parent_id: None,
        runtime_revision: "a".repeat(64),
        runtime_service_name: agent.into(),
    }
}

async fn token(journal: &PostgresJournal, claim: &PgClaim) -> anyhow::Result<String> {
    Ok(signer()?.issue(
        &TaskIdentity {
            task_uid: claim.task.id.to_string(),
            agent_name: claim.task.agent_name.clone(),
            image_digest: claim.task.image_digest.clone(),
            attempt_fence: claim.fence,
            capabilities: journal
                .capability_snapshot(claim.task.policy_snapshot_id)
                .await?,
        },
        Utc::now(),
    )?)
}

async fn invoke(
    http: &reqwest::Client,
    base: &str,
    journal: &PostgresJournal,
    claim: &PgClaim,
) -> anyhow::Result<InvocationOutcome> {
    let (checkpoint, child_result) = journal.resume_context(claim.task.id).await?;
    let invocation = Invocation {
        task_id: claim.task.id.to_string(),
        agent_name: claim.task.agent_name.clone(),
        attempt: claim.fence,
        objective: wasmagenthq_control_plane::app_api::resolve_research_objective(
            journal,
            claim.task.id,
            &claim.task.objective,
        )
        .await?,
        checkpoint: checkpoint
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default(),
        child_result,
    };
    Ok(http
        .post(format!("{base}/v1/invoke"))
        .bearer_auth(token(journal, claim).await?)
        .json(&invocation)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn drive(
    journal: &PostgresJournal,
    claim: &PgClaim,
    outcome: InvocationOutcome,
) -> anyhow::Result<()> {
    match outcome {
        InvocationOutcome::Waiting {
            checkpoint,
            delegation,
        } => {
            let mut child = task(
                &delegation.idempotency_key,
                &delegation.agent_name,
                &delegation.objective,
                vec!["web.search".into(), "model.invoke".into()],
            );
            child.parent_id = Some(claim.task.id);
            journal
                .delegate(
                    claim.task.id,
                    claim.fence,
                    &delegation.idempotency_key,
                    &child,
                    &child.runtime_service_name,
                    &serde_json::to_value(checkpoint)?,
                    &[],
                    &serde_json::to_value(AgentLimits::default())?,
                )
                .await?;
        }
        InvocationOutcome::Complete { checkpoint, result } => {
            journal
                .checkpoint(
                    claim.task.id,
                    claim.fence,
                    &format!("checkpoint:{}", checkpoint.revision),
                    &serde_json::to_value(&checkpoint)?,
                )
                .await?;
            journal
                .commit_result(
                    claim.task.id,
                    claim.fence,
                    &format!("result:{}", claim.fence),
                    &result,
                )
                .await?;
        }
        InvocationOutcome::Failed { error_code, .. } => anyhow::bail!("agent failed: {error_code}"),
        InvocationOutcome::Cancelled { .. } => anyhow::bail!("agent cancelled"),
    }
    Ok(())
}

async fn claim(journal: &PostgresJournal) -> anyhow::Result<PgClaim> {
    for _ in 0..100 {
        if let Some(claim) = journal.claim("zero-key-demo", 60).await? {
            return Ok(claim);
        }
        // sdlc-keep-reason: bounded poll interval waiting for local Spin server readiness and task completion in demo harness
        tokio::time::sleep(StdDuration::from_millis(100)).await;
    }
    anyhow::bail!("no demo task became available")
}

async fn research_demo(
    journal: &PostgresJournal,
    http: &reqwest::Client,
    app: &str,
    app_token: &str,
    coordinator: &str,
    researcher: &str,
) -> anyhow::Result<Value> {
    let mut consumer = Command::new("node")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(["examples/consumer-ts/dist/index.js", QUESTION])
        .env("WASMAGENTHQ_URL", app)
        .env("WASMAGENTHQ_APP_TOKEN", app_token)
        .env("WASMAGENTHQ_IDEMPOTENCY_KEY", Uuid::new_v4().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let run = async {
        for expected in ["coordinator", "researcher", "coordinator"] {
            let claim = claim(journal).await?;
            ensure!(
                claim.task.agent_name == expected,
                "unexpected task sequence"
            );
            let agent = if expected == "coordinator" {
                coordinator
            } else {
                researcher
            };
            let outcome = invoke(http, agent, journal, &claim).await?;
            drive(journal, &claim, outcome).await?;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if run.is_err() {
        let _ = consumer.kill();
        let _ = consumer.wait();
    }
    run?;
    let output = tokio::task::spawn_blocking(move || consumer.wait_with_output()).await??;
    ensure!(output.status.success(), "consumer failed");
    let value: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        value["answer"].as_str().is_some_and(|v| !v.is_empty()),
        "answer missing"
    );
    ensure!(
        value["citations"].as_array().is_some_and(|v| !v.is_empty()),
        "citations missing"
    );
    ensure!(
        value["citations"][0]["title"] == "WebAssembly overview",
        "question was not passed through delegation"
    );
    Ok(value)
}

async fn denial_demo(
    directory: &Path,
    artifact: &Path,
    journal: &PostgresJournal,
    http: &reqwest::Client,
    gateway: &str,
    researcher: &str,
) -> anyhow::Result<(u16, bool)> {
    let definition = task(
        &Uuid::new_v4().to_string(),
        "researcher",
        QUESTION,
        vec!["model.invoke".into()],
    );
    journal
        .submit(
            &definition,
            "researcher",
            &[],
            &serde_json::to_value(AgentLimits::default())?,
        )
        .await?;
    let denied_claim = claim(journal).await?;
    let token = token(journal, &denied_claim).await?;
    let status = http
        .post(format!("{gateway}/v1/capabilities/web.search"))
        .bearer_auth(&token)
        .json(&json!({"query": QUESTION}))
        .send()
        .await?
        .status()
        .as_u16();
    ensure!(status == 403, "capability denial not enforced");
    let result = invoke(http, researcher, journal, &denied_claim).await?;
    ensure!(
        matches!(result, InvocationOutcome::Failed { error_code, .. } if error_code == "capability_denied"),
        "agent did not propagate denial"
    );
    journal
        .mark_failed(
            denied_claim.task.id,
            denied_claim.fence,
            "capability denied",
        )
        .await?;

    let trap = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let blocked = format!("http://{}", trap.local_addr()?);
    let (_spin, probe) = spin(directory, "egress", artifact, &blocked, gateway, http).await?;
    let definition = task(
        &Uuid::new_v4().to_string(),
        "researcher",
        QUESTION,
        vec!["web.search".into(), "model.invoke".into()],
    );
    journal
        .submit(
            &definition,
            "researcher",
            &[],
            &serde_json::to_value(AgentLimits::default())?,
        )
        .await?;
    let claim = claim(journal).await?;
    let result = invoke(http, &probe, journal, &claim).await?;
    ensure!(
        matches!(result, InvocationOutcome::Failed { error_code, .. } if error_code == "capability_gateway_error"),
        "egress attempt did not fail"
    );
    let blocked = tokio::time::timeout(StdDuration::from_millis(250), trap.accept())
        .await
        .is_err();
    ensure!(blocked, "direct egress reached the disallowed listener");
    journal
        .mark_failed(claim.task.id, claim.fence, "direct egress blocked")
        .await?;
    Ok((status, blocked))
}

async fn recovery_demo(
    url: &str,
    schema: &str,
    pool: &PgPool,
    journal: &PostgresJournal,
    http: &reqwest::Client,
    gateway: &str,
    spin_files: (&Path, &Path),
) -> anyhow::Result<i64> {
    let definition = task(
        &Uuid::new_v4().to_string(),
        "researcher",
        QUESTION,
        vec!["web.search".into(), "model.invoke".into()],
    );
    let task = journal
        .submit(
            &definition,
            "researcher",
            &[],
            &serde_json::to_value(AgentLimits::default())?,
        )
        .await?;
    let claim = claim(journal).await?;
    ensure!(claim.task.id == task.id, "unexpected recovery task");
    let token = token(journal, &claim).await?;
    let body = json!({"query":QUESTION, "idempotencyKey":format!("{}:web.search:research", task.id), "maxResults":5});
    let first: Value = http
        .post(format!("{gateway}/v1/capabilities/web.search"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let checkpoint = Checkpoint {
        revision: 1,
        schema_version: "v1".into(),
        state: json!({"phase":"searched"}),
    };
    journal
        .checkpoint(
            task.id,
            claim.fence,
            "recovery-checkpoint",
            &serde_json::to_value(&checkpoint)?,
        )
        .await?;

    let fresh_pool = scoped_pool(url, schema).await?;
    let fresh = PostgresJournal::new(fresh_pool.clone()).with_spend_limits(demo_limits()?);
    let (saved, _) = fresh.resume_context(task.id).await?;
    ensure!(
        saved == Some(serde_json::to_value(checkpoint)?),
        "checkpoint not persisted"
    );
    let (fresh_gateway, server) = server(gateway_router(gateway_state(fresh.clone())?)).await?;
    let replay: Value = http
        .post(format!("{fresh_gateway}/v1/capabilities/web.search"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(first == replay, "journal replay changed the search result");
    let (_spin, fresh_researcher) = spin(
        spin_files.0,
        "recovery",
        spin_files.1,
        &fresh_gateway,
        &fresh_gateway,
        http,
    )
    .await?;
    let outcome = invoke(http, &fresh_researcher, &fresh, &claim).await?;
    drive(&fresh, &claim, outcome).await?;
    let operations: i64 = sqlx::query_scalar("SELECT count(*) FROM operations WHERE task_id=$1")
        .bind(task.id)
        .fetch_one(pool)
        .await?;
    let results: i64 = sqlx::query_scalar("SELECT count(*) FROM results WHERE task_id=$1")
        .bind(task.id)
        .fetch_one(pool)
        .await?;
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM attempts WHERE task_id=$1")
        .bind(task.id)
        .fetch_one(pool)
        .await?;
    ensure!(
        operations == 2 && results == 1 && attempts == 1,
        "recovery duplicated attempts, operations or results"
    );
    server.abort();
    fresh_pool.close().await;
    Ok(operations)
}

async fn run(url: &str, schema: &str, pool: PgPool) -> anyhow::Result<Value> {
    let journal = PostgresJournal::new(pool.clone()).with_spend_limits(demo_limits()?);
    journal.migrate().await?;
    journal.sync_provider_policy().await?;
    let app_token =
        std::env::var("WAHQ_DEMO_APP_TOKEN").context("demo application token required")?;
    let authenticator = BearerTokenAuthenticator::from_json(
        &json!([
            {"appId":"demo", "allowedAgents":["coordinator","researcher"], "currentToken":app_token}
        ])
        .to_string(),
    )?;
    let app = app_api_router(AppApiState {
        journal: journal.clone(),
        authenticator,
        runtime: Arc::new(DemoRuntime),
    })
    .merge(gateway_router(gateway_state(journal.clone())?));
    let (gateway, server) = server(app).await?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(StdDuration::from_secs(10))
        .build()?;
    let target =
        PathBuf::from(std::env::var("CARGO_TARGET_DIR").context("CARGO_TARGET_DIR required")?);
    let artifacts = target.join("wasm32-wasip1/release");
    let directory =
        PathBuf::from(std::env::var("WAHQ_DEMO_TEMP").context("WAHQ_DEMO_TEMP required")?);
    let agent = artifacts
        .join("wasmagenthq_agent.wasm")
        .canonicalize()
        .context("coordinator component required")?;
    let starter = artifacts
        .join("wasmagenthq_researcher_starter.wasm")
        .canonicalize()
        .context("Rust researcher component required")?;
    let typescript_starter = PathBuf::from("examples/researcher-ts/dist/researcher.wasm")
        .canonicalize()
        .context("TypeScript researcher component required")?;
    let (_coordinator_process, coordinator) =
        spin(&directory, "coordinator", &agent, &gateway, &gateway, &http).await?;
    let (_researcher_process, researcher) = spin(
        &directory,
        "researcher",
        &starter,
        &gateway,
        &gateway,
        &http,
    )
    .await?;
    let research = research_demo(
        &journal,
        &http,
        &gateway,
        &app_token,
        &coordinator,
        &researcher,
    )
    .await?;
    let (_typescript_process, typescript_researcher) = spin(
        &directory,
        "researcher-ts",
        &typescript_starter,
        &gateway,
        &gateway,
        &http,
    )
    .await?;
    let typescript_research = research_demo(
        &journal,
        &http,
        &gateway,
        &app_token,
        &coordinator,
        &typescript_researcher,
    )
    .await?;
    let (denied, blocked) =
        denial_demo(&directory, &starter, &journal, &http, &gateway, &researcher).await?;
    let operations = recovery_demo(
        url,
        schema,
        &pool,
        &journal,
        &http,
        &gateway,
        (&directory, &starter),
    )
    .await?;
    server.abort();
    Ok(
        json!({"research":research, "typescriptResearch":typescript_research, "deniedCapabilityStatus":denied,
        "directEgressBlocked":blocked, "recoveryOperationCount":operations}),
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("TEST_DATABASE_URL").context("TEST_DATABASE_URL required")?;
    let parsed = reqwest::Url::parse(&url)?;
    ensure!(
        parsed.scheme() == "postgresql" || parsed.scheme() == "postgres",
        "PostgreSQL URL required"
    );
    ensure!(
        parsed.host_str() == Some("127.0.0.1")
            && parsed.username() == "wasmagenthq_ci"
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "credential-free local test database URL required"
    );
    ensure!(
        (parsed.port() == Some(55432) && parsed.path() == "/wahq_v01_t6")
            || (parsed.port() == Some(5432) && parsed.path() == "/wasmagenthq_ci"),
        "configured dedicated test database required"
    );
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("wahq_demo_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let result = match scoped_pool(&url, &schema).await {
        Ok(pool) => {
            let result = run(&url, &schema, pool.clone()).await;
            pool.close().await;
            result
        }
        Err(error) => Err(error),
    };
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await?;
    admin.close().await;
    println!("{}", serde_json::to_string(&result?)?);
    Ok(())
}
