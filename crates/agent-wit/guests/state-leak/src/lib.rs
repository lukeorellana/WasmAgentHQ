#![allow(clippy::too_many_arguments)]

use std::sync::atomic::{AtomicU64, Ordering};

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

static INVOCATION_COUNTER: AtomicU64 = AtomicU64::new(0);

struct StateLeakProbeAgent;

impl Guest for StateLeakProbeAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        if request.method == "GET" && request.path == "/healthz" {
            return CoreResponse {
                status: 200,
                body: br#"{"status":"ok"}"#.to_vec(),
            };
        }
        // In a fresh per-invocation Store, `previous` must always be 0 and `current` always 1.
        let previous = INVOCATION_COUNTER.fetch_add(1, Ordering::SeqCst);
        let current = previous + 1;
        let body = format!(r#"{{"previous":{previous},"current":{current}}}"#);
        CoreResponse {
            status: 200,
            body: body.into_bytes(),
        }
    }
}

export!(StateLeakProbeAgent);
