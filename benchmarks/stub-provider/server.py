#!/usr/bin/env python3
"""Deterministic local stub model/tool provider server for isolated benchmarks (wasm-i4c.7.5).

Serves OpenAI-compatible `/v1/chat/completions` and direct `/v1/capabilities/model.invoke`
responses with configurable fixed latency (`--delay-ms`, e.g., 0 ms or 150 ms) and zero
external network calls or API spend.
"""
from __future__ import annotations

import argparse
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def make_handler(delay_ms: int, expected_token: str | None):
    delay_s = max(0, delay_ms) / 1000.0

    class StubProviderHandler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_GET(self):
            if self.path == "/healthz":
                payload = json.dumps({"status": "ok", "delayMs": delay_ms}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            self.send_response(404)
            self.end_headers()

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            if expected_token:
                auth = self.headers.get("Authorization", "")
                if auth != f"Bearer {expected_token}":
                    payload = json.dumps({"errorCode": "unauthorized", "error": "invalid token"}).encode()
                    self.send_response(403)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return

            if delay_s > 0:
                time.sleep(delay_s)

            if self.path == "/v1/capabilities/model.invoke":
                payload = json.dumps({
                    "result": {
                        "text": "deterministic-stub-response",
                        "delayMs": delay_ms,
                        "requestBytes": len(raw),
                    }
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return

            if self.path.endswith("/chat/completions"):
                payload = json.dumps({
                    "id": "chatcmpl-deterministic-stub",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "deterministic-stub-response"},
                        "finish_reason": "stop",
                    }],
                    "usage": {"prompt_tokens": 16, "completion_tokens": 8, "total_tokens": 24},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return

            self.send_response(404)
            self.end_headers()

    return StubProviderHandler


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8081)
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--expected-token", default=None)
    args = parser.parse_args()

    server = ThreadingHTTPServer((args.bind, args.port), make_handler(args.delay_ms, args.expected_token))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
