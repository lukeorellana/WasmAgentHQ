#!/usr/bin/env python3
"""Live end-to-end integration proof for @wasmagenthq/client + WasmAgentHQAdapter
against real running binaries (crates/wasm-worker + Capability Gateway +
control-plane App API + PostgreSQL 17) — zero in-memory mocks for WasmHQ.

Implements Beads task wasm-i4c.9.3.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
COMP_DIR = ROOT / "benchmarks/competitive"
sys.path.insert(0, str(COMP_DIR))
import common_stubs  # noqa: E402


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def target_root(crate_dir: Path) -> Path:
    env_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    return Path(env_dir) if env_dir else crate_dir / "target"


def http_json(method: str, url: str, body: dict | None = None, headers: dict | None = None) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Content-Type": "application/json"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    with urllib.request.urlopen(req, timeout=15) as resp:
        raw = resp.read().decode("utf-8")
        return resp.status, (json.loads(raw) if raw else {})


def wait_healthz(base_url: str, timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            st, body = http_json("GET", f"{base_url}/healthz")
            if st == 200 and body.get("status") == "ok":
                return
        except Exception:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"wasm-worker not healthy at {base_url}")


def main() -> int:
    db_url = os.environ.get("TEST_DATABASE_URL", "").strip()
    if not db_url:
        raise RuntimeError("TEST_DATABASE_URL is required for live E2E integration")

    # 1. Build wasm32-wasip2 normal-agent guest + wasm-worker binary
    subprocess.run(
        [
            "cargo", "build", "--locked", "--release",
            "--manifest-path", str(ROOT / "crates/agent-wit/Cargo.toml"),
            "--workspace", "--target", "wasm32-wasip2",
        ],
        check=True,
    )
    subprocess.run(
        [
            "cargo", "build", "--locked", "--release",
            "--manifest-path", str(ROOT / "crates/wasm-worker/Cargo.toml"),
            "--bin", "wasmagenthq-wasm-worker",
        ],
        check=True,
    )

    guest_path = target_root(ROOT / "crates/agent-wit") / "wasm32-wasip2/release/wasmagenthq_wit_normal_agent.wasm"
    worker_bin = target_root(ROOT / "crates/wasm-worker") / "release/wasmagenthq-wasm-worker"
    admin_token = "live-e2e-admin-token"
    cap_token = "live-e2e-cap-token"

    with common_stubs.LocalStubServer(common_stubs.StubConfig(expected_token=cap_token)) as stub:
        with tempfile.TemporaryDirectory(prefix="live-e2e-cat-") as cat_dir:
            cat = Path(cat_dir)
            raw = guest_path.read_bytes()
            digest = hashlib.sha256(raw).hexdigest()
            (cat / "normal.wasm").write_bytes(raw)

            port = free_port()
            worker_url = f"http://127.0.0.1:{port}"
            env = os.environ.copy()
            env.update({
                "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
                "GATEWAY_URL": stub.base_url,
                "WORKER_ADMIN_TOKEN": admin_token,
                "WORKER_CATALOG_DIR": str(cat),
                "WORKER_MAX_CACHED_COMPONENTS": "8",
                "WORKER_MAX_CACHE_BYTES": str(64 * 1024 * 1024),
            })
            proc = subprocess.Popen([str(worker_bin)], env=env)
            try:
                wait_healthz(worker_url)
                st, _ = http_json(
                    "POST",
                    f"{worker_url}/v1/agents",
                    {
                        "agentId": "researcher",
                        "artifact": "normal.wasm",
                        "sha256": digest,
                        "memoryLimitBytes": 32 * 1024 * 1024,
                        "timeoutMs": 5000,
                    },
                    headers={"Authorization": f"Bearer {admin_token}"},
                )
                assert st == 201, f"failed to register researcher on wasm-worker: {st}"

                test_env = os.environ.copy()
                test_env["TEST_DATABASE_URL"] = db_url
                test_env["SDK_TEST_WASM_WORKER_URL"] = worker_url
                test_env["SDK_TEST_CAP_TOKEN"] = cap_token
                subprocess.run(
                    [
                        "cargo", "test", "--locked",
                        "--manifest-path", str(ROOT / "crates/control-plane/Cargo.toml"),
                        "--test", "app_api_postgres",
                        "typescript_sdk_live_contract",
                        "--", "--exact", "--ignored", "--nocapture",
                    ],
                    env=test_env,
                    check=True,
                )
                print("PASS: live @wasmagenthq/client + WasmAgentHQAdapter + PostgreSQL 17 + wasm-worker E2E verified")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=5)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
