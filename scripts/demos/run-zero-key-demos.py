#!/usr/bin/env python3
"""Run the PostgreSQL-backed, zero-provider-key demonstrations."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from demo_guards import validate_evidence

ROOT = Path(__file__).resolve().parents[2]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("zero-key", "openai-compatible"), default="zero-key")
    args = parser.parse_args()
    if not os.environ.get("TEST_DATABASE_URL"):
        raise RuntimeError("TEST_DATABASE_URL is required")
    if not os.environ.get("CARGO_TARGET_DIR"):
        raise RuntimeError("CARGO_TARGET_DIR is required")
    if args.mode == "openai-compatible":
        endpoint = os.environ.get("GENERAL_MODEL_ENDPOINT", "").lower()
        if not endpoint or "%" in endpoint or any(value in endpoint for value in ("aks", "azure", "shared-platform")):
            raise RuntimeError("invalid or protected model endpoint")
        limit = os.environ.get("GENERAL_MODEL_HOURLY_TOKEN_LIMIT", "")
        if not limit.isascii() or not limit.isdecimal() or int(limit) <= 0:
            raise RuntimeError("a positive GENERAL_MODEL_HOURLY_TOKEN_LIMIT is required")
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="wahq-zero-key-") as directory:
        env = os.environ.copy()
        env["WAHQ_DEMO_TEMP"] = directory
        env["WAHQ_DEMO_MODE"] = args.mode
        env["WAHQ_DEMO_APP_TOKEN"] = secrets.token_urlsafe(48)
        env["WAHQ_DEMO_SIGNING_SECRET"] = secrets.token_urlsafe(48)
        target = (ROOT / env["CARGO_TARGET_DIR"]).resolve()
        env["CARGO_TARGET_DIR"] = str(target)
        build_env = env.copy()
        for key in list(build_env):
            if key == "TEST_DATABASE_URL" or any(
                marker in key.upper() for marker in ("API_KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL")
            ):
                del build_env[key]
        for manifest in ("crates/agent/Cargo.toml", "examples/researcher-rust/Cargo.toml"):
            subprocess.run(
                ["cargo", "build", "--locked", "--manifest-path", manifest,
                 "--target", "wasm32-wasip1", "--release"],
                cwd=ROOT, env=build_env, check=True,
            )
        subprocess.run(["npm", "--prefix", "examples/consumer-ts", "run", "build"],
                       cwd=ROOT, env=build_env, check=True)
        subprocess.run(["npm", "--prefix", "examples/researcher-ts", "run", "build:spin"],
                       cwd=ROOT, env=build_env, check=True)
        subprocess.run(
            ["cargo", "build", "--locked", "--manifest-path", "crates/control-plane/Cargo.toml",
             "--example", "starter_demos"],
            cwd=ROOT, env=build_env, check=True,
        )
        binary = target / "debug/examples/starter_demos"
        result = subprocess.run(
            [str(binary)],
            cwd=ROOT, env=env, text=True, capture_output=True,
        )
        if result.returncode:
            detail = result.stderr.replace(env["TEST_DATABASE_URL"], "[database URL]")
            for name in ("GENERAL_MODEL_API_KEY", "WAHQ_DEMO_APP_TOKEN", "WAHQ_DEMO_SIGNING_SECRET"):
                if env.get(name):
                    detail = detail.replace(env[name], "[credential]")
            raise RuntimeError(f"local demo harness failed:\n{detail}")
        for name in ("GENERAL_MODEL_API_KEY", "WAHQ_DEMO_APP_TOKEN", "WAHQ_DEMO_SIGNING_SECRET"):
            if env.get(name) and env[name] in result.stdout:
                raise RuntimeError("demo output contains credentials")
        evidence = json.loads(result.stdout)
        validate_evidence(evidence)
        print(json.dumps(evidence, indent=2))
        print(f"Local {args.mode} wall time: {time.monotonic() - started:.3f} seconds")


if __name__ == "__main__":
    main()
