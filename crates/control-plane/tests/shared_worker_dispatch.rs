use std::collections::HashMap;
use wasmagenthq_control_plane::scheduler::SharedWorkerDispatchConfig;

fn lookup(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |key: &str| map.get(key).cloned()
}

#[test]
fn shared_worker_dispatch_is_disabled_by_default() {
    let cfg = SharedWorkerDispatchConfig::from_lookup(lookup(&[])).unwrap();
    assert!(cfg.is_none());

    let cfg = SharedWorkerDispatchConfig::from_lookup(lookup(&[(
        "SHARED_WORKER_DISPATCH_ENABLED",
        "false",
    )]))
    .unwrap();
    assert!(cfg.is_none());
}

#[test]
fn shared_worker_dispatch_rejects_invalid_flags_names_and_ports() {
    assert!(
        SharedWorkerDispatchConfig::from_lookup(lookup(&[(
            "SHARED_WORKER_DISPATCH_ENABLED",
            "yes",
        )]))
        .is_err()
    );
    assert!(
        SharedWorkerDispatchConfig::from_lookup(lookup(&[(
            "SHARED_WORKER_DISPATCH_ENABLED",
            "true",
        )]))
        .is_err()
    );
    assert!(
        SharedWorkerDispatchConfig::from_lookup(lookup(&[
            ("SHARED_WORKER_DISPATCH_ENABLED", "true"),
            ("SHARED_WORKER_SERVICE_NAME", "https://evil.example"),
        ]))
        .is_err()
    );
    assert!(
        SharedWorkerDispatchConfig::from_lookup(lookup(&[
            ("SHARED_WORKER_DISPATCH_ENABLED", "true"),
            ("SHARED_WORKER_SERVICE_NAME", "wasm-worker"),
            ("SHARED_WORKER_SERVICE_PORT", "0"),
        ]))
        .is_err()
    );
}

#[test]
fn shared_worker_dispatch_constructs_internal_same_namespace_url() {
    let cfg = SharedWorkerDispatchConfig::from_lookup(lookup(&[
        ("SHARED_WORKER_DISPATCH_ENABLED", "true"),
        ("SHARED_WORKER_SERVICE_NAME", "wasm-worker"),
        ("SHARED_WORKER_SERVICE_PORT", "8080"),
    ]))
    .unwrap()
    .expect("enabled config");

    assert_eq!(cfg.service_name(), "wasm-worker");
    let url = cfg.invoke_url("wasmagenthq").unwrap();
    assert_eq!(
        url.as_str(),
        "http://wasm-worker.wasmagenthq.svc.cluster.local:8080/v1/invoke"
    );
    assert!(cfg.invoke_url("bad.namespace").is_err());
}
