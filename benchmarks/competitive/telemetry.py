"""Cgroup v2, process RSS, and whole-node telemetry collector (wasm-i4c.8.2).

Explicitly separates:
- `cgroup_memory_current_bytes` (and peak) when running inside a cgroup v2 hierarchy
- `process_rss_bytes` (from `/proc/<pid>/status` VmRSS)
- `node_memory_used_bytes` (from `/proc/meminfo`)
- `cpu_user_sys_seconds` (from `/proc/<pid>/stat`)

Never equates process RSS with cgroup memory.
"""
from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import threading
import time


@dataclass(frozen=True)
class ProfileSpec:
    name: str
    vcpus: int
    ram_mib: int

    @property
    def ram_bytes(self) -> int:
        return self.ram_mib * 1024 * 1024


PROFILES: dict[str, ProfileSpec] = {
    "tiny": ProfileSpec(name="tiny", vcpus=1, ram_mib=2048),
    "small": ProfileSpec(name="small", vcpus=2, ram_mib=4096),
    "medium": ProfileSpec(name="medium", vcpus=4, ram_mib=8192),
}


def read_process_rss_bytes(pid: int) -> int:
    path = Path(f"/proc/{pid}/status")
    if not path.exists():
        return 0
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) * 1024
    return 0


def read_process_cpu_seconds(pid: int) -> float:
    path = Path(f"/proc/{pid}/stat")
    if not path.exists():
        return 0.0
    raw = path.read_text(encoding="utf-8")
    rparen = raw.rfind(")")
    if rparen == -1:
        return 0.0
    fields = raw[rparen + 2 :].split()
    if len(fields) < 13:
        return 0.0
    utime = int(fields[11])
    stime = int(fields[12])
    ticks = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
    return round((utime + stime) / float(ticks), 6)


def read_cgroup_v2_memory_bytes(pid: int) -> tuple[int | None, int | None, str]:
    """Return `(memory_current, memory_peak, cgroup_path)` from cgroup v2, or `(None, None, '')`."""
    cgroup_file = Path(f"/proc/{pid}/cgroup")
    if not cgroup_file.exists():
        return None, None, ""
    rel_path = ""
    for line in cgroup_file.read_text(encoding="utf-8").splitlines():
        if line.startswith("0::"):
            rel_path = line.split("::", 1)[1].strip()
            break
    if not rel_path:
        return None, None, ""
    cg_dir = Path("/sys/fs/cgroup") / rel_path.lstrip("/")
    current_file = cg_dir / "memory.current"
    peak_file = cg_dir / "memory.peak"
    if not current_file.exists():
        return None, None, str(cg_dir)
    current = int(current_file.read_text(encoding="utf-8").strip())
    peak = int(peak_file.read_text(encoding="utf-8").strip()) if peak_file.exists() else None
    return current, peak, str(cg_dir)


def read_node_memory_used_bytes() -> int:
    info: dict[str, int] = {}
    for line in Path("/proc/meminfo").read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].endswith(":"):
            info[parts[0][:-1]] = int(parts[1]) * 1024
    return max(0, info.get("MemTotal", 0) - info.get("MemAvailable", 0))


class TelemetrySampler:
    """Background sampler capturing idle, steady-state, and peak RSS/cgroup/node metrics."""

    def __init__(self, pid: int, interval_s: float = 0.05) -> None:
        self.pid = pid
        self.interval_s = interval_s
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self.rss_samples: list[int] = []
        self.cgroup_samples: list[int] = []
        self.node_samples: list[int] = []
        self.cgroup_path = ""

    def _sample_once(self) -> None:
        rss = read_process_rss_bytes(self.pid)
        if rss > 0:
            self.rss_samples.append(rss)
        cg_cur, _, cg_path = read_cgroup_v2_memory_bytes(self.pid)
        if cg_path:
            self.cgroup_path = cg_path
        if cg_cur is not None:
            self.cgroup_samples.append(cg_cur)
        self.node_samples.append(read_node_memory_used_bytes())

    def _run(self) -> None:
        while not self._stop.is_set():
            self._sample_once()
            self._stop.wait(self.interval_s)

    def start(self) -> None:
        self._sample_once()
        self._thread.start()

    def stop(self) -> dict:
        self._stop.set()
        self._thread.join(timeout=2.0)
        self._sample_once()
        return {
            "process_rss_steady_bytes": int(sum(self.rss_samples) / len(self.rss_samples)) if self.rss_samples else 0,
            "process_rss_peak_bytes": max(self.rss_samples) if self.rss_samples else 0,
            "cgroup_memory_steady_bytes": int(sum(self.cgroup_samples) / len(self.cgroup_samples)) if self.cgroup_samples else None,
            "cgroup_memory_peak_bytes": max(self.cgroup_samples) if self.cgroup_samples else None,
            "cgroup_path": self.cgroup_path or None,
            "node_memory_used_peak_bytes": max(self.node_samples) if self.node_samples else 0,
            "cpu_seconds": read_process_cpu_seconds(self.pid),
            "sample_count": len(self.rss_samples),
        }


def profile_wrapper_command(profile: ProfileSpec, command: list[str]) -> tuple[list[str], str]:
    """Wrap a command with CPU affinity (`taskset`) matching profile vCPUs when available.

    Returns `(wrapped_command, enforcement_mode)` so receipts honestly report whether
    limits were enforced via Docker cgroups or Linux `taskset` process affinity.
    """
    available_cpus = os.cpu_count() or 1
    target_cpus = min(profile.vcpus, available_cpus)
    cpu_list = ",".join(str(i) for i in range(target_cpus))
    if Path("/usr/bin/taskset").exists():
        return (
            ["/usr/bin/taskset", "-c", cpu_list, *command],
            f"process_taskset_cpus={cpu_list};ram_budget_mib={profile.ram_mib}_monitored",
        )
    return (command, f"unbounded_host;ram_budget_mib={profile.ram_mib}_monitored")
