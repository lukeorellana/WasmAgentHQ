#!/usr/bin/env python3
# sdlc-allow-source-read: Mutates copied YAML and shell fixtures before executing the image scanner.
"""Behavioral tests for the repository image-reference scanner."""
from pathlib import Path
import hashlib
import importlib.util
import json
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCANNER = ROOT / "scripts" / "check-image-pins.py"


class ImageReferenceScannerTests(unittest.TestCase):
    def test_scanner_requires_and_checks_benchmark_dockerfile(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            dockerfile = mutated_root / "benchmarks/rust-container-agent/Dockerfile"
            original = dockerfile.read_text(encoding="utf-8")
            mutable = original.replace(
                "debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251",
                "debian:bookworm-slim",
            )
            self.assertNotEqual(original, mutable)
            dockerfile.write_text(mutable, encoding="utf-8")
            command = [str(mutated_root / "scripts/check-image-pins.py"), "--root", str(mutated_root)]
            result = subprocess.run(command, cwd=mutated_root, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("benchmarks/rust-container-agent/Dockerfile", result.stderr)
            dockerfile.unlink()
            result = subprocess.run(command, cwd=mutated_root, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Dockerfile required but missing", result.stderr)

    def test_named_scanner_accepts_all_repo_owned_executable_image_surfaces(self):
        self.assertTrue(SCANNER.is_file(), "named image-reference scanner is required")
        result = subprocess.run(
            [str(SCANNER), "--root", str(ROOT)],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for role in (
            "Dockerfile builder base",
            "Dockerfile runtime base",
            "Helm rendered image",
            "deploy curl gate",
            "conformance curl gate",
            "ephemeral curl gate",
            "SpinKube rendered image",
            "SpinKube dynamic image SHIM_DOWNLOADER_IMAGE",
            "SpinKube dynamic image SHIM_NODE_INSTALLER_IMAGE",
            "cert-manager cainjector",
            "cert-manager controller",
            "cert-manager webhook",
        ):
            self.assertIn(role, result.stdout)
        self.assertIn("2 ACR push destinations allowlisted", result.stdout)

    def test_named_scanner_rejects_mutated_postgres_digest(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            values = mutated_root / "charts" / "wasmagenthq" / "values.yaml"
            original = "postgres:17.6-bookworm@sha256:f3bd19c606e442c3d7bdfa8002e03fe260a1023351e0ea4598032022b68dd6e3"
            mutated = "postgres:17.6-bookworm"
            text = values.read_text(encoding="utf-8")
            self.assertEqual(text.count(original), 1)
            values.write_text(text.replace(original, mutated), encoding="utf-8")

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "Helm rendered image",
                result.stderr,
            )

    def test_named_scanner_rejects_mutable_service_image_in_yaml_workflow(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            workflow = mutated_root / ".github" / "workflows" / "extra-service.yaml"
            workflow.write_text(
                """name: Extra service
on: workflow_dispatch
jobs:
  test:
    runs-on: ubuntu-latest
    services:
      cache:
        image: redis:latest
    steps: []
""",
                encoding="utf-8",
            )

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("redis:latest", result.stderr)

    def test_named_scanner_rejects_flow_style_workflow_service_image(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            workflow = mutated_root / ".github" / "workflows" / "flow-service.yml"
            workflow.write_text(
                """name: Flow service
on: workflow_dispatch
jobs: {test: {runs-on: ubuntu-latest, services: {cache: {image: memcached:latest}}, steps: []}}
""",
                encoding="utf-8",
            )

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("memcached:latest", result.stderr)

    def test_named_scanner_rejects_mutable_workflow_job_container(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            workflow = mutated_root / ".github" / "workflows" / "job-container.yaml"
            workflow.write_text(
                """name: Job container
on: workflow_dispatch
jobs: {work: {runs-on: ubuntu-latest, container: {image: node:latest}, steps: [{run: "true"}]}}
""",
                encoding="utf-8",
            )
            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0, "mutable job container must stop the scanner")
            self.assertIn("node:latest", result.stderr)

    def test_named_scanner_rejects_mutable_workflow_docker_step(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            workflow = mutated_root / ".github" / "workflows" / "docker-step.yml"
            workflow.write_text(
                """name: Docker step
on: workflow_dispatch
jobs: {work: {runs-on: ubuntu-latest, steps: [{uses: 'docker://alpine:latest'}]}}
""",
                encoding="utf-8",
            )
            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0, "mutable docker step must stop the scanner")
            self.assertIn("alpine:latest", result.stderr)

    def test_named_scanner_rejects_mutable_literal_image_flag_in_deployment_script(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            script = mutated_root / "scripts" / "deploy-poc.sh"
            with script.open("a", encoding="utf-8") as handle:
                handle.write('\nkubectl run mutation-probe --image=alpine:latest\n')

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("alpine:latest", result.stderr)

    def test_named_scanner_rejects_quoted_shell_image_option(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(ROOT, mutated_root, ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"))
            script = mutated_root / "scripts" / "deploy-poc.sh"
            with script.open("a", encoding="utf-8") as handle:
                handle.write('\nkubectl run mutation-probe "--image" "busybox:latest"\n')
            result = subprocess.run([str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)], cwd=mutated_root, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0, "quoted shell option must stop the scanner")
            self.assertIn("busybox:latest", result.stderr)

    def test_named_scanner_ignores_non_executable_shell_comments(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(ROOT, mutated_root, ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"))
            script = mutated_root / "scripts" / "deploy-poc.sh"
            with script.open("a", encoding="utf-8") as handle:
                handle.write('\n# Example only: kubectl run demo --image=alpine:latest\n')
                handle.write('true # Example only: kubectl run demo --image=busybox:latest\n')
            result = subprocess.run([str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)], cwd=mutated_root, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_named_scanner_rejects_shell_wrapped_rendered_image_argument(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(ROOT, mutated_root, ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"))
            extra = mutated_root / "charts" / "wasmagenthq" / "templates" / "shell-helper-job.yaml"
            extra.write_text(
                """apiVersion: batch/v1
kind: Job
metadata: {name: shell-helper}
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: work
          image: alpine@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
          command: ["/bin/sh", "-c"]
          args:
            - "exec helper --helper-image busybox:latest"
""",
                encoding="utf-8",
            )
            result = subprocess.run([str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)], cwd=mutated_root, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0, "shell-wrapped helper image must stop the scanner")
            self.assertIn("busybox:latest", result.stderr)

    def test_named_scanner_rejects_mutable_images_in_extra_chart_job(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            extra = mutated_root / "charts" / "wasmagenthq" / "templates" / "extra-job.yaml"
            extra.write_text(
                """apiVersion: batch/v1
kind: Job
metadata:
  name: image-contract-extra
spec:
  template:
    spec:
      restartPolicy: Never
      initContainers:
        - name: init
          image: busybox:latest
      containers:
        - name: work
          image: alpine:latest
          env:
            - name: SIDECAR_IMAGE
              value: ubuntu:latest
          args:
            - "--helper-image=debian:latest"
""",
                encoding="utf-8",
            )
            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("busybox:latest", result.stderr)
            self.assertIn("alpine:latest", result.stderr)
            self.assertIn("ubuntu:latest", result.stderr)
            self.assertIn("debian:latest", result.stderr)

    def test_named_scanner_rejects_flow_style_image_in_extra_chart_job(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            extra = mutated_root / "charts" / "wasmagenthq" / "templates" / "extra-flow-job.yaml"
            extra.write_text(
                """apiVersion: batch/v1
kind: Job
metadata: {name: image-contract-flow-extra}
spec:
  template:
    spec:
      restartPolicy: Never
      initContainers: [{name: init, image: alpine:latest}]
      containers: [{name: work, image: busybox:latest}]
      ephemeralContainers: [{name: debug, image: ubuntu:latest, env: [{name: SIDECAR_IMAGE, value: debian:latest}], args: [--helper-image=fedora:latest]}]
""",
                encoding="utf-8",
            )

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(
                result.returncode,
                0,
                "flow-style PodSpec images must be rejected by the behavioral scanner",
            )
            self.assertIn("busybox:latest", result.stderr)
            self.assertIn("alpine:latest", result.stderr)
            self.assertIn("ubuntu:latest", result.stderr)
            self.assertIn("debian:latest", result.stderr)
            self.assertIn("fedora:latest", result.stderr)

    def test_named_scanner_rejects_split_rendered_podspec_image_argument(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            extra = mutated_root / "charts" / "wasmagenthq" / "templates" / "split-image-job.yaml"
            extra.write_text(
                """apiVersion: batch/v1
kind: Job
metadata:
  name: image-contract-split-extra
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: work
          image: alpine@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
          args:
            - "--helper-image"
            - "busybox:latest"
""",
                encoding="utf-8",
            )

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("--helper-image", result.stderr)
            self.assertIn("busybox:latest", result.stderr)

    def test_named_scanner_accepts_non_image_pull_policy_argument(self):
        with tempfile.TemporaryDirectory() as temp:
            mutated_root = Path(temp) / "repo"
            shutil.copytree(
                ROOT,
                mutated_root,
                ignore=shutil.ignore_patterns(".git", ".artifacts", "conformance-results", "target"),
            )
            extra = mutated_root / "charts" / "wasmagenthq" / "templates" / "image-policy-job.yaml"
            extra.write_text(
                """apiVersion: batch/v1
kind: Job
metadata:
  name: image-contract-policy-extra
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: work
          image: alpine@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
          args:
            - "--image-pull-policy=Always"
""",
                encoding="utf-8",
            )

            result = subprocess.run(
                [str(mutated_root / "scripts" / "check-image-pins.py"), "--root", str(mutated_root)],
                cwd=mutated_root,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("Always", result.stderr)

    def test_registry_parser_normalizes_docker_hub_and_preserves_explicit_registries(self):
        verifier = ROOT / "scripts" / "verify-registry-image.py"
        spec = importlib.util.spec_from_file_location("verify_registry_image", verifier)
        self.assertIsNotNone(spec)
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        cases = {
            "postgres:17.6-bookworm": (
                "registry-1.docker.io", "library/postgres", "17.6-bookworm"
            ),
            "curlimages/curl:8.12.1": (
                "registry-1.docker.io", "curlimages/curl", "8.12.1"
            ),
            "docker.io/postgres:17.6-bookworm": (
                "registry-1.docker.io", "library/postgres", "17.6-bookworm"
            ),
            "docker.io/curlimages/curl:8.12.1": (
                "registry-1.docker.io", "curlimages/curl", "8.12.1"
            ),
            "ghcr.io/spinframework/spin-operator:v0.6.1": (
                "ghcr.io", "spinframework/spin-operator", "v0.6.1"
            ),
            "quay.io/jetstack/cert-manager-controller:v1.20.0": (
                "quay.io", "jetstack/cert-manager-controller", "v1.20.0"
            ),
            "registry.example:5000/team/agent:v1": (
                "registry.example:5000", "team/agent", "v1"
            ),
            "localhost:5000/agent:v2": ("localhost:5000", "agent", "v2"),
        }
        for reference, expected in cases.items():
            with self.subTest(reference=reference):
                self.assertEqual(module._registry_parts(reference), expected)

    def test_registry_preflight_verifies_tag_digest_and_linux_amd64_offline(self):
        verifier = ROOT / "scripts" / "verify-registry-image.py"
        self.assertTrue(verifier.is_file(), "explicit registry preflight is required")
        manifest = {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"digest": "sha256:" + "a" * 64, "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:" + "b" * 64, "platform": {"os": "linux", "architecture": "arm64"}},
            ],
        }
        payload = json.dumps(manifest, separators=(",", ":")).encode()
        digest = "sha256:" + hashlib.sha256(payload).hexdigest()
        with tempfile.TemporaryDirectory() as temp:
            fixture = Path(temp) / "index.json"
            fixture.write_bytes(payload)
            valid = subprocess.run(
                [str(verifier), "--manifest-file", str(fixture), f"registry.invalid/example:v1@{digest}"],
                text=True,
                capture_output=True,
            )
            self.assertEqual(valid.returncode, 0, valid.stdout + valid.stderr)
            self.assertIn("tag digest and linux/amd64 verified", valid.stdout)
            child_digest = "sha256:" + "a" * 64
            child = subprocess.run(
                [str(verifier), "--manifest-file", str(fixture), f"registry.invalid/example:v1@{child_digest}"],
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(child.returncode, 0)
            self.assertIn("tag resolved to", child.stderr)


if __name__ == "__main__":
    unittest.main()
