use std::{env, path::PathBuf};
use wasmagenthq_wasm_worker::{
    DEFAULT_MAX_CACHE_BYTES, DEFAULT_MAX_CACHED_COMPONENTS, DEFAULT_MAX_CONCURRENCY, WorkerConfig,
    WorkerRuntime,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind_addr = env::var("WORKER_BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
    let gateway_url = env::var("GATEWAY_URL").unwrap_or_else(|_| {
        "http://capability-gateway.wasmagenthq.svc.cluster.local:8080".to_owned()
    });
    let admin_token = env::var("WORKER_ADMIN_TOKEN")
        .map_err(|_| anyhow::anyhow!("WORKER_ADMIN_TOKEN is required"))?;
    let catalog_dir = PathBuf::from(
        env::var("WORKER_CATALOG_DIR")
            .unwrap_or_else(|_| "/var/lib/wasmagenthq/catalog".to_owned()),
    );
    let max_concurrency = env::var("WORKER_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENCY);
    let use_pooling_allocator = env::var("WORKER_POOLING_ALLOCATOR")
        .ok()
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let max_cached_components = env::var("WORKER_MAX_CACHED_COMPONENTS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_CACHED_COMPONENTS);
    let max_cache_bytes = env::var("WORKER_MAX_CACHE_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_CACHE_BYTES);
    let precompiled_cache_dir = env::var("WORKER_PRECOMPILED_CACHE_DIR")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let runtime = WorkerRuntime::new(WorkerConfig {
        gateway_url,
        admin_token,
        catalog_dir,
        max_concurrency,
        use_pooling_allocator,
        max_cached_components,
        max_cache_bytes,
        precompiled_cache_dir,
    })?;

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    axum::serve(listener, runtime.into_router()).await?;
    Ok(())
}
