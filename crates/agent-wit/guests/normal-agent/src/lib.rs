#![allow(clippy::too_many_arguments)]

use async_trait::async_trait;
use wasmagenthq_agent::{
    CapabilityGateway, CoreRequest as AgentCoreRequest, GatewayResponse as AgentGatewayResponse,
    handle,
};

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

struct WitGateway;

#[async_trait(?Send)]
impl CapabilityGateway for WitGateway {
    async fn post(
        &self,
        path: &str,
        capability_token: &str,
        body: &[u8],
    ) -> Result<AgentGatewayResponse, String> {
        let response = wasmagenthq::agent::gateway::post(path, capability_token, body)?;
        Ok(AgentGatewayResponse {
            status: response.status,
            body: response.body,
        })
    }
}

struct NormalAgent;

impl Guest for NormalAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        let core_request = AgentCoreRequest {
            method: request.method,
            path: request.path,
            body: request.body,
            authorization: request.authorization,
        };
        let response = futures::executor::block_on(handle(core_request, &WitGateway));
        CoreResponse {
            status: response.status,
            body: response.body,
        }
    }
}

export!(NormalAgent);
