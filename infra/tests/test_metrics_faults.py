"""The fault proof must never restore over a concurrent live edit."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("metrics_faults", ROOT / "scripts/test-metrics-faults.py")
faults = importlib.util.module_from_spec(spec)
spec.loader.exec_module(faults)


class MetricsFaultIsolationTests(unittest.TestCase):
    def test_concurrent_edits_survive_success_and_interruption(self):
        for interrupted in (False, True):
            with self.subTest(interrupted=interrupted), tempfile.TemporaryDirectory() as directory:
                root = Path(directory) / "live"
                source = root / "crates/control-plane/src/metrics.rs"
                source.parent.mkdir(parents=True)
                source.write_text("original guard")
                workspaces = []
                original_mkdtemp = tempfile.mkdtemp

                def scoped_mkdtemp(suffix=None, prefix=None, dir=None):
                    return original_mkdtemp(suffix=suffix, prefix=prefix, dir=directory)

                def run(command, *, cwd, **kwargs):
                    workspaces.append(cwd)
                    copy = cwd / "crates/control-plane/src/metrics.rs"
                    self.assertNotEqual(copy, source)
                    contents = copy.read_text()
                    if contents == "original guard":
                        source.write_text("concurrent edit")
                        return subprocess.CompletedProcess(command, 0, "test proof ... ok", "")
                    self.assertEqual(contents, "injected fault")
                    if interrupted:
                        raise RuntimeError("interrupted")
                    return subprocess.CompletedProcess(command, 1, "test proof ... FAILED\nassertion failed", "")

                with mock.patch.object(faults, "ROOT", root), \
                     mock.patch.object(faults, "CASES", [("test", "metrics.rs", "original guard", "injected fault", "proof")]), \
                     mock.patch.object(faults.tempfile, "mkdtemp", side_effect=scoped_mkdtemp), \
                     mock.patch.object(faults.subprocess, "run", side_effect=run):
                    if interrupted:
                        with self.assertRaisesRegex(RuntimeError, "interrupted"):
                            faults.main()
                    else:
                        faults.main()
                self.assertEqual(source.read_text(), "concurrent edit")
                self.assertTrue(workspaces)
                self.assertTrue(all(not workspace.exists() for workspace in workspaces))


if __name__ == "__main__":
    unittest.main()
