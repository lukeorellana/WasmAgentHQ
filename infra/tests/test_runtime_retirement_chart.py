"""Retirement activation must not add a controller Pod or widen agent access."""
from pathlib import Path
import subprocess
import unittest
import yaml
ROOT=Path(__file__).resolve().parents[2]

def render(*extra):
    return subprocess.run(["helm","template","test",str(ROOT/"charts/wasmagenthq"),"--namespace","test",
        "--set-string","controller.image.digest=sha256:"+"a"*64,"--set-string","networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32",
        "--set","retirement.enabled=true",*extra],capture_output=True,text=True)

class RuntimeRetirementChartTests(unittest.TestCase):
    def test_priority_adds_only_scoped_pod_mutating_webhook(self):
        result=render("--set","retirement.aksKonnectivityIngress=true",
                      "--set-json","imagePullSecrets=[]",
                      "--set-string","priorityClassName=platform-development-standard")
        self.assertEqual(result.returncode,0,result.stderr)
        docs=[d for d in yaml.safe_load_all(result.stdout) if d]
        mutating=next(d for d in docs if d["kind"]=="MutatingWebhookConfiguration")
        validating=next(d for d in docs if d["kind"]=="ValidatingWebhookConfiguration")
        self.assertEqual(len(mutating["webhooks"]),2)
        self.assertEqual(len(validating["webhooks"]),1)
        hook=mutating["webhooks"][1]
        self.assertEqual(hook["name"],"mutate-pods.runtime.wasmagenthq.io")
        self.assertEqual(hook["objectSelector"],{"matchExpressions":[{"key":"core.spinkube.dev/app-name","operator":"Exists"}]})
        self.assertEqual(hook["namespaceSelector"],{})
        self.assertEqual(hook["matchConditions"],mutating["webhooks"][0]["matchConditions"])
        self.assertEqual(hook["failurePolicy"],"Fail")
        self.assertEqual(hook["sideEffects"],"NoneOnDryRun")
        self.assertEqual(hook["clientConfig"]["service"]["path"],"/mutate-pod")
        self.assertEqual(hook["rules"],[{"apiGroups":[""],"apiVersions":["v1"],"operations":["CREATE"],"resources":["pods"],"scope":"Namespaced"}])

    def test_aks_enforcer_cannot_add_selector_bypass_to_scoped_webhooks(self):
        result=render("--set","retirement.aksKonnectivityIngress=true")
        self.assertEqual(result.returncode,0,result.stderr)
        hooks=[d for d in yaml.safe_load_all(result.stdout) if d and d["kind"].endswith("WebhookConfiguration")]
        self.assertEqual(len(hooks),2)
        for doc in hooks:
            self.assertEqual(doc["metadata"].get("labels",{}).get("admissions.enforcer/disabled"),"true","AKS must not insert namespace-label bypass selectors into these scoped webhooks")
            hook=doc["webhooks"][0]
            self.assertEqual(hook["namespaceSelector"],{})
            self.assertEqual(hook["objectSelector"],{})
            self.assertEqual(hook["matchConditions"],[{"name":"managed-namespace","expression":"request.namespace == 'test'"}],"the opt-out must not expand webhook scope")

    def test_aks_proxy_admission_requires_both_namespace_and_pod_identity(self):
        result=render("--set","retirement.aksKonnectivityIngress=true")
        self.assertEqual(result.returncode,0,"the verified AKS API proxy needs a Pod identity rule: "+result.stderr)
        docs=list(yaml.safe_load_all(result.stdout))
        policies=[d for d in docs if d and d["kind"]=="NetworkPolicy" and d["metadata"]["name"].endswith("admission-ingress")]
        self.assertEqual(len(policies),1)
        self.assertEqual(policies[0]["spec"]["ingress"],[{"from":[{
            "namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"kube-system"}},
            "podSelector":{"matchLabels":{"app":"konnectivity-agent"}}
        }],"ports":[{"protocol":"TCP","port":8443}]}],"namespace and proxy labels must be ANDed, never separate broad peers")
        self.assertNotIn("0.0.0.0/0",result.stdout)
        for extra in (["--set","networkPolicy.enabled=false"],["--set-string","retirement.aksKonnectivityIngress=true"]):
            denied=render("--set","retirement.aksKonnectivityIngress=true",*extra)
            self.assertNotEqual(denied.returncode,0,"proxy activation must retain the network and typed opt-in gates")

    def test_activation_requires_explicit_api_server_ingress_sources(self):
        result=render()
        self.assertNotEqual(result.returncode,0,"retirement must refuse an unknown API server ingress source")
    def test_activation_shares_controller_and_protects_admission(self):
        result=render("--set-string","retirement.apiServerIngressCidrs[0]=192.0.2.2/32")
        self.assertEqual(result.returncode,0,result.stderr)
        docs=list(yaml.safe_load_all(result.stdout))
        hooks=[d for d in docs if d and d["kind"].endswith("WebhookConfiguration")]
        self.assertEqual(len(hooks),2,"retirement must install mutating and validating admission")
        for doc in hooks:
            self.assertEqual(doc["metadata"]["name"],"test-wasmagenthq-runtime-admission")
            self.assertEqual(len(doc["webhooks"]),1)
            hook=doc["webhooks"][0]
            self.assertEqual(hook["failurePolicy"],"Fail")
            self.assertEqual(hook["sideEffects"],"NoneOnDryRun")
            self.assertEqual(hook["matchConditions"],[{"name":"managed-namespace","expression":"request.namespace == 'test'"}])
            self.assertEqual(hook["namespaceSelector"],{})
            self.assertEqual(hook["objectSelector"],{})
            self.assertEqual(hook["clientConfig"]["service"]["port"],8443)
        deployments=[d for d in docs if d and d["kind"]=="Deployment"]
        self.assertEqual(len(deployments),1)
        containers=deployments[0]["spec"]["template"]["spec"]["containers"]
        self.assertEqual(len(containers),1)
        self.assertIn({"name":"admission","containerPort":8443},containers[0]["ports"])
        self.assertIn("RUNTIME_ADMISSION_CERT",[e["name"] for e in containers[0]["env"]])
        self.assertTrue(any(d and d["kind"]=="Certificate" for d in docs))
        role=next(d for d in docs if d and d["kind"]=="ClusterRole")
        self.assertEqual(role["rules"],[{"apiGroups":["admissionregistration.k8s.io"],"resources":["mutatingwebhookconfigurations","validatingwebhookconfigurations"],"resourceNames":["test-wasmagenthq-runtime-admission"],"verbs":["get"]}])
        policy=next(d for d in docs if d and d["kind"]=="NetworkPolicy" and d["metadata"]["name"].endswith("admission-ingress"))
        self.assertEqual(policy["spec"]["ingress"],[{"from":[{"ipBlock":{"cidr":"192.0.2.2/32"}}],"ports":[{"protocol":"TCP","port":8443}]}])
        self.assertNotIn("0.0.0.0/0",result.stdout)

    def test_namespaced_webhook_name_prevents_multi_namespace_collision(self):
        result=render("--set","retirement.namespacedWebhookName=true","--set-string","retirement.apiServerIngressCidrs[0]=192.0.2.2/32")
        self.assertEqual(result.returncode,0,result.stderr)
        docs=list(yaml.safe_load_all(result.stdout))
        hooks=[d for d in docs if d and d["kind"].endswith("WebhookConfiguration")]
        self.assertEqual(len(hooks),2)
        for doc in hooks:
            self.assertEqual(doc["metadata"]["name"],"test-wasmagenthq-test-runtime-admission")
        role=next(d for d in docs if d and d["kind"]=="ClusterRole")
        self.assertEqual(role["rules"],[{"apiGroups":["admissionregistration.k8s.io"],"resources":["mutatingwebhookconfigurations","validatingwebhookconfigurations"],"resourceNames":["test-wasmagenthq-test-runtime-admission"],"verbs":["get"]}])
        denied=render("--set-string","retirement.namespacedWebhookName=true","--set-string","retirement.apiServerIngressCidrs[0]=192.0.2.2/32")
        self.assertNotEqual(denied.returncode,0,"namespacedWebhookName must require a boolean")

    def test_retirement_cannot_disable_its_network_boundary(self):
        for extra in ([],["--set-string","retirement.apiServerIngressCidrs[0]=192.0.2.2/32"]):
            with self.subTest(extra=extra):
                result=render("--set","networkPolicy.enabled=false",*extra)
                self.assertNotEqual(result.returncode,0,"retirement must never activate without network policy protection")
