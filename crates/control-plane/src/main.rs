use anyhow::Context;
use chrono::Duration;
use sqlx::postgres::PgPoolOptions;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use wasmagenthq_control_plane::app_api::{
    AppApiState, AppAuthenticator, KubernetesAppTaskRuntime, app_api_router,
};
use wasmagenthq_control_plane::controller::{controller_namespace, run_controllers};
use wasmagenthq_control_plane::gateway::{GatewayState, gateway_router};
use wasmagenthq_control_plane::metrics::{ControlPlaneMetrics, serve_metrics};
use wasmagenthq_control_plane::postgres::PostgresJournal;
use wasmagenthq_control_plane::runtime_spin::SpinKubeConfig;
use wasmagenthq_control_plane::scheduler::{SharedWorkerDispatchConfig, Worker};
use wasmagenthq_control_plane::token::TaskTokenSigner;

struct ListenerAddresses {
    gateway: SocketAddr,
    admission: Option<SocketAddr>,
}

fn ips_overlap(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
        (IpAddr::V6(a), IpAddr::V6(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
        (IpAddr::V4(v4), IpAddr::V6(v6)) | (IpAddr::V6(v6), IpAddr::V4(v4)) => {
            v6.is_unspecified()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped == v4 || v4.is_unspecified())
        }
    }
}

fn listener_addresses(gateway: &str, admission: Option<&str>) -> anyhow::Result<ListenerAddresses> {
    let gateway: SocketAddr = gateway.parse().context("invalid BIND_ADDR")?;
    let admission: Option<SocketAddr> = admission
        .map(|address| {
            address
                .parse()
                .context("invalid runtime admission bind address")
        })
        .transpose()?;
    let listeners = [("gateway", Some(gateway)), ("admission", admission)];
    for (index, (name, address)) in listeners.iter().enumerate() {
        if let Some(address) = address {
            for (other_name, other) in &listeners[index + 1..] {
                if other.is_some_and(|other| {
                    other.port() == address.port() && ips_overlap(other.ip(), address.ip())
                }) {
                    anyhow::bail!(
                        "listener port collision: {name} and {other_name} use port {}",
                        address.port()
                    );
                }
            }
        }
    }
    Ok(ListenerAddresses { gateway, admission })
}

fn metrics_listener_address(
    addresses: &ListenerAddresses,
    metrics: Option<&str>,
) -> anyhow::Result<Option<SocketAddr>> {
    let Some(metrics) = metrics else {
        return Ok(None);
    };
    let metrics: SocketAddr = metrics.parse().context("invalid METRICS_BIND_ADDR")?;
    for (name, address) in [
        ("gateway", Some(addresses.gateway)),
        ("admission", addresses.admission),
    ] {
        if address.is_some_and(|address| {
            address.port() == metrics.port() && ips_overlap(address.ip(), metrics.ip())
        }) {
            anyhow::bail!(
                "listener port collision: {name} and metrics use port {}",
                metrics.port()
            );
        }
    }
    Ok(Some(metrics))
}

