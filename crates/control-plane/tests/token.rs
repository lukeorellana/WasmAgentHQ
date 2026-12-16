use chrono::{Duration, TimeZone, Utc};
use wasmagenthq_control_plane::token::{TaskIdentity, TaskTokenSigner, TokenError};

fn identity() -> TaskIdentity {
    TaskIdentity {
        task_uid: "task-1".into(),
        agent_name: "researcher".into(),
        image_digest: format!("sha256:{}", "a".repeat(64)),
        attempt_fence: 7,
        capabilities: vec!["model.invoke".into()],
    }
}

#[test]
fn token_is_bound_to_task_agent_digest_fence_and_capability() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer.issue(&identity(), now).unwrap();
    let claims = signer.validate(&token, "model.invoke", now).unwrap();

    assert_eq!(claims.task_uid, "task-1");
    assert_eq!(claims.agent_name, "researcher");
    assert_eq!(claims.attempt_fence, 7);
    assert!(claims.image_digest.starts_with("sha256:"));
}

#[test]
fn token_rejects_capability_outside_snapshot() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer.issue(&identity(), now).unwrap();

    assert_eq!(
        signer.validate(&token, "web.search", now),
        Err(TokenError::CapabilityDenied)
    );
}

#[test]
fn token_rejects_expiry() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer.issue(&identity(), now).unwrap();

    assert_eq!(
        signer.validate(&token, "model.invoke", now + Duration::seconds(61)),
        Err(TokenError::Expired)
    );
}

#[test]
fn token_rejects_tampering() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let mut token = signer.issue(&identity(), now).unwrap();
    token.push('x');

    assert_eq!(
        signer.validate(&token, "model.invoke", now),
        Err(TokenError::Invalid)
    );
}

#[test]
fn token_rejects_tenant_agent_resource_attempt_mismatch() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer
        .issue_scoped(&identity(), Some("tenant-a".into()), "model.invoke", now)
        .unwrap();

    assert_eq!(
        signer.validate_scoped(
            &token,
            Some("tenant-b"),
            "researcher",
            "model.invoke",
            7,
            now,
        ),
        Err(TokenError::ScopeMismatch)
    );
    assert_eq!(
        signer.validate_scoped(
            &token,
            Some("tenant-a"),
            "researcher",
            "model.invoke",
            8,
            now,
        ),
        Err(TokenError::ScopeMismatch)
    );
}

#[test]
fn token_replay_is_rejected_once_consumed() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer.issue(&identity(), now).unwrap();

    assert!(signer.validate_once(&token, "model.invoke", now).is_ok());
    assert_eq!(
        signer.validate_once(&token, "model.invoke", now),
        Err(TokenError::Replay)
    );
}

#[test]
fn scoped_token_rejects_tenant_resource_and_replay() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let signer = TaskTokenSigner::new(
        b"a-secret-with-at-least-32-bytes!!",
        "capability-gateway",
        Duration::seconds(60),
    );
    let token = signer
        .issue_scoped(&identity(), Some("tenant-a".into()), "model.invoke", now)
        .unwrap();

    assert_eq!(
        signer.validate_once_scoped(
            &token,
            Some("tenant-b"),
            "researcher",
            "model.invoke",
            7,
            now,
        ),
        Err(TokenError::ScopeMismatch)
    );
    assert!(
        signer
            .validate_once_scoped(
                &token,
                Some("tenant-a"),
                "researcher",
                "model.invoke",
                7,
                now,
            )
            .is_ok()
    );
    assert_eq!(
        signer.validate_once_scoped(
            &token,
            Some("tenant-a"),
            "researcher",
            "model.invoke",
            7,
            now,
        ),
        Err(TokenError::Replay)
    );
}
