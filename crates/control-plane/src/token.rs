use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};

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
    pub aud: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Clone)]
pub struct TaskTokenSigner {
    secret: Vec<u8>,
    audience: String,
    ttl: Duration,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    #[error("invalid task token")]
    Invalid,
    #[error("task token expired")]
    Expired,
    #[error("capability denied")]
    CapabilityDenied,
}

impl TaskTokenSigner {
    pub fn new(secret: &[u8], audience: impl Into<String>, ttl: Duration) -> Self {
        Self {
            secret: secret.to_vec(),
            audience: audience.into(),
            ttl,
        }
    }

    pub fn issue(&self, identity: &TaskIdentity, now: DateTime<Utc>) -> Result<String, TokenError> {
        let claims = TaskClaims {
            task_uid: identity.task_uid.clone(),
            agent_name: identity.agent_name.clone(),
            image_digest: identity.image_digest.clone(),
            attempt_fence: identity.attempt_fence,
            capabilities: identity.capabilities.clone(),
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
        Ok(claims)
    }
}
