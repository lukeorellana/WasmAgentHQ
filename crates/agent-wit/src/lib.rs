//! Shared WasmHQ WIT contract definition (`wit/agent.wit`).
//!
//! Guest crates generate their own `wit_bindgen::generate!` bindings against
//! `crates/agent-wit/wit` for `wasm32-wasip2`, and `crates/wasm-worker` binds
//! the host side with `wasmtime::component::bindgen!`.

pub const WIT_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/wit/agent.wit");
pub const WIT_SOURCE: &str = include_str!("../wit/agent.wit");
pub const WORLD_NAME: &str = "shared-agent";
pub const PACKAGE_ID: &str = "wasmagenthq:agent@0.1.0";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wit_contract_declares_minimal_gateway_only_world() {
        assert!(WIT_SOURCE.contains("package wasmagenthq:agent@0.1.0;"));
        assert!(WIT_SOURCE.contains("world shared-agent"));
        assert!(WIT_SOURCE.contains("import gateway;"));
        assert!(
            WIT_SOURCE.contains("export invoke: func(request: core-request) -> core-response;")
        );
        // Verify zero ambient WASI filesystem, socket, or environment imports in the world.
        assert!(!WIT_SOURCE.contains("wasi:filesystem"));
        assert!(!WIT_SOURCE.contains("wasi:sockets"));
        assert!(!WIT_SOURCE.contains("wasi:cli"));
    }
}
