"""Common 7-step reference agent contract and deterministic LLM + MCP stubs (wasm-i4c.8.2).

Reference 7-step agent workflow:
1. Receive a task objective.
2. Load configuration and permissions.
3. Invoke a simulated LLM endpoint (`/v1/capabilities/model.invoke` or `/v1/chat/completions`).
4. Call a simulated MCP tool (`/v1/capabilities/mcp.tool`).
5. Persist a checkpoint (`/v1/checkpoints`).
6. Perform a second model invocation.
7. Return a structured result.

Zero external network calls and zero inference spend.
"""
from __future__ import annotations

from dataclasses import dataclass
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any


@dataclass(frozen=True)
class StubConfig:
    llm_delay_ms: int = 0
    mcp_delay_ms: int = 0
    expected_token: str | None = None


class StubState:
    """Thread-safe counters proving actual simultaneous in-flight executions."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.in_flight = 0
        self.peak_in_flight = 0
        self.llm_calls = 0
        self.mcp_calls = 0
        self.checkpoints: dict[str, dict[str, Any]] = {}

    def enter(self) -> int:
        with self._lock:
            self.in_flight += 1
            if self.in_flight > self.peak_in_flight:
                self.peak_in_flight = self.in_flight
            return self.in_flight

    def leave(self) -> None:
        with self._lock:
            self.in_flight = max(0, self.in_flight - 1)

    def record_llm(self) -> None:
        with self._lock:
            self.llm_calls += 1

    def record_mcp(self) -> None:
        with self._lock:
            self.mcp_calls += 1

    def save_checkpoint(self, task_id: str, payload: dict[str, Any]) -> None:
        with self._lock:
            self.checkpoints[task_id] = payload

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            return {
                "in_flight": self.in_flight,
                "peak_in_flight": self.peak_in_flight,
                "llm_calls": self.llm_calls,
                "mcp_calls": self.mcp_calls,
                "checkpoints_saved": len(self.checkpoints),
            }


def make_stub_handler(config: StubConfig, state: StubState):
    llm_delay_s = max(0, config.llm_delay_ms) / 1000.0
    mcp_delay_s = max(0, config.mcp_delay_ms) / 1000.0

    class ReferenceStubHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            return

        def _send_json(self, status: int, body: dict[str, Any]) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            if self.path == "/healthz":
                self._send_json(200, {"status": "ok", **state.snapshot()})
                return
            if self.path == "/metrics":
                self._send_json(200, state.snapshot())
                return
            self._send_json(404, {"error": "not_found"})

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            if config.expected_token:
                if self.headers.get("Authorization", "") != f"Bearer {config.expected_token}":
                    self._send_json(403, {"errorCode": "forbidden", "error": "invalid token"})
                    return

            state.enter()
            try:
                if self.path in ("/v1/capabilities/model.invoke", "/v1/chat/completions"):
                    if llm_delay_s > 0:
                        time.sleep(llm_delay_s)
                    state.record_llm()
                    if self.path == "/v1/chat/completions":
                        self._send_json(200, {
                            "id": "chatcmpl-comp-stub",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "stub-llm-output"},
                                "finish_reason": "stop",
                            }],
                            "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30},
                        })
                    else:
                        self._send_json(200, {
                            "result": {
                                "text": "stub-llm-output",
                                "delayMs": config.llm_delay_ms,
                                "requestBytes": len(raw),
                            }
                        })
                    return

                if self.path == "/v1/capabilities/mcp.tool":
                    if mcp_delay_s > 0:
                        time.sleep(mcp_delay_s)
                    state.record_mcp()
                    self._send_json(200, {
                        "tool": "lookup_policy",
                        "ok": True,
                        "data": {"policyVersion": "v1", "allowed": True},
                    })
                    return

                if self.path == "/v1/checkpoints":
                    payload = json.loads(raw.decode("utf-8")) if raw else {}
                    task_id = str(payload.get("taskId", "unknown"))
                    state.save_checkpoint(task_id, payload)
                    self._send_json(201, {"saved": True, "taskId": task_id})
                    return

                self._send_json(404, {"error": "unknown_endpoint"})
            finally:
                state.leave()

    return ReferenceStubHandler


class _HighBacklogThreadingHTTPServer(ThreadingHTTPServer):
    request_queue_size = 512
    allow_reuse_address = True


class LocalStubServer:
    def __init__(self, config: StubConfig) -> None:
        self.config = config
        self.state = StubState()
        self.server = _HighBacklogThreadingHTTPServer(("127.0.0.1", 0), make_stub_handler(config, self.state))
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def __enter__(self) -> "LocalStubServer":
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.server.shutdown()
        self.server.server_close()
