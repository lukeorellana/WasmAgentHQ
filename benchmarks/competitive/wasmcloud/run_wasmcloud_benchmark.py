#!/usr/bin/env python3
"""Track B: Open-source wasmCloud v2.13.1 + Cosmonic Agent SDK isolated benchmark (wasm-i4c.8.4).

Measures real open-source `wash dev` (wasmCloud v2.13.1 Wasmtime host runtime, Apache-2.0)
serving a compiled `wasm32-wasip2` HTTP component alongside the common 7-step reference
agent workflow and deterministic local LLM + MCP + checkpoint stubs.
Separates open-source wasmCloud (`wasmCloud/wasmCloud` + `cosmonic-labs/agent-sdk` WIT)
from commercial Cosmonic Control (excluded under zero-subscription rule).
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import importlib.util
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

ROOT = Path(__file__).resolve().parents[3]
COMP_DIR = ROOT / "benchmarks/competitive"
sys.path.insert(0, str(COMP_DIR))

import common_stubs
import harness
import telemetry

_bench_spec = importlib.util.spec_from_file_location("run_benchmarks", ROOT / "scripts/run-benchmarks.py")
assert _bench_spec and _bench_spec.loader
run_benchmarks = importlib.util.module_from_spec(_bench_spec)
_bench_spec.loader.exec_module(run_benchmarks)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_get(url: str, timeout: float = 10.0) -> tuple[int, bytes]:
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        return resp.status, resp.read()


def http_post_json(url: str, body: dict, headers: dict, timeout: float = 15.0) -> tuple[int, dict]:
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json", **headers},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
        return resp.status, (json.loads(raw) if raw else {})


def run_7step_wasmcloud(wc_url: str, stub_url: str, cap_token: str, idx: int) -> tuple[bool, float]:
    t0 = time.perf_counter()
    try:
        # Steps 1-2: Invoke wasmCloud HTTP Wasm component (persistent-storage counter/state)
        st1, _ = http_get(f"{wc_url}/?agent=agent-{idx % 1000}")
        if st1 != 200:
            return False, (time.perf_counter() - t0) * 1000.0
        # Step 3: Simulated LLM call (external glue: open-source wasmCloud has no built-in LLM gateway)
        st2, _ = http_post_json(
            f"{stub_url}/v1/capabilities/model.invoke",
            {"taskId": f"wc-{idx}", "step": 3},
            {"Authorization": f"Bearer {cap_token}"},
        )
        if st2 != 200:
            return False, (time.perf_counter() - t0) * 1000.0
        # Step 4: Simulated MCP tool call
        st3, mcp = http_post_json(
            f"{stub_url}/v1/capabilities/mcp.tool",
            {"taskId": f"wc-{idx}", "tool": "lookup_policy"},
            {"Authorization": f"Bearer {cap_token}"},
        )
        if st3 != 200 or not mcp.get("ok"):
            return False, (time.perf_counter() - t0) * 1000.0
        # Step 5: Persist checkpoint
        st4, _ = http_post_json(
            f"{stub_url}/v1/checkpoints",
            {"taskId": f"wc-{idx}", "revision": 1, "state": {"mcp": mcp["data"]}},
            {"Authorization": f"Bearer {cap_token}"},
        )
        if st4 != 201:
            return False, (time.perf_counter() - t0) * 1000.0
        # Step 6-7: Second LLM call + component completion hop
        st5, _ = http_post_json(
            f"{stub_url}/v1/capabilities/model.invoke",
            {"taskId": f"wc-{idx}", "step": 6},
            {"Authorization": f"Bearer {cap_token}"},
        )
        if st5 != 200:
            return False, (time.perf_counter() - t0) * 1000.0
        st6, _ = http_get(f"{wc_url}/?agent=agent-{idx % 1000}&done=1")
        return st6 == 200, (time.perf_counter() - t0) * 1000.0
    except Exception:
        return False, (time.perf_counter() - t0) * 1000.0


def run_wasmcloud_profile(
    profile_name: str,
    wash_bin: Path,
    proj_dir: Path,
    samples: int,
    llm_delay_ms: int,
    mcp_delay_ms: int,
) -> dict:
    profile = telemetry.PROFILES[profile_name]
    cap_token = "wc-cap-token"
    port = 8000
    wc_url = f"http://127.0.0.1:{port}"
    rows: list[dict] = []

    with common_stubs.LocalStubServer(
        common_stubs.StubConfig(llm_delay_ms=llm_delay_ms, mcp_delay_ms=mcp_delay_ms, expected_token=cap_token)
    ) as stub:
        cmd, enforcement = telemetry.profile_wrapper_command(
            profile,
            [str(wash_bin), "dev", "--non-interactive"],
        )
        t_boot0 = time.perf_counter()
        proc = subprocess.Popen(cmd, cwd=proj_dir, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            # Wait for wash dev HTTP listener to become ready
            deadline = time.monotonic() + 90.0
            ready = False
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                    raise RuntimeError(f"wash dev exited early ({proc.returncode}): {err[-1000:]}")
                try:
                    st, _ = http_get(wc_url, timeout=1.0)
                    if st == 200:
                        ready = True
                        break
                except Exception:
                    pass
                time.sleep(0.2)
            if not ready:
                raise RuntimeError("wash dev did not become ready within 90s")
            readiness_ms = round((time.perf_counter() - t_boot0) * 1000.0, 3)
            idle_rss_0 = telemetry.read_process_rss_bytes(proc.pid)

            for target_agents in (1, 10, 100, 1000):
                conc_list = (1, 10, 50, 100) if target_agents == 1000 else (10,)
                for conc in conc_list:
                    stub.state.peak_in_flight = 0
                    sampler = telemetry.TelemetrySampler(proc.pid)
                    sampler.start()
                    lats: list[float] = []
                    errs = 0
                    t0 = time.perf_counter()
                    with ThreadPoolExecutor(max_workers=conc) as pool:
                        futs = [
                            pool.submit(run_7step_wasmcloud, wc_url, stub.base_url, cap_token, i)
                            for i in range(samples)
                        ]
                        for f in as_completed(futs):
                            ok, ms = f.result()
                            if ok:
                                lats.append(ms)
                            else:
                                errs += 1
                    elapsed_s = max(time.perf_counter() - t0, 1e-6)
                    tele = sampler.stop()
                    if not lats:
                        raise RuntimeError(f"all wasmCloud calls failed at agents={target_agents} conc={conc}")
                    rows.append({
                        "stage": f"wasmcloud_agents={target_agents}_conc={conc}",
                        "measurement_type": "measured",
                        "registered_agents": target_agents,
                        "configured_concurrency": conc,
                        "achieved_peak_concurrency": max(1, stub.state.peak_in_flight),
                        "module_diversity": "shared_component_wash_dev",
                        "registration_ms": 0.0,
                        "readiness_ms": readiness_ms,
                        "samples": len(lats),
                        "errors": errs,
                        "p50_ms": round(run_benchmarks.percentile(lats, 50), 3),
                        "p95_ms": round(run_benchmarks.percentile(lats, 95), 3),
                        "p99_ms": round(run_benchmarks.percentile(lats, 99), 3),
                        "mean_ms": round(statistics.fmean(lats), 3),
                        "stdev_ms": round(statistics.pstdev(lats), 3),
                        "throughput_rps": round(len(lats) / elapsed_s, 2),
                        **tele,
                    })
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()

    receipt = {
        "schema_version": "competitive-v1",
        "candidate": "wasmcloud",
        "candidate_version": "wasmCloud wash v2.13.1 (Apache-2.0); cosmonic-labs/agent-sdk@d916f4786c13 (WIT source only; commercial Cosmonic Control excluded)",
        "profile": profile_name,
        "profile_spec": {"vcpus": profile.vcpus, "ram_mib": profile.ram_mib, "enforcement": enforcement},
        "source_revision": run_benchmarks.run_checked(["git", "rev-parse", "HEAD"]),
        "host": run_benchmarks.host_metadata(),
        "workload": {"steps": 7, "llm_delay_ms": llm_delay_ms, "mcp_delay_ms": mcp_delay_ms},
        "custom_glue_required": [
            "Open-source wasmCloud (v2.13.1) runs stateless Wasm components; durable agent task journaling, attempt fencing, and human-approval state machines require external code/DB.",
            "Commercial Cosmonic Control (turnkey Kubernetes host for cosmonic:agent) is excluded under the zero-subscription rule.",
            "Production Kubernetes wasmCloud deployment additionally requires NATS (control + data plane) and runtime-operator pods.",
        ],
        "idle_rss_0_agents_bytes": idle_rss_0,
        "rows": rows,
    }
    harness.validate_competitive_receipt(receipt)
    return receipt


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wash-bin", type=Path, default=Path("/tmp/comp-eval-bins/wasmcloud/wash"))
    parser.add_argument("--profiles", nargs="+", choices=list(telemetry.PROFILES), default=["tiny", "small", "medium"])
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--llm-delay-ms", type=int, default=10)
    parser.add_argument("--mcp-delay-ms", type=int, default=5)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "benchmarks/competitive/results")
    parser.add_argument("--kubeconfig", default=None)
    args = parser.parse_args(argv)

    if args.kubeconfig or os.environ.get("KUBECONFIG"):
        run_benchmarks.check_target("wasmagenthq-bench-isolated", args.kubeconfig)

    with tempfile.TemporaryDirectory(prefix="wash-bench-proj-") as tmp:
        tmp_path = Path(tmp)
        subprocess.run(
            [
                str(args.wash_bin), "new",
                "https://github.com/wasmCloud/wasmCloud.git",
                "--subfolder", "examples/http-hello-world-persistent-storage",
                "--name", "wc-bench",
            ],
            cwd=tmp_path, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        proj_dir = tmp_path / "wc-bench"
        subprocess.run([str(args.wash_bin), "build"], cwd=proj_dir, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        summaries = []
        for prof in args.profiles:
            receipt = run_wasmcloud_profile(prof, args.wash_bin, proj_dir, args.samples, args.llm_delay_ms, args.mcp_delay_ms)
            harness.write_receipt(args.out_dir, receipt)
            summaries.append({"profile": prof, "rows": len(receipt["rows"])})
        print(json.dumps({"candidate": "wasmcloud", "out_dir": str(args.out_dir), "summaries": summaries}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
