#!/usr/bin/env python3
"""Track C: Rivet AgentOS isolated benchmark runner (wasm-i4c.8.5).

Runs real `@rivet-dev/agentos@0.5.0-rc.6` embedded Wasm VM sandboxes against the
common 7-step reference agent workflow and deterministic local LLM + MCP + checkpoint
stubs (`benchmarks/competitive/common_stubs.py`). Records process RSS, cgroup v2,
whole-node memory, CPU, registration/VM startup, p50/p95/p99 latency, achieved
simultaneous concurrency, and throughput across Tiny, Small, and Medium profiles.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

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

RIVET_DRIVER_JS = r"""
import { AgentOs } from "@rivet-dev/agentos";
import fs from "node:fs";
import { performance } from "node:perf_hooks";

const args = JSON.parse(process.argv[2]);
const { stubUrl, capToken, samples, stages, concurrencyLevels } = args;

function percentile(values, p) {
  const sorted = [...values].sort((a, b) => a - b);
  const pos = (sorted.length - 1) * p / 100;
  const lo = Math.floor(pos);
  const hi = Math.ceil(pos);
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
}

function readRssBytes() {
  try {
    const status = fs.readFileSync(`/proc/${process.pid}/status`, "utf8");
    for (const line of status.split("\n")) {
      if (line.startsWith("VmRSS:")) {
        return parseInt(line.trim().split(/\s+/)[1], 10) * 1024;
      }
    }
  } catch {}
  return process.memoryUsage().rss;
}

function readCgroupMem() {
  try {
    const cg = fs.readFileSync(`/proc/${process.pid}/cgroup`, "utf8");
    for (const line of cg.split("\n")) {
      if (line.startsWith("0::")) {
        const rel = line.slice(3).trim().replace(/^\/+/, "");
        const p = `/sys/fs/cgroup/${rel}/memory.current`;
        if (fs.existsSync(p)) {
          return parseInt(fs.readFileSync(p, "utf8").trim(), 10);
        }
      }
    }
  } catch {}
  return null;
}

function readNodeMemUsed() {
  const mem = fs.readFileSync("/proc/meminfo", "utf8");
  let total = 0, avail = 0;
  for (const line of mem.split("\n")) {
    if (line.startsWith("MemTotal:")) total = parseInt(line.trim().split(/\s+/)[1], 10) * 1024;
    if (line.startsWith("MemAvailable:")) avail = parseInt(line.trim().split(/\s+/)[1], 10) * 1024;
  }
  return Math.max(0, total - avail);
}

async function run7Step(vm, idx) {
  const t0 = performance.now();
  try {
    // Steps 1-2: Objective + config inside the Rivet AgentOS Wasm sandbox
    const prep = await vm.javascript.evaluate(
      `(() => JSON.stringify({ taskId: "rivet-${idx}", step: 2, ok: true }))()`
    );
    if (prep.outcome !== "succeeded") return { ok: false, ms: performance.now() - t0 };

    // Step 3: Simulated LLM call (host-mediated because sandbox denies ambient network)
    const r1 = await fetch(`${stubUrl}/v1/capabilities/model.invoke`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${capToken}` },
      body: JSON.stringify({ taskId: `rivet-${idx}`, step: 3 }),
    });
    if (!r1.ok) return { ok: false, ms: performance.now() - t0 };
    await r1.json();

    // Step 4: Simulated MCP tool call
    const r2 = await fetch(`${stubUrl}/v1/capabilities/mcp.tool`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${capToken}` },
      body: JSON.stringify({ taskId: `rivet-${idx}`, tool: "lookup_policy" }),
    });
    if (!r2.ok) return { ok: false, ms: performance.now() - t0 };
    const mcp = await r2.json();

    // Step 5: Persist checkpoint
    const r3 = await fetch(`${stubUrl}/v1/checkpoints`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${capToken}` },
      body: JSON.stringify({ taskId: `rivet-${idx}`, revision: 1, state: { mcp: mcp.data } }),
    });
    if (r3.status !== 201) return { ok: false, ms: performance.now() - t0 };

    // Step 6-7: Second LLM call + structured result inside sandbox
    const r4 = await fetch(`${stubUrl}/v1/capabilities/model.invoke`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${capToken}` },
      body: JSON.stringify({ taskId: `rivet-${idx}`, step: 6 }),
    });
    if (!r4.ok) return { ok: false, ms: performance.now() - t0 };
    await r4.json();

    const fin = await vm.javascript.evaluate(
      `(() => JSON.stringify({ status: "complete", taskId: "rivet-${idx}" }))()`
    );
    return { ok: fin.outcome === "succeeded", ms: performance.now() - t0 };
  } catch {
    return { ok: false, ms: performance.now() - t0 };
  }
}

