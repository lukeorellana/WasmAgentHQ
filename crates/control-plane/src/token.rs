use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskIdentity {
    pub task_uid: String,
    pub agent_name: String,
    pub image_digest: String,
    pub attempt_fence: i64,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskClaims {
    pub task_uid: String,
    pub agent_name: String,
    pub image_digest: String,
    pub attempt_fence: i64,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub jti: String,
    pub aud: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Clone)]
pub struct TaskTokenSigner {
    secret: Vec<u8>,
    audience: String,
    ttl: Duration,
    replayed: Arc<Mutex<HashSet<String>>>,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    #[error("invalid task token")]
    Invalid,
    #[error("task token expired")]
    Expired,
    #[error("capability denied")]
    CapabilityDenied,
    #[error("task token replayed")]
    Replay,
    #[error("task token scope mismatch")]
    ScopeMismatch,
}

impl TaskTokenSigner {
    pub fn new(secret: &[u8], audience: impl Into<String>, ttl: Duration) -> Self {
        Self {
            secret: secret.to_vec(),
            audience: audience.into(),
            ttl,
            replayed: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn issue(&self, identity: &TaskIdentity, now: DateTime<Utc>) -> Result<String, TokenError> {
        self.issue_scoped(identity, None, "*", now)
    }

    pub fn issue_scoped(
        &self,
        identity: &TaskIdentity,
        tenant_id: Option<String>,
        resource: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<String, TokenError> {
        let claims = TaskClaims {
            task_uid: identity.task_uid.clone(),
            agent_name: identity.agent_name.clone(),
            image_digest: identity.image_digest.clone(),
            attempt_fence: identity.attempt_fence,
            capabilities: identity.capabilities.clone(),
            tenant_id,
            resource: resource.into(),
            jti: Uuid::new_v4().to_string(),
            aud: self.audience.clone(),
            iat: now.timestamp(),
            exp: (now + self.ttl).timestamp(),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&self.secret),
        )
        .map_err(|_| TokenError::Invalid)
    }

    pub fn validate(
        &self,
        token: &str,
        required_capability: &str,
        now: DateTime<Utc>,
    ) -> Result<TaskClaims, TokenError> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        validation.validate_aud = false;
        validation.required_spec_claims.clear();
        let claims =
            decode::<TaskClaims>(token, &DecodingKey::from_secret(&self.secret), &validation)
                .map_err(|_| TokenError::Invalid)?
                .claims;
        if claims.aud != self.audience {
            return Err(TokenError::Invalid);
        }
        if now.timestamp() >= claims.exp {
            return Err(TokenError::Expired);
        }
        if !claims
            .capabilities
            .iter()
            .any(|item| item == required_capability)
        {
            return Err(TokenError::CapabilityDenied);
        }
        if claims.resource != "*" && claims.resource != required_capability {
            return Err(TokenError::ScopeMismatch);
        }
        if claims.jti.is_empty() {
            return Err(TokenError::Invalid);
        }
        Ok(claims)
    }

    pub fn validate_scoped(
        &self,
        token: &str,
        tenant_id: Option<&str>,
        agent_name: &str,
        resource: &str,
        attempt_fence: i64,
        now: DateTime<Utc>,
    ) -> Result<TaskClaims, TokenError> {
        let claims = self.validate(token, resource, now)?;
        if claims.agent_name != agent_name
            || claims.attempt_fence != attempt_fence
            || claims.resource != "*" && claims.resource != resource
            || claims.tenant_id.as_deref() != tenant_id
        {
            return Err(TokenError::ScopeMismatch);
        }
        Ok(claims)
    }

    pub fn validate_once(
        &self,
        token: &str,
        required_capability: &str,
        now: DateTime<Utc>,
    ) -> Result<TaskClaims, TokenError> {
        let claims = self.validate(token, required_capability, now)?;
        let mut replayed = self.replayed.lock().map_err(|_| TokenError::Invalid)?;
        if !replayed.insert(claims.jti.clone()) {
            return Err(TokenError::Replay);
        }
        Ok(claims)
    }

    pub fn validate_once_scoped(
        &self,
        token: &str,
        tenant_id: Option<&str>,
        agent_name: &str,
        resource: &str,
        attempt_fence: i64,
        now: DateTime<Utc>,
    ) -> Result<TaskClaims, TokenError> {
        let claims =
            self.validate_scoped(token, tenant_id, agent_name, resource, attempt_fence, now)?;
        let mut replayed = self.replayed.lock().map_err(|_| TokenError::Invalid)?;
        if !replayed.insert(claims.jti.clone()) {
            return Err(TokenError::Replay);
        }
        Ok(claims)
    }
}
