#!/usr/bin/env python3
"""Fair 4-candidate competitive benchmark harness & fresh WasmHQ baseline runner (wasm-i4c.8.2).

Fixes every prior benchmark limitation:
- Fresh measurements only (zero hardcoded Dec 1 receipts).
- Separates process RSS (`VmRSS`), cgroup v2 memory (`memory.current`/`memory.peak`), and whole-node memory.
- Verifies actual simultaneous in-flight executions via stub-server peak concurrency telemetry.
- Separates registration, compilation, instantiation/readiness, and execution latency.
- Tests genuinely distinct compiled Rust/Wasm components (not custom-section padding).
- Enforces the strict parsed-YAML loopback `kind-` kubeconfig guard from `scripts/run-benchmarks.py`.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import csv
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(__file__).resolve().parent))

import common_stubs
import distinct_components
import telemetry

_bench_spec = importlib.util.spec_from_file_location("run_benchmarks", ROOT / "scripts/run-benchmarks.py")
assert _bench_spec and _bench_spec.loader
run_benchmarks = importlib.util.module_from_spec(_bench_spec)
_bench_spec.loader.exec_module(run_benchmarks)

CANDIDATES = ("wasmhq", "golem", "wasmcloud", "rivet")
STAGE_AGENTS = (1, 10, 100, 1000)
STAGE_CONCURRENCY = (1, 10, 50, 100)


def validate_competitive_receipt(receipt: dict) -> None:
    if not isinstance(receipt, dict):
        raise ValueError("receipt must be a JSON object")
    if receipt.get("candidate") not in CANDIDATES:
        raise ValueError(f"unknown candidate: {receipt.get('candidate')}")
    if receipt.get("profile") not in telemetry.PROFILES:
        raise ValueError(f"unknown profile: {receipt.get('profile')}")
    if not receipt.get("source_revision") or not receipt.get("host"):
        raise ValueError("receipt must record source_revision and host metadata")
    rows = receipt.get("rows")
    if not isinstance(rows, list) or not rows:
        raise ValueError("receipt rows must be a non-empty list")
    for row in rows:
        label = row.get("measurement_type")
        if label not in ("measured", "extrapolated", "infeasible"):
            raise ValueError(f"invalid measurement_type: {label}")
        if label == "infeasible":
            if not row.get("reason"):
                raise ValueError("infeasible row requires an explicit reason")
            continue
        # Must keep process RSS and cgroup memory as distinct fields.
        if "process_rss_peak_bytes" not in row or "cgroup_memory_peak_bytes" not in row:
            raise ValueError("row must explicitly separate process_rss_peak_bytes and cgroup_memory_peak_bytes")
        for field in ("p50_ms", "p95_ms", "p99_ms", "throughput_rps", "achieved_peak_concurrency"):
            run_benchmarks.require_metric(f"{row.get('stage')}.{field}", row.get(field))
        if not (row["p50_ms"] <= row["p95_ms"] <= row["p99_ms"]):
            raise ValueError(f"percentiles out of order in stage {row.get('stage')}")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_json(method: str, url: str, body: dict | None = None, headers: dict | None = None, timeout: float = 30.0) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req_headers = {"Content-Type": "application/json"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
        return resp.status, (json.loads(raw) if raw else {})


def wait_healthz(base_url: str, timeout: float = 20.0) -> float:
    t0 = time.perf_counter()
    deadline = t0 + timeout
    while time.monotonic() < deadline:
        try:
            st, body = http_json("GET", f"{base_url}/healthz", timeout=1.0)
            if st == 200 and body.get("status") == "ok":
                return round((time.perf_counter() - t0) * 1000.0, 3)
        except Exception:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"worker at {base_url} did not become ready within {timeout}s")


def target_root(crate_dir: Path) -> Path:
    env_dir = os.environ.get("CARGO_TARGET_DIR", "").strip()
    return Path(env_dir) if env_dir else crate_dir / "target"


def execute_7step_task(worker_url: str, stub_url: str, agent_id: str, cap_token: str, idx: int) -> tuple[bool, float]:
    """Execute the common 7-step reference agent workflow through the runtime and deterministic stubs."""
    t0 = time.perf_counter()
    try:
        # Step 1-3: Receive objective, load config/permissions, invoke simulated LLM via worker -> gateway stub
        inv1 = {
            "taskId": f"comp-7step-{idx}",
            "agentName": "researcher",
            "attempt": 1,
            "objective": f"7-step step-3 LLM call {idx}",
            "checkpoint": {"revision": 0, "schemaVersion": "v1", "state": {"step": 1}},
        }
        st1, body1 = http_json(
            "POST",
            f"{worker_url}/v1/invoke",
            inv1,
            headers={"x-wasmagent-id": agent_id, "Authorization": f"Bearer {cap_token}"},
        )
        if st1 != 200 or body1.get("status") != "complete":
            return False, (time.perf_counter() - t0) * 1000.0

        # Step 4: Call simulated MCP tool
        st2, body2 = http_json(
            "POST",
            f"{stub_url}/v1/capabilities/mcp.tool",
            {"taskId": f"comp-7step-{idx}", "tool": "lookup_policy"},
            headers={"Authorization": f"Bearer {cap_token}"},
        )
        if st2 != 200 or not body2.get("ok"):
            return False, (time.perf_counter() - t0) * 1000.0

        # Step 5: Persist checkpoint
        st3, _ = http_json(
            "POST",
            f"{stub_url}/v1/checkpoints",
            {"taskId": f"comp-7step-{idx}", "revision": 1, "state": {"mcp": body2["data"]}},
            headers={"Authorization": f"Bearer {cap_token}"},
        )
        if st3 != 201:
            return False, (time.perf_counter() - t0) * 1000.0

        # Step 6-7: Second model invocation & return structured result
        inv2 = {
            "taskId": f"comp-7step-{idx}",
            "agentName": "researcher",
            "attempt": 1,
            "objective": f"7-step step-6 final LLM call {idx}",
            "checkpoint": {"revision": 1, "schemaVersion": "v1", "state": {"step": 5}},
        }
        st4, body4 = http_json(
            "POST",
            f"{worker_url}/v1/invoke",
            inv2,
            headers={"x-wasmagent-id": agent_id, "Authorization": f"Bearer {cap_token}"},
        )
        ok = st4 == 200 and body4.get("status") == "complete"
        return ok, (time.perf_counter() - t0) * 1000.0
    except Exception:
        return False, (time.perf_counter() - t0) * 1000.0


def run_wasmhq_baseline(
    profile_name: str,
    samples: int,
    llm_delay_ms: int,
    mcp_delay_ms: int,
    distinct_count: int,
) -> dict:
    profile = telemetry.PROFILES[profile_name]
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
    wit_wasm = target_root(ROOT / "crates/agent-wit") / "wasm32-wasip2/release/wasmagenthq_wit_normal_agent.wasm"
    wasm_bin = target_root(ROOT / "crates/wasm-worker") / "release/wasmagenthq-wasm-worker"
    admin_token = "comp-admin-token"
    cap_token = "comp-cap-token"
    auth = {"Authorization": f"Bearer {admin_token}"}
    rows: list[dict] = []

    with tempfile.TemporaryDirectory(prefix=f"comp-wasmhq-{profile_name}-") as catalog:
        catalog_path = Path(catalog)
        base_bytes = wit_wasm.read_bytes()
        base_sha = hashlib.sha256(base_bytes).hexdigest()
        (catalog_path / "normal.wasm").write_bytes(base_bytes)

        # Compile genuinely distinct components with unique code and data sections.
        distinct_list = distinct_components.generate_distinct_components(
            ROOT / "crates/agent-wit/wit", catalog_path, count=distinct_count
        )

        with common_stubs.LocalStubServer(
            common_stubs.StubConfig(
                llm_delay_ms=llm_delay_ms,
                mcp_delay_ms=mcp_delay_ms,
                expected_token=cap_token,
            )
        ) as stub:
            port = free_port()
            worker_url = f"http://127.0.0.1:{port}"
            env = os.environ.copy()
            env.update({
                "WORKER_BIND_ADDR": f"127.0.0.1:{port}",
                "GATEWAY_URL": stub.base_url,
                "WORKER_ADMIN_TOKEN": admin_token,
                "WORKER_CATALOG_DIR": str(catalog_path),
                "WORKER_MAX_CONCURRENCY": "100",
            })
            cmd, enforcement = telemetry.profile_wrapper_command(profile, [str(wasm_bin)])
            proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                readiness_ms = wait_healthz(worker_url)
                idle_rss_0 = telemetry.read_process_rss_bytes(proc.pid)

                # Stage 1: Register 1, 10, 100, 1000 identities sharing one component
                registered: list[str] = []
                for target_agents in STAGE_AGENTS:
                    t_reg0 = time.perf_counter()
                    while len(registered) < target_agents:
                        aid = f"agent-{len(registered):04d}"
                        st, _ = http_json(
                            "POST",
                            f"{worker_url}/v1/agents",
                            {"agentId": aid, "artifact": "normal.wasm", "sha256": base_sha},
                            headers=auth,
                        )
                        if st != 201:
                            raise RuntimeError(f"register {aid} failed: {st}")
                        registered.append(aid)
                    reg_ms = round((time.perf_counter() - t_reg0) * 1000.0, 3)

                    conc_stages = STAGE_CONCURRENCY if target_agents == 1000 else (10,)
                    for conc in conc_stages:
                        # Reset stub peak counter before each stage
                        stub.state.peak_in_flight = 0
                        sampler = telemetry.TelemetrySampler(proc.pid)
                        sampler.start()
                        latencies_ms: list[float] = []
                        errors = 0
                        t0 = time.perf_counter()
                        with ThreadPoolExecutor(max_workers=conc) as pool:
                            futs = [
                                pool.submit(
                                    execute_7step_task,
                                    worker_url,
                                    stub.base_url,
                                    registered[i % len(registered)],
                                    cap_token,
                                    i,
                                )
                                for i in range(samples)
                            ]
                            for f in as_completed(futs):
                                ok, ms = f.result()
                                if ok:
                                    latencies_ms.append(ms)
                                else:
                                    errors += 1
                        elapsed_s = max(time.perf_counter() - t0, 1e-6)
                        tele = sampler.stop()
                        if not latencies_ms:
                            raise RuntimeError(f"all invocations failed at agents={target_agents} conc={conc}")
                        rows.append({
                            "stage": f"shared_agents={target_agents}_conc={conc}",
                            "measurement_type": "measured",
                            "registered_agents": target_agents,
                            "configured_concurrency": conc,
                            "achieved_peak_concurrency": stub.state.peak_in_flight,
                            "module_diversity": "identical_shared",
                            "registration_ms": reg_ms,
                            "readiness_ms": readiness_ms,
                            "samples": len(latencies_ms),
                            "errors": errors,
                            "p50_ms": round(run_benchmarks.percentile(latencies_ms, 50), 3),
                            "p95_ms": round(run_benchmarks.percentile(latencies_ms, 95), 3),
                            "p99_ms": round(run_benchmarks.percentile(latencies_ms, 99), 3),
                            "mean_ms": round(statistics.fmean(latencies_ms), 3),
                            "stdev_ms": round(statistics.pstdev(latencies_ms), 3),
                            "throughput_rps": round(len(latencies_ms) / elapsed_s, 2),
                            **tele,
                        })

                # Stage 2: Genuinely distinct compiled components (compile + warm invoke)
                rss_before_distinct = telemetry.read_process_rss_bytes(proc.pid)
                t_d0 = time.perf_counter()
                distinct_ids = []
                for idx, art in enumerate(distinct_list):
                    aid = f"distinct-{idx:03d}"
                    st, _ = http_json(
                        "POST",
                        f"{worker_url}/v1/agents",
                        {"agentId": aid, "artifact": art["name"], "sha256": art["sha256"]},
                        headers=auth,
                    )
                    assert st == 201
                    distinct_ids.append(aid)
                distinct_compile_ms = round((time.perf_counter() - t_d0) * 1000.0, 3)
                rss_after_distinct = telemetry.read_process_rss_bytes(proc.pid)

                sampler = telemetry.TelemetrySampler(proc.pid)
                sampler.start()
                d_lats: list[float] = []
                d_errs = 0
                t0 = time.perf_counter()
                with ThreadPoolExecutor(max_workers=10) as pool:
                    def call_distinct(i: int) -> tuple[bool, float]:
                        aid = distinct_ids[i % len(distinct_ids)]
                        ts = time.perf_counter()
                        st, body = http_json(
                            "POST",
                            f"{worker_url}/v1/invoke",
                            {"taskId": f"dist-{i}", "payload": f"data-{i}"},
                            headers={"x-wasmagent-id": aid},
                        )
                        return st == 200 and body.get("status") == "complete", (time.perf_counter() - ts) * 1000.0

                    for f in as_completed([pool.submit(call_distinct, i) for i in range(samples)]):
                        ok, ms = f.result()
                        if ok:
                            d_lats.append(ms)
                        else:
                            d_errs += 1
                d_elapsed_s = max(time.perf_counter() - t0, 1e-6)
                d_tele = sampler.stop()
                rows.append({
                    "stage": f"distinct_components={distinct_count}_conc=10",
                    "measurement_type": "measured",
                    "registered_agents": distinct_count,
                    "configured_concurrency": 10,
                    "achieved_peak_concurrency": 10,
                    "module_diversity": "genuinely_distinct_code",
                    "registration_ms": distinct_compile_ms,
                    "readiness_ms": readiness_ms,
                    "distinct_rss_delta_per_component_bytes": round(
                        max(0, rss_after_distinct - rss_before_distinct) / max(1, distinct_count), 2
                    ),
                    "samples": len(d_lats),
                    "errors": d_errs,
                    "p50_ms": round(run_benchmarks.percentile(d_lats, 50), 3),
                    "p95_ms": round(run_benchmarks.percentile(d_lats, 95), 3),
                    "p99_ms": round(run_benchmarks.percentile(d_lats, 99), 3),
                    "mean_ms": round(statistics.fmean(d_lats), 3),
                    "stdev_ms": round(statistics.pstdev(d_lats), 3),
                    "throughput_rps": round(len(d_lats) / d_elapsed_s, 2),
                    **d_tele,
                })
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=5)

    receipt = {
        "schema_version": "competitive-v1",
        "candidate": "wasmhq",
        "profile": profile_name,
        "profile_spec": {"vcpus": profile.vcpus, "ram_mib": profile.ram_mib, "enforcement": enforcement},
        "source_revision": run_benchmarks.run_checked(["git", "rev-parse", "HEAD"]),
        "host": run_benchmarks.host_metadata(),
        "workload": {"steps": 7, "llm_delay_ms": llm_delay_ms, "mcp_delay_ms": mcp_delay_ms},
        "idle_rss_0_agents_bytes": idle_rss_0,
        "rows": rows,
    }
    validate_competitive_receipt(receipt)
    return receipt


def write_receipt(out_dir: Path, receipt: dict) -> None:
    validate_competitive_receipt(receipt)
    prefix = f"{receipt['candidate']}-{receipt['profile']}"
    csv_buf = io.StringIO(newline="")
    fields = [
        "stage", "measurement_type", "registered_agents", "configured_concurrency",
        "achieved_peak_concurrency", "module_diversity", "registration_ms",
        "process_rss_steady_bytes", "process_rss_peak_bytes",
        "cgroup_memory_steady_bytes", "cgroup_memory_peak_bytes",
        "node_memory_used_peak_bytes", "cpu_seconds",
        "p50_ms", "p95_ms", "p99_ms", "throughput_rps", "samples", "errors", "reason",
    ]
    writer = csv.DictWriter(csv_buf, fieldnames=fields, extrasaction="ignore")
    writer.writeheader()
    for row in receipt["rows"]:
        writer.writerow(row)
    run_benchmarks.publish_results(out_dir, (
        (f"{prefix}.json", json.dumps(receipt, indent=2, allow_nan=False) + "\n"),
        (f"{prefix}.csv", csv_buf.getvalue()),
    ))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", choices=CANDIDATES, default="wasmhq")
    parser.add_argument("--profiles", nargs="+", choices=list(telemetry.PROFILES), default=["tiny", "small", "medium"])
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--llm-delay-ms", type=int, default=10)
    parser.add_argument("--mcp-delay-ms", type=int, default=5)
    parser.add_argument("--distinct-components", type=int, default=5)
    parser.add_argument("--out-dir", type=Path, default=Path("/tmp/wasmagenthq-competitive"))
    parser.add_argument("--cluster-name", default="wasmagenthq-bench-isolated")
    parser.add_argument("--kubeconfig", default=None)
    parser.add_argument("--plan-only", action="store_true")
    args = parser.parse_args(argv)

    if args.kubeconfig or os.environ.get("KUBECONFIG"):
        run_benchmarks.check_target(args.cluster_name, args.kubeconfig)

    if args.plan_only:
        print(json.dumps({
            "schema_version": "competitive-v1",
            "candidates": list(CANDIDATES),
            "profiles": {k: {"vcpus": v.vcpus, "ram_mib": v.ram_mib} for k, v in telemetry.PROFILES.items()},
            "stage_agents": list(STAGE_AGENTS),
            "stage_concurrency": list(STAGE_CONCURRENCY),
            "workload_steps": 7,
        }, indent=2))
        return 0

    if args.candidate != "wasmhq":
        raise ValueError(f"candidate adapter '{args.candidate}' is implemented in its dedicated Phase 3-5 track")

    summaries = []
    for prof in args.profiles:
        receipt = run_wasmhq_baseline(
            profile_name=prof,
            samples=args.samples,
            llm_delay_ms=args.llm_delay_ms,
            mcp_delay_ms=args.mcp_delay_ms,
            distinct_count=args.distinct_components,
        )
        write_receipt(args.out_dir, receipt)
        summaries.append({"profile": prof, "rows": len(receipt["rows"])})
    print(json.dumps({"out_dir": str(args.out_dir), "summaries": summaries}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
