#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

struct CpuLoopAgent;

impl Guest for CpuLoopAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        if request.method == "GET" && request.path == "/healthz" {
            return CoreResponse {
                status: 200,
                body: br#"{"status":"ok"}"#.to_vec(),
            };
        }
        let mut acc: u64 = 1;
        loop {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
            std::hint::black_box(acc);
        }
    }
}

export!(CpuLoopAgent);
