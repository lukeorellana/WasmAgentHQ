#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

struct RuntimeTrapAgent;

impl Guest for RuntimeTrapAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        if request.method == "GET" && request.path == "/healthz" {
            return CoreResponse {
                status: 200,
                body: br#"{"status":"ok"}"#.to_vec(),
            };
        }
        core::arch::wasm32::unreachable();
    }
}

export!(RuntimeTrapAgent);
