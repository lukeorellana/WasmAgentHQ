"""Metrics are opt-in and isolated from Spin workload egress."""
import unittest
import yaml

from test_chart import render_chart


def rendered(args=None):
    return [doc for doc in yaml.safe_load_all(render_chart(args)) if doc]


class MetricsChartTests(unittest.TestCase):
    def test_default_has_no_metrics_surface(self):
        docs = rendered()
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        container = deployment["spec"]["template"]["spec"]["containers"][0]
        self.assertNotIn("metrics", [port["name"] for port in container["ports"]])
        self.assertNotIn("METRICS_ENABLED", [env["name"] for env in container["env"]])
        self.assertFalse(any(doc["metadata"]["name"].endswith("-metrics-ingress") for doc in docs))

    def test_opt_in_is_namespace_scoped_and_spin_egress_cannot_scrape(self):
        docs = rendered(["--set", "metrics.enabled=true",
                         "--set-string", "metrics.allowedNamespace=monitoring",
                         "--set-string", "metrics.allowedPodLabels.app=prometheus"])
        policy = next(doc for doc in docs if doc["metadata"]["name"].endswith("-metrics-ingress"))
        self.assertEqual(policy["spec"], {
            "podSelector": {"matchLabels": {"app.kubernetes.io/name": "wasmagenthq",
                                             "app.kubernetes.io/instance": "poc",
                                             "app.kubernetes.io/component": "control-plane"}},
            "policyTypes": ["Ingress"],
            "ingress": [{"from": [{
                "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "monitoring"}},
                "podSelector": {"matchLabels": {"app": "prometheus"}},
            }], "ports": [{"protocol": "TCP", "port": 9090}]}],
        })
        deployment = next(doc for doc in docs if doc["kind"] == "Deployment")
        container = deployment["spec"]["template"]["spec"]["containers"][0]
        env = {item["name"]: item.get("value") for item in container["env"]}
        self.assertEqual(env["METRICS_ENABLED"], "true")
        self.assertEqual(env["METRICS_BIND_ADDR"], "0.0.0.0:9090")
        self.assertIn({"name": "metrics", "containerPort": 9090}, container["ports"])
        service = next(doc for doc in docs if doc["kind"] == "Service"
                       and doc["metadata"]["name"].endswith("-controller"))
        self.assertIn({"name": "metrics", "port": 9090, "targetPort": "metrics"}, service["spec"]["ports"])
        egress = next(doc for doc in docs if doc["metadata"]["name"].endswith("-controller-egress"))
        self.assertEqual(egress["spec"]["podSelector"]["matchExpressions"], [
            {"key": "core.spinkube.dev/app-name", "operator": "Exists"}])
        self.assertEqual(egress["spec"]["egress"], [{
            "to": [{"podSelector": {"matchLabels": {"app.kubernetes.io/component": "control-plane"}}}],
            "ports": [{"protocol": "TCP", "port": 8080}],
        }])
        policies = [doc for doc in docs if doc["kind"] == "NetworkPolicy"
                    and "Egress" in doc["spec"]["policyTypes"]]
        for policy in policies:
            selector = policy["spec"]["podSelector"]
            if selector in ({}, egress["spec"]["podSelector"]):
                for rule in policy["spec"].get("egress", []):
                    self.assertNotIn({"protocol": "TCP", "port": 9090}, rule.get("ports", []))

    def test_enable_requires_network_policy_namespace_and_noncolliding_port(self):
        for args, message in [
            ([], "metrics.allowedNamespace is required"),
            (["--set", "networkPolicy.enabled=false"], "requires networkPolicy.enabled"),
            (["--set-string", "metrics.allowedNamespace=Bad"], "DNS label"),
            (["--set-string", "metrics.allowedNamespace=monitoring", "--set", "metrics.port=8080"], "must not collide"),
            (["--set-string", "metrics.allowedNamespace=monitoring", "--set", "metrics.port=9999"], "must equal"),
        ]:
            with self.subTest(args=args), self.assertRaisesRegex(AssertionError, message):
                render_chart(["--set", "metrics.enabled=true"] + args)


if __name__ == "__main__":
    unittest.main()
