#!/usr/bin/env python3
"""Verify provider protections with compiled behavioral mutations."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CASES = [
    ("search-replay", "crates/control-plane/src/gateway.rs",
     "OperationReservation::Replay(response) => {\n            return Ok(Json(response));\n        }",
     "OperationReservation::Replay(_) => {},",
     "gateway", "search_replay_never_calls_provider_twice_and_conflicts_on_changes"),
    ("model-fail-closed", "crates/control-plane/src/gateway.rs",
     "if let Some(provider) = &state.model_provider {",
     "if let Some(provider) = &None::<Arc<dyn ModelProvider>> {",
     "gateway", "configured_model_failure_never_falls_back"),
    ("search-url-scheme", "crates/control-plane/src/providers.rs",
     'if url.scheme() != "https"', "if false",
     "providers", "search_rejects_non_https_results_and_secrets"),
    ("search-query-controls", "crates/control-plane/src/gateway.rs",
     "if request.query.chars().any(char::is_control)", "if false",
     "gateway", "search_validation_precedes_reservation_and_failures_are_journaled"),
    ("worker-secret", "crates/control-plane/src/runtime_spin.rs",
     '"runtimeConfig": {},',
     '"runtimeConfig": {"secretKeyRef":{"name":"poc-wasmagenthq","key":"web-search-api-key"}},',
     "api_runtime", "spinapp_has_no_controller_search_secret_reference_or_mount"),
]
CHART_CASES = [
    ("controller-only-egress", "app.kubernetes.io/instance: {{ $.Release.Name }}\n      app.kubernetes.io/component: control-plane",
     "app.kubernetes.io/instance: {{ $.Release.Name }}\n      app.kubernetes.io/component: wrong",
     "test_search_secret_and_egress_are_controller_only"),
    ("cidr-octet-bound",
     '{{- range $provider.cidrs }}\n{{- if not (regexMatch "^([0-9]{1,3}\\\\.){3}[0-9]{1,3}/32$" .) }}{{ fail "provider egress must use exact IPv4 /32 CIDRs" }}{{ end }}\n{{- range (splitList "." (trimSuffix "/32" .)) }}\n{{- if or (gt (int .) 255)',
     '{{- range $provider.cidrs }}\n{{- if not (regexMatch "^([0-9]{1,3}\\\\.){3}[0-9]{1,3}/32$" .) }}{{ fail "provider egress must use exact IPv4 /32 CIDRs" }}{{ end }}\n{{- range (splitList "." (trimSuffix "/32" .)) }}\n{{- if or (gt (int .) 999)',
     "test_provider_guards_reject_invalid_configuration"),
]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    output = args.output or Path(tempfile.mkdtemp(prefix="wasm-provider-faults-"))
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wasm-provider-fault-ws-") as directory:
        workspace = Path(directory) / "workspace"
        shutil.copytree(ROOT, workspace, ignore=shutil.ignore_patterns(".git", "target", "__pycache__"))
        run_cases(workspace, output)


def run_cases(workspace, output):
    matrix = []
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
    for name, old, new, test in CHART_CASES:
        source = workspace / "charts/wasmagenthq/templates/provider-capabilities.tpl"
        original = source.read_bytes()
        if original.count(old.encode()) != 1:
            raise RuntimeError(f"{name}: source substitution must be unique")
        digest = hashlib.sha256(original).hexdigest()
        command = [os.environ.get("PYTHON", "python3"), "-B", "-m", "unittest",
                   f"test_provider_capabilities_chart.ProviderChartTests.{test}", "-v"]

        def run_chart(phase):
            env = dict(os.environ, PYTHONPATH=str(workspace / "infra/tests"))
            result = subprocess.run(command, cwd=workspace, env=env, capture_output=True, text=True, timeout=120)
            text = result.stdout + result.stderr
            (output / f"{name}-{phase}.log").write_text(text)
            return result.returncode, text

        status, _ = run_chart("baseline")
        if status != 0:
            raise RuntimeError(f"{name}: baseline failed; see {output}")
        try:
            source.write_bytes(original.replace(old.encode(), new.encode()))
            status, text = run_chart("fault")
            if status == 0 or "AssertionError" not in text or "FAIL:" not in text:
                raise RuntimeError(f"{name}: no behavioral assertion failure; see {output}")
        finally:
            source.write_bytes(original)
        if hashlib.sha256(source.read_bytes()).hexdigest() != digest:
            raise RuntimeError(f"{name}: source restoration failed")
        status, _ = run_chart("restored")
        if status != 0:
            raise RuntimeError(f"{name}: restored test failed; see {output}")
        matrix.append({"control": name, "test": test, "sha256": digest,
                       "rendered_behavioral_assertion": True})
        (output / "matrix.json").write_text(json.dumps(matrix, indent=2))
    print(json.dumps({"faults": len(matrix), "verified": True, "evidence": str(output)}))


if __name__ == "__main__":
    main()
