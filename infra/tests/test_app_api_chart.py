#!/usr/bin/env python3
"""Application API listener and ingress isolation contracts."""
import unittest

import yaml

from test_chart import render_chart


def docs(args=None):
    return [doc for doc in yaml.safe_load_all(render_chart(args)) if doc]


class AppApiChartTests(unittest.TestCase):
    def test_default_off(self):
        rendered = render_chart()
        self.assertNotIn("APP_API_ENABLED", rendered)
        self.assertNotIn("-app-api-ingress", rendered)
        self.assertNotIn("name: app-api", rendered)

    def test_enabled_and_isolated(self):
        rendered = docs([
            "--set", "appApi.enabled=true",
            "--set-string", "appApi.allowedNamespace=applications",
            "--set-string", "appApi.allowedPodLabels.client=orders",
            "--set-string", "secrets.appApiCallersJson=[]",
        ])
        deployment = next(doc for doc in rendered if doc["kind"] == "Deployment")
        container = deployment["spec"]["template"]["spec"]["containers"][0]
        self.assertIn({"name": "app-api", "containerPort": 8090}, container["ports"])
        env = {item["name"]: item for item in container["env"]}
        self.assertEqual(env["APP_API_ENABLED"]["value"], "true")
        self.assertEqual(env["APP_API_BIND_ADDR"]["value"], "0.0.0.0:8090")
        self.assertEqual(env["APP_API_CALLERS_JSON"]["valueFrom"]["secretKeyRef"]["key"], "app-api-callers-json")
        secret = next(doc for doc in rendered if doc["kind"] == "Secret")
        self.assertEqual(secret["stringData"]["app-api-callers-json"], "[]")
        service = next(doc for doc in rendered if doc["kind"] == "Service" and doc["metadata"]["name"].endswith("-controller"))
        self.assertIn({"name": "app-api", "port": 8090, "targetPort": "app-api"}, service["spec"]["ports"])
        policies = {doc["metadata"]["name"]: doc["spec"] for doc in rendered if doc["kind"] == "NetworkPolicy"}
        app = next(spec for name, spec in policies.items() if name.endswith("-app-api-ingress"))
        rule = app["ingress"][0]
        self.assertEqual(rule["ports"], [{"protocol": "TCP", "port": 8090}])
        peer = rule["from"][0]
        self.assertEqual(peer["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"], "applications")
        self.assertEqual(peer["podSelector"]["matchLabels"], {"client": "orders"})
        self.assertIn({"key": "core.spinkube.dev/app-name", "operator": "DoesNotExist"},
                      peer["podSelector"]["matchExpressions"])
        spin_ingress = next(spec for name, spec in policies.items() if name.endswith("-control-plane-ingress"))
        self.assertEqual(spin_ingress["ingress"][0]["ports"], [{"protocol": "TCP", "port": 8080}])
        spin_egress = next(spec for name, spec in policies.items() if name.endswith("-controller-egress"))
        self.assertEqual(spin_egress["egress"][0]["ports"], [{"protocol": "TCP", "port": 8080}])

    def test_missing_namespace_and_collisions_fail(self):
        with self.assertRaisesRegex(AssertionError, "appApi.allowedNamespace is required"):
            render_chart(["--set", "appApi.enabled=true"])
        for port in (8080, 8443, 9090):
            with self.subTest(port=port), self.assertRaisesRegex(AssertionError, "must not collide"):
                render_chart(["--set", "appApi.enabled=true",
                              "--set-string", "appApi.allowedNamespace=applications",
                              "--set", f"appApi.port={port}"])
        with self.assertRaisesRegex(AssertionError, "generalModelProvider secret key must not collide"):
            render_chart([
                "--set", "appApi.enabled=true",
                "--set-string", "appApi.allowedNamespace=applications",
                "--set-string", "secrets.appApiCallersJson=[]",
                "--set", "generalModelProvider.enabled=true",
                "--set-string", "generalModelProvider.authMode=openai_compatible",
                "--set-string", "generalModelProvider.endpoint=https://models.example.test/v1",
                "--set-string", "generalModelProvider.reasoningDeployment=gpt-4o",
                "--set-string", "generalModelProvider.fastDeployment=gpt-4o-mini",
                "--set-string", "generalModelProvider.cidrs[0]=198.51.100.10/32",
                "--set-string", "generalModelProvider.secretKey=app-api-callers-json",
                "--set-string", "secrets.generalModelApiKey=test-model-key",
            ])
        with self.assertRaisesRegex(AssertionError, "webSearchProvider secret key must not collide"):
            render_chart([
                "--set", "appApi.enabled=true",
                "--set-string", "appApi.allowedNamespace=applications",
                "--set-string", "secrets.appApiCallersJson=[]",
                "--set", "webSearchProvider.enabled=true",
                "--set-string", "webSearchProvider.endpoint=https://search.example.test/v1",
                "--set-string", "webSearchProvider.cidrs[0]=198.51.100.20/32",
                "--set-string", "webSearchProvider.secretKey=app-api-callers-json",
                "--set-string", "secrets.webSearchApiKey=test-search-key",
            ])

    def test_enabled_requires_network_policy(self):
        for namespace in ("applications", ""):
            with self.subTest(namespace=namespace), self.assertRaisesRegex(
                AssertionError, "appApi.enabled requires networkPolicy.enabled"
            ):
                render_chart(["--set", "appApi.enabled=true",
                              "--set", "networkPolicy.enabled=false",
                              "--set-string", f"appApi.allowedNamespace={namespace}"])

    def test_oidc_only_and_combined_configuration(self):
        base = ["--set", "appApi.enabled=true",
                "--set-string", "appApi.allowedNamespace=applications",
                "--set-string", "appApi.oidcConfigSecretKey=oidc-json",
                "--set-string", "secrets.appApiOidcConfigJson=oidc-config"]
        for callers in ("", "callers-config"):
            with self.subTest(callers=callers):
                rendered = docs(base + ["--set-string", f"secrets.appApiCallersJson={callers}"])
                deployment = next(doc for doc in rendered if doc["kind"] == "Deployment")
                env = {item["name"]: item for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
                self.assertEqual(env["APP_API_OIDC_CONFIG_JSON"]["valueFrom"]["secretKeyRef"]["key"], "oidc-json")
                self.assertTrue(env["APP_API_CALLERS_JSON"]["valueFrom"]["secretKeyRef"]["optional"])
                secret = next(doc for doc in rendered if doc["kind"] == "Secret")
                self.assertEqual(secret["stringData"]["oidc-json"], "oidc-config")
                self.assertEqual("app-api-callers-json" in secret["stringData"], bool(callers))
        rendered = docs(base + ["--set-string", "appApi.secretKey="])
        deployment = next(doc for doc in rendered if doc["kind"] == "Deployment")
        env = {item["name"] for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertNotIn("APP_API_CALLERS_JSON", env)
        self.assertIn("APP_API_OIDC_CONFIG_JSON", env)

    def test_oidc_secret_key_collisions_fail(self):
        base = ["--set", "appApi.enabled=true",
                "--set-string", "appApi.allowedNamespace=applications",
                "--set-string", "secrets.appApiOidcConfigJson=oidc-config"]
        for key in ("database-url", "task-token-secret", "postgres-password",
                    "app-api-callers-json"):
            with self.subTest(key=key), self.assertRaisesRegex(AssertionError, "must not collide"):
                render_chart(base + ["--set-string", f"appApi.oidcConfigSecretKey={key}"])
        for provider in ("generalModelProvider", "webSearchProvider"):
            args = ["--set", f"{provider}.enabled=true",
                    "--set-string", f"{provider}.secretKey=oidc-json",
                    "--set-string", "secrets.generalModelApiKey=fixture",
                    "--set-string", "secrets.webSearchApiKey=fixture",
                    "--set-string", f"{provider}.endpoint=https://example.test/v1",
                    "--set-string", f"{provider}.cidrs[0]=198.51.100.10/32"]
            if provider == "generalModelProvider":
                args += ["--set-string", "generalModelProvider.authMode=openai_compatible",
                         "--set-string", "generalModelProvider.reasoningDeployment=model",
                         "--set-string", "generalModelProvider.fastDeployment=model"]
            with self.subTest(provider=provider), self.assertRaisesRegex(AssertionError, "must not collide"):
                render_chart(base + ["--set-string", "appApi.oidcConfigSecretKey=oidc-json"] + args)


if __name__ == "__main__":
    unittest.main()
