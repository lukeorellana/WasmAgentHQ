use async_trait::async_trait;
use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MAX_FEDERATED_TOKEN_BYTES: u64 = 16_384;
const MAX_TOKEN_RESPONSE_BYTES: usize = 65_536;
const COGNITIVE_SCOPE: &str = "https://cognitiveservices.azure.com/.default";

#[derive(Clone, Debug)]
pub struct WorkloadIdentityConfig {
    client_id: String,
    tenant_id: String,
    federated_token_file: std::path::PathBuf,
}

impl WorkloadIdentityConfig {
    pub fn from_lookup<F: FnMut(&str) -> Option<String>>(mut lookup: F) -> anyhow::Result<Self> {
        let required = |value: Option<String>, name| {
            value
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{name} is required"))
        };
        let client_id = required(lookup("AZURE_CLIENT_ID"), "AZURE_CLIENT_ID")?;
        let tenant_id = required(lookup("AZURE_TENANT_ID"), "AZURE_TENANT_ID")?;
        for (name, value) in [
            ("AZURE_CLIENT_ID", &client_id),
            ("AZURE_TENANT_ID", &tenant_id),
        ] {
            let parsed = uuid::Uuid::parse_str(value)
                .map_err(|_| anyhow::anyhow!("{name} must be a canonical UUID"))?;
            anyhow::ensure!(
                parsed.to_string() == *value,
                "{name} must be a canonical UUID"
            );
        }
        let federated_token_file = std::path::PathBuf::from(required(
            lookup("AZURE_FEDERATED_TOKEN_FILE"),
            "AZURE_FEDERATED_TOKEN_FILE",
        )?);
        anyhow::ensure!(
            federated_token_file.is_absolute(),
            "AZURE_FEDERATED_TOKEN_FILE must be absolute"
        );
        Ok(Self {
            client_id,
            tenant_id,
            federated_token_file,
        })
    }
}

#[async_trait]
pub trait TokenCredential: Send + Sync {
    async fn bearer_token(&self) -> anyhow::Result<String>;
}

#[derive(Clone)]
pub struct WorkloadIdentityCredential {
    client_id: String,
    scope: &'static str,
    token_endpoint: String,
    token_file: std::path::PathBuf,
    client: reqwest::Client,
    cached: Arc<Mutex<Option<CachedToken>>>,
}

#[derive(Clone)]
struct CachedToken {
    value: String,
    refresh_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    token_type: String,
}

impl WorkloadIdentityCredential {
    pub fn for_cognitive_services(config: &WorkloadIdentityConfig) -> anyhow::Result<Self> {
        let client = identity_client(true)?;
        Ok(Self {
            client_id: config.client_id.clone(),
            scope: COGNITIVE_SCOPE,
            token_endpoint: format!(
                "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
                config.tenant_id
            ),
            token_file: config.federated_token_file.clone(),
            client,
            cached: Arc::new(Mutex::new(None)),
        })
    }
}

fn identity_client(https_only: bool) -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

#[async_trait]
impl TokenCredential for WorkloadIdentityCredential {
    async fn bearer_token(&self) -> anyhow::Result<String> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref()
            && Instant::now() < token.refresh_at
        {
            return Ok(token.value.clone());
        }
        let assertion = read_federated_token(&self.token_file)?;
        let mut response = self
            .client
            .post(&self.token_endpoint)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(token_form(&self.client_id, &assertion, self.scope))
            .send()
            .await?;
        anyhow::ensure!(
            response.status() == reqwest::StatusCode::OK,
            "workload identity request failed"
        );
        anyhow::ensure!(
            response
                .content_length()
                .is_none_or(|length| length <= MAX_TOKEN_RESPONSE_BYTES as u64),
            "workload identity response exceeds size limit"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            anyhow::ensure!(
                bytes.len().saturating_add(chunk.len()) <= MAX_TOKEN_RESPONSE_BYTES,
                "workload identity response exceeds size limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let response: TokenResponse = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            response.token_type.eq_ignore_ascii_case("bearer")
                && !response.access_token.is_empty()
                && response.expires_in > 0,
            "workload identity returned an invalid token response"
        );
        let refresh_in = response.expires_in.saturating_sub(60).max(1);
        *cached = Some(CachedToken {
            value: response.access_token.clone(),
            refresh_at: Instant::now() + Duration::from_secs(refresh_in),
        });
        Ok(response.access_token)
    }
}

pub fn read_federated_token(path: &Path) -> anyhow::Result<String> {
    let metadata = std::fs::metadata(path)?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= MAX_FEDERATED_TOKEN_BYTES,
        "projected workload identity token must be a bounded regular file"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)?
        .take(MAX_FEDERATED_TOKEN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= MAX_FEDERATED_TOKEN_BYTES as usize,
        "projected workload identity token must be bounded"
    );
    let token = std::str::from_utf8(&bytes)?.trim();
    anyhow::ensure!(
        !token.is_empty()
            && token.len()
                == bytes
                    .iter()
                    .filter(|byte| !byte.is_ascii_whitespace())
                    .count(),
        "projected workload identity token is invalid"
    );
    Ok(token.to_owned())
}

pub fn cognitive_services_token_form(client_id: &str, assertion: &str) -> String {
    token_form(client_id, assertion, COGNITIVE_SCOPE)
}

fn token_form(client_id: &str, assertion: &str, scope: &str) -> String {
    [
        ("client_id", client_id),
        ("scope", scope),
        ("client_assertion", assertion),
        (
            "client_assertion_type",
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        ),
        ("grant_type", "client_credentials"),
    ]
    .into_iter()
    .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
    .collect::<Vec<_>>()
    .join("&")
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{HeaderValue, StatusCode},
        routing::post,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), handle)
    }

    fn credential(endpoint: String, path: std::path::PathBuf) -> WorkloadIdentityCredential {
        WorkloadIdentityCredential {
            client_id: "client".into(),
            scope: COGNITIVE_SCOPE,
            token_endpoint: endpoint,
            token_file: path,
            client: identity_client(false).unwrap(),
            cached: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn identity_rejects_redirect_without_forwarding_assertion() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (target, target_task) = serve(Router::new().fallback(post(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                "forwarded"
            }
        })))
        .await;
        let location = HeaderValue::from_str(&target).unwrap();
        let (source, source_task) = serve(Router::new().fallback(post(move |body: String| {
            let location = location.clone();
            async move {
                assert!(body.contains("client_assertion=assertion"));
                (StatusCode::TEMPORARY_REDIRECT, [("location", location)])
            }
        })))
        .await;
        let path = std::env::temp_dir().join(format!("identity-{}.jwt", uuid::Uuid::new_v4()));
        std::fs::write(&path, "assertion").unwrap();
        assert!(
            credential(source, path.clone())
                .bearer_token()
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        std::fs::remove_file(path).unwrap();
        source_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn identity_rejects_oversized_chunked_token_response() {
        let token = format!(
            r#"{{"access_token":"{}","expires_in":3600,"token_type":"Bearer"}}"#,
            "x".repeat(MAX_TOKEN_RESPONSE_BYTES)
        );
        let (endpoint, handle) = serve(Router::new().fallback(post(move || {
            let token = token.clone();
            async move {
                let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(token)]);
                Body::from_stream(stream)
            }
        })))
        .await;
        let path = std::env::temp_dir().join(format!("identity-{}.jwt", uuid::Uuid::new_v4()));
        std::fs::write(&path, "assertion").unwrap();
        let error = credential(endpoint, path.clone())
            .bearer_token()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds size limit"));
        std::fs::remove_file(path).unwrap();
        handle.abort();
    }
}
