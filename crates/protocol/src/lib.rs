use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadClass {
    Foreground,
    #[default]
    Background,
}

impl<'de> Deserialize<'de> for WorkloadClass {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Option::<String>::deserialize(deserializer)?;
        Ok(match value.as_deref() {
            Some("foreground") => Self::Foreground,
            _ => Self::Background,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Checkpoint {
    pub revision: i64,
    pub schema_version: String,
    pub state: Value,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            revision: 0,
            schema_version: "v1".into(),
            state: Value::Object(Default::default()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Invocation {
    pub task_id: String,
    pub agent_name: String,
    pub attempt: i64,
    pub objective: String,
    pub checkpoint: Checkpoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_result: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Delegation {
    pub agent_name: String,
    pub objective: String,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum InvocationOutcome {
    Complete {
        checkpoint: Checkpoint,
        result: Value,
    },
    Waiting {
        checkpoint: Checkpoint,
        delegation: Delegation,
    },
    Failed {
        checkpoint: Checkpoint,
        #[serde(rename = "errorCode")]
        error_code: String,
        error: String,
    },
    Cancelled {
        checkpoint: Checkpoint,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelInvokeRequest {
    pub idempotency_key: String,
    pub profile: String,
    pub messages: Vec<ModelMessage>,
    pub max_output_tokens: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelMessage {
    pub role: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelInvokeResponse {
    pub result: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearchRequest {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_results: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SearchResultItem {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn assert_wire_roundtrip<T>(value: &T, expected: Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_value(value).unwrap(), expected);
        assert_eq!(serde_json::from_value::<T>(expected).unwrap(), *value);
    }

    #[test]
    fn invocation_uses_canonical_v1_camel_case_wire_format() {
        let mut invocation = Invocation {
            task_id: "task-1".into(),
            agent_name: "coordinator".into(),
            attempt: 2,
            objective: "Research".into(),
            checkpoint: Checkpoint::default(),
            child_result: None,
        };
        let mut expected = json!({
            "taskId": "task-1",
            "agentName": "coordinator",
            "attempt": 2,
            "objective": "Research",
            "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}}
        });
        assert_wire_roundtrip(&invocation, expected.clone());

        invocation.child_result = Some(json!({"answer": 42}));
        expected["childResult"] = json!({"answer": 42});
        assert_wire_roundtrip(&invocation, expected);
    }

    #[test]
    fn invocation_outcomes_use_canonical_v1_status_tags() {
        let checkpoint = Checkpoint {
            revision: 1,
            schema_version: "v1".into(),
            state: json!({"step": 1}),
        };
        let checkpoint_json = json!({"revision": 1, "schemaVersion": "v1", "state": {"step": 1}});
        let cases = [
            (
                InvocationOutcome::Complete {
                    checkpoint: checkpoint.clone(),
                    result: json!({"answer": 42}),
                },
                json!({"status": "complete", "checkpoint": checkpoint_json, "result": {"answer": 42}}),
            ),
            (
                InvocationOutcome::Waiting {
                    checkpoint: checkpoint.clone(),
                    delegation: Delegation {
                        agent_name: "researcher".into(),
                        objective: "Research".into(),
                        idempotency_key: "child-1".into(),
                    },
                },
                json!({"status": "waiting", "checkpoint": checkpoint_json, "delegation": {
                    "agentName": "researcher", "objective": "Research", "idempotencyKey": "child-1"
                }}),
            ),
            (
                InvocationOutcome::Failed {
                    checkpoint: checkpoint.clone(),
                    error_code: "capability_denied".into(),
                    error: "Denied".into(),
                },
                json!({"status": "failed", "checkpoint": checkpoint_json, "errorCode": "capability_denied", "error": "Denied"}),
            ),
            (
                InvocationOutcome::Cancelled { checkpoint },
                json!({"status": "cancelled", "checkpoint": checkpoint_json}),
            ),
        ];
        for (outcome, expected) in cases {
            assert_wire_roundtrip(&outcome, expected);
        }
    }

    fn assert_rejects_unknown_field<T: DeserializeOwned>(mut value: Value) {
        assert!(serde_json::from_value::<T>(value.clone()).is_ok());
        value["unexpectedField"] = json!(true);
        let error = serde_json::from_value::<T>(value).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("unknown field `unexpectedField`")
        );
    }

    #[test]
    fn closed_wire_structs_reject_unknown_fields() {
        let checkpoint = json!({"revision": 0, "schemaVersion": "v1", "state": {}});
        assert_rejects_unknown_field::<Invocation>(json!({
            "taskId": "task-1", "agentName": "coordinator", "attempt": 1,
            "objective": "Research", "checkpoint": checkpoint
        }));
        assert_rejects_unknown_field::<Checkpoint>(checkpoint);
        assert_rejects_unknown_field::<Delegation>(json!({
            "agentName": "researcher", "objective": "Research", "idempotencyKey": "child-1"
        }));
        assert_rejects_unknown_field::<ModelInvokeRequest>(json!({
            "idempotencyKey": "model-1", "profile": "default",
            "messages": [{"role": "user", "content": "Hello"}], "maxOutputTokens": 10
        }));
        assert_rejects_unknown_field::<WebSearchRequest>(json!({
            "query": "wasm", "idempotencyKey": "search-1", "maxResults": 5
        }));
    }

    #[test]
    fn checkpoint_roundtrip_preserves_default_and_explicit_schema_versions() {
        assert_wire_roundtrip(
            &Checkpoint::default(),
            json!({"revision": 0, "schemaVersion": "v1", "state": {}}),
        );
        for version in ["v1", "v2", "custom-version"] {
            let checkpoint = Checkpoint {
                revision: 7,
                schema_version: version.into(),
                state: json!({"nested": [1, null, {"value": "kept"}]}),
            };
            assert_wire_roundtrip(
                &checkpoint,
                json!({"revision": 7, "schemaVersion": version, "state": {"nested": [1, null, {"value": "kept"}]}}),
            );
        }
        assert!(serde_json::from_value::<Checkpoint>(json!({"revision": 0, "state": {}})).is_err());
    }

    #[test]
    fn workload_class_defaults_to_background_on_legacy_deserialization() {
        assert_eq!(WorkloadClass::default(), WorkloadClass::Background);
        assert_eq!(
            serde_json::from_str::<WorkloadClass>(r#""unknown-legacy-class""#).unwrap(),
            WorkloadClass::Background
        );
        assert_eq!(
            serde_json::from_value::<WorkloadClass>(serde_json::Value::Null).unwrap(),
            WorkloadClass::Background
        );
        assert_wire_roundtrip(&WorkloadClass::Foreground, json!("foreground"));
        assert_wire_roundtrip(&WorkloadClass::Background, json!("background"));
    }
}
