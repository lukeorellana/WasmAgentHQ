#!/usr/bin/env python3
# sdlc-allow-source-read: Pre-existing operational script/workflow static contract suite; all new shared-AKS deployment paths are tested behaviorally via DeployBehaviorTests and SharedAksScriptTests.
"""Behavioral/static contracts for operational scripts and workflows."""
from pathlib import Path
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts"


class ScriptContractTests(unittest.TestCase):
    def read_script(self, name: str) -> str:
        return (SCRIPTS / name).read_text(encoding="utf-8")

    def run_bootstrap_preflight(self, runtime: str) -> tuple[subprocess.CompletedProcess[str], str]:
        with tempfile.TemporaryDirectory() as temp:
            temp_path = Path(temp)
            calls = temp_path / "kubectl.calls"
            kubectl = temp_path / "kubectl"
            kubectl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                printf '%s\\n' "$*" >>"${CALLS_FILE}"
                if [[ "$*" == *"status.nodeInfo.containerRuntimeVersion"* ]]; then
                  printf '%s' "${MOCK_RUNTIME}"
                  exit 0
                fi
                if [[ "${1:-}" == get && "${2:-}" == node ]]; then
                  exit 0
                fi
                if [[ "${1:-}" == apply ]]; then
                  exit 42
                fi
                exit 0
            """), encoding="utf-8")
            kubectl.chmod(0o755)
            helm = temp_path / "helm"
            helm.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
            helm.chmod(0o755)
            curl = temp_path / "curl"
            curl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                while (( $# > 0 )); do
                  if [[ "$1" == --output ]]; then
                    printf '%s\n' \
                      'image: quay.io/jetstack/cert-manager-cainjector:v1.20.0' \
                      'image: quay.io/jetstack/cert-manager-controller:v1.20.0' \
                      'image: quay.io/jetstack/cert-manager-webhook:v1.20.0' \
                      '  - --acme-http01-solver-image=quay.io/jetstack/cert-manager-acmesolver:v1.20.0' >"$2"
                    exit 0
                  fi
                  shift
                done
                exit 2
            """), encoding="utf-8")
            curl.chmod(0o755)
            sha256sum = temp_path / "sha256sum"
            sha256sum.write_text("#!/usr/bin/env bash\ncat >/dev/null\nexit 0\n", encoding="utf-8")
            sha256sum.chmod(0o755)
            result = subprocess.run(
                [str(SCRIPTS / "bootstrap-spinkube.sh"), "system-node"],
                cwd=ROOT,
                env={
                    **os.environ,
                    "KUBECTL": str(kubectl),
                    "HELM": str(helm),
                    "PATH": f"{temp_path}:{os.environ['PATH']}",
                    "CALLS_FILE": str(calls),
                    "MOCK_RUNTIME": runtime,
                },
                text=True,
                capture_output=True,
            )
            return result, calls.read_text(encoding="utf-8") if calls.exists() else ""

    def test_spinkube_bootstrap_is_pinned_checked_and_labels_named_nodes_only(self):
        text = self.read_script("bootstrap-spinkube.sh")
        for pin in ("1.20.0", "0.2.0", "0.6.1", "v0.26.0", "4b75c940f621152359efc44082c64f12794071b3ec0a24ca671e0f9d2cfbd956"):
            self.assertIn(pin, text)
        self.assertIn("runtime-class-manager-shim-v1alpha1-v0.26.0.yaml", text)
        self.assertIn(".status.nodesReady", text)
        self.assertNotIn("label node --all", text)

    def test_cluster_admin_assets_are_checksum_verified_or_oci_digest_pinned(self):
        text = self.read_script("bootstrap-spinkube.sh")
        for checksum in (
            "a8e859afe65a630d80b2b7e7ef76b6c86c457cfe2bf194b1b3ed20cf6b23471f",
            "146fbc3ea2cd9089999c25e38e0aa6779485e788fdd7a2c775287df4360edfc9",
            "2d0a0aa0aa1246435ee7c5869aad54058814fa9f690898e9ef629dc3b1cf6b2d",
        ):
            self.assertIn(checksum, text)
        for digest in (
            "sha256:2b9097e7b928c3ac2bd03d4f37703108b1a975a5ec5551ac8ea142a1a5967781",
            "sha256:da40015162864d053bc400776fecae2603548c8676f4afc2610b845834cb05d1",
        ):
            self.assertIn(f"@{digest}", text)
        self.assertNotRegex(text, r'apply -f "https://')
        self.assertIn("sha256sum --check --status", text)
        self.assertGreaterEqual(text.count("download_and_verify"), 5)

    def test_spinkube_render_mode_pins_manager_dynamic_init_privileged_installer_and_operator(self):
        result = subprocess.run(
            [str(SCRIPTS / "bootstrap-spinkube.sh"), "--render"],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        rendered = result.stdout
        expected = {
            "runtime manager": "ghcr.io/spinframework/runtime-class-manager:v0.2.0@sha256:571899fb21f4ddafec7c39a67a9a2c2b62d2851afd4a3c1d5bd55e56dc3674a0",
            "dynamic shim downloader init container": "ghcr.io/spinframework/shim-downloader:v0.2.0@sha256:c80c21bd81c98423386582fd0d40bfb8fdab5bd8ceb9dd4e9b911b1622634793",
            "dynamic privileged node installer Job": "ghcr.io/spinframework/node-installer:v0.2.0@sha256:d98ab3b5b4c62d3498818a7c03cd3ed479428f122e8c593f69593d825c5b851b",
            "Spin operator": "ghcr.io/spinframework/spin-operator:v0.6.1@sha256:a9328fbd192170adf058c6f7d31bddc233850d51b02cbe34cccfb702104064ff",
        }
        for role, image in expected.items():
            with self.subTest(role=role):
                self.assertIn(image, rendered)
        self.assertIn("SHIM_DOWNLOADER_IMAGE", rendered)
        self.assertIn("SHIM_NODE_INSTALLER_IMAGE", rendered)
        self.assertGreater(rendered.count("# Source: runtime-class-manager/"), 0)
        self.assertGreater(rendered.count("# Source: spin-operator/"), 0)

    def test_checksum_verified_cert_manager_manifest_is_rewritten_to_pinned_images_before_apply(self):
        source_images = (
            "quay.io/jetstack/cert-manager-cainjector:v1.20.0",
            "quay.io/jetstack/cert-manager-controller:v1.20.0",
            "quay.io/jetstack/cert-manager-webhook:v1.20.0",
        )
        expected_images = (
            source_images[0] + "@sha256:6a620381d99583d886e8ce745c872f638bcfc854964ad95d657eec2048a6dca1",
            source_images[1] + "@sha256:b9009aa6b45b59da1363a26dab15aee7d77c7ce01ac2c1cf05ecd1121462db16",
            source_images[2] + "@sha256:2133daae1f08ad54bcfd317f4a19b48e2bba1c490dbf04e74c4666b3d5d6a69b",
        )
        source_solver = "quay.io/jetstack/cert-manager-acmesolver:v1.20.0"
        expected_solver = source_solver + "@sha256:5b8f5c747bf4b966eaa244260ac7c6b513871bc3b7c6e2c4a06c3b143d7c8a75"
        pinning_script = SCRIPTS / "pin-cert-manager-images.py"
        self.assertTrue(pinning_script.is_file(), "cert-manager image pinning executable is required")
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "cert-manager.yaml"
            manifest.write_text(
                "\n---\n".join(f"containers:\n  - image: {image}\n" for image in source_images)
                + f"\nargs:\n  - --acme-http01-solver-image={source_solver}\n",
                encoding="utf-8",
            )
            result = subprocess.run(
                [str(SCRIPTS / "pin-cert-manager-images.py"), str(manifest)],
                cwd=ROOT,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            pinned = manifest.read_text(encoding="utf-8")
            for source, expected in zip(source_images, expected_images):
                self.assertNotRegex(pinned, re.escape(source) + r"(?:\s|$)")
                self.assertIn(expected, pinned)
            self.assertNotRegex(pinned, re.escape(source_solver) + r"(?:\s|$)")
            self.assertIn(f"--acme-http01-solver-image={expected_solver}", pinned)

            manifest.write_text(
                "\n".join(f"image: {image}" for image in source_images[:2]),
                encoding="utf-8",
            )
            missing_image = subprocess.run(
                [str(pinning_script), str(manifest)],
                cwd=ROOT,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(missing_image.returncode, 0)
            self.assertIn("cert-manager-webhook:v1.20.0, found 0", missing_image.stderr)

        bootstrap = self.read_script("bootstrap-spinkube.sh")
        verified = bootstrap.index('download_and_verify "${CERT_MANAGER_MANIFEST_URL}"')
        rewritten = bootstrap.index('pin-cert-manager-images.py" "${cert_manager_manifest}"')
        applied = bootstrap.index('apply -f "${cert_manager_manifest}"')
        self.assertLess(verified, rewritten)
        self.assertLess(rewritten, applied)
        self.assertIn('for command in "${KUBECTL}" "${HELM}" curl sha256sum python3;', bootstrap)

    def test_cert_manager_waits_for_all_deployments_and_reads_back_solver_argument(self):
        bootstrap = self.read_script("bootstrap-spinkube.sh")
        for deployment in ("cert-manager", "cert-manager-cainjector", "cert-manager-webhook"):
            self.assertIn(
                f"--for=condition=Available deployment/{deployment} --timeout=300s",
                bootstrap,
            )
        solver = (
            "--acme-http01-solver-image=quay.io/jetstack/cert-manager-acmesolver:"
            "v1.20.0@sha256:5b8f5c747bf4b966eaa244260ac7c6b513871bc3b7c6e2c4a06c3b143d7c8a75"
        )
        self.assertIn(solver, bootstrap)
        self.assertIn("require_deployment_argument cert-manager cert-manager", bootstrap)

    def test_cert_manager_solver_scalar_arguments_are_read_back_exactly(self):
        bootstrap = self.read_script("bootstrap-spinkube.sh")
        start = bootstrap.index("require_deployment_argument() {")
        end = bootstrap.index("\n}\n\nfor command", start) + 2
        function = bootstrap[start:end]
        expected = (
            "--acme-http01-solver-image=quay.io/jetstack/cert-manager-acmesolver:"
            "v1.20.0@sha256:5b8f5c747bf4b966eaa244260ac7c6b513871bc3b7c6e2c4a06c3b143d7c8a75"
        )
        with tempfile.TemporaryDirectory() as temp:
            kubectl = Path(temp) / "kubectl"
            kubectl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                if [[ "$*" == *'{@}'* ]]; then
                  printf '%s\\n' '--v=2' "${MOCK_SOLVER_ARGUMENT}"
                else
                  printf '\\n\\n'
                fi
            """), encoding="utf-8")
            kubectl.chmod(0o700)
            command = f"set -euo pipefail\n{function}\nrequire_deployment_argument cert-manager cert-manager \"$EXPECTED_SOLVER_ARGUMENT\"\n"
            env = {**os.environ, "KUBECTL": str(kubectl), "EXPECTED_SOLVER_ARGUMENT": expected}
            valid = subprocess.run(["bash", "-c", command], env={**env, "MOCK_SOLVER_ARGUMENT": expected}, text=True, capture_output=True)
            self.assertEqual(valid.returncode, 0, valid.stderr)
            wrong = subprocess.run(["bash", "-c", command], env={**env, "MOCK_SOLVER_ARGUMENT": "--acme-http01-solver-image=busybox:latest"}, text=True, capture_output=True)
            self.assertNotEqual(wrong.returncode, 0)
            self.assertIn("expected argument exactly once", wrong.stderr)

    def test_rcm_dynamic_job_gate_rejects_mutable_init_and_non_privileged_installer(self):
        bootstrap = self.read_script("bootstrap-spinkube.sh")
        parser = re.search(
            r"python3 - \"\$\{rcm_jobs\}\"[^\n]*<<'PY'\n(.*?)\nPY",
            bootstrap,
            re.DOTALL,
        )
        self.assertIsNotNone(parser, "bootstrap must execute the dynamic RCM Job gate")
        assert parser is not None
        downloader = "ghcr.io/spinframework/shim-downloader:v0.2.0@sha256:" + "c" * 64
        installer = "ghcr.io/spinframework/node-installer:v0.2.0@sha256:" + "d" * 64

        def job_document(
            downloader_image: str,
            privileged: bool,
            installer_image: str = installer,
            status: dict | None = None,
        ) -> dict:
            return {
                "items": [{
                    "metadata": {
                        "name": "install-spin",
                        "ownerReferences": [{"kind": "Shim", "name": "spin-v2"}],
                    },
                    "spec": {"template": {"spec": {
                        "initContainers": [{"name": "download", "image": downloader_image}],
                        "containers": [{
                            "name": "install",
                            "image": installer_image,
                            "securityContext": {"privileged": privileged},
                        }],
                    }}},
                    "status": status or {"active": 1},
                }],
            }

        with tempfile.TemporaryDirectory() as temp:
            jobs = Path(temp) / "jobs.json"
            args = ["python3", "-c", parser.group(1), str(jobs), downloader, installer]
            jobs.write_text(json.dumps(job_document(downloader, True)), encoding="utf-8")
            valid = subprocess.run(args, text=True, capture_output=True)
            self.assertEqual(valid.returncode, 0, valid.stderr)
            self.assertIn("active RCM installer Job images verified", valid.stdout)

            jobs.write_text(json.dumps(job_document("ghcr.io/spinframework/shim-downloader:v0.2.0", True)), encoding="utf-8")
            mutable_init = subprocess.run(args, text=True, capture_output=True)
            self.assertNotEqual(mutable_init.returncode, 0)
            self.assertIn("mutable RCM Job image", mutable_init.stderr)

            jobs.write_text(json.dumps(job_document(downloader, False)), encoding="utf-8")
            not_privileged = subprocess.run(args, text=True, capture_output=True)
            self.assertNotEqual(not_privileged.returncode, 0)
            self.assertIn("privileged installer", not_privileged.stderr)

            jobs.write_text(json.dumps({"items": []}), encoding="utf-8")
            no_install = subprocess.run(args, text=True, capture_output=True)
            self.assertEqual(no_install.returncode, 0, no_install.stderr)
            self.assertIn("zero active installer Jobs", no_install.stdout)

            historical = job_document(
                "ghcr.io/spinframework/shim-downloader:v0.2.0",
                True,
                installer_image="ghcr.io/spinframework/node-installer:v0.2.0",
                status={"active": 0, "succeeded": 1},
            )
            jobs.write_text(json.dumps(historical), encoding="utf-8")
            migration = subprocess.run(args, text=True, capture_output=True)
            self.assertNotEqual(migration.returncode, 0)
            self.assertIn("historical completed mutable RCM Job install-spin", migration.stderr)
            self.assertIn("capture YAML, events, and logs", migration.stderr)
            self.assertIn("active=0 and succeeded>=1", migration.stderr)

    def test_bootstrap_rejects_unsupported_or_missing_containerd_before_installing(self):
        for runtime in ("", "containerd://2.0.0", "containerd://1.5.18", "cri-o://1.30.0", "containerd://1.7"):
            with self.subTest(runtime=runtime):
                result, calls = self.run_bootstrap_preflight(runtime)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("unsupported container runtime", result.stderr)
                self.assertNotIn("apply ", calls)
                self.assertNotIn("label node", calls)

    def test_bootstrap_accepts_only_containerd_1_6_and_1_7_patch_versions(self):
        for runtime in ("containerd://1.6.36", "containerd://1.7.27"):
            with self.subTest(runtime=runtime):
                result, calls = self.run_bootstrap_preflight(runtime)
                self.assertEqual(result.returncode, 42, result.stderr)
                self.assertIn("status.nodeInfo.containerRuntimeVersion", calls)
                self.assertIn("apply ", calls)

    def test_acr_context_excludes_generated_and_secret_outputs(self):
        dockerignore = (ROOT / ".dockerignore").read_text(encoding="utf-8").splitlines()
        for entry in (".git", ".artifacts", "conformance-results", "**/target", "core", "core.*"):
            self.assertIn(entry, dockerignore)

    def test_build_push_defaults_match_repository_layout_and_use_acr_tasks(self):
        build = self.read_script("build-push.sh")
        self.assertIn('CONTROLLER_CONTEXT="${CONTROLLER_CONTEXT:-${ROOT_DIR}}"', build)
        self.assertIn('CONTROLLER_DOCKERFILE="${CONTROLLER_DOCKERFILE:-${ROOT_DIR}/crates/control-plane/Dockerfile}"', build)
        self.assertIn('AGENT_DIR="${AGENT_DIR:-${ROOT_DIR}/agent}"', build)
        self.assertIn("az acr build", build)

    def test_spin_push_uses_acr_admin_password_only_via_stdin(self):
        build = self.read_script("build-push.sh")
        self.assertIn("az acr credential show", build)
        credential_lookup = build.index("az acr credential show")
        self.assertIn("set +x", build)
        self.assertLess(build.index("set +x"), credential_lookup)
        self.assertIn("--password-stdin", build)
        self.assertRegex(build, r"printf '%s' \"\$\{ACR_PASSWORD\}\" \| spin registry login")
        self.assertNotIn("--expose-token", build)
        output_block = build.split(") >\"${OUTPUT_ENV}\"", 1)[0].rsplit("{", 1)[-1]
        self.assertNotRegex(output_block, r"PASSWORD|TOKEN")

    def test_spin_push_does_not_print_or_save_acr_admin_password(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "crates" / "control-plane").mkdir(parents=True)
            (root / "crates" / "control-plane" / "Dockerfile").write_text("FROM scratch\n", encoding="utf-8")
            (root / "agent").mkdir()
            bin_dir = root / "bin"
            bin_dir.mkdir()
            calls = root / "calls.log"
            az = bin_dir / "az"
            az.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                printf 'az %s\\n' "$*" >>"${CALLS_FILE}"
                if [[ "$*" == *"--query username"* ]]; then printf 'admin-user'; exit 0; fi
                if [[ "$*" == *"passwords[0].value"* ]]; then printf '%s' "${MOCK_ACR_PASSWORD}"; exit 0; fi
                if [[ "$*" == *"acr repository show"* && "$*" == *"controller"* ]]; then printf 'sha256:%064d' 0; exit 0; fi
                if [[ "$*" == *"acr repository show"* ]]; then printf 'sha256:%064d' 1; exit 0; fi
                exit 0
            """), encoding="utf-8")
            az.chmod(0o755)
            spin = bin_dir / "spin"
            spin.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                printf 'spin %s\\n' "$*" >>"${CALLS_FILE}"
                if [[ "${1:-}" == --version ]]; then printf 'spin 4.1.0'; exit 0; fi
                if [[ "${1:-} ${2:-}" == "registry login" ]]; then
                  IFS= read -r password
                  [[ "${password}" == "${MOCK_ACR_PASSWORD}" ]]
                  exit
                fi
                exit 0
            """), encoding="utf-8")
            spin.chmod(0o755)
            output_env = root / ".artifacts" / "poc-images.env"
            password = "test-acr-" + "password-not-for-production"
            result = subprocess.run(
                [str(SCRIPTS / "build-push.sh")],
                env={
                    **os.environ,
                    "PATH": f"{bin_dir}:{os.environ['PATH']}",
                    "ROOT_DIR": str(root),
                    "ACR_NAME": "testregistry",
                    "IMAGE_TAG": "test",
                    "OUTPUT_ENV": str(output_env),
                    "CALLS_FILE": str(calls),
                    "MOCK_ACR_PASSWORD": password,
                },
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn(password, result.stdout + result.stderr)
            self.assertNotIn(password, output_env.read_text(encoding="utf-8"))
            self.assertNotIn("--expose-token", calls.read_text(encoding="utf-8"))

    def test_reused_direct_gate_rejects_old_ready_pod_before_health_probe(self):
        deploy = self.read_script("deploy-poc.sh")
        start = deploy.index(
            '"${KUBECTL}" -n "${NAMESPACE}" wait '
            "--for=jsonpath='{.status.readyReplicas}'=1 spinapp/direct-spin-gate"
        )
        end = deploy.index('\n\nif [[ -z "${PRIORITY_CLASS_NAME}" ]]', start)
        gate = deploy[start:end]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            calls = root / "kubectl.calls"
            health_probe = root / "health-probe-ran"
            kubectl = root / "kubectl"
            kubectl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                printf '%s\\n' "$*" >>"${CALLS_FILE}"
                if [[ "$*" == *"wait "*"deployment/direct-spin-gate"*"spec.template.spec.containers[0].image"* ]]; then
                  [[ "${MOCK_DEPLOYMENT_IMAGE}" == "${AGENT_IMAGE}" ]]
                  exit
                fi
                if [[ "$*" == *"status.observedGeneration"* && "$*" == *"deployment/direct-spin-gate"* ]]; then
                  [[ "${MOCK_OBSERVED_GENERATION:-2}" == "2" ]]
                  exit
                fi
                if [[ "$*" == *"rollout status deployment/direct-spin-gate"* ]]; then
                  [[ "${MOCK_ROLLOUT:-complete}" == "complete" ]]
                  exit
                fi
                if [[ "$*" == *"get deployment direct-spin-gate"*"{.spec.template.spec.containers[0].image}"* ]]; then
                  printf '%s' "${MOCK_DEPLOYMENT_IMAGE}"
                  exit 0
                fi
                if [[ "$*" == *"get deployment direct-spin-gate"*"{.metadata.generation}"* ]]; then
                  printf '2'
                  exit 0
                fi
                if [[ "$*" == *"get deployment direct-spin-gate -o json"* ]]; then printf '%s' "${MOCK_DEPLOYMENT_JSON}"; exit 0; fi
                if [[ "$*" == *"get endpointslice "*"-o json"* ]]; then printf '%s' "${MOCK_ENDPOINT_SLICES_JSON}"; exit 0; fi
                if [[ "$*" == *"get replicaset "*"-o json"* ]]; then printf '%s' "${MOCK_REPLICA_SETS_JSON}"; exit 0; fi
                if [[ "$*" == *"get pods "*"-o json"* ]]; then printf '%s' "${MOCK_PODS_JSON}"; exit 0; fi
                if [[ "$*" == *"get spinapp direct-spin-gate"*"{.spec.image}"* ]]; then
                  printf '%s' "${AGENT_IMAGE}"
                  exit 0
                fi
                if [[ "${1:-}" == debug || "$*" == *" debug "* ]]; then
                  for argument in "$@"; do
                    if [[ "${argument}" == --container=* ]]; then printf '%s' "${argument#--container=}" >"${PROBE_CONTAINER_FILE}"; fi
                  done
                  : >"${HEALTH_PROBE_MARKER}"
                  exit 0
                fi
                if [[ "$*" == *"get pod direct-spin-gate-current"*"-o json"* ]]; then
                  PROBE_CONTAINER="$(cat "${PROBE_CONTAINER_FILE}")" python3 -c 'import json, os; pod=json.loads(os.environ["MOCK_PODS_JSON"])["items"][0]; name=os.environ["PROBE_CONTAINER"]; pod["spec"]["ephemeralContainers"]=[{"name":name,"image":os.environ["CURL_IMAGE"]}]; pod["status"]["ephemeralContainerStatuses"]=[{"name":name,"state":{"terminated":{"exitCode":0,"startedAt":"2026-10-03T00:00:00Z","finishedAt":"2026-10-03T00:00:01Z"}}}]; print(json.dumps(pod))'
                  exit 0
                fi
                if [[ "$*" == *"logs direct-spin-gate-current"* ]]; then printf 'DIRECT_GATE_LOCAL_HTTP_OK\\n'; exit 0; fi
                exit 0
            """), encoding="utf-8")
            kubectl.chmod(0o700)
            script = textwrap.dedent("""\
                set -euo pipefail
                resource_uid() { printf 'direct-gate-uid'; }
                require_retained_runtime_uid() { printf -v "$3" '%s' 'direct-gate-uid'; }
            """) + gate
            result = subprocess.run(
                ["bash", "-c", script],
                env={
                    **os.environ,
                    "KUBECTL": str(kubectl),
                    "NAMESPACE": "agents",
                    "AGENT_IMAGE": "registry.invalid/agent:new",
                    "MOCK_DEPLOYMENT_IMAGE": "registry.invalid/agent:old",
                    "CURL_IMAGE": "registry.invalid/curl:pinned",
                    "CALLS_FILE": str(calls),
                    "HEALTH_PROBE_MARKER": str(health_probe),
                    "previous_direct_gate_uid": "direct-gate-uid",
                },
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0, "stale generated Deployment must fail the direct gate")
            self.assertIn(
                "spec.template.spec.containers[0].image",
                calls.read_text(encoding="utf-8"),
            )
            self.assertFalse(health_probe.exists(), "health probe must not run against an old ready Pod")

            common_env = {
                **os.environ,
                "KUBECTL": str(kubectl),
                "NAMESPACE": "agents",
                "AGENT_IMAGE": "registry.invalid/agent:new",
                "MOCK_DEPLOYMENT_IMAGE": "registry.invalid/agent:new",
                "CURL_IMAGE": "registry.invalid/curl:pinned",
                "CALLS_FILE": str(calls),
                "HEALTH_PROBE_MARKER": str(health_probe),
                "PROBE_CONTAINER_FILE": str(root / "probe.container"),
                "DIRECT_GATE_PROBE_TIMEOUT_SECONDS": "1",
                "DIRECT_GATE_PROBE_POLL_SECONDS": "0",
                "previous_direct_gate_uid": "direct-gate-uid",
                "MOCK_DEPLOYMENT_JSON": json.dumps({
                    "metadata": {
                        "uid": "deployment-uid",
                        "annotations": {"deployment.kubernetes.io/revision": "2"},
                    },
                    "spec": {"template": {"spec": {"containers": [{
                        "image": "registry.invalid/agent:new",
                    }]}}},
                }),
                "MOCK_ENDPOINT_SLICES_JSON": json.dumps({"items": [{"endpoints": [{
                    "conditions": {"ready": True},
                    "targetRef": {"kind": "Pod", "namespace": "agents",
                                  "name": "direct-spin-gate-current", "uid": "current-pod-uid"},
                }]}]}),
                "MOCK_REPLICA_SETS_JSON": json.dumps({"items": [{"metadata": {
                    "uid": "current-rs-uid",
                    "annotations": {"deployment.kubernetes.io/revision": "2"},
                    "ownerReferences": [{"kind": "Deployment", "uid": "deployment-uid"}],
                }}]}),
                "MOCK_PODS_JSON": json.dumps({"items": [{
                    "metadata": {
                        "name": "direct-spin-gate-current",
                        "namespace": "agents",
                        "uid": "current-pod-uid",
                        "ownerReferences": [{"kind": "ReplicaSet", "uid": "current-rs-uid"}],
                    },
                    "spec": {"containers": [{"image": "registry.invalid/agent:new"}]},
                    "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]},
                }]}),
            }
            for name, observed, rollout in (
                ("stale generation", "1", "complete"),
                ("incomplete rollout", "2", "incomplete"),
            ):
                with self.subTest(name=name):
                    health_probe.unlink(missing_ok=True)
                    calls.write_text("", encoding="utf-8")
                    rejected = subprocess.run(
                        ["bash", "-c", script],
                        env={**common_env, "MOCK_OBSERVED_GENERATION": observed, "MOCK_ROLLOUT": rollout},
                        text=True,
                        capture_output=True,
                    )
                    self.assertNotEqual(rejected.returncode, 0, f"{name} must stop the direct gate")
                    self.assertFalse(health_probe.exists(), f"{name} must stop before the probe")
            health_probe.unlink(missing_ok=True)
            accepted = subprocess.run(
                ["bash", "-c", script],
                env={**common_env, "MOCK_OBSERVED_GENERATION": "2", "MOCK_ROLLOUT": "complete"},
                text=True,
                capture_output=True,
            )
            self.assertEqual(accepted.returncode, 0, accepted.stderr)
            self.assertTrue(health_probe.exists(), "current rollout must reach the probe")

    def test_direct_gate_endpoint_target_is_single_current_ready_pod_with_exact_image(self):
        deploy = self.read_script("deploy-poc.sh")
        start = deploy.index(
            '"${KUBECTL}" -n "${NAMESPACE}" wait '
            "--for=jsonpath='{.status.readyReplicas}'=1 spinapp/direct-spin-gate"
        )
        end = deploy.index('\n\nif [[ -z "${PRIORITY_CLASS_NAME}" ]]', start)
        gate = deploy[start:end]
        agent_image = "registry.invalid/agent:new"
        deployment_json = {
            "metadata": {
                "uid": "deployment-uid",
                "annotations": {"deployment.kubernetes.io/revision": "2"},
            },
            "spec": {
                "selector": {"matchLabels": {"app": "direct-spin-gate"}},
                "template": {"spec": {"containers": [{
                    "name": "direct-spin-gate",
                    "image": agent_image,
                }]}},
            },
        }
        replica_sets_json = {"items": [{
            "metadata": {
                "uid": "current-rs-uid",
                "annotations": {"deployment.kubernetes.io/revision": "2"},
                "ownerReferences": [{
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "name": "direct-spin-gate",
                    "uid": "deployment-uid",
                    "controller": True,
                }],
            },
        }]}

        def endpoint(uid: str) -> dict:
            return {
                "conditions": {"ready": True},
                "targetRef": {
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "namespace": "agents",
                    "name": f"direct-spin-gate-{uid}",
                    "uid": uid,
                },
            }

        def pod(uid: str, image: str, current: bool = True) -> dict:
            metadata: dict[str, object] = {
                "uid": uid,
                "name": f"direct-spin-gate-{uid}",
                "namespace": "agents",
            }
            if current:
                metadata["ownerReferences"] = [{
                    "apiVersion": "apps/v1",
                    "kind": "ReplicaSet",
                    "name": "direct-spin-gate-current",
                    "uid": "current-rs-uid",
                    "controller": True,
                }]
            return {
                "metadata": metadata,
                "spec": {"containers": [{"name": "direct-spin-gate", "image": image}]},
                "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]},
            }

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            calls = root / "kubectl.calls"
            health_probe = root / "health-probe-ran"
            kubectl = root / "kubectl"
            kubectl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                printf '%s\\n' "$*" >>"${CALLS_FILE}"
                if [[ "$*" == *"get deployment direct-spin-gate"*"{.metadata.generation}"* ]]; then printf '2'; exit 0; fi
                if [[ "$*" == *"get deployment direct-spin-gate"*"{.spec.template.spec.containers[0].image}"* ]]; then printf '%s' "${AGENT_IMAGE}"; exit 0; fi
                if [[ "$*" == *"get deployment direct-spin-gate -o json"* ]]; then printf '%s' "${MOCK_DEPLOYMENT_JSON}"; exit 0; fi
                if [[ "$*" == *"get endpointslice "*"-o json"* ]]; then printf '%s' "${MOCK_ENDPOINT_SLICES_JSON}"; exit 0; fi
                if [[ "$*" == *"get replicaset "*"-o json"* ]]; then printf '%s' "${MOCK_REPLICA_SETS_JSON}"; exit 0; fi
                if [[ "$*" == *"get pods "*"-o json"* ]]; then printf '%s' "${MOCK_PODS_JSON}"; exit 0; fi
                if [[ "$*" == *"get spinapp direct-spin-gate"*"{.spec.image}"* ]]; then printf '%s' "${AGENT_IMAGE}"; exit 0; fi
                if [[ "${1:-}" == debug || "$*" == *" debug "* ]]; then
                  for argument in "$@"; do
                    if [[ "${argument}" == --container=* ]]; then printf '%s' "${argument#--container=}" >"${PROBE_CONTAINER_FILE}"; fi
                  done
                  : >"${HEALTH_PROBE_MARKER}"
                  exit 0
                fi
                if [[ "$*" == *"get pod "*"-o json"* ]]; then
                  PROBE_CONTAINER="$(cat "${PROBE_CONTAINER_FILE}")" python3 -c 'import json, os; pod=json.loads(os.environ["MOCK_PODS_JSON"])["items"][0]; name=os.environ["PROBE_CONTAINER"]; pod["status"]["conditions"]=[{"type":"Ready","status":"True"}]; pod["spec"]["ephemeralContainers"]=[{"name":name,"image":os.environ["CURL_IMAGE"]}]; pod["status"]["ephemeralContainerStatuses"]=[{"name":name,"state":{"terminated":{"exitCode":0,"startedAt":"2026-10-03T00:00:00Z","finishedAt":"2026-10-03T00:00:01Z"}}}]; print(json.dumps(pod))'
                  exit 0
                fi
                if [[ "$*" == *"logs "* ]]; then printf 'DIRECT_GATE_LOCAL_HTTP_OK\\n'; exit 0; fi
                exit 0
            """), encoding="utf-8")
            kubectl.chmod(0o700)
            script = textwrap.dedent("""\
                set -euo pipefail
                resource_uid() { printf 'direct-gate-uid'; }
                require_retained_runtime_uid() { printf -v "$3" '%s' 'direct-gate-uid'; }
            """) + gate
            common_env = {
                **os.environ,
                "KUBECTL": str(kubectl),
                "NAMESPACE": "agents",
                "AGENT_IMAGE": agent_image,
                "CURL_IMAGE": "registry.invalid/curl:pinned",
                "CALLS_FILE": str(calls),
                "HEALTH_PROBE_MARKER": str(health_probe),
                "PROBE_CONTAINER_FILE": str(root / "probe.container"),
                "DIRECT_GATE_PROBE_TIMEOUT_SECONDS": "1",
                "DIRECT_GATE_PROBE_POLL_SECONDS": "0",
                "previous_direct_gate_uid": "direct-gate-uid",
                "MOCK_DEPLOYMENT_JSON": json.dumps(deployment_json),
                "MOCK_REPLICA_SETS_JSON": json.dumps(replica_sets_json),
            }
            cases = (
                (
                    "legitimate live shape",
                    {"items": [{"metadata": {"labels": {"kubernetes.io/service-name": "direct-spin-gate"}}, "endpoints": [endpoint("current-pod-uid")]}]},
                    {"items": [pod("current-pod-uid", agent_image)]},
                    True,
                    "",
                ),
                (
                    "stale target",
                    {"items": [{"endpoints": [endpoint("old-pod-uid")]}]},
                    {"items": [pod("current-pod-uid", agent_image), pod("old-pod-uid", "registry.invalid/agent:old", current=False)]},
                    False,
                    "is not owned by the current Deployment revision",
                ),
                (
                    "extra ready target",
                    {"items": [{"endpoints": [endpoint("current-pod-uid"), endpoint("extra-pod-uid")]}]},
                    {"items": [pod("current-pod-uid", agent_image), pod("extra-pod-uid", agent_image)]},
                    False,
                    "exactly one ready EndpointSlice target; found 2",
                ),
                (
                    "wrong target image",
                    {"items": [{"endpoints": [endpoint("current-pod-uid")]}]},
                    {"items": [pod("current-pod-uid", "registry.invalid/agent:old")]},
                    False,
                    "expected exactly 'registry.invalid/agent:new'",
                ),
            )
            for name, endpoint_slices, pods, succeeds, expected_error in cases:
                with self.subTest(name=name):
                    calls.write_text("", encoding="utf-8")
                    health_probe.unlink(missing_ok=True)
                    result = subprocess.run(
                        ["bash", "-c", script],
                        env={
                            **common_env,
                            "MOCK_ENDPOINT_SLICES_JSON": json.dumps(endpoint_slices),
                            "MOCK_PODS_JSON": json.dumps(pods),
                        },
                        text=True,
                        capture_output=True,
                    )
                    if succeeds:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertTrue(health_probe.exists(), "legitimate backing Pod must reach the health probe")
                        self.assertGreaterEqual(
                            result.stdout.count("Verified direct gate ready EndpointSlice target Pod UID"),
                            2,
                            "backing Pod must be verified before and after the health probe",
                        )
                    else:
                        self.assertNotEqual(result.returncode, 0, f"{name} must stop the direct gate")
                        self.assertIn(expected_error, result.stderr)
                        self.assertFalse(health_probe.exists(), f"{name} must fail before the health probe")

    def test_control_plane_dockerfile_uses_pinned_multiarch_bases_and_copies_shared_protocol(self):
        dockerfile = (ROOT / "crates" / "control-plane" / "Dockerfile").read_text(
            encoding="utf-8"
        )
        self.assertIn(
            "FROM rust:1.89-bookworm@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff AS builder",
            dockerfile,
        )
        self.assertIn(
            "FROM debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251",
            dockerfile,
        )
        self.assertIn("COPY crates/protocol/Cargo.toml", dockerfile)
        self.assertIn("COPY crates/protocol/src", dockerfile)
        self.assertIn("COPY crates/agent/Cargo.toml", dockerfile)
        self.assertIn("COPY crates/agent/src", dockerfile)

    def test_build_script_captures_image_digests(self):
        build = self.read_script("build-push.sh")
        self.assertIn("spin --version", build)
        self.assertIn("4.1.0", build)
        self.assertIn("az acr repository show", build)
        self.assertIn('${ACR_LOGIN_SERVER}/${CONTROLLER_REPOSITORY}:${IMAGE_TAG}@${CONTROLLER_DIGEST}', build)
        self.assertIn('${ACR_LOGIN_SERVER}/${AGENT_REPOSITORY}:${IMAGE_TAG}@${AGENT_DIGEST}', build)

    def test_deploy_secret_minimum_is_measured_in_bytes(self):
        with tempfile.TemporaryDirectory() as temp:
            base_env = {
                **os.environ,
                "ROOT_DIR": temp,
                "TASK_TOKEN_SECRET": "t" * 32,
            }
            too_short = subprocess.run(
                [str(SCRIPTS / "deploy-poc.sh")],
                env={**base_env, "POSTGRES_PASSWORD": "p" * 31},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(too_short.returncode, 0)
            self.assertIn("POSTGRES_PASSWORD must contain at least 32 bytes", too_short.stderr)
            multibyte = subprocess.run(
                [str(SCRIPTS / "deploy-poc.sh")],
                env={**base_env, "POSTGRES_PASSWORD": "é" * 16},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(multibyte.returncode, 0)
            self.assertIn("image digest file not found", multibyte.stderr)
            self.assertNotIn("must contain at least", multibyte.stderr)

    def test_deploy_only_sources_current_user_protected_local_secret_file(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            artifacts = root / ".artifacts"
            artifacts.mkdir()
            secrets = artifacts / "deployment-secrets.env"
            secrets.write_text(
                f"POSTGRES_PASSWORD={'p' * 32}\nTASK_TOKEN_SECRET={'t' * 32}\n",
                encoding="utf-8",
            )
            secrets.chmod(0o600)
            protected = subprocess.run(
                [str(SCRIPTS / "deploy-poc.sh")],
                env={**os.environ, "ROOT_DIR": temp, "POSTGRES_PASSWORD": "", "TASK_TOKEN_SECRET": ""},
                text=True,
                capture_output=True,
            )
            self.assertIn("image digest file not found", protected.stderr)
            secrets.chmod(0o644)
            exposed = subprocess.run(
                [str(SCRIPTS / "deploy-poc.sh")],
                env={**os.environ, "ROOT_DIR": temp, "POSTGRES_PASSWORD": "", "TASK_TOKEN_SECRET": ""},
                text=True,
                capture_output=True,
            )
            self.assertIn("inaccessible to group/other", exposed.stderr)

    def test_runtime_retention_gate_rejects_named_spinapp_deletion_mutation(self):
        checker = SCRIPTS / "check-runtime-retention.py"
        self.assertTrue(checker.is_file(), "named runtime-retention checker is required")
        clean = subprocess.run(
            [str(checker), str(SCRIPTS / "deploy-poc.sh")],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertIn("PG-only delegated children", clean.stdout)
        self.assertIn("late AgentTask admission", clean.stdout)

        with tempfile.TemporaryDirectory() as temp:
            mutated = Path(temp) / "deploy-poc.sh"
            shutil.copy2(SCRIPTS / "deploy-poc.sh", mutated)
            mutated.write_text(
                mutated.read_text(encoding="utf-8")
                + '\nretire_runtime() { "${KUBECTL}" -n "${NAMESPACE}" delete "spinapp/$1"; }\n'
                + 'retire_runtime "${previous_coordinator_runtime_service}"\n',
                encoding="utf-8",
            )
            rejected = subprocess.run(
                [str(checker), str(mutated)], text=True, capture_output=True
            )
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn("unapproved kubectl delete statement", rejected.stderr)

    def test_runtime_retention_gate_rejects_helper_and_variable_split_spinapp_deletions(self):
        checker = SCRIPTS / "check-runtime-retention.py"
        mutations = {
            "variable split": (
                'kind=spinapp\n'
                '"${KUBECTL}" -n "${NAMESPACE}" delete "${kind}/${service}"\n'
            ),
            "helper split": (
                'delete_resource() { "${KUBECTL}" -n "${NAMESPACE}" delete "$1"; }\n'
                'delete_resource "spinapp/${service}"\n'
            ),
            "quoted double verb": '"${KUBECTL}" -n "${NAMESPACE}" "delete" "spinapp/${service}"\n',
            "quoted single verb": "kubectl 'delete' 'spinapp/example'\n",
            "variable verb": 'verb=delete; "${KUBECTL}" -n "${NAMESPACE}" "$verb" "spinapp/${service}"\n',
            "external verb": '"${KUBECTL}" -n "${NAMESPACE}" "${ACTION}" "spinapp/${service}"\n',
        }
        with tempfile.TemporaryDirectory() as temp:
            for name, mutation in mutations.items():
                with self.subTest(mutation=name):
                    mutated = Path(temp) / f"{name.replace(' ', '-')}.sh"
                    shutil.copy2(SCRIPTS / "deploy-poc.sh", mutated)
                    mutated.write_text(
                        mutated.read_text(encoding="utf-8") + "\n" + mutation,
                        encoding="utf-8",
                    )
                    rejected = subprocess.run(
                        [str(checker), str(mutated)], text=True, capture_output=True
                    )
                    self.assertNotEqual(rejected.returncode, 0)
                    self.assertIn("unapproved kubectl delete statement", rejected.stderr)

    def test_conformance_targets_runtime_created_agents_and_no_provider_secret(self):
        text = self.read_script("conformance.sh")
        for proof in (
            "coordinator", "researcher", "original_pod_uid", "replacement_pod_uid",
            "model.invoke", "direct egress", "@sha256:", "task_id", "attempt",
            "postgres", "pvc_uid", "EXPECTED_COORDINATOR_RUNTIME_REVISION",
            "runtimeRevision", "runtimeServiceName",
        ):
            self.assertIn(proof, text)
        self.assertNotRegex(text, r"provider_secret|PROVIDER_SECRET|base64\.b64decode")
        self.assertNotIn("wasmagenthq-agent", text)

    def test_conformance_uses_existing_agent_pod_for_egress_without_new_pod_slot(self):
        conformance = self.read_script("conformance.sh")
        self.assertIn('/direct-egress-conformance.sh', conformance)
        self.assertNotIn('run conformance-direct-egress', conformance)
        self.assertNotIn('delete pod conformance-direct-egress', conformance)
        gate = self.read_script("direct-egress-conformance.sh")
        self.assertIn('debug -n "${NAMESPACE}" "${target_pod}"', gate)
        self.assertIn('get networkpolicies', gate)

    def test_conformance_fails_when_observed_agent_digest_is_stale(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            kubectl = root / "kubectl"
            kubectl.write_text(textwrap.dedent("""\
                #!/usr/bin/env bash
                if [[ "$*" == *"-o yaml"* ]]; then printf '%s\\n' 'apiVersion: v1'; exit 0; fi
                if [[ "$*" == *"{.spec.image}"* ]]; then
                  printf '%s' 'registry.invalid/agent@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
                  exit 0
                fi
                exit 0
            """), encoding="utf-8")
            kubectl.chmod(0o755)
            expected_agent = "registry.invalid/agent@sha256:" + "a" * 64
            expected_controller = "registry.invalid/controller@sha256:" + "c" * 64
            result = subprocess.run(
                [str(SCRIPTS / "conformance.sh")],
                env={
                    **os.environ,
                    "KUBECTL": str(kubectl),
                    "ARTIFACT_DIR": str(root / "results"),
                    "EXPECTED_AGENT_IMAGE": expected_agent,
                    "EXPECTED_CONTROLLER_IMAGE": expected_controller,
                    "EXPECTED_DIRECT_GATE_UID": "direct-uid",
                    "EXPECTED_COORDINATOR_WASMAGENT_UID": "coordinator-agent-uid",
                    "EXPECTED_RESEARCHER_WASMAGENT_UID": "researcher-agent-uid",
                    "EXPECTED_COORDINATOR_SPINAPP_UID": "coordinator-spin-uid",
                    "EXPECTED_RESEARCHER_SPINAPP_UID": "researcher-spin-uid",
                    "EXPECTED_COORDINATOR_RUNTIME_SERVICE": "wa-coordinator-runtime",
                    "EXPECTED_RESEARCHER_RUNTIME_SERVICE": "wa-researcher-runtime",
                    "EXPECTED_COORDINATOR_RUNTIME_REVISION": "a" * 64,
                    "EXPECTED_RESEARCHER_RUNTIME_REVISION": "b" * 64,
                    "EXPECTED_TASK_UID": "task-uid",
                },
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not match expected agent image", result.stderr)

    def test_provision_exports_invariant_globalization_for_all_azure_commands(self):
        provision = self.read_script("provision-infra.sh")
        export = provision.index("export DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1")
        self.assertLess(export, provision.index("az bicep build"))
        self.assertLess(export, provision.index("az deployment group create"))

    def test_provision_bicep_build_writes_outside_repository(self):
        provision = self.read_script("provision-infra.sh")
        self.assertIn('--outfile "${TMPDIR:-/tmp}/wasmagenthq-main.json"', provision)

    def test_provision_uses_protected_local_ssh_key_fallback(self):
        provision = self.read_script("provision-infra.sh")
        self.assertIn("/opt/data/home/.ssh/wasmagenthq-poc.pub", provision)
        self.assertRegex(provision, r"if \[\[ -z \"\$\{AKS_SSH_PUBLIC_KEY:-\}\" \]\]")
        self.assertIn("kubernetesVersion", provision)

    def test_live_aks_runtime_recreation_scenario_is_executable_and_focused(self):
        scripts = {path.name: path for path in SCRIPTS.glob("*.sh")}
        self.assertIn("aks-runtime-recreation.sh", scripts)
        scenario = scripts["aks-runtime-recreation.sh"].read_text(encoding="utf-8")
        for proof in (
            "CONFIRM_LIVE_AKS",
            "AGENT_IMAGE_A",
            "AGENT_IMAGE_B",
            "scale deployment",
            "--replicas=0",
            "delete wasmagent/coordinator",
            "runtimeRevision",
            "runtimeServiceName",
            "parent_child_links",
            "runtime_service_name",
            "old task dispatched outside revision A",
            "new task did not dispatch to revision B",
        ):
            self.assertIn(proof, scenario)
        self.assertNotRegex(scenario, r"\baz\s+(aks|account|login|group|deployment)\b")
        self.assertTrue(os.access(scripts["aks-runtime-recreation.sh"], os.X_OK))

    def test_live_recreation_waits_for_controller_pod_deletion_before_old_task(self):
        scenario = self.read_script("aks-runtime-recreation.sh")
        pause = scenario.index('scale deployment "${CONTROLLER_DEPLOYMENT}" --replicas=0')
        drain_command = 'wait --for=delete pod -l "app.kubernetes.io/component=control-plane,app.kubernetes.io/instance=${RELEASE_NAME}" --timeout=180s'
        self.assertIn(drain_command, scenario)
        drain = scenario.index(drain_command)
        old_task = scenario.index('apply_task issue3-old-a')
        self.assertLess(pause, drain)
        self.assertLess(drain, old_task)

    def test_live_recreation_parser_reads_nested_dispatch_fields_from_all_pods(self):
        scenario = self.read_script("aks-runtime-recreation.sh")
        parser = re.search(
            r"python3 - \"\$\{ARTIFACT_DIR\}/controller\.jsonl\"[^\n]*<<'PY'\n(.*?)\nPY",
            scenario,
            re.DOTALL,
        )
        self.assertIsNotNone(parser, "live proof must run its dispatch parser")
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / "controller.jsonl"
            def dispatch(task, attempt, revision, service):
                return json.dumps({"timestamp": "2026-09-30T12:00:00Z", "level": "INFO", "fields": {
                    "message": "dispatching agent task", "task_id": task, "attempt": attempt,
                    "runtime_revision": revision, "runtime_service_name": service,
                }})
            args = ["python3", "-c", parser.group(1), str(log), "old", "a" * 64,
                    "wa-old", "b" * 64, "wa-new", "new"]
            env = {**os.environ, "EXPECTED_DISPATCH_ATTEMPTS": json.dumps({
                "old": [1], "new": [1], "child": [1], "child_id": "child",
                "child_revision": "c" * 64, "child_service": "wa-child",
            })}
            log.write_text("\n".join([dispatch("old", 1, "a" * 64, "wa-old"),
                                      dispatch("new", 1, "b" * 64, "wa-new"),
                                      dispatch("child", 1, "c" * 64, "wa-child")]) + "\n")
            valid = subprocess.run(args, env=env, capture_output=True, text=True)
            self.assertEqual(valid.returncode, 0, valid.stderr)
            log.write_text("\n".join([dispatch("old", 1, "b" * 64, "wa-new"),
                                      dispatch("new", 1, "b" * 64, "wa-new"),
                                      dispatch("child", 1, "c" * 64, "wa-child")]) + "\n")
            invalid = subprocess.run(args, env=env, capture_output=True, text=True)
            self.assertNotEqual(invalid.returncode, 0)
            self.assertIn("old task dispatched outside revision A", invalid.stderr)
            log.write_text("\n".join([dispatch("old", 1, "a" * 64, "wa-old"),
                                      dispatch("new", 1, "b" * 64, "wa-new"),
                                      dispatch("child", 1, "b" * 64, "wa-new")]) + "\n")
            wrong_child = subprocess.run(args, env=env, capture_output=True, text=True)
            self.assertNotEqual(wrong_child.returncode, 0)
            self.assertIn("delegated child dispatched outside its snapshotted revision", wrong_child.stderr)
        self.assertNotIn("--all-pods", scenario)
        self.assertIn("get pods -l", scenario)
        self.assertIn('logs "pod/${controller_pod}" --prefix=false', scenario)

    def test_live_recreation_rejects_missing_dispatch_attempt_evidence(self):
        scenario = self.read_script("aks-runtime-recreation.sh")
        parser = re.search(
            r"python3 - \"\$\{ARTIFACT_DIR\}/controller\.jsonl\"[^\n]*<<'PY'\n(.*?)\nPY",
            scenario,
            re.DOTALL,
        )
        self.assertIsNotNone(parser)
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / "controller.jsonl"
            def record(task, attempt, revision, service):
                return json.dumps({"fields": {"message": "dispatching agent task",
                    "task_id": task, "attempt": attempt,
                    "runtime_revision": revision, "runtime_service_name": service}})
            log.write_text("\n".join([
                record("old", 2, "a" * 64, "wa-old"),
                record("new", 1, "b" * 64, "wa-new"),
                record("child", 1, "c" * 64, "wa-child"),
            ]) + "\n")
            args = ["python3", "-c", parser.group(1), str(log), "old", "a" * 64,
                    "wa-old", "b" * 64, "wa-new", "new"]
            env = {**os.environ, "EXPECTED_DISPATCH_ATTEMPTS": json.dumps({
                "old": [1, 2], "new": [1], "child": [1],
                "child_id": "child", "child_revision": "c" * 64,
                "child_service": "wa-child",
            })}
            missing = subprocess.run(args, env=env, capture_output=True, text=True)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("old task dispatch evidence incomplete", missing.stderr)

    def test_live_recreation_collects_unprefixed_logs_from_every_controller_pod(self):
        scenario = self.read_script("aks-runtime-recreation.sh")
        start = scenario.index('controller_pod_names="$(')
        end = scenario.index('EXPECTED_DISPATCH_ATTEMPTS="${expected_dispatch_attempts}" python3 -', start)
        collection = scenario[start:end]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            kubectl = root / "kubectl"
            calls = root / "calls.txt"
            kubectl.write_text(textwrap.dedent('''\
                #!/usr/bin/env bash
                printf '%s\\n' "$*" >>"${CALLS}"
                if [[ "$*" == *"get pods -l "* ]]; then
                  if [[ "${PARTIAL_FAILURE:-0}" == 1 ]]; then
                    printf 'controller-one\\n'
                    exit 7
                  fi
                  printf 'controller-one\\ncontroller-two\\n'
                elif [[ "$*" == *"logs pod/controller-one"* ]]; then
                  printf '{"fields":{"message":"dispatching agent task","task_id":"old"}}\\n'
                elif [[ "$*" == *"logs pod/controller-two"* ]]; then
                  printf '{"fields":{"message":"dispatching agent task","task_id":"new"}}\\n'
                else
                  exit 2
                fi
            '''), encoding="utf-8")
            kubectl.chmod(0o700)
            env = {**os.environ, "KUBECTL": str(kubectl), "NAMESPACE": "agents",
                   "RELEASE_NAME": "wasmagenthq", "ARTIFACT_DIR": str(root),
                   "resume_time": "2026-09-30T12:00:00Z", "CALLS": str(calls)}
            result = subprocess.run(["bash", "-c", "set -euo pipefail\nfail() { printf '%s\\n' \"$*\" >&2; exit 1; }\n" + collection],
                                    env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            rows = [json.loads(line) for line in (root / "controller.jsonl").read_text().splitlines()]
            self.assertEqual([row["fields"]["task_id"] for row in rows], ["old", "new"])
            log_calls = [line for line in calls.read_text().splitlines() if " logs " in line]
            self.assertEqual(len(log_calls), 2)
            self.assertTrue(all("--prefix=false" in line and "--all-pods" not in line for line in log_calls))
            partial = subprocess.run(
                ["bash", "-c", "set -euo pipefail\nfail() { printf '%s\\n' \"$*\" >&2; exit 1; }\n" + collection],
                env={**env, "PARTIAL_FAILURE": "1"}, capture_output=True, text=True,
            )
            self.assertNotEqual(partial.returncode, 0, "a partial pod list must not be accepted")
            self.assertIn("could not list controller pods", partial.stderr)

    def test_image_pin_operations_cover_query_update_architecture_render_deploy_and_readback(self):
        operations = (ROOT / "infra" / "OPERATIONS.md").read_text(encoding="utf-8")
        for requirement in (
            "Image digest update and verification",
            "Docker-Content-Digest",
            "application/vnd.oci.image.index.v1+json",
            "linux/amd64",
            "scripts/check-image-pins.py",
            "scripts/bootstrap-spinkube.sh --render",
            "pin-cert-manager-images.py",
            "helm lint charts/wasmagenthq",
            "helm template",
            "kubectl get deployment",
            "kubectl get jobs",
            "kubectl get spinapps",
            "containerStatuses[].imageID",
            "top-level multi-architecture index digest",
            "Retain referenced revision SpinApps",
        ):
            self.assertIn(requirement, operations)

    def test_runtime_revision_gc_safety_boundary_is_explicit(self):
        operations = (ROOT / "infra" / "OPERATIONS.md").read_text(encoding="utf-8")
        for requirement in (
            "Runtime revision GC safety boundary",
            "no bounded runtime GC is claimed",
            "AgentTask creation",
            "shared transaction",
            "admission",
            "Legacy AgentTask transition",
            "durable journal snapshot",
            "RuntimeBindingRequired",
        ):
            self.assertIn(requirement, operations)

    def test_removed_integration_identifiers_are_absent(self):
        forbidden = tuple("".join(parts) for parts in (
            ("wasm", "pilotrequests"), ("owned", "-call-summary"),
            ("owned", "_call_summary"), ("owned", "callsummary"),
            ("saved", "-form-v1"), ("saved", "_form"), ("saved", "formbridge"),
            ("synthetic", "_summary"), ("synthetic", "-summary"),
            ("synthetic", "summary"), ("browser", "_bridge"),
            ("browser", "-bridge"), ("browser", "bridge"),
            ("aif", "-callagent-voice"), ("aks", "-shared-platform"),
            ("aks", "-wasm-prod"),
        ))
        matches = []
        for directory in ("crates", "charts", "scripts", "docs"):
            root_dir = ROOT / directory
            self.assertTrue(root_dir.is_dir(), f"missing directory: {directory}")
            scanned = 0
            for path in root_dir.rglob("*"):
                if "__pycache__" in path.parts or path.suffix == ".pyc":
                    continue
                if path.is_file() and not path.is_symlink():
                    scanned += 1
                    content = path.read_bytes().lower()
                    relative = str(path.relative_to(ROOT)).lower()
                    for term in forbidden:
                        if term.encode() in content or term in relative:
                            matches.append((relative, term))
            self.assertGreater(scanned, 0, f"no files scanned under {directory}")
        self.assertEqual(matches, [])

    def test_all_shell_scripts_parse(self):
        for path in sorted(SCRIPTS.glob("*.sh")):
            result = subprocess.run(["bash", "-n", str(path)], text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, f"{path}: {result.stderr}")


class DeployBehaviorTests(unittest.TestCase):
    """Run the real deploy entrypoint against a fail-closed, offline cluster."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "scripts").mkdir()
        self.calls = self.root / "calls.jsonl"
        self.image = "registry.invalid/agent@sha256:" + "b" * 64
        self.controller = "registry.invalid/controller@sha256:" + "a" * 64
        self.postgres = "registry.invalid/postgres@sha256:" + "c" * 64
        self.curl = "registry.invalid/curl@sha256:" + "d" * 64
        (self.root / "images.env").write_text(
            f"ACR_NAME=registry\nACR_LOGIN_SERVER=registry.invalid\n"
            f"CONTROLLER_IMAGE={self.controller}\nAGENT_IMAGE={self.image}\n",
            encoding="utf-8",
        )
        double = textwrap.dedent("""\
            #!/usr/bin/env python3
            import json, os, pathlib, sys
            from urllib.parse import urlparse, unquote

            root = pathlib.Path(os.environ["MOCK_ROOT"])
            tool = pathlib.Path(sys.argv[0]).name
            args = sys.argv[1:]
            def record(event, **details):
                with (root / "calls.jsonl").open("a", encoding="utf-8") as output:
                    output.write(json.dumps({"event": event, **details}) + "\\n")
            def fail():
                record("unexpected", tool=tool, args=args)
                print("unexpected command: " + tool + " " + repr(args), file=sys.stderr)
                sys.exit(91)
            def output(value):
                print(value, end="")

            if tool == "sync-chart-crds.sh":
                if args: fail()
                record("sync")
                sys.exit()
            if tool == "direct-gate-network-proof.py":
                if args: fail()
                record("network-proof", source=os.environ["EXPECTED_SOURCE_APP"],
                       image=os.environ["EXPECTED_AGENT_IMAGE"], curl=os.environ["CURL_IMAGE"])
                sys.exit()
            if tool == "az":
                if args[:4] != ["acr", "credential", "show", "--name"]: fail()
                record("acr")
                output('{"username":"fixture","password":"fixture"}')
                sys.exit()
            if tool == "helm":
                values_file = root / "helm-values.json"
                if args == ["list", "--help"]:
                    output("      --all  show all releases\\n")
                elif args == ["list", "--namespace", "agents", "--all", "--filter",
                              "^wasmagenthq$", "--output", "json"] or args == [
                              "list", "--namespace", "agents", "--filter",
                              "^wasmagenthq$", "--output", "json"]:
                    record("helm-list")
                    output('[{"name":"wasmagenthq"}]' if values_file.exists() else "[]")
                elif args == ["get", "values", "wasmagenthq", "--namespace", "agents", "--output", "json"]:
                    record("helm-values")
                    if not values_file.exists(): fail()
                    output(values_file.read_text())
                elif args[:2] == ["upgrade", "--install"]:
                    record("helm", args=args)
                    values = json.loads(values_file.read_text()) if values_file.exists() else {}
                    for i, arg in enumerate(args[:-1]):
                        if arg not in ("--set", "--set-string", "--set-json"): continue
                        key, value = args[i + 1].split("=", 1)
                        if "[" in key: continue
                        target = values
                        parts = key.split(".")
                        for part in parts[:-1]: target = target.setdefault(part, {})
                        if arg == "--set-json": value = json.loads(value)
                        elif arg == "--set" and value in ("true", "false"): value = value == "true"
                        target[parts[-1]] = value
                    values_file.write_text(json.dumps(values))
                    name = values.get("postgresql", {}).get("nameOverride") or "wasmagenthq-wasmagenthq-postgresql"
                    (root / "statefulsets.json").write_text(json.dumps([name]))
                else: fail()
                sys.exit()
            if tool != "kubectl": fail()
            if args[:2] == ["-n", "agents"]:
                args = args[2:]
            if args[:3] == ["config", "view", "--minify"]:
                record("config")
                output("https://127.0.0.1:443")
            elif args[:2] == ["create", "namespace"]:
                record("namespace-create")
                output("kind: Namespace\\n")
            elif args[:3] == ["create", "secret", "docker-registry"]:
                record("pull-secret-create")
                output("kind: Secret\\nmetadata:\\n  name: acr-pull\\n")
            elif args[:3] == ["create", "secret", "generic"]:
                database_url = next(arg.split("=", 2)[2] for arg in args
                                    if arg.startswith("--from-literal=database-url="))
                parsed = urlparse(database_url)
                keys = [arg.split("=", 2)[1] for arg in args if arg.startswith("--from-literal=")]
                record("database-secret-create", host=parsed.hostname, keys=keys,
                       password_matches=unquote(parsed.password or "") == os.environ["POSTGRES_PASSWORD"],
                       user_matches=unquote(parsed.username or "") == os.environ.get("POSTGRES_USERNAME", "wasmagenthq"))
                output("kind: Secret\\nmetadata:\\n  name: wasmagenthq-secrets\\n")
            elif args == ["apply", "-f", "-"]:
                manifest = sys.stdin.read()
                record("apply", manifest=manifest)
                if "kind: WasmAgent" in manifest:
                    (root / "agents-created").touch()
                if "kind: AgentTask" in manifest:
                    (root / "task-created").touch()
            elif args[:2] == ["apply", "-f"] and args[2].endswith("/config/crd"):
                record("crds")
            elif args[:2] == ["get", "secret"] and args[2:] in (["acr-pull"], ["private-pull"]):
                record("pull-secret-read", name=args[2])
            elif args[:2] == ["delete", "serviceaccount/direct-spin-gate"]:
                record("direct-serviceaccount-delete")
            elif args and args[0] == "delete" and args[1] in (
                "agenttask/poc-deployment-gate", "wasmagent/coordinator", "wasmagent/researcher"
            ):
                record("delete", resource=args[1])
            elif args and args[0] == "wait":
                resources = ("spinapp/direct-spin-gate", "deployment/direct-spin-gate",
                             "certificate/wasmagenthq-wasmagenthq-admission",
                             "wasmagent/coordinator", "wasmagent/researcher",
                             "agenttask/poc-deployment-gate", "pod")
                if not any(resource in args for resource in resources): fail()
                record("wait", args=args[1:])
                if ("--for=jsonpath={.status.phase}=Completed" in args
                        and "agenttask/poc-deployment-gate" in args):
                    if not (root / "task-created").exists(): fail()
                    record("task-completion-wait")
                failure = os.environ.get("MOCK_GATE_FAILURE", "")
                if "deployment/direct-spin-gate" in args and (
                    (failure == "stale-image" and "spec.template.spec.containers[0].image" in " ".join(args))
                    or (failure == "stale-generation" and "status.observedGeneration" in " ".join(args))):
                    sys.exit(42)
            elif args[:3] == ["rollout", "status", "deployment/direct-spin-gate"]:
                record("rollout")
                if os.environ.get("MOCK_GATE_FAILURE") == "incomplete-rollout": sys.exit(42)
            elif args[:2] == ["get", "mutatingwebhookconfiguration"]:
                record("webhook")
                output("ca-bundle")
            elif args[:2] == ["get", "deployment"] and args[2] == "direct-spin-gate":
                record("direct-deployment", args=args[3:])
                if args[-1] == "json":
                    output(json.dumps({"metadata": {"uid": "deployment-uid",
                        "annotations": {"deployment.kubernetes.io/revision": "2"}}}))
                elif "metadata.generation" in args[-1]:
                    output("2")
                elif "containers[0].image" in args[-1]:
                    output(os.environ["MOCK_AGENT"])
                else: fail()
            elif args[:2] == ["get", "deployment"] and args[2] == "wasmagenthq-wasmagenthq-controller":
                record("controller-image")
                output("registry.invalid/controller:old" if os.environ.get("MOCK_BAD_READBACK") == "controller"
                       else os.environ["MOCK_CONTROLLER"])
            elif args == ["get", "statefulsets", "-o", "json"]:
                record("statefulset-list")
                stored = root / "statefulsets.json"
                names = json.loads(os.environ.get("MOCK_STATEFULSETS",
                    stored.read_text() if stored.exists() else "[]"))
                items = []
                for entry in names:
                    if isinstance(entry, dict):
                        items.append(entry)
                    else:
                        is_default = entry == "wasmagenthq-wasmagenthq-postgresql"
                        items.append({"metadata": {"name": entry, "labels": {
                            "app.kubernetes.io/component": "postgresql",
                            "app.kubernetes.io/instance": "wasmagenthq"}},
                            "spec": {"selector": {"matchLabels": {
                                "app.kubernetes.io/name": "wasmagenthq" if is_default else entry[:63].removesuffix("-"),
                                "app.kubernetes.io/instance": "wasmagenthq",
                                "app.kubernetes.io/component": "postgresql"}},
                            "volumeClaimTemplates": [{"metadata": {"name": "data",
                                **({} if is_default else {"labels": {"app.kubernetes.io/component": "postgresql"}})}}],
                            "template": {"spec": {"containers": [{
                                "name": "postgresql", "image": os.environ["MOCK_POSTGRES"]}]}}}})
                output(json.dumps({"items": items}))
            elif args[:2] == ["get", "statefulset"] and len(args) >= 3:
                record("statefulset-read", args=args[2:])
                output("registry.invalid/postgres:old" if os.environ.get("MOCK_BAD_READBACK") == "postgres"
                       else os.environ["MOCK_POSTGRES"])
            elif args[:2] == ["get", "endpointslice"]:
                record("endpoint-snapshot")
                endpoint = {"conditions": {"ready": True},
                    "targetRef": {"kind": "Pod", "namespace": "agents", "name": "direct-pod",
                                  "uid": "pod-uid"}}
                if os.environ.get("MOCK_GATE_FAILURE") == "extra-target":
                    output(json.dumps({"items": [{"endpoints": [endpoint, endpoint]}]}))
                else:
                    output(json.dumps({"items": [{"endpoints": [endpoint]}]}))
            elif args[:2] == ["get", "replicaset"]:
                record("replicaset-snapshot")
                output(json.dumps({"items": [{"metadata": {"uid": "rs-uid",
                    "annotations": {"deployment.kubernetes.io/revision": "2"},
                    "ownerReferences": [{"kind": "Deployment", "uid": "deployment-uid"}]}}]}))
            elif args[:2] == ["get", "pods"] or args[:3] == ["get", "pod", "direct-pod"]:
                record("pod-snapshot")
                pod = {"metadata": {"name": "direct-pod", "namespace": "agents", "uid": "pod-uid",
                           "ownerReferences": [{"kind": "ReplicaSet", "uid": "rs-uid"}]},
                       "spec": {"containers": [{"image": os.environ["MOCK_AGENT"]}]},
                       "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}}
                if os.environ.get("MOCK_GATE_FAILURE") == "stale-target":
                    pod["metadata"]["ownerReferences"][0]["uid"] = "old-rs"
                if os.environ.get("MOCK_GATE_FAILURE") == "wrong-image":
                    pod["spec"]["containers"][0]["image"] = "registry.invalid/old:latest"
                if args[1] == "pod":
                    name = (root / "probe-name").read_text()
                    probe_image = ("registry.invalid/curl:latest"
                                   if os.environ.get("MOCK_GATE_FAILURE") == "wrong-probe-image"
                                   else os.environ["CURL_IMAGE"])
                    pod["spec"]["ephemeralContainers"] = [{"name": name, "image": probe_image}]
                    pod["status"]["ephemeralContainerStatuses"] = [{"name": name, "state": {
                        "terminated": {"exitCode": 1 if os.environ.get("MOCK_GATE_FAILURE") == "probe-failed" else 0,
                                       "startedAt": "2026-01-01T00:00:00Z",
                                       "finishedAt": "2026-01-01T00:00:01Z"}}}]
                    output(json.dumps(pod))
                else:
                    output(json.dumps({"items": [pod]}))
            elif args[:3] == ["debug", "-n", "agents"] and args[3] == "direct-pod":
                name = next(arg.split("=", 1)[1] for arg in args if arg.startswith("--container="))
                (root / "probe-name").write_text(name)
                record("local-probe", args=args)
            elif args[:2] == ["logs", "direct-pod"]:
                record("local-probe-logs")
                output("wrong marker\\n" if os.environ.get("MOCK_GATE_FAILURE") == "wrong-probe-marker"
                       else "DIRECT_GATE_LOCAL_HTTP_OK\\n")
            elif args[:2] == ["get", "spinapp"] and args[2] == "direct-spin-gate":
                record("direct-spinapp")
                if "spec.image" in args[-1]: output(os.environ["MOCK_AGENT"])
                else: fail()
            elif args[:2] == ["get", "wasmagent"] and args[2] in ("coordinator", "researcher"):
                record("agent-status", agent=args[2])
                if (root / "agents-created").exists():
                    if "runtimeServiceName" in args[-1]: output(args[2] + "-runtime")
                    elif "runtimeRevision" in args[-1]: output("a" * 64)
                    else: fail()
            elif args and args[0] == "get" and len(args) >= 2 and "/" in args[1]:
                resource = args[1]
                if resource not in ("spinapp/direct-spin-gate", "wasmagent/coordinator",
                                    "wasmagent/researcher", "agenttask/poc-deployment-gate",
                                    "spinapp/coordinator-runtime", "spinapp/researcher-runtime"):
                    fail()
                record("uid", resource=resource)
                if resource == "spinapp/direct-spin-gate": output("direct-uid")
                elif resource.startswith("wasmagent/") and (root / "agents-created").exists():
                    output("new-" + resource)
                elif resource.startswith("spinapp/"): output("uid-" + resource)
                elif resource.startswith("agenttask/") and (root / "task-created").exists():
                    output("new-task")
            elif args[:2] == ["get", "spinapp"] and args[2] in ("coordinator-runtime", "researcher-runtime"):
                agent = args[2].split("-")[0]
                record("runtime", agent=agent)
                if len(args) == 3: pass
                elif "spec.image" in args[-1]:
                    output("registry.invalid/agent:old" if os.environ.get("MOCK_BAD_READBACK") == "agent"
                           else os.environ["MOCK_AGENT"])
                elif "logical-agent" in args[-1]: output(agent)
                elif "runtime-revision" in args[-1]: output("a" * 64)
                elif "policy-snapshot" in args[-1]:
                    policy = {"image": os.environ["MOCK_AGENT"], "serviceName": agent,
                              "capabilities": ["task.delegate" if agent == "coordinator" else "model.invoke"],
                              "allowedDelegateAgents": ["researcher"] if agent == "coordinator" else [],
                              "limits": {"maxDurationSeconds": 300 if agent == "coordinator" else 120,
                                         "maxChildTasks": 1 if agent == "coordinator" else 0,
                                         "maxModelTokens": 0 if agent == "coordinator" else 4096}}
                    output(json.dumps(policy))
                else: fail()
            else:
                fail()
        """)
        for path in (
            self.root / "kubectl", self.root / "helm", self.root / "az",
            self.root / "scripts" / "sync-chart-crds.sh",
            self.root / "scripts" / "direct-gate-network-proof.py",
        ):
            path.write_text(double, encoding="utf-8")
            path.chmod(0o755)
        self.env = {
            **os.environ,
            "PATH": f"{self.root}:{os.environ['PATH']}",
            "TMPDIR": str(self.root),
            "MOCK_ROOT": str(self.root),
            "ROOT_DIR": str(self.root),
            "KUBECTL": str(self.root / "kubectl"),
            "HELM": str(self.root / "helm"),
            "IMAGE_ENV": str(self.root / "images.env"),
            "NAMESPACE": "agents",
            "MOCK_AGENT": self.image,
            "MOCK_CONTROLLER": self.controller,
            "MOCK_POSTGRES": self.postgres,
            "POSTGRES_IMAGE": self.postgres,
            "CURL_IMAGE": self.curl,
            "POSTGRES_PASSWORD": "p" * 32,
            "TASK_TOKEN_SECRET": "t" * 32,
            "SKIP_AKS_GET_CREDENTIALS": "true",
            "SKIP_SPINKUBE_BOOTSTRAP": "true",
            "RETIREMENT_KONNECTIVITY_INGRESS": "true",
            "DIRECT_GATE_PROBE_POLL_SECONDS": "0",
        }
        for name in ("AGENT_IMAGE_PULL_SECRET", "RUNTIME_RETIREMENT_ENABLED",
                     "RETIREMENT_API_SERVER_INGRESS_CIDRS", "ALLOW_POSTGRES_STATEFULSET_RENAME",
                     "POSTGRES_RESTORE_RECEIPT",
                     "POSTGRES_NAME_OVERRIDE", "PRIORITY_CLASS_NAME", "KEYLESS_ACR_PULL"):
            self.env.pop(name, None)

    def run_deploy(self, trace=False, **overrides):
        self.calls.unlink(missing_ok=True)
        for marker in ("agents-created", "task-created", "probe-name"):
            (self.root / marker).unlink(missing_ok=True)
        result = subprocess.run(
            (["bash", "-x"] if trace else []) + [str(SCRIPTS / "deploy-poc.sh")], cwd=ROOT,
            env={**self.env, **overrides}, text=True, capture_output=True,
        )
        events = [json.loads(line) for line in self.calls.read_text(encoding="utf-8").splitlines()] if self.calls.exists() else []
        self.assertFalse([event for event in events if event["event"] == "unexpected"],
                         f"{result.stderr}\n{events}")
        return result, events

    def helm_options(self, events):
        helm = next(event["args"] for event in events if event["event"] == "helm")
        explicit = {}
        for index, option in enumerate(helm[:-1]):
            if option in ("--set", "--set-string", "--set-json"):
                key, value = helm[index + 1].split("=", 1)
                explicit[key] = json.loads(value) if option == "--set-json" else value
        return helm, explicit

    def test_chart_order_and_gate_completion_for_default_and_priority(self):
        for priority in ("", "platform-development-standard"):
            with self.subTest(priority=priority):
                result, events = self.run_deploy(PRIORITY_CLASS_NAME=priority)
                self.assertEqual(result.returncode, 0, result.stderr)
                names = [event["event"] for event in events]
                chart = names.index("helm")
                direct = names.index("direct-serviceaccount-delete")
                probe = names.index("local-probe-logs")
                self.assertLess(chart, direct) if priority else self.assertLess(probe, chart)
                self.assertEqual(names.count("helm"), 1)
                self.assertIn("--reset-then-reuse-values", events[chart]["args"])
                self.assertIn("networkPolicy.kubernetesApiCidrs[0]=127.0.0.1/32",
                              events[chart]["args"])
                deleted = [event["resource"] for event in events if event["event"] == "delete"]
                self.assertEqual(deleted, ["agenttask/poc-deployment-gate",
                                           "wasmagent/coordinator", "wasmagent/researcher"])
                self.assertIn("controller-image", names)
                self.assertIn("statefulset-read", names)
                self.assertLess(chart, names.index("network-proof"))
                self.assertLess(names.index("rollout"), names.index("local-probe"))
                snapshots = [i for i, name in enumerate(names) if name == "endpoint-snapshot"]
                self.assertEqual(len(snapshots), 2)
                self.assertLess(snapshots[0], names.index("local-probe"))
                self.assertGreater(snapshots[1], probe)
                direct_manifest = next(event["manifest"] for event in events
                                       if event["event"] == "apply" and "kind: SpinApp" in event["manifest"])
                self.assertIn(f"image: {self.image}", direct_manifest)
                self.assertEqual(direct_manifest.count("httpHeaders: []"), 2)
                self.assertNotIn("kind: Service\n", direct_manifest)
                probe_args = events[names.index("local-probe")]["args"]
                self.assertIn(f"--image={self.curl}", probe_args)
                self.assertIn("http://127.0.0.1:80/healthz", " ".join(probe_args))
                ready = next(i for i, event in enumerate(events) if event["event"] == "wait"
                             and "core.spinkube.dev/app-name=coordinator-runtime" in " ".join(event["args"]))
                self.assertLess(ready, names.index("network-proof"))
                task = next(i for i, event in enumerate(events) if event["event"] == "apply"
                            and "kind: AgentTask" in event["manifest"])
                self.assertLess(names.index("network-proof"), task)
                self.assertEqual(names.count("task-completion-wait"), 1)
                self.assertLess(task, names.index("task-completion-wait"))
                agents = next(event["manifest"] for event in events
                              if event["event"] == "apply" and "kind: WasmAgent" in event["manifest"])
                self.assertEqual(agents.count("kind: WasmAgent"), 2)
                for agent in ("coordinator", "researcher"):
                    self.assertRegex(agents, rf"kind: WasmAgent[\s\S]*?name: {agent}[\s\S]*?serviceName: {agent}")
                self.assertRegex(agents, r"name: coordinator[\s\S]*?capabilities:\s*\n\s*- task\.delegate")
                self.assertRegex(agents, r"name: coordinator[\s\S]*?allowedDelegateAgents:\s*\n\s*- researcher")
                self.assertRegex(agents, r"name: researcher[\s\S]*?capabilities:\s*\n\s*- model\.invoke")
                self.assertGreaterEqual(agents.count("limits:"), 2)
                task_manifest = events[task]["manifest"]
                self.assertRegex(task_manifest, r"agentRef:\s*\n\s*name: coordinator")
                self.assertIn("runtimeRevision: " + "a" * 64, task_manifest)
                self.assertIn("runtimeServiceName: coordinator-runtime", task_manifest)
                proof = events[names.index("network-proof")]
                self.assertEqual((proof["source"], proof["image"], proof["curl"]),
                                 ("coordinator-runtime", self.image, self.curl))
                gate_artifact = (self.root / ".artifacts" / "deployment-gates.env").read_text(encoding="utf-8")
                for evidence in ("EXPECTED_DIRECT_GATE_UID=direct-uid",
                                 "EXPECTED_COORDINATOR_WASMAGENT_UID=new-wasmagent/coordinator",
                                 "EXPECTED_RESEARCHER_WASMAGENT_UID=new-wasmagent/researcher",
                                 "EXPECTED_COORDINATOR_SPINAPP_UID=uid-spinapp/coordinator-runtime",
                                 "EXPECTED_RESEARCHER_SPINAPP_UID=uid-spinapp/researcher-runtime",
                                 "EXPECTED_TASK_UID=new-task"):
                    self.assertIn(evidence, gate_artifact)
                self.assertNotIn("kind: Ingress", "\n".join(
                    event["manifest"] for event in events if event["event"] == "apply"))

    def test_database_secret_contains_exact_keys_and_encoded_credentials(self):
        result, events = self.run_deploy(POSTGRES_USERNAME="fixture@user",
                                         POSTGRES_PASSWORD="p" * 32 + ":/@?")
        self.assertEqual(result.returncode, 0, result.stderr)
        secret = next(event for event in events if event["event"] == "database-secret-create")
        self.assertCountEqual(secret["keys"], ["postgres-password", "database-url", "task-token-secret"])
        self.assertTrue(secret["password_matches"])
        self.assertTrue(secret["user_matches"])
        self.assertEqual(secret["host"], "wasmagenthq-wasmagenthq-postgresql")

    def test_deploy_reuses_protected_secrets_without_trace_or_rotation(self):
        artifacts = self.root / ".artifacts"
        artifacts.mkdir()
        secrets = artifacts / "deployment-secrets.env"
        contents = f"POSTGRES_PASSWORD={'p' * 32}\nTASK_TOKEN_SECRET={'t' * 32}\n"
        secrets.write_text(contents, encoding="utf-8")
        secrets.chmod(0o600)
        result, events = self.run_deploy(trace=True, POSTGRES_PASSWORD="", TASK_TOKEN_SECRET="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("database-secret-create", [event["event"] for event in events])
        self.assertEqual(secrets.read_text(encoding="utf-8"), contents)
        self.assertNotIn("p" * 32, result.stdout + result.stderr)
        self.assertNotIn("t" * 32, result.stdout + result.stderr)

    def test_direct_gate_failures_stop_before_health_probe_and_chart(self):
        for failure in ("stale-image", "stale-generation", "incomplete-rollout",
                        "stale-target", "extra-target", "wrong-image"):
            with self.subTest(failure=failure):
                result, events = self.run_deploy(MOCK_GATE_FAILURE=failure)
                self.assertNotEqual(result.returncode, 0)
                names = [event["event"] for event in events]
                self.assertNotIn("local-probe", names)
                self.assertNotIn("helm", names)

    def test_direct_gate_rejects_bad_probe_readback_before_chart(self):
        for failure in ("wrong-probe-image", "probe-failed", "wrong-probe-marker"):
            with self.subTest(failure=failure):
                result, events = self.run_deploy(MOCK_GATE_FAILURE=failure)
                self.assertNotEqual(result.returncode, 0)
                names = [event["event"] for event in events]
                self.assertIn("local-probe", names)
                self.assertNotIn("helm", names)

    def test_stale_component_readback_prevents_task_submission(self):
        for component in ("controller", "postgres", "agent"):
            with self.subTest(component=component):
                result, events = self.run_deploy(MOCK_BAD_READBACK=component)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("stale", result.stderr)
                self.assertFalse(any(event["event"] == "apply" and "kind: AgentTask" in event["manifest"]
                                     for event in events))

    def test_existing_postgres_rename_is_refused_before_rewriting_secrets(self):
        statefulsets = json.dumps(["wasmagenthq-wasmagenthq-postgresql"])
        rejected, events = self.run_deploy(
            MOCK_STATEFULSETS=statefulsets, POSTGRES_NAME_OVERRIDE="postgresql",
        )
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("refusing to switch StatefulSet/PVC on an existing database", rejected.stderr)
        names = [event["event"] for event in events]
        self.assertIn("statefulset-list", names)
        self.assertNotIn("database-secret-create", names)
        self.assertNotIn("pull-secret-create", names)
        self.assertNotIn("helm", names)

        same_name_drift, events = self.run_deploy(
            MOCK_STATEFULSETS=statefulsets,
            POSTGRES_NAME_OVERRIDE="wasmagenthq-wasmagenthq-postgresql",
        )
        self.assertNotEqual(same_name_drift.returncode, 0)
        self.assertIn("would mutate immutable selector or volumeClaimTemplates", same_name_drift.stderr)
        self.assertNotIn("database-secret-create", [event["event"] for event in events])
        self.assertNotIn("helm", [event["event"] for event in events])

        same, events = self.run_deploy(MOCK_STATEFULSETS=json.dumps(["postgresql"]),
                                       POSTGRES_NAME_OVERRIDE="postgresql")
        self.assertEqual(same.returncode, 0, same.stderr)
        self.assertIn("helm", [event["event"] for event in events])

    def test_upgrade_explicitly_replaces_overrides_in_both_directions(self):
        cases = (
            {"PRIORITY_CLASS_NAME": "platform-development-standard",
             "POSTGRES_NAME_OVERRIDE": "postgresql", "KEYLESS_ACR_PULL": "true"},
            {"PRIORITY_CLASS_NAME": "",
             "POSTGRES_NAME_OVERRIDE": "postgresql", "KEYLESS_ACR_PULL": "false"},
            {"PRIORITY_CLASS_NAME": "platform-development-standard",
             "POSTGRES_NAME_OVERRIDE": "postgresql", "KEYLESS_ACR_PULL": "true"},
        )
        for overrides in cases:
            with self.subTest(overrides=overrides):
                result, events = self.run_deploy(**overrides)
                self.assertEqual(result.returncode, 0, result.stderr)
                helm, explicit = self.helm_options(events)
                self.assertIn("--reset-then-reuse-values", helm)
                self.assertEqual(explicit["postgresql.nameOverride"], overrides["POSTGRES_NAME_OVERRIDE"])
                for key in ("priorityClassName", "postgresql.priorityClassName",
                            "controller.priorityClassName", "agent.priorityClassName"):
                    self.assertEqual(explicit[key], overrides["PRIORITY_CLASS_NAME"])
                self.assertEqual(explicit["imagePullSecrets"],
                                 [] if overrides["KEYLESS_ACR_PULL"] == "true" else [{"name": "acr-pull"}])
                persisted = json.loads((self.root / "helm-values.json").read_text(encoding="utf-8"))
                self.assertEqual(persisted["postgresql"]["nameOverride"], overrides["POSTGRES_NAME_OVERRIDE"])
                self.assertEqual(persisted["priorityClassName"], overrides["PRIORITY_CLASS_NAME"])
                self.assertEqual(persisted["imagePullSecrets"], explicit["imagePullSecrets"])

        rejected, events = self.run_deploy(POSTGRES_NAME_OVERRIDE="")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("refusing to switch StatefulSet/PVC on an existing database", rejected.stderr)
        self.assertNotIn("database-secret-create", [event["event"] for event in events])
        self.assertNotIn("helm", [event["event"] for event in events])

    def test_keyless_discards_stale_agent_pull_secret(self):
        result, events = self.run_deploy(KEYLESS_ACR_PULL="true",
                                         AGENT_IMAGE_PULL_SECRET="stale-secret")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, options = self.helm_options(events)
        self.assertEqual(options["imagePullSecrets"], [])
        manifest = next(event["manifest"] for event in events
                        if event["event"] == "apply" and "kind: SpinApp" in event["manifest"])
        self.assertNotIn("imagePullSecrets:", manifest)
        names = [event["event"] for event in events]
        self.assertNotIn("pull-secret-read", names)
        self.assertNotIn("pull-secret-create", names)
        self.assertNotIn("acr", names)

    def test_explicit_agent_pull_secret_matches_chart_and_direct_gate(self):
        for secret in ("private-pull", "", "acr-pull", "private-pull"):
            with self.subTest(secret=secret):
                result, events = self.run_deploy(AGENT_IMAGE_PULL_SECRET=secret)
                self.assertEqual(result.returncode, 0, result.stderr)
                helm, options = self.helm_options(events)
                self.assertIn("--set-json", helm)
                self.assertIn("imagePullSecrets=" + json.dumps(
                    [{"name": secret}] if secret else [], separators=(",", ":")), helm)
                self.assertEqual(options["imagePullSecrets"], [{"name": secret}] if secret else [])
                manifest = next(event["manifest"] for event in events
                                if event["event"] == "apply" and "kind: SpinApp" in event["manifest"])
                if secret:
                    self.assertRegex(manifest, rf'imagePullSecrets:\n    - name: "?{re.escape(secret)}"?\n')
                    self.assertIn(secret, [event.get("name") for event in events
                                           if event["event"] == "pull-secret-read"])
                else:
                    self.assertNotIn("imagePullSecrets:", manifest)
                self.assertNotIn("acr", [event["event"] for event in events])
                self.assertNotIn("pull-secret-create", [event["event"] for event in events])

    def test_retirement_requires_effective_ingress_and_respects_retained_cidrs(self):
        no_ingress = {"RETIREMENT_KONNECTIVITY_INGRESS": "false"}
        rejected, events = self.run_deploy(RUNTIME_RETIREMENT_ENABLED="true", **no_ingress)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertNotIn("database-secret-create", [event["event"] for event in events])
        self.assertNotIn("helm", [event["event"] for event in events])

        cidrs = ["192.0.2.17/32", "2001:db8::1/128"]
        accepted, events = self.run_deploy(RUNTIME_RETIREMENT_ENABLED="true",
                                           RETIREMENT_API_SERVER_INGRESS_CIDRS=",".join(cidrs),
                                           **no_ingress)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        _, options = self.helm_options(events)
        self.assertIn(options["retirement.enabled"], (True, "true"))

        self.assertEqual(options["retirement.apiServerIngressCidrs"], cidrs)

        retained, events = self.run_deploy(**no_ingress)
        self.assertEqual(retained.returncode, 0, retained.stderr)
        _, options = self.helm_options(events)
        self.assertNotIn("retirement.apiServerIngressCidrs", options)
        values = json.loads((self.root / "helm-values.json").read_text(encoding="utf-8"))
        self.assertEqual(values["retirement"]["apiServerIngressCidrs"], cidrs)
        self.assertTrue(values["retirement"]["enabled"])

        clearing, events = self.run_deploy(RETIREMENT_API_SERVER_INGRESS_CIDRS="", **no_ingress)
        self.assertNotEqual(clearing.returncode, 0)
        self.assertNotIn("database-secret-create", [event["event"] for event in events])
        self.assertNotIn("helm", [event["event"] for event in events])

        disabled, events = self.run_deploy(RUNTIME_RETIREMENT_ENABLED="false",
                                           RETIREMENT_API_SERVER_INGRESS_CIDRS="", **no_ingress)
        self.assertEqual(disabled.returncode, 0, disabled.stderr)
        _, options = self.helm_options(events)
        self.assertIn(options["retirement.enabled"], (False, "false"))
        self.assertEqual(options["retirement.apiServerIngressCidrs"], [])

        rejected, events = self.run_deploy(RUNTIME_RETIREMENT_ENABLED="false",
                                           PRIORITY_CLASS_NAME="platform-development-standard",
                                           **no_ingress)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertNotIn("database-secret-create", [event["event"] for event in events])
        self.assertNotIn("helm", [event["event"] for event in events])

        priority, events = self.run_deploy(RUNTIME_RETIREMENT_ENABLED="false",
                                           PRIORITY_CLASS_NAME="platform-development-standard")
        self.assertEqual(priority.returncode, 0, priority.stderr)
        _, options = self.helm_options(events)
        self.assertIn(options["retirement.enabled"], (True, "true"))

    def test_retirement_rejects_non_host_cidrs_before_secret_writes(self):
        for cidr in ("192.0.2.0/24", "not-a-cidr"):
            with self.subTest(cidr=cidr):
                result, events = self.run_deploy(
                    RUNTIME_RETIREMENT_ENABLED="true",
                    RETIREMENT_KONNECTIVITY_INGRESS="false",
                    RETIREMENT_API_SERVER_INGRESS_CIDRS=cidr,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("retirement API server ingress", result.stderr)
                self.assertNotIn("database-secret-create", [event["event"] for event in events])
                self.assertNotIn("helm", [event["event"] for event in events])

    def test_explicit_konnectivity_false_overrides_retained_true(self):
        values_file = self.root / "helm-values.json"
        cidr = "192.0.2.17/32"
        for priority, retained_enabled in (("", True), ("platform-development-standard", False)):
            for retained_cidrs in ([], [cidr]):
                with self.subTest(priority=priority, retained_cidrs=retained_cidrs):
                    values_file.write_text(json.dumps({"retirement": {
                        "enabled": retained_enabled,
                        "aksKonnectivityIngress": True,
                        "apiServerIngressCidrs": retained_cidrs,
                    }}), encoding="utf-8")
                    result, events = self.run_deploy(
                        PRIORITY_CLASS_NAME=priority,
                        RETIREMENT_KONNECTIVITY_INGRESS="false",
                    )
                    names = [event["event"] for event in events]
                    self.assertIn("helm-values", names)
                    if not retained_cidrs:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertNotIn("database-secret-create", names)
                        self.assertNotIn("helm", names)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        _, options = self.helm_options(events)
                        self.assertIn(options["retirement.aksKonnectivityIngress"], (False, "false"))
                        self.assertNotIn("retirement.apiServerIngressCidrs", options)
                        retained = json.loads(values_file.read_text(encoding="utf-8"))["retirement"]
                        self.assertFalse(retained["aksKonnectivityIngress"])
                        self.assertEqual(retained["apiServerIngressCidrs"], retained_cidrs)

        values_file.write_text(json.dumps({"retirement": {
            "enabled": True, "aksKonnectivityIngress": False, "apiServerIngressCidrs": [],
        }}), encoding="utf-8")
        result, events = self.run_deploy(RETIREMENT_KONNECTIVITY_INGRESS="true")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, options = self.helm_options(events)
        self.assertIn(options["retirement.aksKonnectivityIngress"], (True, "true"))
        retained = json.loads(values_file.read_text(encoding="utf-8"))["retirement"]
        self.assertTrue(retained["aksKonnectivityIngress"])


class CrdSyncTests(unittest.TestCase):
    def test_crd_sync_and_check_detect_drift(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "config" / "crd").mkdir(parents=True)
            (root / "charts" / "wasmagenthq" / "crds").mkdir(parents=True)
            (root / "config" / "crd" / "agents.yaml").write_text(
                "apiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\n",
                encoding="utf-8",
            )
            env = {**os.environ, "ROOT_DIR": str(root)}
            script = SCRIPTS / "sync-chart-crds.sh"
            sync = subprocess.run([str(script)], env=env, text=True, capture_output=True)
            self.assertEqual(sync.returncode, 0, sync.stderr)
            check = subprocess.run([str(script), "--check"], env=env, text=True, capture_output=True)
            self.assertEqual(check.returncode, 0, check.stderr)
            (root / "charts" / "wasmagenthq" / "crds" / "agents.yaml").write_text("drift\n")
            drift = subprocess.run([str(script), "--check"], env=env, text=True, capture_output=True)
            self.assertNotEqual(drift.returncode, 0)


class WorkflowTests(unittest.TestCase):
    def test_validation_and_manual_deployment_workflows_have_required_gates(self):
        validation = (ROOT / ".github" / "workflows" / "validate-infra.yml").read_text()
        deployment = (ROOT / ".github" / "workflows" / "deploy-poc.yml").read_text()
        for command in ("az bicep build", "helm lint", "helm template", "bash -n", "unittest", "sync-chart-crds.sh --check", "shellcheck"):
            self.assertIn(command, validation)
        self.assertIn("workflow_dispatch:", deployment)
        for secret in ("AZURE_CLIENT_ID", "AZURE_TENANT_ID", "AZURE_SUBSCRIPTION_ID", "AKS_SSH_PUBLIC_KEY", "POSTGRES_PASSWORD", "TASK_TOKEN_SECRET"):
            self.assertIn(f"secrets.{secret}", deployment)
        self.assertNotRegex(deployment, r"PROVIDER_API_KEY|secrets\.PROVIDER_API_KEY")
        self.assertNotIn("client-secret:", deployment)
        self.assertIn("scripts/conformance.sh", deployment)

    def test_validation_workflow_covers_and_gates_all_rust_and_wasm_sources(self):
        validation = (ROOT / ".github" / "workflows" / "validate-infra.yml").read_text()
        self.assertEqual(validation.count('      - "agent/**"'), 2)
        self.assertEqual(validation.count('      - "crates/**"'), 2)
        self.assertEqual(validation.count('      - "benchmarks/**"'), 2)
        self.assertIn("python3 scripts/test-benchmarks-faults.py", validation)
        self.assertIn("timeout-minutes: 60", validation)
        self.assertIn("toolchain: 1.89.0", validation)
        self.assertIn("components: rustfmt, clippy", validation)
        self.assertIn("targets: wasm32-wasip1", validation)
        for manifest in (
            "crates/protocol/Cargo.toml",
            "crates/agent/Cargo.toml",
            "crates/control-plane/Cargo.toml",
            "benchmarks/rust-container-agent/Cargo.toml",
            "examples/researcher-rust/Cargo.toml",
        ):
            self.assertGreaterEqual(validation.count(manifest), 3)
        self.assertIn('cargo fmt --manifest-path "$manifest" --all -- --check', validation)
        self.assertIn('cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings', validation)
        self.assertIn('cargo test --locked --manifest-path "$manifest"', validation)
        self.assertIn("cargo build --locked --manifest-path crates/agent/Cargo.toml --target wasm32-wasip1 --release", validation)
        self.assertIn("cargo build --locked --manifest-path examples/researcher-rust/Cargo.toml --target wasm32-wasip1 --release", validation)

    def test_validation_workflow_gates_starter_examples(self):
        validation = (ROOT / ".github" / "workflows" / "validate-infra.yml").read_text()
        self.assertEqual(validation.count('      - "examples/**"'), 2)
        for command in (
            "npm --prefix examples/researcher-ts ci",
            "npm --prefix examples/researcher-ts run build",
            "npm --prefix examples/researcher-ts run build:spin",
            "npm --prefix examples/researcher-ts test",
            "npm --prefix examples/consumer-ts ci",
            "npm --prefix examples/consumer-ts run build",
            "npm --prefix examples/consumer-ts test",
            "python3 -B -m unittest discover -s scripts/demos -p 'test_*.py' -v",
            "python3 -B scripts/test-starter-demos-faults.py",
            "python3 -B scripts/demos/run-zero-key-demos.py",
        ):
            self.assertIn(command, validation)
        self.assertIn("CARGO_TARGET_DIR: /tmp/wasmagenthq-cargo-target", validation)

    def test_validation_workflow_gates_typescript_sdk(self):
        validation = (ROOT / ".github" / "workflows" / "validate-infra.yml").read_text()
        self.assertEqual(validation.count('      - "packages/client/**"'), 2)
        for command in (
            "npm --prefix packages/client ci",
            "npm --prefix packages/client run build",
            "npm --prefix packages/client run typecheck",
            "npm --prefix packages/client test",
            "python3 -B scripts/test-ts-sdk-faults.py",
            "--test app_api_postgres typescript_sdk_live_contract -- --exact --ignored",
        ):
            self.assertIn(command, validation)
        self.assertIn("grep -Fx 'typescript_sdk_live_contract: test'", validation)
        self.assertIn("typescript_sdk_live_contract", (ROOT / "crates/control-plane/tests/app_api_postgres.rs").read_text())

    def test_postgresql_integration_tests_are_mandatory_in_hosted_ci(self):
        validation = (ROOT / ".github" / "workflows" / "validate-infra.yml").read_text()

        self.assertIn("runs-on: self-hosted", validation)
        self.assertIn("/usr/local/bin/local-postgres.sh start", validation)
        self.assertIn("/usr/local/bin/local-postgres.sh stop", validation)
        self.assertIn("POSTGRES_DB: wasmagenthq_ci", validation)
        self.assertIn("POSTGRES_USER: wasmagenthq_ci", validation)
        self.assertNotRegex(validation, r"POSTGRES_PASSWORD|PGPASSWORD")
        self.assertEqual(validation.count('      - "migrations/**"'), 2)

        pg_start = validation.index("      - name: Start local PostgreSQL 17")
        migration_start = validation.index("      - name: Validate PostgreSQL migration")
        rust_test_start = validation.index("      - name: Test PostgreSQL integration")
        self.assertLess(pg_start, migration_start)
        self.assertLess(migration_start, rust_test_start)
        migration_step = validation[migration_start:rust_test_start]
        self.assertIn("--file migrations/0001_control_plane.sql", migration_step)
        self.assertIn("migrations/00{02,03,04,05,06,07,08,09,10,11,12,13}_*.sql", migration_step)
        self.assertIn("--set ON_ERROR_STOP=1", migration_step)
        self.assertIn("DROP SCHEMA public CASCADE; CREATE SCHEMA public;", migration_step)

        next_step = validation.find("\n      - name:", rust_test_start + 1)
        integration_step = validation[rust_test_start:next_step]
        self.assertIn("env -u TEST_DATABASE_URL cargo test", integration_step)
        self.assertIn("TEST_DATABASE_URL is required for provider spend tests", integration_step)
        self.assertIn(
            ': "${test_database_url:?TEST_DATABASE_URL configuration is required}"',
            integration_step,
        )
        self.assertIn("if ! pg_isready", integration_step)
        self.assertIn("exit 1", integration_step)
        self.assertRegex(
            integration_step,
            r"integration_targets=\(postgres_integration provider_spend_limits app_api_postgres\)",
        )
        self.assertRegex(
            integration_step,
            r'TEST_DATABASE_URL="\$test_database_url"\s+\\\s+cargo test --locked '
            r'--manifest-path crates/control-plane/Cargo.toml --test "\$integration_target"',
        )
        self.assertEqual(validation.count("TEST_DATABASE_URL="), 7)
        self.assertNotRegex(validation, r"(?m)^\s+TEST_DATABASE_URL:")
        self.assertIn('integration_test_count="$(', integration_step)
        self.assertIn('--test "$integration_target" -- --list', integration_step)
        self.assertIn("PostgreSQL integration target %s executed: %s", integration_step)
        self.assertNotRegex(integration_step, r"(?:echo|printf).*test_database_url")

        rust_crates_start = validation.index("      - name: Test Rust crates")
        rust_crates_end = validation.find("\n      - name:", rust_crates_start + 1)
        rust_crates_step = validation[rust_crates_start:rust_crates_end]
        self.assertRegex(
            rust_crates_step,
            r'TEST_DATABASE_URL="\$test_database_url"\s+\\\s+cargo test --locked '
            r'--manifest-path "\$manifest"',
        )
        spend_start = validation.index("      - name: Prove provider spend protections")
        spend_end = validation.find("\n      - name:", spend_start + 1)
        spend_step = validation[spend_start:spend_end]
        self.assertRegex(spend_step, r"TEST_DATABASE_URL='postgresql://wasmagenthq_ci@127\.0\.0\.1:5432/wasmagenthq_ci'\s+\\\s+python3 scripts/test-provider-spend-faults.py")
        self.assertTrue((SCRIPTS / "test-provider-spend-faults.py").is_file())
        compatible_start = validation.index("      - name: Prove OpenAI-compatible provider protections")
        compatible_end = validation.find("\n      - name:", compatible_start + 1)
        compatible_step = validation[compatible_start:compatible_end]
        self.assertRegex(compatible_step, r"TEST_DATABASE_URL='postgresql://wasmagenthq_ci@127\.0\.0\.1:5432/wasmagenthq_ci'\s+\\\s+python3 scripts/test-openai-provider-faults.py")
        self.assertTrue((SCRIPTS / "test-openai-provider-faults.py").is_file())
        app_start = validation.index("      - name: Prove application API protections")
        app_end = validation.find("\n      - name:", app_start + 1)
        self.assertRegex(validation[app_start:app_end], r"TEST_DATABASE_URL='postgresql://wasmagenthq_ci@127\.0\.0\.1:5432/wasmagenthq_ci'\s+\\\s+python3 scripts/test-app-api-faults.py")
        spend_tests = (ROOT / "crates/control-plane/tests/provider_spend_limits.rs").read_text()
        self.assertIn("CREATE SCHEMA {name}", spend_tests)
        self.assertIn("DROP SCHEMA {name} CASCADE", spend_tests)
        self.assertNotIn("DROP SCHEMA public", spend_tests)
        self.assertIn('database.starts_with("wahq_")', spend_tests)
        self.assertIn("advisory_lock_serializes_contending_reservations", spend_tests)
        self.assertIn('"spend-lock"', (SCRIPTS / "test-provider-spend-faults.py").read_text())

    def test_every_github_action_is_pinned_to_a_full_commit_sha(self):
        uses_pattern = re.compile(r"^\s*-?\s*uses:\s*([^\s#]+)", re.MULTILINE)
        for workflow in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
            text = workflow.read_text(encoding="utf-8")
            uses = uses_pattern.findall(text)
            self.assertTrue(uses, workflow)
            for action in uses:
                with self.subTest(workflow=workflow.name, action=action):
                    self.assertRegex(action, r"^[^@]+@[0-9a-f]{40}$")

    def test_generated_artifacts_and_core_dumps_are_ignored(self):
        gitignore = (ROOT / ".gitignore").read_text(encoding="utf-8").splitlines()
        for entry in (".artifacts/", "conformance-results/", "core", "core.*"):
            self.assertIn(entry, gitignore)


if __name__ == "__main__":
    unittest.main()
