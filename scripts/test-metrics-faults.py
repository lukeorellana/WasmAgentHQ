#!/usr/bin/env python3
"""Verify that removing telemetry controls causes compiled behavioral failures."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = [
    ("running-guard", "metrics.rs", "self.metrics.running.fetch_sub(1, Ordering::Relaxed);",
     "self.metrics.running.fetch_add(0, Ordering::Relaxed);", "active_attempt_returns_to_zero_on_error_and_panic"),
    ("retry-fence", "metrics.rs", "if fence > 1 {", "{ let _ = fence;",
     "retries_are_counted_only_after_the_first_fence"),
    ("capability-denial", "gateway.rs",
     "state.metrics.denial(capability, reason);",
     "let _ = (capability, reason);",
     "capability_denials_are_observed_without_exposing_credentials"),
    ("label-sanitization", "metrics.rs", "validate_dns1123_label(name).is_err()",
     "false", "invalid_labels_are_bucketed_without_leaking_input"),
]


def main():
    with tempfile.TemporaryDirectory(prefix="wasm-metrics-fault-ws-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(ROOT, workspace, ignore=shutil.ignore_patterns(".git", "target", "__pycache__"))
        run_cases(workspace)


def run_cases(workspace):
    output = Path(tempfile.mkdtemp(prefix="wasm-metrics-faults-"))
    matrix = []
    for name, filename, old, new, test in CASES:
        source = workspace / "crates/control-plane/src" / filename
        original = source.read_bytes()
        before = hashlib.sha256(original).hexdigest()
        if original.count(old.encode()) != 1:
            raise RuntimeError(f"{name}: source substitution must be unique")
        command = [os.environ.get("CARGO", "cargo"), "test", "--locked", "--manifest-path",
                   "crates/control-plane/Cargo.toml", "--test", "metrics", test, "--", "--exact"]

        def run(phase):
            result = subprocess.run(command, cwd=workspace, capture_output=True, text=True, timeout=600)
            text = result.stdout + result.stderr
            (output / f"{name}-{phase}.log").write_text(text)
            return result.returncode, text

        baseline, text = run("baseline")
        if baseline or f"test {test} ... ok" not in text:
            raise RuntimeError(f"{name}: baseline failed; see {output}")
        try:
            source.write_bytes(original.replace(old.encode(), new.encode()))
            fault, text = run("fault")
            if fault == 0 or f"test {test} ... FAILED" not in text or "assertion" not in text or "could not compile" in text:
                raise RuntimeError(f"{name}: no compiled behavioral failure; see {output}")
        finally:
            source.write_bytes(original)
        after = hashlib.sha256(source.read_bytes()).hexdigest()
        if before != after:
            raise RuntimeError(f"{name}: source restoration failed")
        restored, text = run("restored")
        if restored or f"test {test} ... ok" not in text:
            raise RuntimeError(f"{name}: restored test failed; see {output}")
        matrix.append({"control": name, "test": test, "baseline": baseline, "fault": fault,
                       "restored": restored, "before_sha256": before, "after_sha256": after})
        (output / "matrix.json").write_text(json.dumps(matrix, indent=2))
    print(json.dumps({"faults": len(matrix), "verified": True, "evidence": str(output)}))


if __name__ == "__main__":
    main()