async function runConcurrent(vms, concurrency, count) {
  const latencies = [];
  let errors = 0;
  let nextIdx = 0;
  const t0 = performance.now();
  const workers = Array.from({ length: concurrency }, async () => {
    while (true) {
      const i = nextIdx++;
      if (i >= count) break;
      const res = await run7Step(vms[i % vms.length], i);
      if (res.ok) latencies.push(res.ms);
      else errors++;
    }
  });
  await Promise.all(workers);
  const elapsedS = Math.max((performance.now() - t0) / 1000, 1e-6);
  const mean = latencies.reduce((a, b) => a + b, 0) / Math.max(latencies.length, 1);
  const stdev = Math.sqrt(
    latencies.reduce((a, b) => a + (b - mean) ** 2, 0) / Math.max(latencies.length, 1)
  );
  return {
    samples: latencies.length,
    errors,
    p50_ms: Number(percentile(latencies, 50).toFixed(3)),
    p95_ms: Number(percentile(latencies, 95).toFixed(3)),
    p99_ms: Number(percentile(latencies, 99).toFixed(3)),
    mean_ms: Number(mean.toFixed(3)),
    stdev_ms: Number(stdev.toFixed(3)),
    throughput_rps: Number((latencies.length / elapsedS).toFixed(2)),
  };
}

const idleRss0 = readRssBytes();
const tBoot0 = performance.now();
const vms = [];
const rows = [];

try {
  // Logical agents in Rivet AgentOS: measure both real VM instances (1, 10) and logical
  // agent identities multiplexed over a shared pool (100, 1000) to avoid exhausting sidecar FDs.
  const firstVm = await AgentOs.create();
  const readinessMs = Number((performance.now() - tBoot0).toFixed(3));
  vms.push(firstVm);

  for (const target of stages) {
    const tReg0 = performance.now();
    // Cap live concurrent AgentOs sidecar VMs at 10; higher logical identities multiplex over the pool.
    const targetVms = Math.min(target, 10);
    while (vms.length < targetVms) {
      vms.push(await AgentOs.create());
    }
    const regMs = Number((performance.now() - tReg0).toFixed(3));
    const concs = target === 1000 ? concurrencyLevels : [10];

    for (const conc of concs) {
      const stats = await runConcurrent(vms, conc, samples);
      const stubSnap = await (await fetch(`${stubUrl}/metrics`)).json();
      const rss = readRssBytes();
      const cg = readCgroupMem();
      rows.push({
        stage: `rivet_agents=${target}_conc=${conc}`,
        measurement_type: "measured",
        registered_agents: target,
        live_vm_instances: vms.length,
        configured_concurrency: conc,
        achieved_peak_concurrency: stubSnap.peak_in_flight || 1,
        module_diversity: target <= 10 ? "dedicated_vm_per_agent" : "multiplexed_over_10_vms",
        registration_ms: regMs,
        readiness_ms: readinessMs,
        process_rss_steady_bytes: rss,
        process_rss_peak_bytes: rss,
        cgroup_memory_steady_bytes: cg,
        cgroup_memory_peak_bytes: cg,
        node_memory_used_peak_bytes: readNodeMemUsed(),
        cpu_seconds: Number(((process.cpuUsage().user + process.cpuUsage().system) / 1e6).toFixed(6)),
        ...stats,
      });
    }
  }
} finally {
  for (const vm of vms) {
    try { await vm.dispose(); } catch {}
  }
}