fn app_api_listener_address(
    addresses: &ListenerAddresses,
    metrics: Option<SocketAddr>,
    app_api: Option<&str>,
) -> anyhow::Result<Option<SocketAddr>> {
    let Some(app_api) = app_api else {
        return Ok(None);
    };
    let app_api: SocketAddr = app_api.parse().context("invalid APP_API_BIND_ADDR")?;
    for (name, address) in [
        ("gateway", Some(addresses.gateway)),
        ("admission", addresses.admission),
        ("metrics", metrics),
    ] {
        if address.is_some_and(|address| {
            address.port() == app_api.port() && ips_overlap(address.ip(), app_api.ip())
        }) {
            anyhow::bail!(
                "listener port collision: {name} and application API use port {}",
                app_api.port()
            );
        }
    }
    Ok(Some(app_api))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wasmagenthq_control_plane=info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let retirement = wasmagenthq_control_plane::retirement::retirement_command(&args)?;
    let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL is required")?;
    let token_secret =
        std::env::var("TASK_TOKEN_SECRET").context("TASK_TOKEN_SECRET is required")?;
    if token_secret.len() < 32 {
        anyhow::bail!("TASK_TOKEN_SECRET must contain at least 32 bytes");
    }
    let addresses = if retirement.is_none() {
        let addresses = listener_addresses(
            &std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into()),
            std::env::var("RUNTIME_ADMISSION_BIND_ADDR").ok().as_deref(),
        )?;
        let metrics_enabled = match std::env::var("METRICS_ENABLED").as_deref() {
            Ok("true") => true,
            Ok("false") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("METRICS_ENABLED must be true or false"),
        };
        let metrics_bind = if metrics_enabled {
            match std::env::var("METRICS_BIND_ADDR") {
                Ok(value) => value,
                Err(std::env::VarError::NotPresent) => "127.0.0.1:9090".into(),
                Err(error) => return Err(error).context("invalid METRICS_BIND_ADDR"),
            }
        } else {
            String::new()
        };
        let metrics_address =
            metrics_listener_address(&addresses, metrics_enabled.then_some(metrics_bind.as_str()))?;
        let app_api_enabled = match std::env::var("APP_API_ENABLED").as_deref() {
            Ok("true") => true,
            Ok("false") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("APP_API_ENABLED must be true or false"),
        };
        let app_api_bind = if app_api_enabled {
            Some(
                std::env::var("APP_API_BIND_ADDR")
                    .or_else(|error| match error {
                        std::env::VarError::NotPresent => Ok("0.0.0.0:8090".into()),
                        error => Err(error),
                    })
                    .context("invalid APP_API_BIND_ADDR")?,
            )
        } else {
            None
        };
        let app_api_address =
            app_api_listener_address(&addresses, metrics_address, app_api_bind.as_deref())?;
        let authenticator = if app_api_enabled {
            let optional = |name| match std::env::var(name) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(error) => Err(anyhow::Error::new(error).context(format!("invalid {name}"))),
            };
            let callers = optional("APP_API_CALLERS_JSON")?;
            let oidc = optional("APP_API_OIDC_CONFIG_JSON")?;
            Some(
                AppAuthenticator::from_configs(callers.as_deref(), oidc.as_deref())
                    .context("invalid application API authentication")?,
            )
        } else {
            None
        };
        Some((addresses, metrics_address, app_api_address, authenticator))
    } else {
        None
    };
    let namespace = std::env::var("AGENT_NAMESPACE").unwrap_or_else(|_| "default".into());
    let namespace = controller_namespace(&namespace)
        .map_err(anyhow::Error::msg)?
        .to_owned();
    let runtime_config = SpinKubeConfig {
        service_account_name: std::env::var("AGENT_SERVICE_ACCOUNT")
            .context("AGENT_SERVICE_ACCOUNT is required")?
            .trim()
            .to_owned(),
        image_pull_secret: std::env::var("AGENT_IMAGE_PULL_SECRET")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        gateway_url: std::env::var("CAPABILITY_GATEWAY_URL")
            .context("CAPABILITY_GATEWAY_URL is required")?
            .trim()
            .to_owned(),
    };
    anyhow::ensure!(
        !runtime_config.service_account_name.is_empty(),
        "AGENT_SERVICE_ACCOUNT is required"
    );
    anyhow::ensure!(
        !runtime_config.gateway_url.is_empty(),
        "CAPABILITY_GATEWAY_URL is required"
    );
    let pod_priority_class = std::env::var("POD_PRIORITY_CLASS")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let pod_priority_class = if pod_priority_class.is_empty() {
        None
    } else {
        wasmagenthq_control_plane::api::validate_dns1123_subdomain(&pod_priority_class)
            .map_err(anyhow::Error::msg)
            .context("invalid POD_PRIORITY_CLASS")?;
        Some(pod_priority_class)
    };
    let worker_id = std::env::var("HOSTNAME").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());

    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&database_url)
        .await
        .context("connect to PostgreSQL")?;
    for key in [
        "GENERAL_MODEL_KILL_SWITCH",
        "WEB_SEARCH_KILL_SWITCH",
        "GENERAL_MODEL_HOURLY_TOKEN_LIMIT",
        "WEB_SEARCH_HOURLY_CALL_LIMIT",
    ] {
        if matches!(std::env::var(key), Err(std::env::VarError::NotUnicode(_))) {
            anyhow::bail!("{key} must be valid Unicode");
        }
    }
    let spend_limits =
        wasmagenthq_control_plane::providers::ProviderSpendLimits::from_lookup(|key| {
            std::env::var(key).ok()
        })?;
    let journal = PostgresJournal::new(pool).with_spend_limits(spend_limits);
    journal.migrate().await?;
    journal.sync_provider_policy().await?;
    let signer = TaskTokenSigner::new(
        token_secret.as_bytes(),
        "capability-gateway",
        Duration::seconds(60),
    );
    let client = kube::Client::try_default()
        .await
        .context("create Kubernetes client")?;

    if let Some(service) = retirement {
        let configuration = std::env::var("RUNTIME_ADMISSION_CONFIGURATION")
            .context("runtime admission must be enabled before retirement")?;
        wasmagenthq_control_plane::retirement::retire_runtime(
            client,
            &journal,
            &runtime_config,
            &namespace,
            service,
            &configuration,
        )
        .await?;
        tracing::info!(
            runtime = service,
            "runtime retired; SpinApp and Pods absent; history retained"
        );
        return Ok(());
    }
    let (addresses, metrics_address, app_api_address, app_api_authenticator) =
        addresses.expect("server listener configuration is present");
    let bind = addresses.gateway;
    let admission = if let Some(address) = addresses.admission {
        let cert = std::env::var("RUNTIME_ADMISSION_CERT")
            .context("runtime admission certificate is required")?;
        let key =
            std::env::var("RUNTIME_ADMISSION_KEY").context("runtime admission key is required")?;
        // rustls 0.23.48 deprecated ring::default_provider in favor of aws-lc-rs,
        // but control-plane intentionally pins the ring feature without aws-lc-rs.
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key).await?;
        let reload = tls.clone();
        tokio::spawn(async move {
            loop {
                // sdlc-keep-reason: reload the admission certificate every 60 seconds
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                if let Err(error) = reload.reload_from_pem_file(&cert, &key).await {
                    tracing::error!(error=%error,"runtime admission certificate reload failed");
                }
            }
        });
        Some((
            address,
            tls,
            wasmagenthq_control_plane::admission::AdmissionState {
                journal: journal.clone(),
                namespace: namespace.clone(),
                runtime_config: runtime_config.clone(),
                pod_priority_class,
            },
        ))
    } else {
        None
    };

    let providers =
        wasmagenthq_control_plane::providers::providers_from_lookup(|key| std::env::var(key).ok())?;
    let metrics = Arc::new(ControlPlaneMetrics::default());
    tokio::spawn(run_controllers(
        client.clone(),
        journal.clone(),
        runtime_config.clone(),
        namespace.clone(),
    ));
    let metrics_listener = if let Some(address) = metrics_address {
        Some(
            tokio::net::TcpListener::bind(address)
                .await
                .context("bind metrics listener")?,
        )
    } else {
        None
    };
    let app_api =
        if let (Some(address), Some(authenticator)) = (app_api_address, app_api_authenticator) {
            let listener = tokio::net::TcpListener::bind(address)
                .await
                .context("bind application API listener")?;
            let runtime = KubernetesAppTaskRuntime::new(
                client.clone(),
                namespace.clone(),
                journal.clone(),
                runtime_config.clone(),
            );
            let state = AppApiState {
                journal: journal.clone(),
                authenticator,
                runtime: Arc::new(runtime),
            };
            Some((listener, state))
        } else {
            None
        };
    let shared_worker = SharedWorkerDispatchConfig::from_lookup(|key| std::env::var(key).ok())?;
    tokio::spawn(
        Worker::new(
            journal.clone(),
            client,
            signer.clone(),
            runtime_config,
            namespace,
            worker_id,
        )
        .with_metrics(metrics.clone())
        .with_shared_worker(shared_worker)
        .run(),
    );

    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(address = %bind, "control plane gateway listening");
    let mut gateway_state = GatewayState::new(signer, journal)
        .with_metrics(metrics.clone())
        .with_spend_limits(spend_limits);
    if let Some(provider) = providers.model {
        gateway_state = gateway_state.with_model_provider(provider);
    }
    if let Some(provider) = providers.search {
        gateway_state = gateway_state.with_search_provider(provider);
    }
    let gateway =
        axum::serve(listener, gateway_router(gateway_state)).with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        });
    let services = async move {
        let admission_server = async move {
            if let Some((address, tls, state)) = admission {
                let handle = axum_server::Handle::new();
                let signal_handle = handle.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    signal_handle.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
                });
                let router = wasmagenthq_control_plane::admission::admission_router(state);
                let server = axum_server::bind_rustls(address, tls)
                    .handle(handle)
                    .serve(router.into_make_service());
                server.await?;
            }
            Ok::<(), std::io::Error>(())
        };
        let metrics_server = async move {
            if let Some(listener) = metrics_listener {
                tracing::info!(address = %listener.local_addr()?, "metrics listener starting");
                serve_metrics(
                    listener,
                    metrics,
                    8,
                    std::time::Duration::from_secs(10),
                    async {
                        let _ = tokio::signal::ctrl_c().await;
                    },
                )
                .await?;
            }
            Ok::<(), std::io::Error>(())
        };
        let app_api_server = async move {
            if let Some((listener, state)) = app_api {
                tracing::info!(address = %listener.local_addr()?, "application API listener starting");
                axum::serve(listener, app_api_router(state))
                    .with_graceful_shutdown(async {
                        let _ = tokio::signal::ctrl_c().await;
                    })
                    .await?;
            }
            Ok::<(), std::io::Error>(())
        };
        tokio::try_join!(
            async { gateway.await },
            admission_server,
            metrics_server,
            app_api_server
        )?;
        Ok::<(), anyhow::Error>(())
    };
    services.await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{app_api_listener_address, listener_addresses, metrics_listener_address};

    #[test]
    fn listeners_reject_overlapping_addresses() {
        let addresses = listener_addresses("0.0.0.0:8080", Some("0.0.0.0:8443")).unwrap();
        let metrics = Some("0.0.0.0:9090".parse().unwrap());
        for port in [8080, 8443, 9090] {
            assert!(
                app_api_listener_address(&addresses, metrics, Some(&format!("127.0.0.1:{port}")))
                    .is_err()
            );
        }
        for port in [8080, 8443] {
            assert!(
                metrics_listener_address(&addresses, Some(&format!("127.0.0.1:{port}"))).is_err()
            );
        }
        assert!(listener_addresses("[::]:8080", Some("127.0.0.1:8080")).is_err());
        assert!(listener_addresses("127.0.0.1:8080", Some("127.0.0.2:8080")).is_ok());
        assert!(listener_addresses("bad", None).is_err());
        assert!(listener_addresses("0.0.0.0:8080", Some("bad")).is_err());
    }
}
