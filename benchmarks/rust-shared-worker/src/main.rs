use std::env;
use wasmagenthq_rust_shared_worker::{DEFAULT_MAX_CONCURRENCY, WorkerConfig, build_router};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind_addr = env::var("WORKER_BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
    let gateway_url = env::var("GATEWAY_URL").unwrap_or_else(|_| {
        "http://capability-gateway.wasmagenthq.svc.cluster.local:8080".to_owned()
    });
    let admin_token = env::var("WORKER_ADMIN_TOKEN")
        .map_err(|_| anyhow::anyhow!("WORKER_ADMIN_TOKEN is required"))?;
    let max_concurrency = env::var("WORKER_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENCY);

    let app = build_router(WorkerConfig {
        gateway_url,
        admin_token,
        max_concurrency,
    })?;

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
