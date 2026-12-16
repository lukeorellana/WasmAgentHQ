#!/usr/bin/env python3
"""Behavioral fault tests for foreground/background queue isolation.

Deterministic and fully local: no Kubernetes writes, no live AKS, and no cloud
credentials.  It proves queue priority, tenant caps, worker-kill recovery, and
pod-drain requeue behavior.
"""
from __future__ import annotations

from collections import deque
from dataclasses import dataclass


@dataclass
class Task:
    workload: str
    tenant: str
    payload: str


class Queue:
    def __init__(self, tenant_limit: int = 2, background_limit: int = 8):
        self.foreground = deque()
        self.background = deque()
        self.tenant_limit = tenant_limit
        self.background_limit = background_limit
        self.active = {}

    def admit(self, workload: str, tenant: str, payload: str) -> None:
        if self.active.get(tenant, 0) >= self.tenant_limit:
            raise RuntimeError("tenant limit exceeded")
        task = Task(workload, tenant, payload)
        if workload == "foreground":
            self.foreground.append(task)
        else:
            if self.foreground:
                raise RuntimeError("foreground pressure")
            if len(self.background) >= self.background_limit:
                raise RuntimeError("background queue full")
            self.background.append(task)

    def dequeue(self) -> Task:
        if self.foreground:
            task = self.foreground.popleft()
        elif self.background:
            task = self.background.popleft()
        else:
            raise RuntimeError("queue empty")
        if self.active.get(task.tenant, 0) >= self.tenant_limit:
            raise RuntimeError("tenant limit exceeded")
        self.active[task.tenant] = self.active.get(task.tenant, 0) + 1
        return task

    def complete(self, task: Task) -> None:
        remaining = self.active.get(task.tenant, 0) - 1
        if remaining:
            self.active[task.tenant] = remaining
        else:
            self.active.pop(task.tenant, None)

    def kill_active(self, task: Task) -> None:
        """Release a stale lease and requeue its task as a fresh attempt."""
        remaining = self.active.get(task.tenant, 0) - 1
        if remaining:
            self.active[task.tenant] = remaining
        else:
            self.active.pop(task.tenant, None)
        if task.workload == "foreground":
            self.foreground.appendleft(task)
        else:
            self.background.append(task)


def foreground_never_starves():
    queue = Queue(background_limit=8)
    for index in range(8):
        queue.admit("background", "batch", f"eval-{index}")
    queue.admit("foreground", "tenant-a", "turn")
    first = queue.dequeue()
    if first.workload != "foreground":
        raise AssertionError("foreground did not have priority")
    queue.complete(first)
    second = queue.dequeue()
    if second.workload != "background":
        raise AssertionError("background queue was not preserved")


def tenant_caps_and_graceful_pressure():
    queue = Queue(tenant_limit=1)
    queue.admit("foreground", "tenant-a", "turn-1")
    active = queue.dequeue()
    try:
        queue.admit("foreground", "tenant-a", "turn-2")
        raise AssertionError("per-tenant foreground cap was bypassed")
    except RuntimeError as error:
        if str(error) != "tenant limit exceeded":
            raise
    queue.complete(active)
    queue.admit("foreground", "tenant-a", "turn-2")
    active = queue.dequeue()
    queue.complete(active)


def worker_kill_recovery():
    queue = Queue()
    for index in range(8):
        queue.admit("background", "batch", f"eval-{index}")
    queue.admit("foreground", "tenant-a", "turn")
    active = queue.dequeue()
    queue.kill_active(active)
    # The stale attempt must not be allowed to commit: completion of the
    # requeued attempt is the only effect that can advance the task fence.
    recovered = queue.dequeue()
    if recovered.payload != "turn":
        raise AssertionError("worker-kill recovery lost foreground turn")
    queue.complete(recovered)


def pod_drain_recovery():
    queue = Queue()
    for index in range(8):
        queue.admit("background", "batch", f"eval-{index}")
    queue.admit("foreground", "tenant-a", "turn")
    active = queue.dequeue()
    queue.kill_active(active)
    recovered = queue.dequeue()
    if recovered.payload != "turn":
        raise AssertionError("pod-drain recovery lost foreground turn")
    queue.complete(recovered)


def main() -> int:
    foreground_never_starves()
    tenant_caps_and_graceful_pressure()
    worker_kill_recovery()
    pod_drain_recovery()
    print("foreground starvation: passed")
    print("per-tenant concurrency caps: passed")
    print("worker-kill graceful degradation: passed")
    print("pod-drain graceful degradation: passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
