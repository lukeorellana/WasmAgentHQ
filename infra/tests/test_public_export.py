"""Behavioral tests for the offline public export gate."""

import json
import importlib.util
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/public-export-hygiene.py"
SPEC = importlib.util.spec_from_file_location("public_export_hygiene", SCRIPT)
HYGIENE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(HYGIENE)
ENV = {
    **os.environ,
    "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.invalid",
    "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.invalid",
    "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
}


def command(*args, cwd=ROOT, check=False, env=ENV):
    return subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True, check=check)


def hygiene(*args, env=ENV):
    optimized = ["-O"] if sys.flags.optimize else []
    return command(sys.executable, *optimized, "-B", str(SCRIPT), *map(str, args), env=env)


class LicenseAndLinksTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "crate").mkdir()
        (self.root / "crate/Cargo.toml").write_text(
            '[package]\nname = "fixture"\nversion = "0.1.0"\nlicense = "Apache-2.0"\n'
        )
        (self.root / "package.json").write_text('{"name":"fixture","license":"Apache-2.0"}')
        (self.root / "package-lock.json").write_text(json.dumps({
            "lockfileVersion": 3,
            "packages": {"": {}, "node_modules/dependency": {"license": "MIT"}},
        }))
        (self.root / "Chart.yaml").write_text("annotations:\n  artifacthub.io/license: Apache-2.0\n")

    def test_rejects_incompatible_license(self):
        lock = self.root / "package-lock.json"
        data = json.loads(lock.read_text())
        data["packages"]["node_modules/dependency"]["license"] = "AGPL-3.0-only"
        lock.write_text(json.dumps(data))
        result = hygiene("audit-licenses", "--root", self.root)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("AGPL-3.0-only", result.stderr)
        data["packages"]["node_modules/dependency"]["license"] = "(AGPL-3.0-only OR MIT)"
        lock.write_text(json.dumps(data))
        self.assertEqual(hygiene("audit-licenses", "--root", self.root).returncode, 0)
        data["packages"]["node_modules/dependency"]["license"] = "(AGPL-3.0-only AND MIT)"
        lock.write_text(json.dumps(data))
        self.assertNotEqual(hygiene("audit-licenses", "--root", self.root).returncode, 0)

    def test_rejects_missing_project_license(self):
        (self.root / "package.json").write_text('{"name":"fixture"}')
        result = hygiene("audit-licenses", "--root", self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing or incompatible", result.stderr)

    def test_cargo_metadata_mode_reports_transitive_audit(self):
        cargo = self.root / "cargo"
        cargo.write_text(
            "#!" + sys.executable + "\n"
            "import json, sys\n"
            "assert '--locked' in sys.argv\n"
            "licenses = ['MIT/Apache-2.0', 'Apache-2.0 / MIT', 'MPL-2.0+', "
            "'CDLA-Permissive-2.0', 'Apache-2.0+', 'MIT+']\n"
            "print(json.dumps({'packages': [{'id': str(i), 'name': str(i), "
            "'version': '1.0', 'license': value} for i, value in enumerate(licenses)]}))\n"
        )
        cargo.chmod(0o755)
        env = {**ENV, "PATH": str(self.root) + os.pathsep + os.environ["PATH"]}
        result = hygiene("audit-licenses", "--root", self.root, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(json.loads(result.stdout)["rust_transitive_audited"])
        result = hygiene("audit-licenses", "--root", self.root, "--cargo-metadata", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(json.loads(result.stdout)["rust_transitive_audited"])
        cargo.write_text("#!" + sys.executable + "\nimport sys\nsys.exit(1)\n")
        result = hygiene("audit-licenses", "--root", self.root, "--cargo-metadata", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cargo metadata failed", result.stderr)

    def test_license_precedence_and_legacy_syntax(self):
        cases = {
            "MIT/Apache-2.0": True, "Apache-2.0 / MIT": True, "MPL-2.0+": True,
            "CDLA-Permissive-2.0": True, "Apache-2.0+": True, "MIT+": True,
            "GPL-3.0+": False, "AGPL-3.0-only": False,
            "MIT OR GPL-3.0-only AND AGPL-3.0-only": True,
            "(MIT OR GPL-3.0-only) AND AGPL-3.0-only": False,
            "MIT / GPL-3.0-only AND AGPL-3.0-only": True,
            "MIT AND GPL-3.0-only / AGPL-3.0-only": False,
            "Apache-2.0 WITH LLVM-exception": True,
            "MIT WITH LLVM-exception": False, "MIT/": False,
        }
        for expression, expected in cases.items():
            with self.subTest(expression=expression):
                self.assertEqual(HYGIENE.compatible_license(expression), expected)

    def test_missing_npm_license_requires_exact_audited_artifact(self):
        lock = self.root / "package-lock.json"
        data = json.loads(lock.read_text())
        data["packages"]["node_modules/dependency"] = {"version": "1.0.0"}
        lock.write_text(json.dumps(data))
        result = hygiene("audit-licenses", "--root", self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing license metadata", result.stderr)
        entry = next(iter(HYGIENE.NPM_LICENSE_EXCEPTIONS))
        path, name, version, integrity = entry
        audited_lock = self.root / path
        audited_lock.parent.mkdir(parents=True)
        audited_lock.write_text(json.dumps({"lockfileVersion": 3, "packages": {
            name: {"version": version, "integrity": integrity}}}))
        data["packages"]["node_modules/dependency"]["license"] = "MIT"
        lock.write_text(json.dumps(data))
        self.assertEqual(hygiene("audit-licenses", "--root", self.root).returncode, 0)
        audited_lock.write_text(json.dumps({"lockfileVersion": 3, "packages": {
            name: {"version": version, "integrity": integrity + "changed"}}}))
        result = hygiene("audit-licenses", "--root", self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing license metadata", result.stderr)

    def test_workspace_links_must_point_to_audited_project_manifests(self):
        lock = self.root / "package-lock.json"
        data = json.loads(lock.read_text())
        data["packages"]["node_modules/dependency"] = {"link": True, "resolved": "."}
        lock.write_text(json.dumps(data))
        self.assertEqual(hygiene("audit-licenses", "--root", self.root).returncode, 0)
        data["packages"]["node_modules/dependency"]["resolved"] = "missing"
        lock.write_text(json.dumps(data))
        result = hygiene("audit-licenses", "--root", self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unaudited npm workspace link", result.stderr)

    def test_sensitive_patterns(self):
        samples = (
            ("embedded credential", "API_" + "KEY=" + "supersecretapikey12345678"),
            ("embedded credential", "pass" + "word: " + "supersecretpassword12345678"),
            ("embedded credential", "access_" + "token = " + '"eyJabc123.eyJdef456.signature123"'),
            ("private key", "-----BEGIN " + "PGP PRIVATE KEY BLOCK-----"),
            ("private key", "-----BEGIN " + "ED25519 PRIVATE KEY-----"),
            ("Azure resource hostname", "my_" + "acr." + "azurecr.io"),
            ("Azure resource hostname", "cluster." + "region." + "azmk8s.io"),
        )
        for expected, sample in samples:
            with self.subTest(expected=expected, sample=sample):
                with self.assertRaisesRegex(ValueError, expected):
                    HYGIENE.scan_content("fixture", sample.encode())
        HYGIENE.scan_content("fixture", b"https://kubernetes.azure.com")
        HYGIENE.scan_content("fixture", b"https://cluster." + b"azmk8s.io")

    def test_subprocess_timeout_is_reported_without_traceback(self):
        stderr = io.StringIO()
        with (mock.patch.object(sys, "argv", ["hygiene", "verify-export", "--repo", str(self.root)]),
              mock.patch.object(HYGIENE, "git", side_effect=subprocess.TimeoutExpired("git", 60)),
              mock.patch.object(sys, "stderr", stderr)):
            self.assertEqual(HYGIENE.main(), 1)
        self.assertIn("timed out", stderr.getvalue())
        self.assertNotIn("Traceback", stderr.getvalue())

    def test_links_include_references_and_images(self):
        (self.root / "README.md").write_text("[ok][target]\n\n[target]: other.md\n![image](image.png)\n")
        (self.root / "other.md").write_text("# exists\n")
        (self.root / "image.png").write_bytes(b"fixture")
        self.assertEqual(hygiene("check-links", "--root", self.root).returncode, 0)
        (self.root / "README.md").write_text("[broken][target]\n\n[target]: absent.md\n")
        result = hygiene("check-links", "--root", self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("absent.md", result.stderr)
        result = hygiene("check-links", "--root", self.root / "absent")
        self.assertNotEqual(result.returncode, 0)


class ExportTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.base = Path(cls.temp.name)
        cls.source = cls.base / "source"
        cls.source.mkdir()
        result = command("git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", check=True)
        for name in set(result.stdout.split("\0")) - {""}:
            if "__pycache__" in Path(name).parts or name.endswith(".pyc"):
                continue
            src = ROOT / name
            if not src.is_file():
                continue
            dst = cls.source / name
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
        command("git", "init", "-q", "--initial-branch=main", cwd=cls.source, check=True)
        command("git", "add", "--all", cwd=cls.source, check=True)
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m",
                "test snapshot", cwd=cls.source, check=True)

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def setUp(self):
        self.temp_export = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp_export.cleanup)
        self.out = Path(self.temp_export.name) / "export"
        result = hygiene("export", "--source", self.source, "--out", self.out)
        self.assertEqual(result.returncode, 0, result.stderr)

    def verify(self):
        return hygiene("verify-export", "--repo", self.out)

    def commit_changes(self):
        command("git", "add", "--all", cwd=self.out, check=True)
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "-q",
                "--amend", "--no-edit", cwd=self.out, check=True)

    def test_export_and_verify_real_tree(self):
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.out / ".beads").exists())
        self.assertFalse((self.out / "AGENTS.md").exists())
        self.assertFalse((self.out / "CONTEXT.md").exists())
        self.assertTrue((self.out / "docs/development-coordination.md").is_file())
        second = Path(self.temp_export.name) / "second"
        result = hygiene("export", "--source", self.source, "--out", second)
        self.assertEqual(result.returncode, 0, result.stderr)
        first_hash = command("git", "rev-parse", "HEAD", cwd=self.out, check=True).stdout
        second_hash = command("git", "rev-parse", "HEAD", cwd=second, check=True).stdout
        self.assertEqual(first_hash, second_hash)

    def test_rejects_dolt_ref(self):
        head = command("git", "rev-parse", "HEAD", cwd=self.out, check=True).stdout.strip()
        command("git", "update-ref", "refs/dolt/data", head, cwd=self.out, check=True)
        result = self.verify()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("unexpected refs", result.stderr)

    def test_rejects_secret_and_internal_id(self):
        migration = self.out / ("migrations/0004_" + "browser" + "_bridge.sql")
        original = migration.read_bytes()
        samples = (
            ("private key", "-----BEGIN " + "PRIVATE KEY-----"),
            ("Azure resource hostname", "sensitive." + "azurecr.io"),
            ("Azure resource hostname", "private." + "azure.com"),
            ("subscription GUID", "/subscriptions/" + "12345678-1234-1234-1234-123456789abc"),
            ("subscription GUID", '"subscriptionId": "' + "12345678-1234-1234-1234-123456789abc" + '"'),
            ("subscription GUID", '"subscription": "' + "12345678-1234-1234-1234-123456789abc" + '"'),
            ("embedded credential", "api_" + "key = " + '"' + "a1b2c3d4e5f6g7h8" + '"'),
        )
        for expected, sample in samples:
            with self.subTest(expected=expected):
                migration.write_bytes(original + b"\n-- " + sample.encode())
                self.commit_changes()
                result = self.verify()
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(expected, result.stderr)
                migration.write_bytes(original)
                self.commit_changes()
        path = self.out / "unexpected.txt"
        path.write_text("".join(("wasm", "pilotrequests")))
        self.commit_changes()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("removed legacy identifier", result.stderr)
        path.unlink()
        migration.write_bytes(original + b"\n-- " + "".join(("wasm", "pilotrequests")).encode())
        self.commit_changes()
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_scans_commit_log(self):
        other = Path(self.temp_export.name) / "bad-message"
        result = hygiene("export", "--source", self.source, "--out", other,
                         "--commit-message", "-----BEGIN " + "PRIVATE KEY-----")
        self.assertEqual(result.returncode, 0, result.stderr)
        result = hygiene("verify-export", "--repo", other)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("commit log", result.stderr)

    def test_rejects_internal_files_and_multiple_commits(self):
        (self.out / ".beads").mkdir()
        self.assertNotEqual(self.verify().returncode, 0)
        (self.out / ".beads").rmdir()
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "--allow-empty",
                "-m", "second", cwd=self.out, check=True)
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exactly one commit", result.stderr)

    def test_rejects_broken_export_link(self):
        (self.out / "broken.md").write_text("[bad](missing.md)\n")
        self.commit_changes()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("broken local Markdown links", result.stderr)

    def test_rejects_dirty_and_archive_hidden_secret(self):
        (self.out / ".gitattributes").write_text("hidden.txt export-ignore\n")
        secret = self.out / "hidden.txt"
        secret.write_text("API_" + "KEY=" + "supersecretapikey12345678\n")
        self.commit_changes()
        secret.unlink()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("working tree and index must be clean", result.stderr)
        secret.write_text("API_" + "KEY=" + "supersecretapikey12345678\n")
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("embedded credential", result.stderr)

    def test_rejects_staged_changes(self):
        (self.out / "new.txt").write_text("staged\n")
        command("git", "add", "new.txt", cwd=self.out, check=True)
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("working tree and index must be clean", result.stderr)

    def test_untracked_required_file_does_not_satisfy_head(self):
        (self.out / "LICENSE").unlink()
        self.commit_changes()
        (self.out / "LICENSE").write_text("untracked\n")
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("working tree and index must be clean", result.stderr)
        (self.out / "LICENSE").unlink()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing required file in commit: LICENSE", result.stderr)

    def test_rejects_archive_hidden_broken_markdown(self):
        (self.out / ".gitattributes").write_text("hidden.md export-ignore\n")
        (self.out / "hidden.md").write_text("[broken](absent.md)\n")
        self.commit_changes()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("hidden.md: absent.md", result.stderr)

    def test_rejects_committed_symlink_and_gitlink(self):
        (self.out / "link").symlink_to("README.md")
        self.commit_changes()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("symlink", result.stderr)
        (self.out / "link").unlink()
        self.commit_changes()
        oid = command("git", "rev-parse", "HEAD", cwd=self.out, check=True).stdout.strip()
        command("git", "update-index", "--add", "--cacheinfo", f"160000,{oid},submodule",
                cwd=self.out, check=True)
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "-q", "--amend",
                "--no-edit", cwd=self.out, check=True)
        (self.out / "submodule").mkdir()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("gitlink", result.stderr)

    def test_rejects_nested_git_pointer_even_if_ignored(self):
        (self.out / ".gitignore").write_text("/nested/\n")
        self.commit_changes()
        (self.out / "nested").mkdir()
        (self.out / "nested/.git").write_text("gitdir: ../elsewhere\n")
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nested Git file", result.stderr)

    def test_export_rejects_dangling_symlinks_and_linked_parents(self):
        dangling = Path(self.temp_export.name) / "dangling"
        target = Path(self.temp_export.name) / "missing"
        dangling.symlink_to(target)
        for out in (dangling, dangling / "child", Path(self.temp_export.name) / "nonexistent" / ".." / "dangling"):
            result = hygiene("export", "--source", self.source, "--out", out)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(target.exists())
        target.mkdir()
        out = dangling / ".." / "hidden-export"
        result = hygiene("export", "--source", self.source, "--out", out)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((Path(self.temp_export.name) / "hidden-export").exists())

    def test_export_rejects_archive_links_before_extraction(self):
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
            with self.subTest(kind=kind):
                archive = io.BytesIO()
                with tarfile.open(fileobj=archive, mode="w") as tar:
                    member = tarfile.TarInfo("link")
                    member.type = kind
                    member.linkname = "target"
                    tar.addfile(member)
                out = Path(self.temp_export.name) / ("linked-" + kind.decode())
                with mock.patch.object(HYGIENE, "git", return_value=mock.Mock(stdout=archive.getvalue())):
                    with self.assertRaisesRegex(ValueError, "symlink or hardlink"):
                        HYGIENE.export(self.source, out, "test")
                self.assertFalse(out.exists())

    def test_rejects_grafted_secret_bearing_parent_history(self):
        marker = "".join(("-----", "BEGIN", " ", "PRIVATE", " ", "KEY", "-----"))
        (self.out / "secret.txt").write_text(f"{marker}\nfixture\n")
        command("git", "add", "secret.txt", cwd=self.out, check=True)
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "secret parent",
                cwd=self.out, check=True)
        (self.out / "secret.txt").unlink()
        command("git", "add", "-u", cwd=self.out, check=True)
        command("git", "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "clean child",
                cwd=self.out, check=True)
        head = command("git", "rev-parse", "HEAD", cwd=self.out, check=True).stdout.strip()
        grafts = self.out / ".git" / "info" / "grafts"
        grafts.write_text(f"{head}\n")
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("graft or shallow metadata", result.stderr)
        grafts.unlink()
        result = self.verify()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exactly one commit", result.stderr)


if __name__ == "__main__":
    unittest.main()
