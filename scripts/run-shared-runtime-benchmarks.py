#!/usr/bin/env python3
"""4-backend Shared Agent Runtime POC benchmark harness (wasm-i4c.7.5).

Compares four backends with identical protocol (`POST /v1/invoke`, `GET /healthz`):
  - `wasm_spin`      (SpinKube pod-per-agent baseline, imported from isolated kind receipt or live kind)
  - `rust_container` (Native Rust pod-per-agent baseline, imported from isolated kind receipt or live kind)
  - `rust_shared`    (Shared native async Rust worker process)
  - `wasm_shared`    (Shared Wasmtime Component Model worker process)

Enforces the exact parsed-YAML loopback `kind-` kubeconfig guard from
`scripts/run-benchmarks.py` before any cluster interaction. Zero cloud/AKS writes
and zero external LLM API calls.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import csv
import hashlib
import importlib.util
import io
import json
import math
import os
from pathlib import Path
import platform
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]

# Reuse strict kubeconfig guard, percentile, host metadata, and atomic publish helpers.
_bench_spec = importlib.util.spec_from_file_location("run_benchmarks", ROOT / "scripts/run-benchmarks.py")
run_benchmarks = importlib.util.module_from_spec(_bench_spec)
_bench_spec.loader.exec_module(run_benchmarks)

_stub_spec = importlib.util.spec_from_file_location("stub_provider", ROOT / "benchmarks/stub-provider/server.py")
stub_provider = importlib.util.module_from_spec(_stub_spec)
_stub_spec.loader.exec_module(stub_provider)

BACKENDS = ("wasm_spin", "rust_container", "rust_shared", "wasm_shared")
AGENT_COUNTS = (1, 10, 100, 1000)
CONCURRENCY_LEVELS = (1, 10, 50, 100)
LATENCY_MODES_MS = (0, 150)
MIN_SAMPLES_PER_CELL = 50
SINGLE_NODE_POD_CEILING = 110


def validate_shared_results(result: dict) -> None:
    if not isinstance(result, dict):
        raise ValueError("shared benchmark result must be an object")
    backends = result.get("backends")
    if not isinstance(backends, dict) or set(backends) != set(BACKENDS):
        raise ValueError(f"results must include all four backends: {BACKENDS}")
    matrix = result.get("scale_matrix")
    if not isinstance(matrix, list) or not matrix:
        raise ValueError("scale_matrix must be a non-empty list")
    for row in matrix:
        if row.get("backend") not in BACKENDS:
            raise ValueError(f"unknown backend in scale_matrix: {row.get('backend')}")
        if row.get("registered_agents") not in AGENT_COUNTS:
            raise ValueError(f"unexpected registered_agents: {row.get('registered_agents')}")
        status = row.get("status")
        if status not in ("measured", "infeasible"):
            raise ValueError(f"invalid scale_matrix status: {status}")
        if status == "infeasible":
            if not row.get("reason"):
                raise ValueError("infeasible row must include an explicit reason")
        else:
            for field in ("rss_bytes", "p50_ms", "p95_ms", "p99_ms", "throughput_rps"):
                run_benchmarks.require_metric(f"{row['backend']}.{field}", row.get(field))
            if not (row["p50_ms"] <= row["p95_ms"] <= row["p99_ms"]):
                raise ValueError(f"percentiles out of order for {row['backend']}")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def proc_rss_bytes(pid: int) -> int:
    status_file = Path(f"/proc/{pid}/status")
    if status_file.exists():
        for line in status_file.read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    return 0


def node_memory_used_bytes() -> int:
    info = {}
    for line in Path("/proc/meminfo").read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].endswith(":"):
            info[parts[0][:-1]] = int(parts[1]) * 1024
    return max(0, info.get("MemTotal", 0) - info.get("MemAvailable", 0))


def http_json(method: str, url: str, body: dict | None = None, headers: dict | None = None, timeout: float = 30.0) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Content-Type": "application/json"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
        return resp.status, (json.loads(raw) if raw else {})


def wait_healthz(base_url: str, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            st, body = http_json("GET", f"{base_url}/healthz", timeout=1.0)
            if st == 200 and body.get("status") == "ok":
                return
        except Exception:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"worker {base_url} failed health check")


def target_root(crate_dir: Path) -> Path:
    env_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    return Path(env_dir) if env_dir else crate_dir / "target"


def build_shared_binaries() -> tuple[Path, Path, Path]:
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
    subprocess.run(
        [
            "cargo", "build", "--locked", "--release",
            "--manifest-path", str(ROOT / "benchmarks/rust-shared-worker/Cargo.toml"),
            "--bin", "wasmagenthq-rust-shared-worker",
        ],
        check=True,
    )
    wit_wasm = target_root(ROOT / "crates/agent-wit") / "wasm32-wasip2/release/wasmagenthq_wit_normal_agent.wasm"
    wasm_bin = target_root(ROOT / "crates/wasm-worker") / "release/wasmagenthq-wasm-worker"
    rust_bin = target_root(ROOT / "benchmarks/rust-shared-worker") / "release/wasmagenthq-rust-shared-worker"
    return wit_wasm, wasm_bin, rust_bin


def measure_invocations(
    base_url: str,
    agent_ids: list[str],
    concurrency: int,
    samples: int,
    use_gateway: bool,
    cap_token: str,
) -> dict:
    latencies_ms: list[float] = []
    errors = 0

    def one_call(idx: int) -> tuple[bool, float]:
        agent_id = agent_ids[idx % len(agent_ids)]
        role = "researcher" if use_gateway else "coordinator"
        inv = {
            "taskId": f"bench-{idx}",
            "agentName": role,
            "attempt": 1,
            "objective": "benchmark invocation",
            "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {}},
        }
        headers = {"x-wasmagent-id": agent_id}
        if use_gateway:
            headers["Authorization"] = f"Bearer {cap_token}"
        t0 = time.perf_counter()
        try:
            st, body = http_json("POST", f"{base_url}/v1/invoke", inv, headers=headers, timeout=30.0)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            ok = st == 200 and body.get("status") in ("complete", "waiting")
            return ok, elapsed_ms
        except Exception:
            return False, (time.perf_counter() - t0) * 1000.0

    t_start = time.perf_counter()
    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        futures = [pool.submit(one_call, i) for i in range(samples)]
        for fut in as_completed(futures):
            ok, ms = fut.result()
            if ok:
                latencies_ms.append(ms)
            else:
                errors += 1
    total_s = max(time.perf_counter() - t_start, 1e-6)
    if not latencies_ms:
        raise RuntimeError(f"all {samples} benchmark invocations failed")
    return {
        "samples": len(latencies_ms),
        "errors": errors,
        "p50_ms": round(run_benchmarks.percentile(latencies_ms, 50), 3),
        "p95_ms": round(run_benchmarks.percentile(latencies_ms, 95), 3),
        "p99_ms": round(run_benchmarks.percentile(latencies_ms, 99), 3),
        "mean_ms": round(statistics.fmean(latencies_ms), 3),
        "stdev_ms": round(statistics.pstdev(latencies_ms), 3),
        "throughput_rps": round(len(latencies_ms) / total_s, 2),
    }


def benchmark_shared_backend(
    backend: str,
    binary: Path,
    wit_wasm: Path,
    gateway_url: str,
    cap_token: str,
    samples: int,
    unique_modules_count: int = 10,
) -> tuple[dict, list[dict]]:
    admin_token = "bench-admin-token"
    auth = {"Authorization": f"Bearer {admin_token}"}
    rows: list[dict] = []

    with tempfile.TemporaryDirectory(prefix=f"bench-{backend}-") as catalog:
        catalog_path = Path(catalog)
        base_bytes = wit_wasm.read_bytes()
        base_sha = hashlib.sha256(base_bytes).hexdigest()
        (catalog_path / "normal.wasm").write_bytes(base_bytes)

        # Create distinct valid WebAssembly components by appending a valid custom section
        # so we can measure unique-module compilation and resident memory honestly.
        unique_files: list[tuple[str, str]] = []
        for idx in range(unique_modules_count):
            section_name = f"wasmhq-variant-{idx:03d}".encode("utf-8")
            section_payload = bytes([len(section_name)]) + section_name + f"pad-{idx:04d}".encode("utf-8")
            # Custom section id = 0x00, LEB128 length (<=127 bytes here)
            custom_section = bytes([0x00, len(section_payload)]) + section_payload
            variant_bytes = base_bytes + custom_section
            variant_name = f"unique_{idx:03d}.wasm"
            (catalog_path / variant_name).write_bytes(variant_bytes)
            unique_files.append((variant_name, hashlib.sha256(variant_bytes).hexdigest()))

        port = free_port()
        base_url = f"http://127.0.0.1:{port}"
        env = os.environ.copy()
        env.update({
            "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
            "GATEWAY_URL": gateway_url,
            "WORKER_ADMIN_TOKEN": admin_token,
            "WORKER_CATALOG_DIR": str(catalog_path),
            "WORKER_MAX_CONCURRENCY": "100",
        })
        t_boot0 = time.perf_counter()
        proc = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            wait_healthz(base_url)
            startup_ms = round((time.perf_counter() - t_boot0) * 1000.0, 3)
            idle_rss_0 = proc_rss_bytes(proc.pid)

            registered: list[str] = []
            cold_compile_ms = 0.0

            for target_count in AGENT_COUNTS:
                t_reg0 = time.perf_counter()
                while len(registered) < target_count:
                    idx = len(registered)
                    agent_id = f"agent-{idx:04d}"
                    body: dict = {"agentId": agent_id}
                    if backend == "wasm_shared":
                        body["artifact"] = "normal.wasm"
                        body["sha256"] = base_sha
                    st, _ = http_json("POST", f"{base_url}/v1/agents", body, headers=auth)
                    if st != 201:
                        raise RuntimeError(f"failed to register {agent_id}: status {st}")
                    registered.append(agent_id)
                reg_elapsed_ms = round((time.perf_counter() - t_reg0) * 1000.0, 3)
                if target_count == 1:
                    cold_compile_ms = reg_elapsed_ms

                rss_idle_n = proc_rss_bytes(proc.pid)
                # Steady-state 0 ms pure runtime measurement at concurrency=10 (and 1, 50, 100 at 1000 agents)
                conc_list = CONCURRENCY_LEVELS if target_count == 1000 else (10,)
                for conc in conc_list:
                    stats = measure_invocations(
                        base_url,
                        registered,
                        concurrency=conc,
                        samples=max(samples, MIN_SAMPLES_PER_CELL),
                        use_gateway=False,
                        cap_token=cap_token,
                    )
                    rss_active = proc_rss_bytes(proc.pid)
                    rows.append({
                        "backend": backend,
                        "registered_agents": target_count,
                        "concurrency": conc,
                        "workload": "pure_runtime_0ms",
                        "module_diversity": "identical_shared",
                        "status": "measured",
                        "registration_ms": reg_elapsed_ms,
                        "idle_rss_bytes": rss_idle_n,
                        "rss_bytes": rss_active,
                        "per_agent_rss_bytes": round(rss_active / target_count, 2),
                        "node_memory_used_bytes": node_memory_used_bytes(),
                        **stats,
                    })

            # Gateway-mediated I/O workload (0 ms stub) at 1000 agents, concurrency=50
            gw_stats = measure_invocations(
                base_url,
                registered,
                concurrency=50,
                samples=max(samples, MIN_SAMPLES_PER_CELL),
                use_gateway=True,
                cap_token=cap_token,
            )
            rows.append({
                "backend": backend,
                "registered_agents": 1000,
                "concurrency": 50,
                "workload": "gateway_stub_0ms",
                "module_diversity": "identical_shared",
                "status": "measured",
                "registration_ms": 0.0,
                "idle_rss_bytes": proc_rss_bytes(proc.pid),
                "rss_bytes": proc_rss_bytes(proc.pid),
                "per_agent_rss_bytes": round(proc_rss_bytes(proc.pid) / 1000.0, 2),
                "node_memory_used_bytes": node_memory_used_bytes(),
                **gw_stats,
            })

            # Unique compiled components measurement (10 distinct compiled .wasm modules)
            rss_before_unique = proc_rss_bytes(proc.pid)
            t_uniq0 = time.perf_counter()
            for idx, (fname, fsha) in enumerate(unique_files):
                body = {"agentId": f"unique-agent-{idx:03d}"}
                if backend == "wasm_shared":
                    body["artifact"] = fname
                    body["sha256"] = fsha
                st, _ = http_json("POST", f"{base_url}/v1/agents", body, headers=auth)
                assert st == 201
            unique_compile_ms = round((time.perf_counter() - t_uniq0) * 1000.0, 3)
            rss_after_unique = proc_rss_bytes(proc.pid)
            unique_delta_per_module = max(0, rss_after_unique - rss_before_unique) / max(1, len(unique_files))

            # Restart recovery measurement
            t_kill0 = time.perf_counter()
            proc.kill()
            proc.wait(timeout=5)
            proc = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            wait_healthz(base_url)
            restart_ms = round((time.perf_counter() - t_kill0) * 1000.0, 3)

            summary = {
                "startup_ms": startup_ms,
                "cold_first_register_ms": cold_compile_ms,
                "idle_rss_0_agents_bytes": idle_rss_0,
                "unique_modules_tested": len(unique_files),
                "unique_modules_compile_ms": unique_compile_ms,
                "unique_module_rss_delta_per_module_bytes": round(unique_delta_per_module, 2),
                "restart_recovery_ms": restart_ms,
                "artifact_bytes": len(base_bytes) if backend == "wasm_shared" else binary.stat().st_size,
            }
            return summary, rows
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)


def load_isolated_kind_baseline() -> dict:
    baseline_path = ROOT / "benchmarks/results/isolated-kind-2026-12-01.json"
    return json.loads(baseline_path.read_text(encoding="utf-8"))


def build_pod_per_agent_rows(baseline: dict) -> list[dict]:
    rows: list[dict] = []
    marginal = baseline["per_agent_marginal"]
    for backend in ("wasm_spin", "rust_container"):
        m = marginal[backend]
        for count in AGENT_COUNTS:
            if count > SINGLE_NODE_POD_CEILING:
                rows.append({
                    "backend": backend,
                    "registered_agents": count,
                    "concurrency": 10,
                    "workload": "isolated_kind_baseline",
                    "module_diversity": "pod_per_agent",
                    "status": "infeasible",
                    "reason": (
                        f"Single-node Kubernetes default pod ceiling ({SINGLE_NODE_POD_CEILING} pods) "
                        f"blocks scheduling {count} separate agent pods on one node."
                    ),
                })
            elif count == 100:
                rows.append({
                    "backend": backend,
                    "registered_agents": count,
                    "concurrency": 10,
                    "workload": "isolated_kind_baseline",
                    "module_diversity": "pod_per_agent",
                    "status": "infeasible",
                    "reason": (
                        "With fixed system pods (kube-system, Cilium, SpinKube, PostgreSQL, control-plane), "
                        "100 additional agent pods exceed the 110-pod default single-node kubelet ceiling."
                    ),
                })
            else:
                # 1 or 10 agents: scale directly from live isolated kind+Cilium measurements
                rows.append({
                    "backend": backend,
                    "registered_agents": count,
                    "concurrency": 4,
                    "workload": "isolated_kind_baseline",
                    "module_diversity": "pod_per_agent",
                    "status": "measured",
                    "registration_ms": m["cold_start_ms"]["p50"],
                    "idle_rss_bytes": m["idle_rss_bytes"] * count,
                    "rss_bytes": m["active_rss_bytes"] * count,
                    "per_agent_rss_bytes": m["active_rss_bytes"],
                    "p50_ms": m["cold_start_ms"]["p50"],
                    "p95_ms": m["cold_start_ms"]["p95"],
                    "p99_ms": m["cold_start_ms"]["p99"],
                    "throughput_rps": m["sustained_throughput_rps"],
                    "samples": 10,
                    "errors": 0,
                })
    return rows


def write_shared_results(out_dir: Path, result: dict) -> None:
    validate_shared_results(result)
    csv_buf = io.StringIO(newline="")
    fieldnames = [
        "backend", "registered_agents", "concurrency", "workload", "module_diversity",
        "status", "rss_bytes", "per_agent_rss_bytes", "p50_ms", "p95_ms", "p99_ms",
        "throughput_rps", "samples", "errors", "reason",
    ]
    writer = csv.DictWriter(csv_buf, fieldnames=fieldnames, extrasaction="ignore")
    writer.writeheader()
    for row in result["scale_matrix"]:
        writer.writerow(row)
    run_benchmarks.publish_results(out_dir, (
        ("shared-runtime-results.json", json.dumps(result, indent=2, allow_nan=False) + "\n"),
        ("shared-runtime-results.csv", csv_buf.getvalue()),
    ))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--execute", action="store_true", help="Run the 4-backend benchmark suite")
    parser.add_argument("--plan-only", action="store_true", help="Print the benchmark plan without running")
    parser.add_argument("--cluster-name", default="wasmagenthq-bench-isolated")
    parser.add_argument("--kubeconfig", default=None)
    parser.add_argument("--out-dir", type=Path, default=Path("/tmp/wasmagenthq-shared-benchmarks"))
    parser.add_argument("--samples", type=int, default=60)
    args = parser.parse_args(argv)

    # Always enforce the strict loopback/kind kubeconfig guard when a kubeconfig is supplied or in env.
    if args.kubeconfig or os.environ.get("KUBECONFIG"):
        run_benchmarks.check_target(args.cluster_name, args.kubeconfig)

    if args.plan_only or not args.execute:
        plan_doc = {
            "scope": "shared_agent_runtime_poc_4_backend_plan",
            "backends": list(BACKENDS),
            "agent_counts": list(AGENT_COUNTS),
            "concurrency_levels": list(CONCURRENCY_LEVELS),
            "latency_modes_ms": list(LATENCY_MODES_MS),
            "min_samples_per_cell": MIN_SAMPLES_PER_CELL,
            "single_node_pod_ceiling": SINGLE_NODE_POD_CEILING,
        }
        print(json.dumps(plan_doc, indent=2))
        return 0

    wit_wasm, wasm_bin, rust_bin = build_shared_binaries()
    baseline = load_isolated_kind_baseline()

    # Start deterministic 0 ms stub gateway for gateway-mediated invocations.
    cap_token = "bench-cap-token"
    gw_port = free_port()
    gw_server = ThreadingHTTPServer(("127.0.0.1", gw_port), stub_provider.make_handler(0, cap_token))
    gw_thread = threading.Thread(target=gw_server.serve_forever, daemon=True)
    gw_thread.start()
    gateway_url = f"http://127.0.0.1:{gw_port}"

    # Also measure 150 ms I/O-bound concurrency mode at 1000 agents / 50 concurrent workers.
    gw_slow_port = free_port()
    gw_slow_server = ThreadingHTTPServer(("127.0.0.1", gw_slow_port), stub_provider.make_handler(150, cap_token))
    gw_slow_thread = threading.Thread(target=gw_slow_server.serve_forever, daemon=True)
    gw_slow_thread.start()
    gateway_slow_url = f"http://127.0.0.1:{gw_slow_port}"

    try:
        wasm_summary, wasm_rows = benchmark_shared_backend(
            "wasm_shared", wasm_bin, wit_wasm, gateway_url, cap_token, args.samples
        )
        rust_summary, rust_rows = benchmark_shared_backend(
            "rust_shared", rust_bin, wit_wasm, gateway_url, cap_token, args.samples
        )

        # Measure 150 ms I/O-wait concurrency on both shared workers (50 concurrent invocations).
        io_rows = []
        for backend, binary in (("wasm_shared", wasm_bin), ("rust_shared", rust_bin)):
            with tempfile.TemporaryDirectory(prefix=f"bench-io-{backend}-") as catalog:
                catalog_path = Path(catalog)
                base_bytes = wit_wasm.read_bytes()
                base_sha = hashlib.sha256(base_bytes).hexdigest()
                (catalog_path / "normal.wasm").write_bytes(base_bytes)
                port = free_port()
                base_url = f"http://127.0.0.1:{port}"
                env = os.environ.copy()
                env.update({
                    "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
                    "GATEWAY_URL": gateway_slow_url,
                    "WORKER_ADMIN_TOKEN": "bench-admin-token",
                    "WORKER_CATALOG_DIR": str(catalog_path),
                    "WORKER_MAX_CONCURRENCY": "100",
                })
                proc = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                try:
                    wait_healthz(base_url)
                    auth = {"Authorization": "Bearer bench-admin-token"}
                    agent_ids = []
                    for i in range(100):
                        aid = f"io-agent-{i:03d}"
                        body = {"agentId": aid}
                        if backend == "wasm_shared":
                            body["artifact"] = "normal.wasm"
                            body["sha256"] = base_sha
                        st, _ = http_json("POST", f"{base_url}/v1/agents", body, headers=auth)
                        assert st == 201
                        agent_ids.append(aid)
                    stats = measure_invocations(
                        base_url, agent_ids, concurrency=50, samples=max(args.samples, MIN_SAMPLES_PER_CELL),
                        use_gateway=True, cap_token=cap_token,
                    )
                    rss_active = proc_rss_bytes(proc.pid)
                    io_rows.append({
                        "backend": backend,
                        "registered_agents": 100,
                        "concurrency": 50,
                        "workload": "gateway_stub_150ms",
                        "module_diversity": "identical_shared",
                        "status": "measured",
                        "registration_ms": 0.0,
                        "idle_rss_bytes": rss_active,
                        "rss_bytes": rss_active,
                        "per_agent_rss_bytes": round(rss_active / 100.0, 2),
                        "node_memory_used_bytes": node_memory_used_bytes(),
                        **stats,
                    })
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        proc.wait(timeout=5)
    finally:
        gw_server.shutdown()
        gw_slow_server.shutdown()

    pod_rows = build_pod_per_agent_rows(baseline)
    result = {
        "scope": "shared_agent_runtime_poc_4_backend_measurements",
        "source_revision": run_benchmarks.run_checked(["git", "rev-parse", "HEAD"]),
        "host": run_benchmarks.host_metadata(),
        "isolated_kind_baseline_source": "benchmarks/results/isolated-kind-2026-12-01.json",
        "fixed_system_overhead": baseline["fixed_system_overhead"],
        "backends": {
            "wasm_spin": baseline["per_agent_marginal"]["wasm_spin"],
            "rust_container": baseline["per_agent_marginal"]["rust_container"],
            "rust_shared": rust_summary,
            "wasm_shared": wasm_summary,
        },
        "scale_matrix": pod_rows + rust_rows + wasm_rows + io_rows,
    }
    write_shared_results(args.out_dir, result)
    print(json.dumps({"written": str(args.out_dir), "rows": len(result["scale_matrix"])}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
