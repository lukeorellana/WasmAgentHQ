#!/usr/bin/env python3
"""Prove the export gate's guards with isolated behavioral mutations."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
CASES = (
    ("dolt-ref-guard", "test_rejects_dolt_ref", (
        ('if refs != ["refs/heads/main"]:', 'if False and refs != ["refs/heads/main"]:'),
    )),
    ("secret-and-internal-id-guard", "test_rejects_secret_and_internal_id", (
        ("if pattern.search(content):", "if False and pattern.search(content):"),
        ("if identifier.encode() in lower:", "if False and identifier.encode() in lower:"),
    )),
    ("license-compatibility-guard", "test_rejects_incompatible_license", (
        ("if not compatible_license(license_value):", "if False and not compatible_license(license_value):"),
    )),
)


def run(args, cwd):
    return subprocess.run(args, cwd=cwd, text=True, capture_output=True, timeout=120)


def main():
    with tempfile.TemporaryDirectory(prefix="wasm-public-export-faults-") as directory:
        workspace = Path(directory) / "workspace"
        workspace.mkdir()
        listing = run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], ROOT)
        if listing.returncode:
            raise RuntimeError(f"cannot list repository files: {listing.stderr}")
        for name in set(listing.stdout.split("\0")) - {""}:
            source = ROOT / name
            if source.is_file():
                target = workspace / name
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(source, target)
        env = os.environ.copy()
        env.update({
            "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.invalid",
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
        })
        for args in (["git", "init", "-q", "--initial-branch=main"],
                     ["git", "add", "--all"],
                     ["git", "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "fault snapshot"]):
            subprocess.run(args, cwd=workspace, env=env, check=True, capture_output=True, text=True,
                           timeout=60)
        source = workspace / "scripts/public-export-hygiene.py"
        original = source.read_text(encoding="utf-8")

        def test(name):
            return run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "infra/tests",
                        "-p", "test_public_export.py", "-k", name, "-v"], workspace)

        for name, selector, replacements in CASES:
            mutated = original
            for old, new in replacements:
                if mutated.count(old) != 1:
                    raise RuntimeError(f"{name}: expected exactly one matching guard")
                mutated = mutated.replace(old, new)
            baseline = test(selector)
            if baseline.returncode or "Ran 1 test" not in baseline.stderr:
                raise RuntimeError(f"{name}: baseline failed:\n{baseline.stdout}{baseline.stderr}")
            try:
                source.write_text(mutated, encoding="utf-8")
                fault = test(selector)
                if fault.returncode == 0 or "AssertionError" not in fault.stderr:
                    raise RuntimeError(f"{name}: mutation was not detected:\n{fault.stdout}{fault.stderr}")
            finally:
                source.write_text(original, encoding="utf-8")
            restored = test(selector)
            if restored.returncode or "Ran 1 test" not in restored.stderr:
                raise RuntimeError(f"{name}: restoration failed:\n{restored.stdout}{restored.stderr}")
            print(f"{name}: baseline passed, guard removal failed, restoration passed", flush=True)


if __name__ == "__main__":
    main()
