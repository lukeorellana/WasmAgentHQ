"""Exercise deployment ordering and keyless behavior using offline command doubles."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "deploy-poc.sh"
CONTROLLER = "registry.invalid/controller@sha256:" + "a" * 64
AGENT = "registry.invalid/agent@sha256:" + "b" * 64
POSTGRES = "registry.invalid/postgres@sha256:" + "c" * 64
CURL = "registry.invalid/curl@sha256:" + "d" * 64


class SharedAksScriptTests(unittest.TestCase):
    def run_deploy(self, keyless, priority, pull_secret=None, namespaced_webhook=None, retained_values=None):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "scripts").mkdir()
            sync = root / "scripts" / "sync-chart-crds.sh"
            sync.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            sync.chmod(0o755)
            images = root / "images.env"
            images.write_text(f"ACR_NAME=registry\nACR_LOGIN_SERVER=registry.invalid\n"
                              f"CONTROLLER_IMAGE={CONTROLLER}\nAGENT_IMAGE={AGENT}\n", encoding="utf-8")
            kubectl = root / "kubectl"
            kubectl.write_text("""#!/bin/bash
printf 'kubectl %s\\n' "$*" >>"$CALLS"
case "$*" in
  *"config view --minify"*) printf 'https://127.0.0.1:443' ;;
  *"get statefulsets -o json"*) printf '{"items":[]}' ;;
  *"get deployment "*"jsonpath="*) printf '%s' "$CONTROLLER_IMAGE" ;;
  *"get statefulset postgresql "*) printf '%s' "$POSTGRES_IMAGE" ;;
  *"get mutatingwebhookconfiguration "*) printf 'ca-bundle' ;;
  *"wait --for=jsonpath="*"spinapp/direct-spin-gate"*) exit 42 ;;
  *"apply -f -"*) cat >>"$MANIFEST" ;;
