#!/usr/bin/env python3
"""Render-level security and workload contracts for the Helm chart."""
from pathlib import Path
import re
import subprocess
import unittest
import yaml

ROOT = Path(__file__).resolve().parents[2]
CHART = ROOT / "charts" / "wasmagenthq"


def render_chart(extra_args: list[str] | None = None) -> str:
    command = [
        "helm", "template", "poc", str(CHART),
        "--namespace", "wasmagenthq-system",
        "--set-string", "controller.image.repository=example.invalid/controller",
        "--set-string", "controller.image.digest=sha256:" + "a" * 64,
        "--set", "secrets.create=true",
        "--set-string", "secrets.postgresPassword=" + "p" * 32,
        "--set-string", "secrets.databaseUrl=postgresql://user:password@example.invalid/db",
        "--set-string", "secrets.taskTokenSecret=" + "t" * 32,
        "--set-string", "networkPolicy.kubernetesApiCidrs[0]=203.0.113.42/32",
    ]
    command.extend(extra_args or [])
    result = subprocess.run(command, cwd=ROOT, text=True, capture_output=True)
    if result.returncode:
        raise AssertionError(result.stderr)
    return result.stdout


def documents(rendered: str) -> list[str]:
    return [doc for doc in re.split(r"\n---\s*\n", rendered) if doc.strip()]


class HelmRenderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rendered = render_chart()
        cls.documents = documents(cls.rendered)

    def test_postgres_17_6_is_digest_pinned_stateful_and_persistent(self):
        self.assertIn(
            "image: postgres:17.6-bookworm@sha256:f3bd19c606e442c3d7bdfa8002e03fe260a1023351e0ea4598032022b68dd6e3",
            self.rendered,
        )
        self.assertNotRegex(self.rendered, r"image: postgres:17\.6-bookworm(?:\s|$)")
        self.assertIn("volumeClaimTemplates:", self.rendered)
        self.assertRegex(self.rendered, r"storageClassName: managed-csi")
        self.assertIn("- name: PGDATA", self.rendered)
        self.assertIn("value: /var/lib/postgresql/data/pgdata", self.rendered)
        self.assertNotIn("subPath: postgres", self.rendered)

    def test_controller_image_is_digest_pinned(self):
        self.assertIn("example.invalid/controller@sha256:" + "a" * 64, self.rendered)
        self.assertNotRegex(self.rendered, r"example\.invalid/controller:")

    def test_chart_does_not_deploy_a_static_agent_spinapp_or_service(self):
        self.assertNotIn("kind: SpinApp", self.rendered)
        self.assertFalse(any(re.search(r"^  name: .*\-agent$", doc, re.MULTILINE) and "kind: Service\n" in doc for doc in self.documents))
        agent_accounts = [doc for doc in self.documents if "kind: ServiceAccount" in doc and re.search(r"^  name: .*\-agent$", doc, re.MULTILINE)]
        self.assertEqual(len(agent_accounts), 1)
        self.assertIn("automountServiceAccountToken: false", agent_accounts[0])

    def test_controller_uses_one_private_8080_service_port(self):
        service = next(doc for doc in self.documents if "kind: Service\n" in doc and re.search(r"^  name: .*\-controller$", doc, re.MULTILINE))
        self.assertIn("type: ClusterIP", service)
        self.assertEqual(service.count("- name:"), 1)
        self.assertIn("port: 8080", service)
        self.assertNotIn("8081", self.rendered)
        deployment = next(doc for doc in self.documents if "kind: Deployment\n" in doc)
        self.assertEqual(deployment.count("containerPort: 8080"), 1)

    def test_controller_runtime_configuration_matches_binary_contract(self):
        deployment = next(doc for doc in self.documents if "kind: Deployment\n" in doc)
        for name in (
            "DATABASE_URL",
            "TASK_TOKEN_SECRET",
            "AGENT_NAMESPACE",
            "CAPABILITY_GATEWAY_URL",
            "AGENT_SERVICE_ACCOUNT",
            "AGENT_IMAGE_PULL_SECRET",
        ):
            self.assertIn(f"- name: {name}", deployment)
        self.assertRegex(deployment, r"name: DATABASE_URL[\s\S]+key: database-url")
        self.assertRegex(deployment, r"name: TASK_TOKEN_SECRET[\s\S]+key: task-token-secret")
        self.assertIn('value: "wasmagenthq-system"', deployment)
        self.assertIn('value: "http://poc-wasmagenthq-controller:8080"', deployment)
        self.assertIn('value: "poc-wasmagenthq-agent"', deployment)
        self.assertIn('value: "acr-pull"', deployment)
        self.assertNotRegex(self.rendered, r"PROVIDER_API_KEY|provider-api-key")

    def test_controller_health_probes_use_existing_healthz_route(self):
        deployment = next(doc for doc in self.documents if "kind: Deployment\n" in doc)
        self.assertEqual(deployment.count("path: /healthz"), 2)
        self.assertNotIn("/readyz", self.rendered)

    def test_shared_aks_postgres_and_keyless_configuration(self):
        rendered = render_chart([
            "--set-json", "imagePullSecrets=[]",
            "--set-string", "priorityClassName=platform-development-standard",
            "--set-string", "postgresql.nameOverride=postgresql",
            "--set", "retirement.enabled=true",
            "--set", "retirement.aksKonnectivityIngress=true",
        ])
        docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        pod = deployment["spec"]["template"]["spec"]
        self.assertNotIn("imagePullSecrets", pod)
        self.assertEqual(pod["priorityClassName"], "platform-development-standard")
        env = {item["name"]: item.get("value") for item in pod["containers"][0]["env"]}
        self.assertEqual(env["AGENT_IMAGE_PULL_SECRET"], "")
        self.assertEqual(env["POD_PRIORITY_CLASS"], "platform-development-standard")
        pg = next(doc for doc in docs if doc["kind"] == "StatefulSet")
        self.assertEqual(pg["metadata"]["name"], "postgresql")
        self.assertEqual(pg["spec"]["serviceName"], "postgresql")
        pg_pod = pg["spec"]["template"]
        self.assertEqual(pg_pod["metadata"]["labels"]["app.kubernetes.io/name"], "postgresql")
        self.assertEqual(pg_pod["metadata"]["labels"]["app.kubernetes.io/component"], "postgresql")
        self.assertEqual(pg_pod["spec"]["serviceAccountName"], "default")
        self.assertIs(pg_pod["spec"]["automountServiceAccountToken"], False)
        self.assertEqual(pg_pod["spec"]["priorityClassName"], "platform-development-standard")
        claim = pg["spec"]["volumeClaimTemplates"][0]
        self.assertEqual(claim["metadata"]["name"], "data")
        self.assertEqual(claim["metadata"]["labels"]["app.kubernetes.io/component"], "postgresql")
        self.assertEqual(claim["spec"]["storageClassName"], "managed-csi")
        self.assertEqual(claim["spec"]["accessModes"], ["ReadWriteOnce"])
        self.assertEqual(claim["spec"]["resources"]["requests"]["storage"], "8Gi")
        self.assertTrue(any(doc["kind"] == "Service" and doc["metadata"]["name"] == "postgresql" for doc in docs))

    def test_existing_postgres_claim_is_mounted_without_claim_template(self):
        docs = list(yaml.safe_load_all(render_chart([
            "--set-string", "postgresql.existingClaim=data-postgresql-0",
        ])))
        pg = next(doc for doc in docs if doc and doc["kind"] == "StatefulSet")
        self.assertNotIn("volumeClaimTemplates", pg["spec"])
        self.assertEqual(pg["spec"]["template"]["spec"]["volumes"],
                         [{"name": "data", "persistentVolumeClaim": {"claimName": "data-postgresql-0"}}])

    def test_helm_set_empty_list_string_is_keyless(self):
        docs = list(yaml.safe_load_all(render_chart(["--set", "imagePullSecrets=[]"])))
        pod = next(doc for doc in docs if doc and doc["kind"] == "Deployment")["spec"]["template"]["spec"]
        self.assertNotIn("imagePullSecrets", pod)
        env = {item["name"]: item.get("value") for item in pod["containers"][0]["env"]}
        self.assertEqual(env["AGENT_IMAGE_PULL_SECRET"], "")

    def test_secret_contains_only_required_runtime_keys(self):
        secret = next(doc for doc in self.documents if "kind: Secret\n" in doc)
        for key in ("postgres-password:", "database-url:", "task-token-secret:"):
            self.assertIn(key, secret)
        self.assertNotIn("provider", secret.lower())

    def test_private_services_resource_limits_and_probes_exist(self):
        self.assertEqual(self.rendered.count("type: ClusterIP"), 2)
        self.assertGreaterEqual(self.rendered.count("limits:"), 2)
        self.assertGreaterEqual(self.rendered.count("readinessProbe:"), 2)
        self.assertGreaterEqual(self.rendered.count("livenessProbe:"), 2)

    def test_network_policies_allow_only_required_agent_and_controller_paths(self):
        self.assertIn("name: poc-wasmagenthq-default-deny", self.rendered)
        for suffix in ("dns-egress", "controller-egress", "postgres-egress", "kube-api-egress", "direct-gate-client-egress", "direct-gate-client-ingress"):
            self.assertIn(f"name: poc-wasmagenthq-{suffix}", self.rendered)
        self.assertEqual(self.rendered.count("wasmagenthq.io/direct-gate-client"), 2)
        self.assertIn("core.spinkube.dev/app-name: direct-spin-gate", self.rendered)
        controller_egress = next(doc for doc in self.documents if "name: poc-wasmagenthq-controller-egress" in doc)
        self.assertIn("key: core.spinkube.dev/app-name", controller_egress)
        self.assertIn("app.kubernetes.io/component: control-plane", controller_egress)
        self.assertIn("port: 8080", controller_egress)
        agent_egress = [doc for doc in self.documents if "policyTypes: [\"Egress\"]" in doc and "key: core.spinkube.dev/app-name" in doc]
        self.assertTrue(agent_egress)
        self.assertTrue(all("ipBlock:" not in doc for doc in agent_egress))
        self.assertNotRegex(self.rendered, r"egress:\s*- \{\}")

    def test_controller_https_egress_is_limited_to_exact_kubernetes_api_cidrs(self):
        kube_api = next(doc for doc in self.documents if "name: poc-wasmagenthq-kube-api-egress" in doc)
        self.assertIn("cidr: 203.0.113.42/32", kube_api)
        self.assertEqual(kube_api.count("port: 443"), 1)
        self.assertNotIn("0.0.0.0/0", self.rendered)
        controller_https = [
            doc for doc in self.documents
            if "app.kubernetes.io/component: control-plane" in doc and "port: 443" in doc
        ]
        self.assertEqual(controller_https, [kube_api])

    def test_rbac_is_namespace_scoped_and_agent_gets_no_binding(self):
        self.assertIn("kind: Role\n", self.rendered)
        self.assertIn("kind: RoleBinding\n", self.rendered)
        self.assertNotIn("kind: ClusterRole\n", self.rendered)
        self.assertNotIn("kind: ClusterRoleBinding\n", self.rendered)
        bindings = [doc for doc in self.documents if "kind: RoleBinding" in doc]
        self.assertTrue(all("poc-wasmagenthq-controller" in doc for doc in bindings))


if __name__ == "__main__":
    unittest.main()