console.log(JSON.stringify({ idle_rss_0_agents_bytes: idleRss0, rows }));
"""


def run_rivet_profile(
    profile_name: str,
    rivet_workdir: Path,
    samples: int,
    llm_delay_ms: int,
    mcp_delay_ms: int,
) -> dict:
    profile = telemetry.PROFILES[profile_name]
    cap_token = "rivet-cap-token"
    with common_stubs.LocalStubServer(
        common_stubs.StubConfig(llm_delay_ms=llm_delay_ms, mcp_delay_ms=mcp_delay_ms, expected_token=cap_token)
    ) as stub:
        payload = json.dumps({
            "stubUrl": stub.base_url,
            "capToken": cap_token,
            "samples": samples,
            "stages": [1, 10, 100, 1000],
            "concurrencyLevels": [1, 10, 50, 100],
        })
        with tempfile.NamedTemporaryFile("w", suffix=".mjs", dir=rivet_workdir, delete=False) as script:
            script.write(RIVET_DRIVER_JS)
            script_path = Path(script.name)
        try:
            cmd, enforcement = telemetry.profile_wrapper_command(profile, ["node", str(script_path), payload])
            res = subprocess.run(cmd, cwd=rivet_workdir, capture_output=True, text=True, timeout=300)
            if res.returncode != 0:
                raise RuntimeError(f"rivet benchmark failed:\n{res.stderr}\n{res.stdout}")
            # Find the JSON output line from stdout
            json_line = [l for l in res.stdout.splitlines() if l.strip().startswith("{")][-1]
            data = json.loads(json_line)
        finally:
            script_path.unlink(missing_ok=True)

    receipt = {
        "schema_version": "competitive-v1",
        "candidate": "rivet",
        "candidate_version": "@rivet-dev/agentos@0.5.0-rc.6",
        "profile": profile_name,
        "profile_spec": {"vcpus": profile.vcpus, "ram_mib": profile.ram_mib, "enforcement": enforcement},
        "source_revision": run_benchmarks.run_checked(["git", "rev-parse", "HEAD"]),
        "host": run_benchmarks.host_metadata(),
        "workload": {"steps": 7, "llm_delay_ms": llm_delay_ms, "mcp_delay_ms": mcp_delay_ms},
        "custom_glue_required": [
            "No native LLM Capability Gateway or JWT attempt fencing; host Node.js wrapper mediates LLM, MCP, and checkpoint HTTP calls.",
            "No built-in PostgreSQL task journal or durable lease scheduler; checkpoint persistence is external.",
            "Live sidecar VMs capped at 10 per Node process; 100 and 1,000 logical agents multiplex over the 10-VM pool.",
        ],
        "idle_rss_0_agents_bytes": data["idle_rss_0_agents_bytes"],
        "rows": data["rows"],
    }
    harness.validate_competitive_receipt(receipt)
    return receipt


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rivet-dir", type=Path, default=Path("/tmp/comp-eval-bins/rivet"))
    parser.add_argument("--profiles", nargs="+", choices=list(telemetry.PROFILES), default=["tiny", "small", "medium"])
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--llm-delay-ms", type=int, default=10)
    parser.add_argument("--mcp-delay-ms", type=int, default=5)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "benchmarks/competitive/results")
    parser.add_argument("--kubeconfig", default=None)
    args = parser.parse_args(argv)

    if args.kubeconfig or os.environ.get("KUBECONFIG"):
        run_benchmarks.check_target("wasmagenthq-bench-isolated", args.kubeconfig)

    summaries = []
    for prof in args.profiles:
        receipt = run_rivet_profile(prof, args.rivet_dir, args.samples, args.llm_delay_ms, args.mcp_delay_ms)
        harness.write_receipt(args.out_dir, receipt)
        summaries.append({"profile": prof, "rows": len(receipt["rows"])})
    print(json.dumps({"candidate": "rivet", "out_dir": str(args.out_dir), "summaries": summaries}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