esac
""", encoding="utf-8")
            kubectl.chmod(0o755)
            helm_list = '[{"name":"wasmagenthq"}]' if retained_values is not None else "[]"
            helm_vals = retained_values if retained_values is not None else "{}"
            helm = root / "helm"
            helm.write_text(
                '#!/bin/sh\nif [ "$1" = list ] && [ "$2" = --help ]; then printf "  --all\\n"; exit 0; fi\n'
                'printf "helm %s\\n" "$*" >>"$CALLS"\n'
                f'if [ "$1" = list ]; then printf \'{helm_list}\'; exit 0; fi\n'
                f'if [ "$1" = get ] && [ "$2" = values ]; then printf \'{helm_vals}\'; exit 0; fi\n',
                encoding="utf-8",
            )
            helm.chmod(0o755)
            az = root / "az"
            az.write_text('#!/bin/sh\nprintf "az %s\\n" "$*" >>"$CALLS"\n'
                          'printf \'{"username":"fake","password":"fake"}\'\n', encoding="utf-8")
            az.chmod(0o755)
            calls, applied = root / "calls", root / "applied"
            env = {**os.environ, "PATH": f"{root}:{os.environ['PATH']}", "ROOT_DIR": str(root),
                   "IMAGE_ENV": str(images), "KUBECTL": str(kubectl), "HELM": str(helm),
                   "CALLS": str(calls), "MANIFEST": str(applied), "CONTROLLER_IMAGE": CONTROLLER,
                   "POSTGRES_IMAGE": POSTGRES, "CURL_IMAGE": CURL, "POSTGRES_PASSWORD": "p" * 32,
                   "TASK_TOKEN_SECRET": "t" * 32, "KEYLESS_ACR_PULL": str(keyless).lower(),
                   "PRIORITY_CLASS_NAME": priority, "POSTGRES_NAME_OVERRIDE": "postgresql",
                   "SKIP_SPINKUBE_BOOTSTRAP": "true", "SKIP_AKS_GET_CREDENTIALS": "true",
                   "RETIREMENT_KONNECTIVITY_INGRESS": "true"}
            env.pop("RETIREMENT_NAMESPACED_WEBHOOK", None)
            if namespaced_webhook is not None:
                env["RETIREMENT_NAMESPACED_WEBHOOK"] = str(namespaced_webhook).lower()
            env.pop("AGENT_IMAGE_PULL_SECRET", None)
            if pull_secret is not None:
                env["AGENT_IMAGE_PULL_SECRET"] = pull_secret
            result = subprocess.run([str(SCRIPT)], env=env, text=True, capture_output=True)
            return result, calls.read_text(encoding="utf-8"), applied.read_text(encoding="utf-8")

    def test_keyless_priority_installs_webhook_before_direct_gate(self):
        result, calls, applied = self.run_deploy(True, "platform-development-standard")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertNotIn("az ", calls)
        self.assertNotIn("docker-registry acr-pull", calls)
        self.assertIn("imagePullSecrets=[]", calls)
        self.assertIn('postgresql.nameOverride="postgresql"', calls)
        self.assertIn(f"postgresql.image={POSTGRES}", calls)
        self.assertIn('priorityClassName="platform-development-standard"', calls)
        self.assertIn("retirement.aksKonnectivityIngress=true", calls)
        self.assertLess(calls.index("helm upgrade"), calls.index("delete serviceaccount/direct-spin-gate"))
        self.assertLess(calls.index("get mutatingwebhookconfiguration"), calls.index("delete serviceaccount/direct-spin-gate"))
        self.assertNotIn("imagePullSecrets:", applied)
        self.assertIn(f"image: {AGENT}", applied)

    def test_namespaced_webhook_flag_queries_namespaced_admission_config(self):
        result, calls, _ = self.run_deploy(True, "platform-production-critical", namespaced_webhook=True)
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertIn("retirement.namespacedWebhookName=true", calls)
        self.assertIn("get mutatingwebhookconfiguration wasmagenthq-wasmagenthq-wasmagenthq-system-runtime-admission", calls)

    def test_unset_namespaced_webhook_preserves_retained_true_on_upgrade(self):
        result, calls, _ = self.run_deploy(
            True,
            "platform-production-critical",
            namespaced_webhook=None,
            retained_values='{"retirement":{"enabled":true,"aksKonnectivityIngress":true,"namespacedWebhookName":true}}',
        )
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertNotIn("retirement.namespacedWebhookName=", calls)
        self.assertIn("get mutatingwebhookconfiguration wasmagenthq-wasmagenthq-wasmagenthq-system-runtime-admission", calls)

    def test_keyless_ignores_stale_pull_secret(self):
        result, calls, applied = self.run_deploy(True, "platform-development-standard", "stale-secret")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertIn("imagePullSecrets=[]", calls)
        self.assertNotIn("stale-secret", calls)
        self.assertNotIn("imagePullSecrets:", applied)
        self.assertNotIn("az ", calls)

    def test_default_order_keeps_secret_and_defers_chart(self):
        result, calls, applied = self.run_deploy(False, "")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertIn("az acr credential show", calls)
        self.assertIn("docker-registry acr-pull", calls)
        self.assertNotIn("helm upgrade", calls)
        self.assertIn('imagePullSecrets:\n    - name: "acr-pull"', applied)

    def test_invalid_image_overrides_fail_before_cluster_operations(self):
        with tempfile.TemporaryDirectory() as temp:
            images = Path(temp) / "images.env"
            images.write_text(f"ACR_NAME=a\nACR_LOGIN_SERVER=a\nCONTROLLER_IMAGE={CONTROLLER}\nAGENT_IMAGE={AGENT}\n", encoding="utf-8")
            env = {**os.environ, "IMAGE_ENV": str(images), "POSTGRES_PASSWORD": "p" * 32,
                   "TASK_TOKEN_SECRET": "t" * 32, "CURL_IMAGE": "registry.invalid/curl:latest"}
            result = subprocess.run([str(SCRIPT)], env=env, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("CURL_IMAGE is not digest pinned", result.stderr)


if __name__ == "__main__":
    unittest.main()
