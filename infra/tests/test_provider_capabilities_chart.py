#!/usr/bin/env python3
"""Provider chart security and opt-in contracts."""
import importlib.util
import unittest
import yaml
from test_chart import ROOT, render_chart


class ProviderChartTests(unittest.TestCase):
    def test_default_is_off(self):
        rendered = render_chart()
        self.assertNotIn("WEB_SEARCH_API_KEY", rendered)
        self.assertNotIn("GENERAL_MODEL_PROVIDER_ENABLED", rendered)

    def test_spend_limits_and_kill_switches_are_rendered_and_validated(self):
        rendered = render_chart([
            "--set", "generalModelProvider.killSwitch=true",
            "--set", "generalModelProvider.hourlyTokenLimit=100",
            "--set", "webSearchProvider.killSwitch=true",
            "--set", "webSearchProvider.hourlyCallLimit=12",
        ])
        docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        env = {item["name"]: item.get("value") for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertEqual({name: env[name] for name in (
            "GENERAL_MODEL_KILL_SWITCH", "GENERAL_MODEL_HOURLY_TOKEN_LIMIT",
            "WEB_SEARCH_KILL_SWITCH", "WEB_SEARCH_HOURLY_CALL_LIMIT")}, {
                "GENERAL_MODEL_KILL_SWITCH": "true", "GENERAL_MODEL_HOURLY_TOKEN_LIMIT": "100",
                "WEB_SEARCH_KILL_SWITCH": "true", "WEB_SEARCH_HOURLY_CALL_LIMIT": "12"})
        for setting in ("generalModelProvider.killSwitch=perhaps", "webSearchProvider.hourlyCallLimit=-1",
                        "generalModelProvider.hourlyTokenLimit=1.5"):
            with self.subTest(setting=setting), self.assertRaises(AssertionError):
                render_chart(["--set-string", setting])

    def test_search_secret_and_egress_are_controller_only(self):
        rendered = render_chart([
            "--set", "webSearchProvider.enabled=true",
            "--set-string", "webSearchProvider.endpoint=https://search.example.org/v1/search",
            "--set-string", "webSearchProvider.cidrs[0]=203.0.113.8/32",
            "--set-string", "secrets.webSearchApiKey=search-secret",
        ])
        docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        env = {item["name"]: item for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertEqual(env["WEB_SEARCH_API_KEY"]["valueFrom"]["secretKeyRef"]["key"], "web-search-api-key")
        policy = next(doc for doc in docs if doc["kind"] == "NetworkPolicy" and doc["metadata"]["name"].endswith("-websearchprovider-egress"))
        selector = policy["spec"]["podSelector"]["matchLabels"]
        self.assertEqual(selector, {"app.kubernetes.io/name": "wasmagenthq",
                                    "app.kubernetes.io/instance": "poc",
                                    "app.kubernetes.io/component": "control-plane"})
        labels = deployment["spec"]["template"]["metadata"]["labels"]
        self.assertTrue(all(labels.get(key) == value for key, value in selector.items()))
        other_release = dict(labels, **{"app.kubernetes.io/instance": "another"})
        self.assertFalse(all(other_release.get(key) == value for key, value in selector.items()))
        self.assertEqual(policy["spec"]["egress"][0]["to"], [{"ipBlock": {"cidr": "203.0.113.8/32"}}])
        self.assertTrue(all("search-secret" not in yaml.safe_dump(doc) for doc in docs if doc["kind"] != "Secret"))

    def test_provider_guards_reject_invalid_configuration(self):
        base = ["--set", "webSearchProvider.enabled=true",
                "--set-string", "webSearchProvider.endpoint=https://search.example.org/v1",
                "--set-string", "webSearchProvider.cidrs[0]=203.0.113.8/32",
                "--set-string", "secrets.webSearchApiKey=secret"]
        for extra in (
            ["--set", "networkPolicy.enabled=false"],
            ["--set-string", "webSearchProvider.endpoint=http://example.org"],
            ["--set-string", "webSearchProvider.secretKey="],
            ["--set-string", "webSearchProvider.secretKey=task-token-secret"],
            ["--set-string", "webSearchProvider.cidrs[0]=256.0.0.1/32"],
            ["--set-string", "webSearchProvider.cidrs[0]=192.0.2.0/24"],
        ):
            with self.subTest(extra=extra), self.assertRaises(AssertionError):
                render_chart(base + extra)

    def test_model_workload_identity_is_controller_only(self):
        model = ["--set", "generalModelProvider.enabled=true",
                 "--set-string", "generalModelProvider.endpoint=https://model.example.org",
                 "--set-string", "generalModelProvider.reasoningDeployment=reason",
                 "--set-string", "generalModelProvider.fastDeployment=fast",
                 "--set-string", "generalModelProvider.cidrs[0]=198.51.100.2/32"]
        with self.assertRaisesRegex(AssertionError, "workload identity"):
            render_chart(model)
        identity = ["--set-string", "generalModelProvider.workloadIdentity.clientId=11111111-1111-4111-8111-111111111111",
                    "--set-string", "generalModelProvider.workloadIdentity.tenantId=22222222-2222-4222-8222-222222222222",
                    "--set-string", "generalModelProvider.workloadIdentity.azureActiveDirectoryCidrs[0]=198.51.100.10/32"]
        docs = [doc for doc in yaml.safe_load_all(render_chart(model + identity)) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        self.assertEqual(deployment["spec"]["template"]["metadata"]["labels"]["azure.workload.identity/use"], "true")
        accounts = [doc for doc in docs if doc["kind"] == "ServiceAccount"]
        controller = next(doc for doc in accounts if doc["metadata"]["name"].endswith("-controller"))
        agent = next(doc for doc in accounts if doc["metadata"]["name"].endswith("-agent"))
        self.assertEqual(controller["metadata"]["annotations"]["azure.workload.identity/client-id"], "11111111-1111-4111-8111-111111111111")
        self.assertNotIn("annotations", agent["metadata"])
        self.assertFalse(agent["automountServiceAccountToken"])
        policy = next(doc for doc in docs if doc["kind"] == "NetworkPolicy" and doc["metadata"]["name"].endswith("-workload-identity-egress"))
        self.assertEqual(policy["spec"]["podSelector"]["matchLabels"]["app.kubernetes.io/component"], "control-plane")
        self.assertEqual(policy["spec"]["egress"][0]["to"], [{"ipBlock": {"cidr": "198.51.100.10/32"}}])
        for bad in ("0.0.0.0/0", "256.0.0.1/32"):
            with self.subTest(cidr=bad), self.assertRaises(AssertionError):
                render_chart(model + identity + ["--set-string", "generalModelProvider.workloadIdentity.azureActiveDirectoryCidrs[0]=" + bad])

    def test_compatible_model_is_cloud_neutral_and_uses_controller_secret(self):
        options = ["--set", "generalModelProvider.enabled=true",
                   "--set-string", "generalModelProvider.authMode=openai_compatible",
                   "--set-string", "generalModelProvider.endpoint=https://model.example.org/v1",
                   "--set-string", "generalModelProvider.reasoningDeployment=org/reason:v1",
                   "--set-string", "generalModelProvider.fastDeployment=fast",
                   "--set-string", "generalModelProvider.cidrs[0]=198.51.100.2/32",
                   "--set-string", "secrets.generalModelApiKey=model-secret",
                   "--set-json", "imagePullSecrets=[]"]
        rendered = render_chart(options)
        docs = [doc for doc in yaml.safe_load_all(rendered) if doc]
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        env = {item["name"]: item for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertEqual(env["GENERAL_MODEL_AUTH_MODE"]["value"], "openai_compatible")
        self.assertEqual(env["GENERAL_MODEL_API_KEY"]["valueFrom"]["secretKeyRef"]["key"], "general-model-api-key")
        secret = next(doc for doc in docs if doc["kind"] == "Secret")
        self.assertEqual(secret["stringData"]["general-model-api-key"], "model-secret")
        self.assertTrue(all("model-secret" not in yaml.safe_dump(doc) for doc in docs if doc["kind"] != "Secret"))
        policy = next(doc for doc in docs if doc["kind"] == "NetworkPolicy" and doc["metadata"]["name"].endswith("-generalmodelprovider-egress"))
        self.assertEqual(policy["spec"]["egress"][0]["to"], [{"ipBlock": {"cidr": "198.51.100.2/32"}}])
        self.assertNotIn("azure.workload.identity", rendered)
        spec = importlib.util.spec_from_file_location("portable_verifier", ROOT / "scripts/verify-portable-k8s.py")
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        verifier.inspect(docs)
        existing = render_chart(options + ["--set", "secrets.create=false",
                                           "--set-string", "secrets.existingSecret=existing-provider-secret"])
        existing_docs = [doc for doc in yaml.safe_load_all(existing) if doc]
        deployment = next(doc for doc in existing_docs if doc["kind"] == "Deployment")
        env = {item["name"]: item for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
        self.assertEqual(env["GENERAL_MODEL_API_KEY"]["valueFrom"]["secretKeyRef"]["name"], "existing-provider-secret")

    def test_compatible_model_rejects_bad_auth_egress_and_secret(self):
        base = ["--set", "generalModelProvider.enabled=true",
                "--set-string", "generalModelProvider.authMode=openai_compatible",
                "--set-string", "generalModelProvider.endpoint=https://model.example.org",
                "--set-string", "generalModelProvider.reasoningDeployment=reason",
                "--set-string", "generalModelProvider.fastDeployment=fast",
                "--set-string", "generalModelProvider.cidrs[0]=198.51.100.2/32",
                "--set-string", "secrets.generalModelApiKey=secret"]
        for extra in (["--set-string", "generalModelProvider.authMode=unknown"],
                      ["--set-string", "generalModelProvider.cidrs[0]=198.51.100.0/24"],
                      ["--set-string", "generalModelProvider.secretKey="],
                      ["--set-string", "generalModelProvider.secretKey=task-token-secret"],
                      ["--set-string", "secrets.generalModelApiKey="],
                      ["--set-string", "generalModelProvider.endpoint=https://model.example.org/v2"],
                      ["--set-string", "generalModelProvider.reasoningDeployment=../bad"]):
            with self.subTest(extra=extra), self.assertRaises(AssertionError):
                render_chart(base + extra)

    def test_compatible_model_accepts_origin_and_v1_paths(self):
        base = ["--set", "generalModelProvider.enabled=true",
                "--set-string", "generalModelProvider.authMode=openai_compatible",
                "--set-string", "generalModelProvider.reasoningDeployment=reason",
                "--set-string", "generalModelProvider.fastDeployment=fast",
                "--set-string", "generalModelProvider.cidrs[0]=198.51.100.2/32",
                "--set-string", "secrets.generalModelApiKey=secret"]
        for path in ("", "/", "/v1", "/v1/"):
            endpoint = "https://model.example.org" + path
            with self.subTest(endpoint=endpoint):
                docs = [doc for doc in yaml.safe_load_all(render_chart(base + [
                    "--set-string", "generalModelProvider.endpoint=" + endpoint])) if doc]
                deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
                env = {item["name"]: item.get("value") for item in deployment["spec"]["template"]["spec"]["containers"][0]["env"]}
                self.assertEqual(env["GENERAL_MODEL_ENDPOINT"], endpoint)
