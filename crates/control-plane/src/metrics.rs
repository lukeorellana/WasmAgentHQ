use crate::api::validate_dns1123_label;
use axum::{Router, http::header, routing::get};
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicU64, Ordering};
use std::time::Instant;
use tower::ServiceExt;

const BOUNDS: [f64; 11] = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 60.0, 120.0];
const OUTCOMES: [&str; 3] = ["completed", "failed", "cancelled"];
const STATUSES: [&str; 5] = [
    "complete",
    "waiting",
    "failed",
    "cancelled",
    "transport_error",
];
const CAPABILITIES: [&str; 3] = ["model.invoke", "web.search", "unknown"];
const MAX_TRACKED_AGENT_SERIES: usize = 512;
const MAX_CONCURRENT_SCRAPES: usize = 8;
const REASONS: [&str; 6] = [
    "invalid_token",
    "lease_expired",
    "capability_not_granted",
    "stale_fence",
    "limit_exceeded",
    "kill_switch",
];

#[derive(Clone, Copy)]
pub enum TaskOutcome {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy)]
pub enum InvocationStatus {
    Complete,
    Waiting,
    Failed,
    Cancelled,
    TransportError,
}

impl From<&wasmagenthq_protocol::InvocationOutcome> for InvocationStatus {
    fn from(outcome: &wasmagenthq_protocol::InvocationOutcome) -> Self {
        use wasmagenthq_protocol::InvocationOutcome;
        match outcome {
            InvocationOutcome::Complete { .. } => Self::Complete,
            InvocationOutcome::Waiting { .. } => Self::Waiting,
            InvocationOutcome::Failed { .. } => Self::Failed,
            InvocationOutcome::Cancelled { .. } => Self::Cancelled,
        }
    }
}

#[derive(Clone, Copy)]
pub enum DenialReason {
    InvalidToken,
    LeaseExpired,
    CapabilityNotGranted,
    StaleFence,
    LimitExceeded,
    KillSwitch,
}

#[derive(Default)]
struct Histogram {
    buckets: [AtomicU64; 12],
    nanos: AtomicU64,
}

#[derive(Default)]
struct AgentMetrics {
    name: String,
    series_count: usize,
    tasks: [AtomicU64; 3],
    duration: [Histogram; 3],
    retries: AtomicU64,
    invocations: [AtomicU64; 5],
    next: AtomicPtr<AgentMetrics>,
}

pub struct ControlPlaneMetrics {
    running: AtomicI64,
    agents: AtomicPtr<AgentMetrics>,
    invalid: AgentMetrics,
    overflow: AgentMetrics,
    agent_series_overflow: AtomicU64,
    denied: [[AtomicU64; 6]; 3],
}

impl Default for ControlPlaneMetrics {
    fn default() -> Self {
        Self {
            running: AtomicI64::new(0),
            agents: AtomicPtr::new(std::ptr::null_mut()),
            invalid: AgentMetrics {
                name: "invalid".into(),
                ..Default::default()
            },
            overflow: AgentMetrics {
                name: "_overflow".into(),
                ..Default::default()
            },
            agent_series_overflow: AtomicU64::new(0),
            denied: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
        }
    }
}

impl Drop for ControlPlaneMetrics {
    fn drop(&mut self) {
        let mut ptr = *self.agents.get_mut();
        while !ptr.is_null() {
            // Nodes are published once and owned by the registry.
            let mut node = unsafe { Box::from_raw(ptr) };
            ptr = *node.next.get_mut();
        }
    }
}

impl ControlPlaneMetrics {
    fn agent(&self, name: &str) -> &AgentMetrics {
        if validate_dns1123_label(name).is_err() || name == "invalid" {
            return &self.invalid;
        }
        loop {
            let head = self.agents.load(Ordering::Acquire);
            let mut ptr = head;
            while !ptr.is_null() {
                // Published nodes remain alive until exclusive registry destruction.
                let agent = unsafe { &*ptr };
                if agent.name == name {
                    return agent;
                }
                ptr = agent.next.load(Ordering::Acquire);
            }
            // The immutable head count and the list it describes are published together.
            let series_count = if head.is_null() {
                0
            } else {
                unsafe { &*head }.series_count
            };
            if series_count >= MAX_TRACKED_AGENT_SERIES {
                self.agent_series_overflow.fetch_add(1, Ordering::Relaxed);
                return &self.overflow;
            }
            let candidate = Box::into_raw(Box::new(AgentMetrics {
                name: name.to_owned(),
                series_count: series_count + 1,
                next: AtomicPtr::new(head),
                ..Default::default()
            }));
            if self
                .agents
                .compare_exchange(head, candidate, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return unsafe { &*candidate };
            }
            // Another insertion won; retry the lookup to avoid duplicate names.
            unsafe { drop(Box::from_raw(candidate)) };
        }
    }

