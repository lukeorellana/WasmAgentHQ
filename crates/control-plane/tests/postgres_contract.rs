use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use wasmagenthq_control_plane::journal::JournalError;
use wasmagenthq_control_plane::postgres::{
    OperationRecord, OperationReservation, PostgresJournal, classify_operation,
};

#[test]
fn migration_defines_complete_journal_and_database_time_fencing() {
    let sql = std::fs::read_to_string("../../migrations/0001_control_plane.sql").unwrap();
    for table in [
        "tasks",
        "attempts",
        "leases",
        "checkpoints",
        "operations",
        "parent_child_links",
        "results",
        "policy_snapshots",
    ] {
        assert!(
            sql.contains(&format!("CREATE TABLE {table}")),
            "missing {table}"
        );
    }
    assert!(sql.contains("clock_timestamp()"));
    assert!(sql.contains("current_fence"));
    assert!(sql.contains("idempotency_key"));
}

#[tokio::test]
async fn postgres_journal_queries_are_runtime_checked_without_database_metadata() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    let _journal = PostgresJournal::new(pool);
}

#[test]
fn completed_operation_replays_only_for_the_exact_payload() {
    let record = OperationRecord {
        capability: "model.invoke".into(),
        request: json!({"profile": "reasoning"}),
        response: Some(json!({"result": {"text": "saved"}})),
        status: "Completed".into(),
    };

    assert_eq!(
        classify_operation(&record, "model.invoke", &json!({"profile": "reasoning"})),
        Ok(OperationReservation::Replay(json!({
            "result": {"text": "saved"}
        })))
    );
    assert_eq!(
        classify_operation(&record, "model.invoke", &json!({"profile": "different"})),
        Err(JournalError::IdempotencyConflict)
    );
}
