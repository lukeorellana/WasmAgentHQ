#!/usr/bin/env python3
"""Prove compatible model safeguards with compiled, isolated guard removals."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = (
    ("api-key-leak", "crates/control-plane/src/providers.rs",
     "text.contains(&self.api_key)", "false",
     "providers", "compatible_model_rejects_api_key_leaks"),
    ("redirect", "crates/control-plane/src/providers.rs",
     ".redirect(reqwest::redirect::Policy::none())",
     ".redirect(reqwest::redirect::Policy::limited(10))",
     "providers", "compatible_model_rejects_redirects"),
    ("hourly-spend", "crates/control-plane/src/postgres.rs",
     "strictest(self.spend_limits.model_hourly_tokens, policy.2)?", "None",
     "provider_spend_limits", "openai_compatible_enforces_spend_and_runtime_policy"),
)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if not os.environ.get("TEST_DATABASE_URL"):
        raise RuntimeError("TEST_DATABASE_URL is required for fault proof")
    temporary_output = tempfile.TemporaryDirectory(prefix="wasm-openai-faults-") if args.output is None else None
    output = args.output or Path(temporary_output.name)
    output.mkdir(parents=True, exist_ok=True)
    matrix = []
    with tempfile.TemporaryDirectory(prefix="wasm-openai-fault-ws-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(ROOT, workspace, ignore=shutil.ignore_patterns(".git", "target", "__pycache__"))
        for name, source_path, old, new, target, test in CASES:
            source = workspace / source_path
            original = source.read_bytes()
            if original.count(old.encode()) != 1:
                raise RuntimeError(f"{name}: source substitution must be unique")
            digest = hashlib.sha256(original).hexdigest()
            command = [os.environ.get("CARGO", "cargo"), "test", "--locked", "--manifest-path",
                       "crates/control-plane/Cargo.toml", "--test", target, test, "--", "--exact"]

            def run(phase):
                result = subprocess.run(command, cwd=workspace, capture_output=True, text=True, timeout=600)
                text = result.stdout + result.stderr
                (output / f"{name}-{phase}.log").write_text(text)
                return result.returncode, text

            status, text = run("baseline")
            if status != 0 or f"test {test} ... ok" not in text:
                raise RuntimeError(f"{name}: baseline failed; see {output}")
            try:
                source.write_bytes(original.replace(old.encode(), new.encode()))
                status, text = run("fault")
                if status == 0 or f"test {test} ... FAILED" not in text or "assertion" not in text or "could not compile" in text:
                    raise RuntimeError(f"{name}: no compiled behavioral assertion failure; see {output}")
            finally:
                source.write_bytes(original)
            if hashlib.sha256(source.read_bytes()).hexdigest() != digest:
                raise RuntimeError(f"{name}: source restoration failed")
            status, text = run("restored")
            if status != 0 or f"test {test} ... ok" not in text:
                raise RuntimeError(f"{name}: restored test failed; see {output}")
            matrix.append({"control": name, "test": test, "sha256": digest,
                           "compiled_behavioral_assertion": True})
            (output / "matrix.json").write_text(json.dumps(matrix, indent=2))
    print(json.dumps({"faults": len(matrix), "verified": True,
                      "evidence": str(output) if args.output else None}))
    if temporary_output is not None:
        temporary_output.cleanup()


if __name__ == "__main__":
    main()