    pub fn attempt(&self, name: &str, fence: i64) -> ActiveAttemptGuard<'_> {
        let agent = self.agent(name);
        self.running.fetch_add(1, Ordering::Relaxed);
        if fence > 1 {
            agent.retries.fetch_add(1, Ordering::Relaxed);
        }
        ActiveAttemptGuard {
            metrics: self,
            agent,
            started: Instant::now(),
            outcome: Some(TaskOutcome::Failed),
        }
    }

    pub fn invocation(&self, name: &str, status: InvocationStatus) {
        self.agent(name).invocations[status as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub fn denial(&self, capability: &str, reason: DenialReason) {
        let capability = CAPABILITIES
            .iter()
            .position(|v| *v == capability)
            .unwrap_or(2);
        self.denied[capability][reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub fn render(&self) -> String {
        let mut output = String::new();
        let mut agents = vec![&self.invalid, &self.overflow];
        let mut ptr = self.agents.load(Ordering::Acquire);
        while !ptr.is_null() {
            let agent = unsafe { &*ptr };
            agents.push(agent);
            ptr = agent.next.load(Ordering::Acquire);
        }
        writeln!(output, "# HELP wasmagenthq_tasks_total Attempts by terminal outcome.\n# TYPE wasmagenthq_tasks_total counter").unwrap();
        for agent in &agents {
            for (i, outcome) in OUTCOMES.iter().enumerate() {
                writeln!(
                    output,
                    "wasmagenthq_tasks_total{{agent_name=\"{}\",outcome=\"{outcome}\"}} {}",
                    agent.name,
                    agent.tasks[i].load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        writeln!(output, "# HELP wasmagenthq_tasks_running Active claimed attempts.\n# TYPE wasmagenthq_tasks_running gauge").unwrap();
        writeln!(
            output,
            "wasmagenthq_tasks_running {}",
            self.running.load(Ordering::Relaxed)
        )
        .unwrap();
        writeln!(output, "# HELP wasmagenthq_metrics_agent_series_overflow_total Valid agent metric updates assigned to the overflow series.\n# TYPE wasmagenthq_metrics_agent_series_overflow_total counter").unwrap();
        writeln!(
            output,
            "wasmagenthq_metrics_agent_series_overflow_total {}",
            self.agent_series_overflow.load(Ordering::Relaxed)
        )
        .unwrap();
        writeln!(output, "# HELP wasmagenthq_task_duration_seconds Attempt duration in seconds.\n# TYPE wasmagenthq_task_duration_seconds histogram").unwrap();
        for agent in &agents {
            for (i, outcome) in OUTCOMES.iter().enumerate() {
                let labels = format!("agent_name=\"{}\",outcome=\"{outcome}\"", agent.name);
                let histogram = &agent.duration[i];
                let mut count = 0u64;
                for (j, bound) in BOUNDS.iter().enumerate() {
                    count += histogram.buckets[j].load(Ordering::Relaxed);
                    writeln!(
                        output,
                        "wasmagenthq_task_duration_seconds_bucket{{{labels},le=\"{bound}\"}} {count}"
                    )
                    .unwrap();
                }
                count += histogram.buckets[BOUNDS.len()].load(Ordering::Relaxed);
                writeln!(output, "wasmagenthq_task_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {count}\nwasmagenthq_task_duration_seconds_sum{{{labels}}} {}\nwasmagenthq_task_duration_seconds_count{{{labels}}} {count}", histogram.nanos.load(Ordering::Relaxed) as f64 / 1e9).unwrap();
            }
        }
        writeln!(output, "# HELP wasmagenthq_task_retries_total Claims with a retry fence.\n# TYPE wasmagenthq_task_retries_total counter").unwrap();
        for agent in &agents {
            writeln!(
                output,
                "wasmagenthq_task_retries_total{{agent_name=\"{}\"}} {}",
                agent.name,
                agent.retries.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        writeln!(output, "# HELP wasmagenthq_capability_denied_total Capability authorization denials.\n# TYPE wasmagenthq_capability_denied_total counter").unwrap();
        for (i, capability) in CAPABILITIES.iter().enumerate() {
            for (j, reason) in REASONS.iter().enumerate() {
                writeln!(output, "wasmagenthq_capability_denied_total{{capability=\"{capability}\",reason=\"{reason}\"}} {}", self.denied[i][j].load(Ordering::Relaxed)).unwrap();
            }
        }
        writeln!(output, "# HELP wasmagenthq_agent_invocations_total Agent dispatch outcomes.\n# TYPE wasmagenthq_agent_invocations_total counter").unwrap();
        for agent in &agents {
            for (i, status) in STATUSES.iter().enumerate() {
                writeln!(output, "wasmagenthq_agent_invocations_total{{agent_name=\"{}\",status=\"{status}\"}} {}", agent.name, agent.invocations[i].load(Ordering::Relaxed)).unwrap();
            }
        }
        output
    }
}

pub struct ActiveAttemptGuard<'a> {
    metrics: &'a ControlPlaneMetrics,
    agent: &'a AgentMetrics,
    started: Instant,
    outcome: Option<TaskOutcome>,
}

impl ActiveAttemptGuard<'_> {
    pub fn finish(&mut self, outcome: Option<TaskOutcome>) {
        self.outcome = outcome;
    }
}

impl Drop for ActiveAttemptGuard<'_> {
    fn drop(&mut self) {
        self.metrics.running.fetch_sub(1, Ordering::Relaxed);
        if let Some(outcome) = self.outcome {
            let i = outcome as usize;
            let elapsed = self.started.elapsed();
            self.agent.tasks[i].fetch_add(1, Ordering::Relaxed);
            let histogram = &self.agent.duration[i];
            let bucket = BOUNDS
                .iter()
                .position(|bound| elapsed.as_secs_f64() <= *bound)
                .unwrap_or(BOUNDS.len());
            histogram.nanos.fetch_add(
                elapsed.as_nanos().min(u64::MAX as u128) as u64,
                Ordering::Relaxed,
            );
            histogram.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub fn metrics_router(metrics: Arc<ControlPlaneMetrics>) -> Router {
    Router::new().route(
        "/metrics",
        get(move || {
            let metrics = metrics.clone();
            async move {
                (
                    [(
                        header::CONTENT_TYPE,
                        "text/plain; version=0.0.4; charset=utf-8",
                    )],
                    metrics.render(),
                )
            }
        }),
    )
}

pub async fn serve_metrics(
    listener: tokio::net::TcpListener,
    metrics: Arc<ControlPlaneMetrics>,
    max_connections: usize,
    connection_lifetime: std::time::Duration,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    serve_metrics_with_accept(
        || listener.accept(),
        metrics,
        max_connections,
        connection_lifetime,
        shutdown,
    )
    .await
}

async fn serve_metrics_with_accept<F, Fut>(
    mut accept: F,
    metrics: Arc<ControlPlaneMetrics>,
    max_connections: usize,
    connection_lifetime: std::time::Duration,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>>,
{
    let permits = Arc::new(tokio::sync::Semaphore::new(
        max_connections.min(MAX_CONCURRENT_SCRAPES),
    ));
    let mut connections = tokio::task::JoinSet::new();
    let app = metrics_router(metrics);
    tokio::pin!(shutdown);
    loop {
        while let Some(result) = connections.try_join_next() {
            if let Err(error) = result {
                tracing::warn!(%error, "metrics connection task failed");
            }
        }
        tokio::select! {
            _ = &mut shutdown => break,
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "metrics connection task failed");
                }
            }
            accepted = accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(%error, "metrics listener accept failed; retrying");
                        tokio::select! {
                            _ = &mut shutdown => break,
                            // sdlc-keep-reason: bounded accept error backoff to prevent tight FD-exhaustion spin without crashing control-plane
                            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                        }
                        continue;
                    }
                };
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    continue;
                };
                let app = app.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    let service = hyper::service::service_fn(move |request| {
                        app.clone().oneshot(request.map(axum::body::Body::new))
                    });
                    let connection = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
                    if let Ok(Err(error)) = tokio::time::timeout(connection_lifetime, connection).await {
                        tracing::debug!(%error, "metrics connection closed");
                    }
                });
            }
        }
    }
    connections.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn listener_retries_transient_accept_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = AtomicUsize::new(0);
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let server = async {
            serve_metrics_with_accept(
                || async {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        Err(std::io::Error::other("injected accept failure"))
                    } else {
                        listener.accept().await
                    }
                },
                Arc::default(),
                8,
                Duration::from_secs(2),
                async {
                    let _ = shutdown.await;
                },
            )
            .await
        };
        let client = async {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream
                .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(
                String::from_utf8(response)
                    .unwrap()
                    .starts_with("HTTP/1.1 200 OK")
            );
            assert!(calls.load(Ordering::Relaxed) >= 2);
            stop.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(server, client);
        result.unwrap();
    }
}
