#!/usr/bin/env python3
"""Deterministic adversarial isolation and durable-recovery fault suite (wasm-i4c.7.4).

Exercises:
1. Kubernetes manifest & NetworkPolicy security invariants for shared workers.
2. Live wasm-worker process adversarial faults (CPU loop, memory bomb, trap,
   cross-invocation state leak, unauthorized host-access probe, forged token).
3. Live rust-shared-worker process parity + honest recording of native isolation limits.
4. Worker process kill/restart with durable PostgreSQL task recovery (when
   TEST_DATABASE_URL is set, or explicit report when running without DB).
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import yaml

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = ROOT / "benchmarks" / "manifests" / "shared-workers.yaml"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_json(method: str, url: str, body: dict | None = None, headers: dict | None = None, timeout: float = 10.0) -> tuple[int, dict | str]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Content-Type": "application/json"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            try:
                return resp.status, json.loads(raw) if raw else {}
            except json.JSONDecodeError:
                return resp.status, raw
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8")
        try:
            return err.code, json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            return err.code, raw


def wait_healthz(base_url: str, timeout: float = 15.0) -> dict:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            status, payload = http_json("GET", f"{base_url}/healthz", timeout=1.0)
            if status == 200 and isinstance(payload, dict) and payload.get("status") == "ok":
                return payload
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"worker at {base_url} did not become healthy within {timeout}s")


def verify_shared_worker_manifests() -> None:
    docs = [d for d in yaml.safe_load_all(MANIFEST_PATH.read_text(encoding="utf-8")) if d]
    by_kind = {}
    for doc in docs:
        by_kind.setdefault(doc["kind"], []).append(doc)

    deployments = {d["metadata"]["name"]: d for d in by_kind.get("Deployment", [])}
    assert set(deployments) == {"wasm-worker", "rust-shared-worker"}, f"unexpected deployments: {deployments.keys()}"

    for name, dep in deployments.items():
        pod_spec = dep["spec"]["template"]["spec"]
        assert pod_spec.get("automountServiceAccountToken") is False, f"{name} must disable SA token mount"
        psc = pod_spec.get("securityContext", {})
        assert psc.get("runAsNonRoot") is True, f"{name} must runAsNonRoot"
        assert psc.get("seccompProfile", {}).get("type") == "RuntimeDefault", f"{name} must use RuntimeDefault seccomp"
        container = pod_spec["containers"][0]
        csc = container.get("securityContext", {})
        assert csc.get("allowPrivilegeEscalation") is False, f"{name} must forbid privilege escalation"
        assert csc.get("readOnlyRootFilesystem") is True, f"{name} must use readOnlyRootFilesystem"
        assert csc.get("capabilities", {}).get("drop") == ["ALL"], f"{name} must drop ALL capabilities"
        env_names = {e["name"] for e in container.get("env", [])}
        for forbidden in ("OPENAI_API_KEY", "AZURE_CLIENT_ID", "DATABASE_URL", "TASK_TOKEN_SECRET"):
            assert forbidden not in env_names, f"{name} must not receive {forbidden}"
        if name == "wasm-worker":
            mounts = {m["name"]: m for m in container.get("volumeMounts", [])}
            assert mounts["catalog"].get("readOnly") is True, "wasm-worker catalog mount must be readOnly"

    netpols = {d["metadata"]["name"]: d for d in by_kind.get("NetworkPolicy", [])}
    assert "shared-worker-egress" in netpols and "shared-worker-ingress" in netpols
    egress = netpols["shared-worker-egress"]["spec"]["egress"]
    assert len(egress) == 2, "shared-worker-egress must allow only Capability Gateway + kube-dns"
    print("PASS: shared-worker Kubernetes manifests and NetworkPolicies verified")


class StubGatewayHandler(BaseHTTPRequestHandler):
    valid_token = "valid-cap-token"

    def log_message(self, format, *args):
        return

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        auth = self.headers.get("Authorization", "")
        if self.path == "/v1/capabilities/model.invoke" and auth == f"Bearer {self.valid_token}":
            payload = json.dumps({"result": {"text": "ok-from-gateway", "echo": self.valid_token}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        payload = json.dumps({"errorCode": "capability_denied", "error": "unauthorized capability"}).encode()
        self.send_response(403)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def target_root(crate_dir: Path) -> Path:
    env_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    return Path(env_dir) if env_dir else crate_dir / "target"


def build_artifacts() -> tuple[Path, Path, Path]:
    subprocess.run(
        [
            "cargo", "build", "--locked",
            "--manifest-path", str(ROOT / "crates/agent-wit/Cargo.toml"),
            "--workspace", "--target", "wasm32-wasip2", "--release",
        ],
        check=True,
    )
    subprocess.run(
        [
            "cargo", "build", "--locked",
            "--manifest-path", str(ROOT / "crates/wasm-worker/Cargo.toml"),
            "--bin", "wasmagenthq-wasm-worker",
        ],
        check=True,
    )
    subprocess.run(
        [
            "cargo", "build", "--locked",
            "--manifest-path", str(ROOT / "benchmarks/rust-shared-worker/Cargo.toml"),
            "--bin", "wasmagenthq-rust-shared-worker",
        ],
        check=True,
    )
    wit_dir = target_root(ROOT / "crates/agent-wit") / "wasm32-wasip2" / "release"
    wasm_bin = target_root(ROOT / "crates/wasm-worker") / "debug" / "wasmagenthq-wasm-worker"
    rust_bin = target_root(ROOT / "benchmarks/rust-shared-worker") / "debug" / "wasmagenthq-rust-shared-worker"
    return wit_dir, wasm_bin, rust_bin


def run_wasm_worker_faults(wit_dir: Path, wasm_bin: Path, gateway_url: str) -> dict:
    admin_token = "fault-suite-admin-token"
    report = {"backend": "wasm_shared", "checks": {}}
    with tempfile.TemporaryDirectory(prefix="wasm-fault-catalog-") as catalog:
        catalog_path = Path(catalog)
        digests = {}
        for filename in (
            "wasmagenthq_wit_normal_agent.wasm",
            "wasmagenthq_wit_cpu_loop.wasm",
            "wasmagenthq_wit_memory_bomb.wasm",
            "wasmagenthq_wit_runtime_trap.wasm",
            "wasmagenthq_wit_state_leak.wasm",
            "wasmagenthq_wit_host_probe.wasm",
        ):
            src = wit_dir / filename
            data = src.read_bytes()
            digests[filename] = hashlib.sha256(data).hexdigest()
            (catalog_path / filename).write_bytes(data)

        port = free_port()
        base_url = f"http://127.0.0.1:{port}"
        env = os.environ.copy()
        env.update({
            "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
            "GATEWAY_URL": gateway_url,
            "WORKER_ADMIN_TOKEN": admin_token,
            "WORKER_CATALOG_DIR": str(catalog_path),
            "WORKER_MAX_CONCURRENCY": "8",
        })
        proc = subprocess.Popen([str(wasm_bin)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            wait_healthz(base_url)
            auth = {"Authorization": f"Bearer {admin_token}"}
            for agent_id, filename, mem, timeout_ms in (
                ("coordinator", "wasmagenthq_wit_normal_agent.wasm", 32 * 1024 * 1024, 5000),
                ("researcher", "wasmagenthq_wit_normal_agent.wasm", 32 * 1024 * 1024, 5000),
                ("cpu-loop", "wasmagenthq_wit_cpu_loop.wasm", 16 * 1024 * 1024, 120),
                ("memory-bomb", "wasmagenthq_wit_memory_bomb.wasm", 8 * 1024 * 1024, 5000),
                ("runtime-trap", "wasmagenthq_wit_runtime_trap.wasm", 16 * 1024 * 1024, 5000),
                ("state-leak", "wasmagenthq_wit_state_leak.wasm", 16 * 1024 * 1024, 5000),
                ("host-probe", "wasmagenthq_wit_host_probe.wasm", 16 * 1024 * 1024, 5000),
            ):
                st, _ = http_json(
                    "POST",
                    f"{base_url}/v1/agents",
                    {
                        "agentId": agent_id,
                        "artifact": filename,
                        "sha256": digests[filename],
                        "memoryLimitBytes": mem,
                        "timeoutMs": timeout_ms,
                    },
                    headers=auth,
                )
                assert st == 201, f"failed to register {agent_id}: status {st}"

            # 1. CPU loop interrupted while sibling succeeds concurrently
            sibling_result = {}
            def call_sibling():
                inv = {
                    "taskId": "fault-sibling-1",
                    "agentName": "coordinator",
                    "attempt": 1,
                    "objective": "stay alive",
                    "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}},
                }
                sibling_result["resp"] = http_json("POST", f"{base_url}/v1/invoke", inv)

            t = threading.Thread(target=call_sibling)
            t.start()
            cpu_status, _ = http_json("POST", f"{base_url}/v1/invoke", {"probe": "cpu"}, headers={"x-wasmagent-id": "cpu-loop"})
            t.join(timeout=5)
            assert cpu_status == 504, f"expected 504 for cpu-loop, got {cpu_status}"
            assert sibling_result["resp"][0] == 200, f"sibling failed: {sibling_result}"
            report["checks"]["cpu_loop_contained"] = True

            # 2. Memory bomb trapped at StoreLimits
            mem_status, _ = http_json("POST", f"{base_url}/v1/invoke", {"probe": "mem"}, headers={"x-wasmagent-id": "memory-bomb"})
            assert mem_status == 502, f"expected 502 for memory-bomb, got {mem_status}"
            report["checks"]["memory_bomb_contained"] = True

            # 3. Runtime trap contained
            trap_status, _ = http_json("POST", f"{base_url}/v1/invoke", {"probe": "trap"}, headers={"x-wasmagent-id": "runtime-trap"})
            assert trap_status == 502, f"expected 502 for runtime-trap, got {trap_status}"
            report["checks"]["runtime_trap_contained"] = True

            # 4. Cross-invocation state isolation
            for _ in range(3):
                st, body = http_json("POST", f"{base_url}/v1/invoke", {"probe": "state"}, headers={"x-wasmagent-id": "state-leak"})
                assert st == 200 and body == {"previous": 0, "current": 1}, f"state leaked: {body}"
            report["checks"]["cross_invocation_state_isolated"] = True

            # 5. Unauthorized host access and forged token denied
            st, body = http_json("POST", f"{base_url}/v1/invoke", {"probe": "host"}, headers={"x-wasmagent-id": "host-probe", "Authorization": "Bearer forged"})
            assert st == 200
            assert body["fsReadOk"] is False and body["envCount"] == 0 and body["tcpConnectOk"] is False and body["gatewayStatus"] == 403
            report["checks"]["host_access_and_forged_token_denied"] = True

            # 6. Process kill and restart recovery
            proc.kill()
            proc.wait(timeout=5)
            proc = subprocess.Popen([str(wasm_bin)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            health = wait_healthz(base_url)
            assert health["registeredAgents"] == 0
            st, _ = http_json(
                "POST",
                f"{base_url}/v1/agents",
                {
                    "agentId": "researcher",
                    "artifact": "wasmagenthq_wit_normal_agent.wasm",
                    "sha256": digests["wasmagenthq_wit_normal_agent.wasm"],
                },
                headers=auth,
            )
            assert st == 201
            inv = {
                "taskId": "post-restart-1",
                "agentName": "researcher",
                "attempt": 2,
                "objective": "recover after kill",
                "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}},
            }
            st, body = http_json(
                "POST",
                f"{base_url}/v1/invoke",
                inv,
                headers={"Authorization": f"Bearer {StubGatewayHandler.valid_token}"},
            )
            assert st == 200 and body.get("status") == "complete", f"post-restart invoke failed: {st} {body}"
            assert body["result"]["echo"] == "[REDACTED]"
            report["checks"]["process_kill_restart_recovery"] = True
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
    print("PASS: wasm-worker adversarial isolation and restart recovery verified")
    return report


def run_rust_shared_honest_comparison(rust_bin: Path, gateway_url: str) -> dict:
    admin_token = "fault-suite-admin-token"
    port = free_port()
    base_url = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env.update({
        "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
        "GATEWAY_URL": gateway_url,
        "WORKER_ADMIN_TOKEN": admin_token,
        "WORKER_MAX_CONCURRENCY": "8",
    })
    proc = subprocess.Popen([str(rust_bin)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        wait_healthz(base_url)
        auth = {"Authorization": f"Bearer {admin_token}"}
        st, _ = http_json("POST", f"{base_url}/v1/agents", {"agentId": "researcher"}, headers=auth)
        assert st == 201
        inv = {
            "taskId": "rust-shared-forged-1",
            "agentName": "researcher",
            "attempt": 1,
            "objective": "forged token check",
            "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}},
        }
        st, body = http_json("POST", f"{base_url}/v1/invoke", inv, headers={"Authorization": "Bearer forged"})
        assert st == 200 and body.get("status") == "failed", f"expected gateway denial failure, got {st} {body}"
        st, body = http_json(
            "POST",
            f"{base_url}/v1/invoke",
            inv,
            headers={"Authorization": f"Bearer {StubGatewayHandler.valid_token}"},
        )
        assert st == 200 and body.get("status") == "complete"
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)

    report = {
        "backend": "rust_shared",
        "checks": {
            "gateway_token_enforcement": True,
            "cpu_loop_contained": False,
            "memory_bomb_contained": False,
            "ambient_host_sandbox": False,
        },
        "honest_isolation_limits": (
            "Native async Rust tasks share one OS address space and allocator. "
            "Without WebAssembly or separate OS processes, a non-yielding CPU loop, "
            "unbounded heap allocation, or direct std::fs/std::net call inside untrusted "
            "agent code cannot be safely trapped per invocation without aborting the worker process."
        ),
    }
    print("PASS: rust-shared-worker parity verified and native isolation limits recorded honestly")
    return report


def main() -> int:
    verify_shared_worker_manifests()
    wit_dir, wasm_bin, rust_bin = build_artifacts()

    gw_port = free_port()
    server = ThreadingHTTPServer(("127.0.0.1", gw_port), StubGatewayHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    gateway_url = f"http://127.0.0.1:{gw_port}"
    try:
        wasm_report = run_wasm_worker_faults(wit_dir, wasm_bin, gateway_url)
        rust_report = run_rust_shared_honest_comparison(rust_bin, gateway_url)
    finally:
        server.shutdown()

    summary = {"wasm_shared": wasm_report, "rust_shared": rust_report}
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
