use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode, header},
    routing::post,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, process::Command, sync::OnceLock};
use tempfile::TempDir;
use tower::ServiceExt;
use wasmagenthq_protocol::{Checkpoint, Invocation, InvocationOutcome};
use wasmagenthq_wasm_worker::{WorkerConfig, WorkerRuntime};

static BUILD_ONCE: OnceLock<PathBuf> = OnceLock::new();

fn build_wasip2_guests() -> PathBuf {
    BUILD_ONCE
        .get_or_init(|| {
            let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../agent-wit/Cargo.toml")
                .canonicalize()
                .expect("agent-wit Cargo.toml");
            let status = Command::new("cargo")
                .args([
                    "build",
                    "--locked",
                    "--manifest-path",
                    manifest.to_str().unwrap(),
                    "--workspace",
                    "--target",
                    "wasm32-wasip2",
                    "--release",
                ])
                .status()
                .expect("spawn cargo build for wasm32-wasip2 guests");
            assert!(status.success(), "wasm32-wasip2 guest build must succeed");
            let target_root = std::env::var_os("CARGO_TARGET_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| manifest.parent().unwrap().join("target"));
            target_root.join("wasm32-wasip2/release")
        })
        .clone()
}

fn prepare_catalog() -> (TempDir, std::collections::HashMap<String, String>) {
    let release_dir = build_wasip2_guests();
    let dir = TempDir::new().unwrap();
    let mut digests = std::collections::HashMap::new();
    for file in [
        "wasmagenthq_wit_normal_agent.wasm",
        "wasmagenthq_wit_cpu_loop.wasm",
        "wasmagenthq_wit_memory_bomb.wasm",
        "wasmagenthq_wit_runtime_trap.wasm",
        "wasmagenthq_wit_state_leak.wasm",
        "wasmagenthq_wit_host_probe.wasm",
    ] {
        let src = release_dir.join(file);
        let bytes = std::fs::read(&src).unwrap_or_else(|e| panic!("read {src:?}: {e}"));
        let digest = format!("{:x}", Sha256::digest(&bytes));
        std::fs::write(dir.path().join(file), &bytes).unwrap();
        digests.insert(file.to_owned(), digest);
    }
    (dir, digests)
}

async fn start_stub_gateway() -> String {
    let app = Router::new().route(
        "/v1/capabilities/model.invoke",
        post(|headers: axum::http::HeaderMap| async move {
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if auth != "Bearer cap-token-xyz" {
                return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"})));
            }
            (
                StatusCode::OK,
                Json(json!({"result": {"text": "wasm-stub-answer", "tokenEcho": "cap-token-xyz"}})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn registration_sha256_eviction_and_gateway_mediation() {
    let (catalog, digests) = prepare_catalog();
    let gateway_url = start_stub_gateway().await;
    let runtime = WorkerRuntime::new(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        catalog_dir: catalog.path().to_path_buf(),
        max_concurrency: 8,
        use_pooling_allocator: false,
        max_cached_components: 16,
        max_cache_bytes: 256 * 1024 * 1024,
        precompiled_cache_dir: None,
    })
    .unwrap();
    let app = runtime.clone().into_router();

    // Unauthenticated registration rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"agentId":"researcher","artifact":"wasmagenthq_wit_normal_agent.wasm","sha256":"{}"}}"#,
                    digests["wasmagenthq_wit_normal_agent.wasm"]
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Path traversal outside catalog rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"agentId":"bad-path","artifact":"../etc/passwd","sha256":"{}"}}"#,
                    digests["wasmagenthq_wit_normal_agent.wasm"]
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // SHA-256 mismatch rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"agentId":"bad-sha","artifact":"wasmagenthq_wit_normal_agent.wasm","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Register two logical agents sharing the same compiled component digest.
    for id in ["coordinator", "researcher"] {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/agents")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"agentId":"{id}","artifact":"wasmagenthq_wit_normal_agent.wasm","sha256":"{}"}}"#,
                        digests["wasmagenthq_wit_normal_agent.wasm"]
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    assert_eq!(runtime.registered_agent_count(), 2);
    assert_eq!(runtime.cached_component_count(), 1);

    // Researcher invokes Capability Gateway and redacts capability token from result.
    let res_inv = Invocation {
        task_id: "task-wasm-1".into(),
        agent_name: "researcher".into(),
        attempt: 1,
        objective: "call model via wit".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header(header::AUTHORIZATION, "Bearer cap-token-xyz")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&res_inv).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let outcome: InvocationOutcome = serde_json::from_value(body_json(resp).await).unwrap();
    match outcome {
        InvocationOutcome::Complete { result, .. } => {
            assert_eq!(result["text"], "wasm-stub-answer");
            assert_eq!(result["tokenEcho"], "[REDACTED]");
        }
        other => panic!("expected Complete, got {other:?}"),
    }

    // Deleting one agent keeps the shared compiled component cached; deleting the second evicts it.
    let resp = app
        .clone()
        .oneshot(
            Request::delete("/v1/agents/coordinator")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(runtime.cached_component_count(), 1);

    let resp = app
        .clone()
        .oneshot(
            Request::delete("/v1/agents/researcher")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(runtime.cached_component_count(), 0);
}

#[tokio::test]
async fn sandbox_isolation_survives_cpu_loop_memory_bomb_trap_state_leak_and_host_probe() {
    let (catalog, digests) = prepare_catalog();
    let gateway_url = start_stub_gateway().await;
    let runtime = WorkerRuntime::new(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        catalog_dir: catalog.path().to_path_buf(),
        max_concurrency: 8,
        use_pooling_allocator: false,
        max_cached_components: 16,
        max_cache_bytes: 256 * 1024 * 1024,
        precompiled_cache_dir: None,
    })
    .unwrap();
    let app = runtime.into_router();

    let registrations = [
        (
            "coordinator",
            "wasmagenthq_wit_normal_agent.wasm",
            32 * 1024 * 1024u64,
            5000u64,
        ),
        (
            "cpu-loop",
            "wasmagenthq_wit_cpu_loop.wasm",
            16 * 1024 * 1024,
            120,
        ),
        (
            "memory-bomb",
            "wasmagenthq_wit_memory_bomb.wasm",
            8 * 1024 * 1024,
            5000,
        ),
        (
            "runtime-trap",
            "wasmagenthq_wit_runtime_trap.wasm",
            16 * 1024 * 1024,
            5000,
        ),
        (
            "state-leak",
            "wasmagenthq_wit_state_leak.wasm",
            16 * 1024 * 1024,
            5000,
        ),
        (
            "host-probe",
            "wasmagenthq_wit_host_probe.wasm",
            16 * 1024 * 1024,
            5000,
        ),
    ];

    for (id, file, mem, timeout) in registrations {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/agents")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"agentId":"{id}","artifact":"{file}","sha256":"{}","memoryLimitBytes":{mem},"timeoutMs":{timeout}}}"#,
                        digests[file]
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "register {id}");
    }

    // 1. Infinite CPU loop is interrupted by epoch deadline; sibling coordinator succeeds.
    let cpu_fut = app.clone().oneshot(
        Request::post("/v1/invoke")
            .header("x-wasmagent-id", "cpu-loop")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"probe":"cpu"}"#))
            .unwrap(),
    );
    let coord_inv = Invocation {
        task_id: "sibling-1".into(),
        agent_name: "coordinator".into(),
        attempt: 1,
        objective: "must succeed".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let sibling_fut = app.clone().oneshot(
        Request::post("/v1/invoke")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&coord_inv).unwrap()))
            .unwrap(),
    );
    let (cpu_resp, sibling_resp) = tokio::join!(cpu_fut, sibling_fut);
    assert_eq!(cpu_resp.unwrap().status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(sibling_resp.unwrap().status(), StatusCode::OK);

    // 2. Memory bomb traps at StoreLimits while worker survives.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header("x-wasmagent-id", "memory-bomb")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"probe":"mem"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

    // 3. Explicit unreachable trap is contained.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header("x-wasmagent-id", "runtime-trap")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"probe":"trap"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

    // 4. Cross-invocation state does not persist across fresh Stores.
    for _ in 0..3 {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/invoke")
                    .header("x-wasmagent-id", "state-leak")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"probe":"state"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["previous"], 0);
        assert_eq!(body["current"], 1);
    }

    // 5. Unauthorized host access (fs, env, raw tcp, forged gateway capability) all fail.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header("x-wasmagent-id", "host-probe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"probe":"host"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["fsReadOk"], false);
    assert_eq!(body["envCount"], 0);
    assert_eq!(body["tcpConnectOk"], false);
    assert_ne!(body["gatewayStatus"], 200);
}

fn append_custom_section(wasm: &[u8], tag: &str) -> Vec<u8> {
    let mut out = wasm.to_vec();
    let name = b"wasmagenthq-variant";
    let payload = tag.as_bytes();
    let mut section = Vec::with_capacity(1 + name.len() + payload.len());
    section.push(name.len() as u8);
    section.extend_from_slice(name);
    section.extend_from_slice(payload);
    out.push(0x00); // custom section id
    let mut len = section.len();
    loop {
        let mut byte = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(&section);
    out
}

#[tokio::test]
async fn bounded_lru_cache_evicts_and_reloads_precompiled_cwasm_and_rejects_tamper() {
    let (catalog, _digests) = prepare_catalog();
    // Use the compact `state-leak` guest (~73 KiB) for 20 distinct digest-pinned artifacts so
    // unoptimized debug-mode Cranelift compilation finishes quickly while exercising real
    // bounded LRU eviction, `.cwasm` disk reload, and SHA-256 tamper rejection.
    let base_bytes = std::fs::read(catalog.path().join("wasmagenthq_wit_state_leak.wasm")).unwrap();
    let precompiled_dir = TempDir::new().unwrap();
    let gateway_url = start_stub_gateway().await;

    let mut variants = Vec::new();
    for idx in 0..20usize {
        let filename = format!("variant-{idx:02}.wasm");
        let bytes = append_custom_section(&base_bytes, &format!("v-{idx:02}"));
        let digest = format!("{:x}", Sha256::digest(&bytes));
        std::fs::write(catalog.path().join(&filename), &bytes).unwrap();
        variants.push((format!("agent-{idx:02}"), filename, digest));
    }

    let runtime = WorkerRuntime::new(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        catalog_dir: catalog.path().to_path_buf(),
        max_concurrency: 8,
        use_pooling_allocator: false,
        max_cached_components: 4,
        max_cache_bytes: 256 * 1024 * 1024,
        precompiled_cache_dir: Some(precompiled_dir.path().to_path_buf()),
    })
    .unwrap();
    let app = runtime.clone().into_router();

    for (agent_id, filename, digest) in &variants {
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/agents")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"agentId":"{agent_id}","artifact":"{filename}","sha256":"{digest}"}}"#,
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(
            runtime.cached_component_count() <= 4,
            "cache count {} exceeded bound 4",
            runtime.cached_component_count()
        );
    }

    assert_eq!(runtime.registered_agent_count(), 20);
    assert_eq!(runtime.cached_component_count(), 4);
    let stats_after_register = runtime.cache_stats();
    assert_eq!(stats_after_register.evictions, 16);
    assert_eq!(stats_after_register.compilations, 20);

    // Invoking the oldest evicted agent (`agent-00`) reloads its `.cwasm` from disk cleanly.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header("x-wasmagent-id", "agent-00")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"probe":"state"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["previous"], 0);
    assert_eq!(body["current"], 1);
    let stats_after_reload = runtime.cache_stats();
    assert_eq!(stats_after_reload.cached_components, 4);
    assert!(stats_after_reload.disk_reloads >= 1);

    // Tampering with an evicted catalog file (`agent-01`) must fail SHA-256 verification on reload.
    std::fs::write(catalog.path().join(&variants[1].1), b"tampered-bytes").unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/invoke")
                .header("x-wasmagent-id", "agent-01")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"probe":"state"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let err_body = body_json(resp).await;
    assert_eq!(err_body["errorCode"], "component_load_failed");

    // Healthz reports bounded cache stats.
    let resp = app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let hz = body_json(resp).await;
    assert_eq!(hz["maxCachedComponents"], 4);
    assert_eq!(hz["cachedComponents"], 4);

    // Prometheus /metrics exposes cache and agent telemetry.
    let resp = app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics_text.contains("wasmagenthq_worker_registered_agents 20"));
    assert!(metrics_text.contains("wasmagenthq_worker_cached_components 4"));
    assert!(metrics_text.contains("wasmagenthq_worker_cache_evictions_total 17"));
}

#[tokio::test]
async fn single_flight_compiles_once_and_byte_budget_evicts() {
    let (catalog, digests) = prepare_catalog();
    let gateway_url = start_stub_gateway().await;
    let runtime = WorkerRuntime::new(WorkerConfig {
        gateway_url,
        admin_token: "admin-secret".into(),
        catalog_dir: catalog.path().to_path_buf(),
        max_concurrency: 8,
        use_pooling_allocator: false,
        max_cached_components: 16,
        // Tight byte budget (~1 byte) forces byte-budget eviction whenever a second distinct
        // component is inserted, proving WORKER_MAX_CACHE_BYTES bounds memory independently of count.
        max_cache_bytes: 1,
        precompiled_cache_dir: None,
    })
    .unwrap();
    let app = runtime.clone().into_router();

    // 6 concurrent cold registrations for the exact same digest must compile exactly once.
    let mut handles = Vec::new();
    for idx in 0..6usize {
        let app_clone = app.clone();
        let digest = digests["wasmagenthq_wit_state_leak.wasm"].clone();
        handles.push(tokio::spawn(async move {
            app_clone
                .oneshot(
                    Request::post("/v1/agents")
                        .header(header::AUTHORIZATION, "Bearer admin-secret")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(format!(
                            r#"{{"agentId":"sf-{idx}","artifact":"wasmagenthq_wit_state_leak.wasm","sha256":"{digest}"}}"#,
                        )))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }));
    }
    for handle in handles {
        assert_eq!(handle.await.unwrap(), StatusCode::CREATED);
    }
    let stats = runtime.cache_stats();
    assert_eq!(stats.compilations, 1, "expected single-flight compilation");
    assert_eq!(stats.cached_components, 1);

    // Registering a second distinct component with max_cache_bytes=1 evicts the first.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/agents")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"agentId":"other","artifact":"wasmagenthq_wit_runtime_trap.wasm","sha256":"{}"}}"#,
                    digests["wasmagenthq_wit_runtime_trap.wasm"]
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let stats_after = runtime.cache_stats();
    assert_eq!(stats_after.cached_components, 1);
    assert_eq!(stats_after.evictions, 1);
}
