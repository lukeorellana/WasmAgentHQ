#!/usr/bin/env python3
"""Exercise starter guards by mutating an isolated repository copy."""
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
RUST = Path("examples/researcher-rust/src/lib.rs")
TYPESCRIPT = Path("examples/researcher-ts/src/index.ts")
DEMO_GUARDS = Path("scripts/demos/demo_guards.py")

CASES = (
    (
        "rust-empty-question",
        RUST,
        "|| invocation.objective.trim().is_empty()",
        "|| false",
        "rust",
        "tests::empty_question_is_rejected",
    ),
    (
        "typescript-missing-token",
        TYPESCRIPT,
        'if (!token) return failed("missing_capability_token");',
        'if (false) return failed("missing_capability_token");',
        "typescript",
        "missing token fails closed",
    ),
    (
        "typescript-redirect-mode",
        TYPESCRIPT,
        'redirect: "manual"',
        'redirect: "follow"',
        "typescript",
        "wire contract forwards only the task bearer token",
    ),
    (
        "rust-capability-denial",
        RUST,
        'Ok(result) if result.status == 403 => return failed(&invocation, "capability_denied"),',
        'Ok(result) if result.status == 499 => return failed(&invocation, "capability_denied"),',
        "rust",
        "tests::denied_capability_fails_closed",
    ),
    (
        "demo-capability-denial",
        DEMO_GUARDS,
        'if evidence["deniedCapabilityStatus"] != 403:',
        "if False:",
        "demo",
        "denial_guard",
    ),
)


def execute(workspace, kind, test):
    if kind == "rust":
        command = [
            "cargo", "test", "--locked", "--manifest-path",
            "examples/researcher-rust/Cargo.toml", test, "--", "--exact",
        ]
    elif kind == "typescript":
        build = subprocess.run(
            ["node", "examples/researcher-ts/node_modules/typescript/bin/tsc",
             "-p", "examples/researcher-ts/tsconfig.json"],
            cwd=workspace, capture_output=True, text=True, timeout=120,
        )
        if build.returncode:
            raise RuntimeError(f"TypeScript build failed:\n{build.stdout}\n{build.stderr}")
        command = [
            "node", "--test", f"--test-name-pattern=^{test}$",
            "examples/researcher-ts/test/researcher.test.mjs",
        ]
    else:
        command = [
            "python3", "-B", "-m", "unittest", "discover",
            "-s", "scripts/demos", "-p", "test_demo_guards.py", "-k", test, "-v",
        ]
    result = subprocess.run(command, cwd=workspace, capture_output=True, text=True, timeout=180)
    return result.returncode, result.stdout + result.stderr


def main():
    modules = Path("examples/researcher-ts/node_modules")
    dependencies = ("typescript", "@spinframework/spin-variables")
    if any(not (ROOT / modules / package).is_dir() for package in dependencies):
        raise RuntimeError("Run npm ci in examples/researcher-ts before the fault proof")
    with tempfile.TemporaryDirectory(prefix="wasm-starter-faults-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(
            ROOT, workspace, symlinks=True,
            ignore=shutil.ignore_patterns(
                ".git", ".spin", ".artifacts", "node_modules", "dist", "target", "__pycache__"
            ),
        )
        for package in dependencies:
            shutil.copytree(ROOT / modules / package, workspace / modules / package)
        for name, path, old, new, kind, test in CASES:
            source = workspace / path
            original = source.read_text()
            if original.count(old) != (2 if name == "rust-capability-denial" else 1):
                raise RuntimeError(f"{name}: expected guard was not found")
            status, output = execute(workspace, kind, test)
            passed = "1 passed" if kind == "rust" else "pass 1" if kind == "typescript" else "Ran 1 test"
            if status or passed not in output:
                raise RuntimeError(f"{name}: baseline failed:\n{output}")
            try:
                source.write_text(original.replace(old, new))
                status, output = execute(workspace, kind, test)
                marker = "test result: FAILED" if kind == "rust" else "AssertionError"
                if status == 0 or marker not in output:
                    raise RuntimeError(f"{name}: mutation did not fail an assertion:\n{output}")
            finally:
                source.write_text(original)
            status, output = execute(workspace, kind, test)
            if status or passed not in output:
                raise RuntimeError(f"{name}: restoration failed:\n{output}")
            print(f"{name}: baseline passed, removal failed, restoration passed", flush=True)


if __name__ == "__main__":
    main()
