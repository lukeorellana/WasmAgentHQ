#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

struct MemoryBombAgent;

impl Guest for MemoryBombAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        if request.method == "GET" && request.path == "/healthz" {
            return CoreResponse {
                status: 200,
                body: br#"{"status":"ok"}"#.to_vec(),
            };
        }
        // Repeatedly allocate 4 MiB chunks until Wasmtime StoreLimits traps the guest.
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        loop {
            let chunk = vec![0xA5u8; 4 * 1024 * 1024];
            std::hint::black_box(&chunk);
            chunks.push(chunk);
        }
    }
}

export!(MemoryBombAgent);
