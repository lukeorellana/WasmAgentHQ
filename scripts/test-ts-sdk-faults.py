#!/usr/bin/env python3
"""Prove SDK guards with isolated, compiled behavioral mutations."""
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = Path("packages/client/src/client.ts")
ERRORS = Path("packages/client/src/errors.ts")
CASES = (
    ("redirect refusal", SOURCE, (
        ("response.status >= 300 && response.status < 400",
         "response.status < 0 && response.status < 400"),
    ), "redirect refusal"),
    ("native redirect mode", SOURCE, (
        ('redirect: "manual"', 'redirect: "follow"'),
    ), "native fetch never forwards credentials across redirects"),
    ("response size bound header", SOURCE, (
        ("Number(length) > limit", "Number(length) > Number.MAX_SAFE_INTEGER"),
    ), "response size bound header"),
    ("response size bound stream", SOURCE, (
        ("total > limit", "total > Number.MAX_SAFE_INTEGER"),
    ), "response size bound stream"),
    ("typed error mapping", ERRORS, (
        ("case 409: return new ConflictError(message, status, code);",
         "case 409: return new WasmAgentHQError(message, status);"),
    ), "typed status mapping"),
)


def main():
    with tempfile.TemporaryDirectory(prefix="wasm-ts-sdk-faults-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(
            ROOT, workspace, symlinks=True,
            ignore=shutil.ignore_patterns(".git", "target", "dist", "__pycache__"),
        )
        if not (workspace / "packages/client/node_modules/typescript").is_dir():
            raise RuntimeError("Run npm ci in packages/client before the fault proof")

        def run(test_name, phase):
            build = subprocess.run(
                ["npm", "--prefix", "packages/client", "run", "build"],
                cwd=workspace, capture_output=True, text=True, timeout=120,
            )
            if build.returncode:
                raise RuntimeError(f"{phase}: build failed:\n{build.stdout}\n{build.stderr}")
            result = subprocess.run(
                ["node", "--test", f"--test-name-pattern=^{test_name}$",
                 "packages/client/test/client.test.mjs"],
                cwd=workspace, capture_output=True, text=True, timeout=120,
            )
            return result.returncode, result.stdout + result.stderr

        for name, path, replacements, test_name in CASES:
            source = workspace / path
            original = source.read_text()
            mutated = original
            for old, new in replacements:
                if mutated.count(old) != 1:
                    raise RuntimeError(f"{name}: expected exactly one matching guard")
                mutated = mutated.replace(old, new)
            status, output = run(test_name, f"{name} baseline")
            if status or "pass 1" not in output:
                raise RuntimeError(f"{name}: baseline failed:\n{output}")
            try:
                source.write_text(mutated)
                status, output = run(test_name, f"{name} mutation")
                if status == 0 or "fail 1" not in output or "AssertionError" not in output:
                    raise RuntimeError(f"{name}: no behavioral assertion failure:\n{output}")
            finally:
                source.write_text(original)
            status, output = run(test_name, f"{name} restored")
            if status or "pass 1" not in output:
                raise RuntimeError(f"{name}: restored test failed:\n{output}")
            print(f"{name}: baseline passed, removal failed, restoration passed", flush=True)


if __name__ == "__main__":
    main()
