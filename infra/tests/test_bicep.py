#!/usr/bin/env python3
"""Static and compiler checks for the disposable AKS infrastructure."""
from pathlib import Path
import os
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]
BICEP = ROOT / "infra" / "aks" / "main.bicep"


class AksBicepTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = BICEP.read_text(encoding="utf-8")

    def test_targets_existing_resource_group_in_eastus2(self):
        self.assertIn("targetScope = 'resourceGroup'", self.source)
        self.assertRegex(self.source, r"param location string = 'eastus2'")

    def test_cluster_pins_kubernetes_1_34(self):
        self.assertRegex(self.source, r"param kubernetesVersion string = '1\.34'")
        cluster_properties = self.source.split("resource cluster", 1)[1]
        self.assertIn("kubernetesVersion: kubernetesVersion", cluster_properties)

    def test_cluster_is_single_small_ubuntu_node_with_identity_features(self):
        for required in (
            "count: 1",
            "vmSize: 'Standard_D2s_v5'",
            "osType: 'Linux'",
            "osSKU: 'Ubuntu'",
            "oidcIssuerProfile",
            "workloadIdentity",
        ):
            self.assertIn(required, self.source)

    def test_registry_is_basic_admin_enabled_without_role_assignments(self):
        self.assertIn("name: 'Basic'", self.source)
        self.assertIn("adminUserEnabled: true", self.source)
        self.assertNotIn("Microsoft.Authorization/roleAssignments", self.source)

    def test_bicep_compiles(self):
        completed = subprocess.run(
            ["az", "bicep", "build", "--file", str(BICEP), "--stdout"],
            cwd=ROOT,
            env={**os.environ, "DOTNET_SYSTEM_GLOBALIZATION_INVARIANT": "1"},
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn('"Microsoft.ContainerService/managedClusters"', completed.stdout)


if __name__ == "__main__":
    unittest.main()
