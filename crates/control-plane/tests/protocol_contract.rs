use async_trait::async_trait;
use futures::executor::block_on;
use wasmagenthq_agent::{CapabilityGateway, CoreRequest, GatewayResponse, handle};
use wasmagenthq_control_plane::scheduler::{Checkpoint, Invocation};

struct NoopGateway;

#[async_trait(?Send)]
impl CapabilityGateway for NoopGateway {
    async fn post(
        &self,
        _path: &str,
        _capability_token: &str,
        _body: &[u8],
    ) -> Result<GatewayResponse, String> {
        panic!("coordinator delegation must not call the capability gateway")
    }
}

#[test]
fn scheduler_invocation_is_accepted_by_agent_core() {
    let invocation = Invocation {
        task_id: "task-1".into(),
        agent_name: "coordinator".into(),
        attempt: 1,
        objective: "research wasm isolation".into(),
        checkpoint: Checkpoint::default(),
        child_result: None,
    };
    let body = serde_json::to_vec(&invocation).unwrap();

    let response = block_on(handle(
        CoreRequest::new("POST", "/v1/invoke", body),
        &NoopGateway,
    ));

    assert_eq!(
        response.status,
        200,
        "scheduler payload: {}",
        String::from_utf8_lossy(&response.body)
    );
}
