#!/usr/bin/env python3
"""Compile and exercise isolated spend-control guard-removal faults."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = Path("crates/control-plane/src/postgres.rs")
CASES = (
    ("model-window", "strictest(self.spend_limits.model_hourly_tokens, policy.2)?", "None",
     "model_hourly_limit_serializes_and_reconciles"),
    ("search-window", "strictest(self.spend_limits.search_hourly_calls, policy.3)?", "None",
     "paid_search_hourly_limit_and_non_reexecution"),
    ("paid-search-fence", "&& persisted_budget.is_none()\n                && !paid_search",
     "&& (persisted_budget.is_none() || paid_search)",
     "paid_search_hourly_limit_and_non_reexecution"),
    ("spend-lock", 'sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()), $1)")\n'
     '                .bind(lock_id)',
     'sqlx::query("SELECT $1::integer")\n'
     '                .bind(lock_id)',
     "advisory_lock_serializes_contending_reservations"),
)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if not os.environ.get("TEST_DATABASE_URL"):
        raise RuntimeError("TEST_DATABASE_URL is required for fault proof")
    temporary_output = tempfile.TemporaryDirectory(prefix="wasm-provider-spend-faults-") if args.output is None else None
    output = args.output or Path(temporary_output.name)
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wasm-provider-spend-ws-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(ROOT, workspace, ignore=shutil.ignore_patterns(".git", "target", "__pycache__"))
        source = workspace / SOURCE
        original = source.read_text()
        start = original.index("    pub async fn finish_reserved_model(")
        end = original.index("    pub async fn fail_operation(", start)
        finish = original[start:end]
        guard = "Self::ensure_active(&mut tx, task_id, fence).await?;"
        if finish.count(guard) != 2:
            raise RuntimeError("model finish guards must each be present")
        cases = (*CASES, ("model-finish-fence", finish, finish.replace(guard, "let _ = (task_id, fence);"),
                          "stale_model_finalization_never_commits"))
        matrix = []
        for name, old, new, test in cases:
            if original.count(old) != 1:
                raise RuntimeError(f"{name}: source substitution must be unique")
            command = [os.environ.get("CARGO", "cargo"), "test", "--locked", "--manifest-path",
                       "crates/control-plane/Cargo.toml", "--test", "provider_spend_limits",
                       test, "--", "--exact"]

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
