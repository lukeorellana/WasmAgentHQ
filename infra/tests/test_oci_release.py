#!/usr/bin/env python3
"""Offline behavioral checks for the OCI release contract."""
import json
import importlib.util
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/release-oci-pipeline.py"
CHART = ROOT / "charts/wasmagenthq"
DIGEST = "sha256:" + "a" * 64


def invoke(*arguments):
    return subprocess.run(
        [sys.executable, "-B", str(SCRIPT), *map(str, arguments)],
        cwd=ROOT, capture_output=True, text=True, timeout=60,
    )


def plan_args(out):
    return [
        "--plan", "--version", "0.1.0", "--repository", "owner/project",
        "--controller-digest", DIGEST, "--rust-starter-digest", DIGEST,
        "--ts-starter-digest", DIGEST, "--wasm-worker-digest", DIGEST,
        "--out", out,
    ]


def replace_arg(arguments, flag, value):
    result = list(arguments)
    result[result.index(flag) + 1] = value
    return result


class ReleasePlanTests(unittest.TestCase):
    def test_digest_pinned_manifest_is_deterministic(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            args = plan_args(output) + ["--chart-digest", "sha256:" + "b" * 64]
            first = invoke(*args)
            self.assertEqual(first.returncode, 0, first.stderr)
            encoded = output.read_bytes()
            second = invoke(*args)
            self.assertEqual(second.returncode, 0, second.stderr)
            self.assertEqual(output.read_bytes(), encoded)
            manifest = json.loads(encoded)
            self.assertEqual(manifest["controller"], f"ghcr.io/owner/project/controller@{DIGEST}")
            self.assertEqual(manifest["wasm_worker"], f"ghcr.io/owner/project/wasm-worker@{DIGEST}")
            self.assertEqual(manifest["researcher_rust_wasm"], f"ghcr.io/owner/project/researcher-rust@{DIGEST}")
            self.assertEqual(manifest["researcher_ts_wasm"], f"ghcr.io/owner/project/researcher-ts@{DIGEST}")
            self.assertEqual(manifest["helm_chart"]["reference"], "oci://ghcr.io/owner/charts/wasmagenthq@sha256:" + "b" * 64)
            self.assertEqual(manifest["dependencies"], {
                "kubernetes": ">=1.29.0",
                "spinkube": {"runtime_class_manager": "0.2.0", "spin_operator": "0.6.1", "containerd_shim_spin": "0.26.0"},
                "cert_manager": "1.20.0", "cilium": "1.16.6", "postgresql": "17.6",
            })

    def test_unpublished_chart_has_no_fabricated_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            result = invoke(*plan_args(output))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIsNone(json.loads(output.read_text())["helm_chart"]["reference"])

    def test_empty_chart_digest_fails_without_writing(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            result = invoke(*plan_args(output), "--chart-digest", "")
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertFalse(output.exists())

    def test_plan_requires_only_standard_library(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            result = subprocess.run(
                [sys.executable, "-S", "-B", str(SCRIPT), *map(str, plan_args(output))],
                cwd=ROOT, capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(output.exists())

    def test_verify_chart_rejects_empty_plan_options(self):
        for flag in ("--repository", "--rust-starter-digest", "--ts-starter-digest",
                     "--wasm-worker-digest", "--chart-digest", "--out"):
            with self.subTest(flag=flag):
                result = invoke("--verify-chart", "--chart-dir", CHART, "--version", "0.1.0",
                                "--controller-digest", DIGEST, flag, "")
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("does not accept plan options", result.stderr)

    def test_rejects_mutable_controller_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            result = invoke(*replace_arg(plan_args(output), "--controller-digest", "ghcr.io/owner/project/controller:latest"))
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertFalse(output.exists())

    def test_rejects_untrusted_registry(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            result = invoke(*replace_arg(plan_args(output), "--repository", "evil.example/owner/project"))
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertFalse(output.exists())

    def test_rejects_invalid_versions_references_and_digests(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            args = plan_args(output)
            cases = [
                ("--version", "v0.1.0"), ("--version", "0.1"), ("--version", "01.1.0"),
                ("--version", "0.1.0-01"), ("--version", "0.1.0\n"),
                ("--repository", ".".join(("registry", "azurecr", "io")) + "/owner/project"),
                ("--repository", "Owner/project"), ("--repository", "owner/project:latest"),
                ("--repository", "ghcr.io/owner/project/controller:latest"),
                ("--controller-digest", "ghcr.io/owner/project/controller"),
                ("--rust-starter-digest", "sha256:" + "A" * 64),
                ("--ts-starter-digest", "sha256:" + "a" * 63),
                ("--wasm-worker-digest", "sha256:" + "f" * 63),
            ]
            for flag, value in cases:
                with self.subTest(flag=flag, value=value):
                    result = invoke(*replace_arg(args, flag, value))
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertFalse(output.exists())
            result = invoke(*args, "--chart-digest", "sha256:" + "c" * 63)
            self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_accepts_semver_prerelease_and_explicit_ghcr(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            args = replace_arg(plan_args(output), "--version", "1.2.3-rc.1+build.02")
            args = replace_arg(args, "--repository", "ghcr.io/owner/project")
            result = invoke(*args)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(output.read_text())["version"], "1.2.3-rc.1+build.02")

    def test_symlink_output_and_parent_are_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / "target"
            target.write_text("unchanged")
            link = root / "manifest.json"
            link.symlink_to(target)
            result = invoke(*plan_args(link))
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(target.read_text(), "unchanged")
            subdir = root / "real"
            subdir.mkdir()
            parent_link = root / "linked"
            parent_link.symlink_to(subdir, target_is_directory=True)
            result = invoke(*plan_args(parent_link / "out.json"))
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertFalse((subdir / "out.json").exists())

    def test_invalid_input_does_not_replace_existing_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "manifest.json"
            output.write_text("existing")
            result = invoke(*replace_arg(plan_args(output), "--version", "latest"))
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(output.read_text(), "existing")


class ChartVerificationTests(unittest.TestCase):
    def verify(self, chart=CHART, version="0.1.0", digest=DIGEST):
        return invoke("--verify-chart", "--chart-dir", chart, "--version", version, "--controller-digest", digest)

    def test_chart_accepts_release(self):
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_version_license_retention_and_claim_regressions(self):
        with tempfile.TemporaryDirectory() as directory:
            chart = Path(directory) / "chart"
            shutil.copytree(CHART, chart)
            self.assertNotEqual(self.verify(chart, version="0.2.0").returncode, 0)
            metadata = chart / "Chart.yaml"
            original = metadata.read_text()
            metadata.write_text(original.replace("Apache-2.0", "MIT"))
            self.assertNotEqual(self.verify(chart).returncode, 0)
            metadata.write_text(original)
            pg = chart / "templates/postgresql.tpl"
            original = pg.read_text()
            for old, new in [
                ("whenDeleted: Retain", "whenDeleted: Delete"),
                ("whenScaled: Retain", "whenScaled: Delete"),
                ('"helm.sh/resource-policy": keep', '"helm.sh/resource-policy": delete'),
                ('claimName: {{ .Values.postgresql.existingClaim | quote }}', 'claimName: wrong-claim'),
                ('claimName: {{ .Values.postgresql.existingClaim | quote }}',
                 'claimName: {{ if .Release.IsInstall }}"wrong-claim"{{ else }}'
                 '{{ .Values.postgresql.existingClaim | quote }}{{ end }}'),
                ('claimName: {{ .Values.postgresql.existingClaim | quote }}',
                 'claimName: {{ if .Release.IsUpgrade }}"wrong-claim"{{ else }}'
                 '{{ .Values.postgresql.existingClaim | quote }}{{ end }}'),
            ]:
                with self.subTest(guard=old):
                    self.assertEqual(original.count(old), 1)
                    pg.write_text(original.replace(old, new))
                    self.assertNotEqual(self.verify(chart).returncode, 0)
                    pg.write_text(original)

    def test_rejects_floating_controller_image(self):
        with tempfile.TemporaryDirectory() as directory:
            chart = Path(directory) / "chart"
            shutil.copytree(CHART, chart)
            helpers = chart / "templates/_helpers.tpl"
            original = helpers.read_text()
            old = 'printf "%s@%s"'
            self.assertEqual(original.count(old), 1)
            helpers.write_text(original.replace(old, 'printf "%s:%s"'))
            self.assertNotEqual(self.verify(chart).returncode, 0)
            self.assertNotEqual(self.verify(digest="latest").returncode, 0)

    def test_rejects_unpinned_images_in_all_rendered_documents(self):
        with tempfile.TemporaryDirectory() as directory:
            chart = Path(directory) / "chart"
            shutil.copytree(CHART, chart)
            values = chart / "values.yaml"
            original = values.read_text()
            pinned = re.search(r"postgres:17\.6-bookworm@sha256:[0-9a-f]{64}", original).group()
            values.write_text(original.replace(pinned, "postgres:latest"))
            self.assertNotEqual(self.verify(chart).returncode, 0)
            values.write_text(original)
            extra = chart / "templates/extra.tpl"
            for container_kind in ("containers", "initContainers"):
                with self.subTest(container_kind=container_kind):
                    extra.write_text(
                        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: extra\nspec:\n"
                        f"  {container_kind}:\n    - name: extra\n      image: example:latest\n"
                    )
                    result = self.verify(chart)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn("image is not digest-pinned", result.stderr)

    def test_rejects_conflicting_data_volume_on_install_and_upgrade(self):
        with tempfile.TemporaryDirectory() as directory:
            chart = Path(directory) / "chart"
            shutil.copytree(CHART, chart)
            pg = chart / "templates/postgresql.tpl"
            original = pg.read_text()
            for upgrade_only in (False, True):
                with self.subTest(upgrade_only=upgrade_only):
                    condition = "and (not .Values.postgresql.existingClaim) .Release.IsUpgrade" if upgrade_only else "not .Values.postgresql.existingClaim"
                    volume = (
                        f"      {{{{- if {condition} }}}}\n"
                        "      volumes:\n        - name: data\n          emptyDir: {}\n"
                        "      {{- end }}\n      containers:\n"
                    )
                    self.assertEqual(original.count("      containers:\n"), 1)
                    pg.write_text(original.replace("      containers:\n", volume))
                    result = self.verify(chart)
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn("conflicts with the claim template", result.stderr)

    def test_helm_timeout_and_absolute_chart_path(self):
        spec = importlib.util.spec_from_file_location("release_oci_pipeline", SCRIPT)
        pipeline = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(pipeline)
        with mock.patch.object(pipeline.subprocess, "run") as run:
            run.return_value.returncode = 0
            pipeline.run_helm(["helm", "version"])
            self.assertEqual(run.call_args.kwargs["timeout"], 60)
        with tempfile.TemporaryDirectory() as directory:
            chart = Path(directory) / "-chart"
            shutil.copytree(CHART, chart)
            args = mock.Mock(version="0.1.0", controller_digest=DIGEST, chart_dir=Path("-chart"))
            previous = os.getcwd()
            try:
                os.chdir(directory)
                with mock.patch.object(pipeline, "run_helm") as helm, mock.patch.object(pipeline, "verify_render") as render:
                    pipeline.verify_chart(args)
                self.assertEqual(helm.call_args.args[0][:3], ["helm", "package", str(chart)])
                self.assertEqual(render.call_count, 4)
                self.assertTrue(any(call.args[2] is None and call.kwargs.get("upgrade") is True
                                    for call in render.call_args_list))
            finally:
                os.chdir(previous)


class WorkflowSafetyTests(unittest.TestCase):
    def test_release_trigger_permissions_and_action_pins(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/release-oci.yml").read_text())
        triggers = workflow.get("on", workflow.get(True))
        self.assertEqual(set(triggers), {"push", "workflow_dispatch"})
        self.assertEqual(triggers["push"], {"tags": ["v*.*.*"]})
        self.assertIs(triggers["workflow_dispatch"]["inputs"]["dry_run"]["default"], True)
        self.assertEqual(workflow["permissions"], {"contents": "read"})
        jobs = workflow["jobs"]
        self.assertEqual(jobs["publish"]["permissions"], {"contents": "read", "packages": "write"})
        self.assertEqual(
            jobs["publish"]["if"],
            "${{ github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.dry_run == false) }}",
        )
        self.assertEqual(jobs["publish"]["needs"], "build")
        for name, job in jobs.items():
            if name != "publish":
                self.assertNotIn("packages", job.get("permissions", {}))
            for step in job.get("steps", []):
                if "uses" in step:
                    self.assertRegex(step["uses"], r"^[^@\s]+@[0-9a-f]{40}$")
                    if step["uses"].startswith("actions/checkout@"):
                        self.assertIs(step["with"]["persist-credentials"], False)

    def test_publish_uses_isolated_credentials_and_no_python_install(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/release-oci.yml").read_text())
        jobs = workflow["jobs"]
        build = "\n".join(step.get("run", "") for step in jobs["build"]["steps"])
        publish = "\n".join(step.get("run", "") for step in jobs["publish"]["steps"])
        self.assertIn("--verify-chart", build)
        self.assertIn("cargo audit --file crates/wasm-worker/Cargo.lock", build)
        self.assertIn("crates/wasm-worker/Dockerfile", build)
        self.assertIn("release/wasm-worker.tar", build)
        self.assertNotIn("pip install", publish)
        self.assertNotIn("--verify-chart", publish)
        for line in build.splitlines():
            if "pip install" in line:
                self.assertIn("--require-hashes", line)
                self.assertIn("--only-binary=:all:", line)
                self.assertIn("infra/requirements-release-oci.txt", line)
        lockfile = (ROOT / "infra/requirements-release-oci.txt").read_text()
        self.assertIn("PyYAML==6.0.3", lockfile)
        self.assertEqual(lockfile.count("--hash=sha256:"), 6)
        self.assertIn("curl --proto '=https' --tlsv1.2", publish)
        for setting in ("DOCKER_CONFIG", "HELM_REGISTRY_CONFIG", "XDG_CONFIG_HOME"):
            self.assertIn(f'export {setting}="$registry_config/', publish)
        for command in ('trap cleanup EXIT', 'docker logout ghcr.io || true',
                        'helm registry logout ghcr.io || true', 'rm -rf -- "$registry_config"'):
            self.assertIn(command, publish)

        publish_step = next(step["run"] for step in jobs["publish"]["steps"]
                            if step.get("name") == "Publish and record immutable digests")
        prefix = publish_step.split("printf '%s' \"$GHCR_TOKEN\"")[0]
        for exit_command in ("true", "false"):
            with self.subTest(exit_command=exit_command), tempfile.TemporaryDirectory() as directory:
                script = (
                    "docker() { echo docker \"$@\"; }\nhelm() { echo helm \"$@\"; }\n"
                    + prefix + '\nmkdir -p "$DOCKER_CONFIG" "$XDG_CONFIG_HOME"\n' + exit_command
                )
                result = subprocess.run(["bash", "-c", script], env={**os.environ, "RUNNER_TEMP": directory},
                                        capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 0 if exit_command == "true" else 1, result.stderr)
                self.assertIn("docker logout ghcr.io", result.stdout)
                self.assertIn("helm registry logout ghcr.io", result.stdout)
                self.assertEqual(list(Path(directory).iterdir()), [])

    def test_digest_extraction_aborts_before_manifest_on_failure(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/release-oci.yml").read_text())
        publish = next(step["run"] for step in workflow["jobs"]["publish"]["steps"]
                       if step.get("name") == "Publish and record immutable digests")
        function = publish[publish.index("digest() {"):publish.index("\ndocker load")]
        assignments = []
        for name in ("worker", "rust", "ts", "chart"):
            log_name = "worker" if name == "worker" else name
            variable = "wasm_worker" if name == "worker" else name
            assignment = f'{variable}_digest="$(digest "$RUNNER_TEMP/{log_name}-push.log")"'
            self.assertIn(assignment, publish)
            if name == "chart":
                self.assertIn('--chart-digest "$chart_digest"', publish)
            elif name == "worker":
                self.assertIn('--wasm-worker-digest "$wasm_worker_digest"', publish)
            else:
                self.assertIn(f'--{name}-starter-digest "${variable}_digest"', publish)
            assignments.append(assignment)
        for failed in ("worker", "rust", "ts", "chart"):
            with self.subTest(failed=failed), tempfile.TemporaryDirectory() as directory:
                for name in ("worker", "rust", "ts", "chart"):
                    (Path(directory) / f"{name}-push.log").write_text("no digest\n" if name == failed else DIGEST + "\n")
                script = "set -euo pipefail\n" + function + "\n" + "\n".join(assignments) + '\necho manifest-written\n'
                result = subprocess.run(["bash", "-c", script], env={**os.environ, "RUNNER_TEMP": directory},
                                        capture_output=True, text=True, timeout=60)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("manifest-written", result.stdout)


if __name__ == "__main__":
    unittest.main()
