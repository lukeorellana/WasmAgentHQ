"""Offline restore verifier contracts, including linked task evidence."""
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "verify-postgres-restore.py"
FIXTURES = ROOT / "infra" / "tests" / "fixtures"
SPEC = importlib.util.spec_from_file_location("restore_verifier", SCRIPT)
VERIFIER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(VERIFIER)
HYGIENE_SPEC = importlib.util.spec_from_file_location("public_export_hygiene", ROOT / "scripts" / "public-export-hygiene.py")
HYGIENE = importlib.util.module_from_spec(HYGIENE_SPEC)
HYGIENE_SPEC.loader.exec_module(HYGIENE)
TABLES = (
    "policy_snapshots", "tasks", "attempts", "leases", "checkpoints",
    "operations", "parent_child_links", "results", "runtime_lifecycle",
    "runtime_admissions", "archive_bridge_submissions",
)


def entry(rows):
    encoded = sorted(json.dumps(row, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
                     for row in rows)
    return {"row_count": len(rows), "sha256": hashlib.sha256(
        b"".join(row + b"\n" for row in encoded)).hexdigest(), "rows": rows}


def manifest():
    rows = {
        "policy_snapshots": [{"id": "policy"}],
        "tasks": [{"id": "parent", "submission_key": "gate", "phase": "Completed",
                   "policy_snapshot_id": "policy"}, {"id": "child", "phase": "Completed"}],
        "attempts": [{"task_id": "parent", "fence": 1}, {"task_id": "child", "fence": 1}],
        "operations": [{"task_id": "child", "fence": 1, "capability": "model.invoke", "status": "Completed"}],
        "parent_child_links": [{"parent_task_id": "parent", "child_task_id": "child"}],
        "results": [{"task_id": "parent", "fence": 1}],
    }
    tables = {name: entry(rows.get(name, [])) for name in TABLES}
    return {"deleted_poc_disk_recoverable": False, "task_names": {"poc-deployment-gate": "parent"},
            "source": {"tables": copy.deepcopy(tables)}, "target": {"tables": copy.deepcopy(tables)}}


class RestoreVerifierTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=ROOT / "infra" / "tests")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.archive = self.root / "dump.pgdump"
        shutil.copyfile(FIXTURES / "complete.pgdump", self.archive)
        self.toc = self.root / "toc.txt"
        self.actual = FIXTURES / "complete.toc"
        self.data = self.root / "manifest.json"
        self.sql = self.root / "restore.sql"
        self.sql.write_text("--\n-- PostgreSQL database dump\n--\n\n"
                            + "".join(f"CREATE TABLE public.{name} (id text);\n" for name in TABLES),
                            encoding="utf-8")
        self.restore = self.root / "pg_restore"
        self.calls = self.root / "calls.txt"
        self.restore.write_text(
            '#!/bin/sh\nprintf "%s\\n" "$*" >> "$MOCK_CALLS"\n'
            'if [ "$1" = "--list" ]; then '
            'if [ "${MOCK_FAIL_LIST:-false}" = true ]; then echo "bad list" >&2; exit 1; fi; '
            '/bin/cat "$MOCK_TOC"; '
            'elif [ "$1" != "-f" ] || [ "$2" != "-" ]; then exit 2; '
            'elif [ "${MOCK_CORRUPT:-false}" = true ]; then echo "corrupt data" >&2; exit 1; '
            'else if [ -n "$MOCK_EXTRA_STDERR" ]; then /bin/cat "$MOCK_EXTRA_STDERR" >&2; fi; '
            '/bin/cat "$MOCK_SQL"; fi\n',
            encoding="utf-8")
        self.restore.chmod(0o755)
        shutil.copyfile(self.actual, self.toc)

    def run_verifier(self, data, *args, corrupt=False, fail_list=False, use_double=False,
                     path=None, extra_stderr="", legacy=True):
        self.data.write_text(json.dumps(data), encoding="utf-8")
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--archive", str(self.archive), "--toc", str(self.toc),
             "--manifest", str(self.data),
             *(["--schema-era", "historical"] if legacy else []),
             *(["--pg-restore-bin", str(self.restore)] if use_double else []), *args],
            env={**os.environ, "PATH": os.environ["PATH"] if path is None else path, "MOCK_CALLS": str(self.calls),
                 "MOCK_TOC": str(self.actual), "MOCK_CORRUPT": str(corrupt).lower(),
                 "MOCK_FAIL_LIST": str(fail_list).lower(), "MOCK_SQL": str(self.sql),
                 "MOCK_EXTRA_STDERR": str(extra_stderr)},
            text=True, capture_output=True, timeout=30)

    def test_additional_archive_tables_require_full_parity(self):
        entries = [line.strip() for line in self.actual.read_text().splitlines()
                   if line.strip() and not line.startswith(";")]
        name = "historical_records"
        entries.extend([f"900; 1259 900 TABLE public {name} owner",
                        f"910; 0 900 TABLE DATA public {name} owner"])
        toc = "; PostgreSQL database dump\n" + "\n".join(entries)
        data = manifest()
        for side in ("source", "target"):
            data[side]["tables"][name] = entry([{"id": "historic"}])
        with (mock.patch.object(VERIFIER.CustomArchive, "parse", return_value=entries),
              mock.patch.object(VERIFIER, "run_restore", return_value=toc),
              mock.patch.object(VERIFIER, "verify_restore_sql")):
            required = VERIFIER.verify_archive(self.archive, toc, "pg_restore", "historical")
        VERIFIER.verify_snapshots(data, None, required)
        data["target"]["tables"][name] = entry([{"id": "different"}])
        with self.assertRaisesRegex(VERIFIER.VerificationError, "historical_records source/restore"):
            VERIFIER.verify_snapshots(data, None, required)
        data["target"]["tables"].pop(name)
        with self.assertRaisesRegex(VERIFIER.VerificationError, "historical_records"):
            VERIFIER.verify_snapshots(data, None, required)

    def test_current_schema_requires_application_history(self):
        names = VERIFIER.CURRENT_TABLES
        entries = [f"{i}; 1259 {i} TABLE public {name} owner"
                   for i, name in enumerate(names, 1)]
        entries += [f"{i + 100}; 0 {i} TABLE DATA public {name} owner"
                    for i, name in enumerate(names, 1)]
        entries = [entry for entry in entries if "public app_task_transitions " not in entry]
        toc = "; PostgreSQL database dump\n" + "\n".join(entries)
        with (mock.patch.object(VERIFIER.CustomArchive, "parse", return_value=entries),
              mock.patch.object(VERIFIER, "run_restore", return_value=toc),
              mock.patch.object(VERIFIER, "verify_restore_sql"),
              self.assertRaisesRegex(VERIFIER.VerificationError, "app_task_transitions")):
            VERIFIER.verify_archive(self.archive, toc, "pg_restore", "current")

    def test_valid_parity_and_linked_completed_task(self):
        result = self.run_verifier(manifest(), "--require-completed-task", "gate")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("verification passed", result.stdout)
        result = self.run_verifier(manifest(), "--require-completed-task", "parent")
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.run_verifier(manifest(), "--require-completed-task", "poc-deployment-gate")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_tables_in_archive_or_target_are_rejected(self):
        shutil.copyfile(FIXTURES / "incomplete.pgdump", self.archive)
        shutil.copyfile(FIXTURES / "incomplete.toc", self.toc)
        result = self.run_verifier(manifest())
        self.assertEqual(result.returncode, 1)
        self.assertIn("source tables absent from archive", result.stderr)
        shutil.copyfile(FIXTURES / "complete.pgdump", self.archive)
        shutil.copyfile(self.actual, self.toc)
        data = manifest()
        del data["target"]["tables"]["leases"]
        result = self.run_verifier(data)
        self.assertEqual(result.returncode, 1)
        self.assertIn("target schema missing tables", result.stderr)

    def test_archive_missing_table_data_entries_is_incomplete(self):
        # sdlc-allow-source-read: Reads are binary archive/TOC fixtures and generated mock logs/SQL only; no source is read.
        self.archive.write_bytes(self.archive.read_bytes().replace(b"TABLE DATA", b"TABLE DATO"))
        self.toc.write_text(self.toc.read_text().replace("TABLE DATA", "TABLE DATO"), encoding="utf-8")
        result = self.run_verifier(manifest())
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing TABLE DATA entries", result.stderr)

    def test_bad_archive_and_toc_are_rejected(self):
        original = self.archive.read_bytes()
        for damaged in (original[:0], original[:5], original[:100], original[:-1]):
            self.archive.write_bytes(damaged)
            self.assertNotEqual(self.run_verifier(manifest()).returncode, 0)
        self.archive.write_bytes(original)
        self.toc.write_text("; missing header\n", encoding="utf-8")
        self.assertNotEqual(self.run_verifier(manifest()).returncode, 0)
        self.toc.write_text(self.actual.read_text().replace("public attempts", "public forged", 1),
                            encoding="utf-8")
        self.assertIn("TOC does not match", self.run_verifier(manifest()).stderr)

    def test_real_pg_restore_with_complete_and_damaged_fixtures(self):
        complete = (FIXTURES / "complete.pgdump").read_bytes()
        incomplete = (FIXTURES / "incomplete.pgdump").read_bytes()
        position = complete.find(b"\x78\x9c")
        self.assertGreater(position, 0)
        corrupted = bytearray(complete)
        corrupted[position + 3] ^= 0xff
        self.assertEqual(complete.count(b"CREATE TABLE public.tasks"), 2)
        bad_definition = complete.replace(b"CREATE TABLE public.tasks", b"CREATE TABLX public.tasks")
        cases = (
            ("complete", complete, "complete.toc", None),
            ("truncated", complete[:position + 4], "complete.toc", "truncated custom archive"),
            ("corrupted zlib", corrupted, "complete.toc", "compressed data"),
            ("corrupted definition", bad_definition, "complete.toc", "invalid public CREATE TABLE definition for tasks"),
            ("incomplete", incomplete, "incomplete.toc", "source tables absent from archive"),
        )
        for name, archive, toc, error in cases:
            with self.subTest(name=name):
                self.archive.write_bytes(archive)
                shutil.copyfile(FIXTURES / toc, self.toc)
                # Exercise the actual archive reader even when our parser fails first.
                for args in (("--list",), ("-f", "-")):
                    restored = subprocess.run(["pg_restore", *args, str(self.archive)],
                                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
                    if name in ("complete", "corrupted definition", "incomplete"):
                        self.assertEqual(restored.returncode, 0, restored.stderr)
                result = self.run_verifier(manifest())
                if error is None:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("verification passed", result.stdout)
                else:
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(error, result.stderr)
                if name == "corrupted definition":
                    with self.archive.open("rb") as stream:
                        with self.assertRaisesRegex(VERIFIER.VerificationError, error):
                            VERIFIER.CustomArchive(stream).parse()
                    with self.assertRaisesRegex(VERIFIER.VerificationError, "missing public CREATE TABLE"):
                        VERIFIER.verify_restore_sql("pg_restore", self.archive, TABLES)

    def test_complete_fixture_contains_only_sanitized_rows(self):
        restored = subprocess.run(["pg_restore", "-f", "-", str(self.archive)],
                                  capture_output=True, text=True, check=True, timeout=30)
        self.assertIn("row-archive_bridge_submissions", restored.stdout)
        for identifier in HYGIENE.LEGACY_IDENTIFIERS:
            with self.subTest(identifier=identifier):
                self.assertNotIn(identifier, restored.stdout.lower())

    def test_truncated_zlib_stream_is_rejected(self):
        data = bytearray(self.archive.read_bytes())
        position = data.find(b"\x78\x9c")
        self.assertGreater(position, 5)
        length = int.from_bytes(data[position - 4:position], "little")
        self.assertGreater(length, 1)
        data[position - 4:position] = (length - 1).to_bytes(4, "little")
        del data[position + length - 1]
        self.archive.write_bytes(data)
        result = self.run_verifier(manifest())
        self.assertIn("truncated or invalid compressed data", result.stderr)

    def test_seekable_offsets_and_rewritten_toc_are_verified(self):
        data = self.archive.read_bytes()
        with self.archive.open("rb") as stream:
            reader = VERIFIER.CustomArchive(stream)
            reader.read(8)
            reader.int_size = reader.byte()
            reader.read(3)
            for _ in range(7):
                reader.integer()
            for _ in range(3):
                reader.string()
            toc_start = stream.tell()
        trailing_start = data.find(data[toc_start:toc_start + 30], toc_start + 1)
        self.assertGreater(trailing_start, toc_start)
        rewritten = data[trailing_start:]
        toc_end = toc_start + len(rewritten)
        self.assertGreater(toc_end, toc_start)
        seekable = data[:toc_start] + rewritten + data[toc_end:trailing_start]
        self.archive.write_bytes(seekable)
        result = self.run_verifier(manifest())
        self.assertEqual(result.returncode, 0, result.stderr)

        offset_pos = next(index for index in range(toc_start, toc_end)
                          if data[index] == 1 and seekable[index] == 2)
        damaged = bytearray(seekable)
        damaged[offset_pos + 1] ^= 1
        self.archive.write_bytes(damaged)
        self.assertIn("offset mismatch", self.run_verifier(manifest()).stderr)
        damaged = bytearray(data)
        damaged[-1] ^= 1
        self.archive.write_bytes(damaged)
        self.assertIn("rewritten custom archive TOC", self.run_verifier(manifest()).stderr)

    def test_restore_modes_and_no_silent_fallback(self):
        result = self.run_verifier(manifest(), corrupt=True, use_double=True)
        self.assertIn("pg_restore failed: corrupt data", result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(),
                         [f"--list {self.archive}", f"-f - {self.archive}"])
        result = self.run_verifier(manifest(), fail_list=True, use_double=True)
        self.assertIn("pg_restore failed: bad list", result.stderr)
        result = self.run_verifier(manifest(), path="")
        self.assertIn("pg_restore not found", result.stderr)
        result = self.run_verifier(manifest(), "--pg-restore-bin", str(self.root / "missing"))
        self.assertIn("cannot run pg_restore", result.stderr)
        result = self.run_verifier(manifest(), "--allow-builtin-pgdmp-parser")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unrecognized arguments", result.stderr)

    def test_pg_restore_subprocess_requires_dump_header(self):
        self.sql.write_text("", encoding="utf-8")
        result = self.run_verifier(manifest(), use_double=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("lacks PostgreSQL database dump header", result.stderr)

    def test_unsupported_version_and_compression_are_rejected(self):
        original = self.archive.read_bytes()
        for offset, value, message in ((6, 17, "unsupported custom archive version"),
                                       (11, 3, "unsupported custom archive compression")):
            data = bytearray(original)
            data[offset] = value
            self.archive.write_bytes(data)
            result = self.run_verifier(manifest())
            self.assertIn(message, result.stderr)

    def test_pg_restore_toc_mismatch_is_rejected(self):
        with mock.patch.object(VERIFIER, "run_restore", return_value="; PostgreSQL database dump\n"):
            with self.assertRaisesRegex(VERIFIER.VerificationError, "TOC does not match pg_restore"):
                VERIFIER.verify_archive(self.archive, self.toc.read_text(), "pg_restore", "historical")

    def verify_sql_output(self, sql, required_tables=TABLES):
        process = mock.Mock()
        process.stdout = io.BytesIO(sql.encode())
        process.stderr = io.BytesIO()
        process.wait.return_value = 0
        with mock.patch.object(VERIFIER.subprocess, "Popen", return_value=process):
            VERIFIER.verify_restore_sql("pg_restore", self.archive, required_tables)

    def test_pg_restore_sql_requires_extra_archive_tables(self):
        sql = self.sql.read_text(encoding="utf-8")
        required = TABLES + ("historical_records",)
        with self.assertRaisesRegex(VERIFIER.VerificationError, "missing public CREATE TABLE.*historical_records"):
            self.verify_sql_output(sql, required)
        self.verify_sql_output(sql + "CREATE TABLE public.historical_records (id text);\n", required)

    def test_pg_restore_requires_nonempty_sql_and_all_public_tables(self):
        complete = self.sql.read_text(encoding="utf-8")
        for sql, message in (
            ("", "lacks PostgreSQL database dump header"),
            ("-- PostgreSQL database dump\n", "missing public CREATE TABLE"),
            (complete.replace("CREATE TABLE public.tasks (id text);\n", ""),
             "missing public CREATE TABLE"),
            (complete.replace("CREATE TABLE public.tasks", "CREATE TABLE private.tasks"),
             "missing public CREATE TABLE"),
            (complete.replace("CREATE TABLE public.tasks", 'CREATE TABLE "public"."TASKS"'),
             "missing public CREATE TABLE"),
            (complete.replace("CREATE TABLE public.tasks (id text);", "CREATE TABLE public.tasks ("),
             "missing public CREATE TABLE"),
        ):
            with self.subTest(sql=sql[:50]):
                with self.assertRaisesRegex(VERIFIER.VerificationError, message):
                    self.verify_sql_output(sql)

    def test_pg_restore_sql_versions_and_streamed_copy_data(self):
        self.sql.write_text(
            "--\n-- PostgreSQL database dump\n--\n"
            "-- Dumped from database version 17.12\n"
            "SET search_path = public, pg_catalog;\n"
            + "".join(f'CREATE TABLE "{name}" (id text);\n' for name in TABLES[:-1])
            + f'CREATE TABLE "public"."{TABLES[-1]}" (id text);\n'
            + "COPY public.tasks (id) FROM stdin;\n" + "x" * 200000 + "\n\\.\n",
            encoding="utf-8")
        self.verify_sql_output(self.sql.read_text(encoding="utf-8"))
        sql = self.sql.read_text(encoding="utf-8")
        sql = sql.replace(f'CREATE TABLE "public"."{TABLES[-1]}" (id text);\n', "")
        sql += f"COPY public.tasks (id) FROM stdin;\nCREATE TABLE public.{TABLES[-1]} (id text);\n\\.\n"
        with self.assertRaisesRegex(VERIFIER.VerificationError, "missing public CREATE TABLE"):
            self.verify_sql_output(sql)

    def test_pg_restore_drains_large_stderr_while_reading_sql(self):
        extra_stderr = self.root / "warnings.txt"
        extra_stderr.write_text("warning\n" * 30000, encoding="utf-8")
        result = self.run_verifier(manifest(), extra_stderr=extra_stderr, use_double=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_count_or_digest_mismatch_and_forged_evidence_are_rejected(self):
        for field, value in (("row_count", 2), ("sha256", "a" * 64)):
            data = manifest()
            for side in ("source", "target"):
                data[side]["tables"]["leases"] = {"row_count": 1, "sha256": "b" * 64}
            data["target"]["tables"]["leases"][field] = value
            result = self.run_verifier(data)
            self.assertEqual(result.returncode, 1)
            self.assertIn("source/restore count or digest mismatch", result.stderr)
        data = manifest()
        data["target"]["tables"]["tasks"]["rows"][0]["phase"] = "Running"
        result = self.run_verifier(data, "--require-completed-task", "gate")
        self.assertIn("rows do not match count and digest", result.stderr)

    def test_missing_or_unrelated_delegation_and_incomplete_task_are_rejected(self):
        for bad_rows in ([], [{"parent_task_id": "other", "child_task_id": "child"}]):
            data = manifest()
            for side in ("source", "target"):
                data[side]["tables"]["parent_child_links"] = entry(bad_rows)
            result = self.run_verifier(data, "--require-completed-task", "gate")
            self.assertEqual(result.returncode, 1)
            self.assertIn("task", result.stderr)
        data = manifest()
        for side in ("source", "target"):
            tasks = data[side]["tables"]["tasks"]["rows"]
            tasks[0]["phase"] = "Running"
            data[side]["tables"]["tasks"] = entry(tasks)
        self.assertNotEqual(self.run_verifier(data, "--require-completed-task", "gate").returncode, 0)
        data = manifest()
        for side in ("source", "target"):
            data[side]["tables"]["operations"] = entry([
                {"task_id": "unrelated", "fence": 1, "status": "Completed"}
            ])
        result = self.run_verifier(data, "--require-completed-task", "gate")
        self.assertIn("completed task or child operation is missing", result.stderr)

    def test_false_deleted_disk_recovery_claim_is_rejected(self):
        data = manifest()
        data["deleted_poc_disk_recoverable"] = True
        result = self.run_verifier(data)
        self.assertEqual(result.returncode, 1)
        self.assertIn("deleted POC disk", result.stderr)


if __name__ == "__main__":
    unittest.main()
