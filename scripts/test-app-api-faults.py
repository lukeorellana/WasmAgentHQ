#!/usr/bin/env python3
"""Compile and test isolated removals of application API authorization guards."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = Path("crates/control-plane/src/app_api.rs")
CASES = (
    ("ownership", "t.id=$1 AND s.app_id=$2", "t.id=$1 AND $2::text IS NOT NULL", "ownership_isolation"),
    ("allowed-agents", "if !principal.allowed_agents.contains(&request.agent) {",
     "if false && !principal.allowed_agents.contains(&request.agent) {", "allowed_agents_enforced"),
    ("idempotency-conflict", "if existing_hash != hash {", "if false && existing_hash != hash {",
     "idempotency_conflicts"),
    ("transition-attempt-fence", "if request.expected_attempt != current_attempt {",
     "if false && request.expected_attempt != current_attempt {", "transition_stale_attempt"),
    ("transition-checkpoint-version", "if request.expected_checkpoint_version != version {",
     "if false && request.expected_checkpoint_version != version {", "transition_checkpoint_version"),
    ("oidc-audience", "validation.set_audience(&[&self.audience]);",
     "validation.validate_aud = false;", "oidc_jwt_validation"),
)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if not os.environ.get("TEST_DATABASE_URL"):
        raise RuntimeError("TEST_DATABASE_URL is required for fault proof")
    temporary_output = tempfile.TemporaryDirectory(prefix="wasm-app-api-faults-") if args.output is None else None
    output = args.output or Path(temporary_output.name)
    output.mkdir(parents=True, exist_ok=True)
    matrix = []
    with tempfile.TemporaryDirectory(prefix="wasm-app-api-ws-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(ROOT, workspace, ignore=shutil.ignore_patterns(".git", "target", "__pycache__"))
        source = workspace / SOURCE
        original = source.read_text()
        for name, old, new, test in CASES:
            if original.count(old) != 1:
                raise RuntimeError(f"{name}: source substitution must be unique")
            command = [os.environ.get("CARGO", "cargo"), "test", "--locked", "--manifest-path",
                       "crates/control-plane/Cargo.toml", "--test", "app_api_postgres", test, "--", "--exact"]

            def run(phase):
                result = subprocess.run(command, cwd=workspace, capture_output=True, text=True, timeout=600)
                text = result.stdout + result.stderr
                (output / f"{name}-{phase}.log").write_text(text)
                return result.returncode, text

            status, text = run("baseline")
            if status != 0 or f"test {test} ... ok" not in text:
                raise RuntimeError(f"{name}: baseline failed; see {output}")
            try:
                source.write_text(original.replace(old, new))
                status, text = run("fault")
                if status == 0 or f"test {test} ... FAILED" not in text or "assertion" not in text or "could not compile" in text:
                    raise RuntimeError(f"{name}: no compiled behavioral assertion failure; see {output}")
            finally:
                source.write_text(original)
            if source.read_text() != original:
                raise RuntimeError(f"{name}: source restoration failed")
            status, text = run("restored")
            if status != 0 or f"test {test} ... ok" not in text:
                raise RuntimeError(f"{name}: restored test failed; see {output}")
            matrix.append({"control": name, "test": test, "sha256": hashlib.sha256(original.encode()).hexdigest(),
                           "compiled_behavioral_assertion": True})
            (output / "matrix.json").write_text(json.dumps(matrix, indent=2))
    print(json.dumps({"faults": len(matrix), "verified": True,
                      "evidence": str(output) if args.output else None}))
    if temporary_output is not None:
        temporary_output.cleanup()


if __name__ == "__main__":
    main()
