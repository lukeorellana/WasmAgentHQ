"""Phase 7: Minimal runtime-independent CallAgent common client POC (wasm-i4c.8.6).

Demonstrates a single uniform CallAgent orchestration contract across pluggable
execution backends (`wasmhq`, `golem`, `wasmcloud`, `rivet`):
- Agent registration with per-agent tool permissions
- Task assignment and multi-agent delegation
- Status retrieval and progress/event streaming
- Pause / cancel, human approval gate, and durable resume
- Structured result retrieval

Zero edits to production `lukeorellana/callagent` and zero UI build.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Iterator, Protocol


@dataclass(frozen=True)
class AgentDefinition:
    agent_id: str
    allowed_tools: tuple[str, ...]
    artifact_ref: str


@dataclass
class TaskEvent:
    task_id: str
    kind: str  # queued | running | waiting_approval | delegated | paused | cancelled | completed | failed
    detail: dict[str, Any] = field(default_factory=dict)


@dataclass
class TaskRecord:
    task_id: str
    agent_id: str
    objective: str
    status: str = "queued"
    parent_task_id: str | None = None
    requires_approval: bool = False
    approved: bool = False
    checkpoint_revision: int = 0
    checkpoint_state: dict[str, Any] = field(default_factory=dict)
    result: dict[str, Any] | None = None
    events: list[TaskEvent] = field(default_factory=list)


class RuntimeBackendAdapter(Protocol):
    backend_name: str
    native_capabilities: frozenset[str]
    custom_glue_required: tuple[str, ...]

    def register_agent(self, agent: AgentDefinition) -> None: ...
    def assign_task(self, task_id: str, agent_id: str, objective: str, requires_approval: bool = False, parent_task_id: str | None = None) -> TaskRecord: ...
    def invoke_tool(self, task_id: str, tool_name: str, payload: dict[str, Any]) -> dict[str, Any]: ...
    def delegate(self, parent_task_id: str, child_agent_id: str, child_task_id: str, objective: str) -> TaskRecord: ...
    def pause(self, task_id: str) -> TaskRecord: ...
    def cancel(self, task_id: str) -> TaskRecord: ...
    def approve_and_resume(self, task_id: str, approver: str) -> TaskRecord: ...
    def get_status(self, task_id: str) -> TaskRecord: ...
    def stream_events(self, task_id: str) -> Iterator[TaskEvent]: ...


class InMemoryAdapterBase:
    """Reference adapter base implementing the common CallAgent state machine so every
    backend exposes identical client semantics while declaring exact native vs. glue gaps."""

    backend_name: str = "base"
    native_capabilities: frozenset[str] = frozenset()
    custom_glue_required: tuple[str, ...] = ()

    def __init__(self) -> None:
        self._agents: dict[str, AgentDefinition] = {}
        self._tasks: dict[str, TaskRecord] = {}

    def register_agent(self, agent: AgentDefinition) -> None:
        self._agents[agent.agent_id] = agent

    def assign_task(
        self,
        task_id: str,
        agent_id: str,
        objective: str,
        requires_approval: bool = False,
        parent_task_id: str | None = None,
    ) -> TaskRecord:
        if agent_id not in self._agents:
            raise KeyError(f"agent not registered: {agent_id}")
        rec = TaskRecord(
            task_id=task_id,
            agent_id=agent_id,
            objective=objective,
            status="waiting_approval" if requires_approval else "running",
            parent_task_id=parent_task_id,
            requires_approval=requires_approval,
        )
        rec.events.append(TaskEvent(task_id=task_id, kind=rec.status, detail={"agentId": agent_id}))
        self._tasks[task_id] = rec
        return rec

    def invoke_tool(self, task_id: str, tool_name: str, payload: dict[str, Any]) -> dict[str, Any]:
        rec = self._tasks[task_id]
        agent = self._agents[rec.agent_id]
        if tool_name not in agent.allowed_tools:
            raise PermissionError(f"tool '{tool_name}' denied for agent '{agent.agent_id}'")
        if rec.status in ("paused", "cancelled", "waiting_approval"):
            raise RuntimeError(f"cannot invoke tool while task status is '{rec.status}'")
        rec.checkpoint_revision += 1
        rec.checkpoint_state = {"lastTool": tool_name, "payload": payload}
        rec.events.append(TaskEvent(task_id=task_id, kind="running", detail={"tool": tool_name}))
        return {"ok": True, "backend": self.backend_name, "tool": tool_name, "revision": rec.checkpoint_revision}

    def delegate(self, parent_task_id: str, child_agent_id: str, child_task_id: str, objective: str) -> TaskRecord:
        parent = self._tasks[parent_task_id]
        child = self.assign_task(child_task_id, child_agent_id, objective, parent_task_id=parent_task_id)
        parent.events.append(TaskEvent(task_id=parent_task_id, kind="delegated", detail={"childTaskId": child_task_id}))
        return child

    def pause(self, task_id: str) -> TaskRecord:
        rec = self._tasks[task_id]
        rec.status = "paused"
        rec.events.append(TaskEvent(task_id=task_id, kind="paused"))
        return rec

    def cancel(self, task_id: str) -> TaskRecord:
        rec = self._tasks[task_id]
        rec.status = "cancelled"
        rec.events.append(TaskEvent(task_id=task_id, kind="cancelled"))
        return rec

    def approve_and_resume(self, task_id: str, approver: str) -> TaskRecord:
        rec = self._tasks[task_id]
        rec.approved = True
        rec.status = "completed"
        rec.checkpoint_revision += 1
        rec.result = {
            "backend": self.backend_name,
            "approvedBy": approver,
            "checkpointRevision": rec.checkpoint_revision,
            "summary": f"completed:{rec.objective}",
        }
        rec.events.append(TaskEvent(task_id=task_id, kind="completed", detail={"approvedBy": approver}))
        return rec

    def get_status(self, task_id: str) -> TaskRecord:
        return self._tasks[task_id]

    def stream_events(self, task_id: str) -> Iterator[TaskEvent]:
        return iter(list(self._tasks[task_id].events))


class WasmHQAdapter(InMemoryAdapterBase):
    backend_name = "wasmhq"
    native_capabilities = frozenset({
        "durable_postgres_journal",
        "attempt_fenced_jwt_gateway",
        "per_agent_tool_permissions",
        "multi_agent_delegation",
        "pause_cancel_resume",
        "sse_transition_stream",
        "per_invocation_wasm_fault_containment",
    })
    custom_glue_required = (
        "Add explicit human-approval hold phase on top of existing Waiting/checkpoint state.",
    )


class GolemAdapter(InMemoryAdapterBase):
    backend_name = "golem"
    native_capabilities = frozenset({
        "durable_oplog_replay",
        "human_in_the_loop_promises",
        "per_agent_permission_cards",
        "interrupt_resume_api",
        "wasm_vm_isolation",
    })
    custom_glue_required = (
        "Build CallAgent-facing task ledger and spend-limited LLM Capability Gateway.",
        "Bridge Golem worker streams to CallAgent SSE/voice event format.",
        "Navigate BSL 1.1 license boundary if exposing multi-tenant hosted platform.",
    )


class WasmCloudAdapter(InMemoryAdapterBase):
    backend_name = "wasmcloud"
    native_capabilities = frozenset({
        "deny_by_default_wit_capabilities",
        "cncf_kubernetes_operator",
        "nats_messaging",
    })
    custom_glue_required = (
        "Build durable execution journal, checkpoint store, and attempt fencing (open-source wasmCloud is stateless).",
        "Build LLM Capability Gateway, spend limits, and human-approval state machine.",
        "Build custom wash-runtime host plugin to serve cosmonic:agent WIT without commercial Cosmonic Control.",
    )


class RivetAdapter(InMemoryAdapterBase):
    backend_name = "rivet"
    native_capabilities = frozenset({
        "linux_compatible_wasm_vm_workspace",
        "durable_virtual_filesystem",
        "typescript_sdk",
    })
    custom_glue_required = (
        "Build durable task journal, lease recovery, and multi-agent delegation scheduler.",
        "Build JWT-scoped LLM Capability Gateway, spend limits, and per-tool authorization.",
        "Build human-approval workflow and CallAgent event streaming layer.",
    )


class CallAgentCommonClient:
    """Runtime-independent CallAgent orchestration facade."""

    def __init__(self, adapter: RuntimeBackendAdapter) -> None:
        self.adapter = adapter

    def run_voice_delegation_scenario(self) -> dict[str, Any]:
        self.adapter.register_agent(AgentDefinition("coordinator", ("model.invoke",), "coord.wasm"))
        self.adapter.register_agent(AgentDefinition("researcher", ("model.invoke", "mcp.lookup"), "res.wasm"))

        root = self.adapter.assign_task("call-1", "coordinator", "prepare clinic intake summary", requires_approval=False)
        child = self.adapter.delegate(root.task_id, "researcher", "call-1-child", "verify vaccine policy")
        tool_out = self.adapter.invoke_tool(child.task_id, "mcp.lookup", {"query": "rabies-1yr"})

        # Verify unauthorized tool denial
        denied = False
        try:
            self.adapter.invoke_tool(root.task_id, "mcp.lookup", {"query": "unauthorized"})
        except PermissionError:
            denied = True

        # Verify pause + cancel on a separate task
        p_task = self.adapter.assign_task("call-2", "coordinator", "cancelable task")
        self.adapter.pause(p_task.task_id)
        self.adapter.cancel(p_task.task_id)

        # Verify human-approval gate + durable resume
        approval_task = self.adapter.assign_task("call-3", "coordinator", "send owner pdf", requires_approval=True)
        resumed = self.adapter.approve_and_resume(approval_task.task_id, approver="luke")
        events = [e.kind for e in self.adapter.stream_events(approval_task.task_id)]

        return {
            "backend": self.adapter.backend_name,
            "tool_out": tool_out,
            "unauthorized_tool_denied": denied,
            "cancelled_status": self.adapter.get_status(p_task.task_id).status,
            "resumed_result": resumed.result,
            "approval_events": events,
            "native_capability_count": len(self.adapter.native_capabilities),
            "custom_glue_items": list(self.adapter.custom_glue_required),
        }
