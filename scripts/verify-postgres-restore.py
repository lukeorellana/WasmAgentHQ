#!/usr/bin/env python3
"""Verify an offline PostgreSQL custom archive and its independently captured snapshots.

Usage: python3 scripts/verify-postgres-restore.py --archive dump.pgdump --toc toc.txt
       --manifest parity.json [--require-completed-task SUBMISSION_KEY_OR_ID]

Capture toc.txt with a leading '; PostgreSQL database dump' line followed by
`pg_restore --list dump.pgdump`. The verifier also runs pg_restore itself, checks
the supplied TOC against the archive, and reads all archive data to detect damage.
Its SQL output must contain a PostgreSQL dump header and CREATE TABLE statements
for the required public tables; it is checked incrementally, not retained.
pg_restore is required; --pg-restore-bin selects a particular executable.
The built-in parser supports custom archive versions 1.10–1.16 with uncompressed
or zlib-compressed data; other versions and compression methods fail closed.

Manifest: {"deleted_poc_disk_recoverable": false, "source": {"tables": {...}},
"target": {"tables": {...}}}. Each required public table entry contains
{"row_count": N, "sha256": "<64 lowercase hex>"}. The target entries represent
the restored schema. The same canonical digest must be computed independently
on each side: encode each row as compact UTF-8 JSON with sorted object keys,
sort these encoded rows bytewise, append a newline to each, and SHA-256 the
concatenation. Preserve duplicate rows. Values must be represented consistently.
Every public table in the archive is checked against both snapshots, including
historical tables. Schema eras do not verify migration history; operators must
independently establish the source schema version.

For task verification, include the complete `rows` array for the six evidence
tables on BOTH sides. Counts and digests are recomputed from those arrays, so
the task and delegation evidence cannot be unrelated to the table snapshots.
For a Kubernetes task name, include `task_names: {"name": "<durable task id>"}`
from the independently captured Kubernetes/journal correlation. Durable task IDs
and submission keys can be supplied directly without this mapping.
These are operator-supplied observations, not proof of their provenance.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import zlib

TABLES = (
    "policy_snapshots", "tasks", "attempts", "leases", "checkpoints",
    "operations", "parent_child_links", "results", "runtime_lifecycle",
    "runtime_admissions",
)
POLICY_TABLE = "provider_runtime_policy"
CURRENT_TABLES = TABLES + (
    POLICY_TABLE, "app_task_submissions", "app_task_transition_state", "app_task_transitions",
)
EVIDENCE_TABLES = (
    "policy_snapshots", "tasks", "attempts", "operations", "parent_child_links", "results",
)
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
TOC_ENTRY = re.compile(r"^\s*\d+;\s+\d+\s+\d+\s+(TABLE(?: DATA)?)\s+(\S+)\s+(\S+)\s+")
CREATE_TABLE = re.compile(
    rb'^[ \t]*CREATE[ \t]+(?:UNLOGGED[ \t]+)?TABLE[ \t]+'
    rb'(?:IF[ \t]+NOT[ \t]+EXISTS[ \t]+)?(?:ONLY[ \t]+)?'
    rb'(?:(?P<schema>"public"|public)[ \t]*\.[ \t]*)?'
    rb'(?P<table>"[a-z_][a-z_0-9]*"|[a-z_][a-z_0-9]*)[ \t]*(?:\(|OF\b|PARTITION[ \t]+OF\b)',
    re.IGNORECASE,
)
SEARCH_PATH = re.compile(rb'^[ \t]*SET[ \t]+search_path[ \t]*(?:=|TO)[ \t]*(.*)', re.IGNORECASE)
PATH_SCHEMA = re.compile(rb'("[^"]+"|[a-z_][a-z_0-9$]*)[ \t]*(?:,|;)', re.IGNORECASE)
CREATE_HEAD = re.compile(rb"^[ \t]*CREATE[ \t]+(?:UNLOGGED[ \t]+)?TABLE[ \t]+", re.IGNORECASE)


class VerificationError(Exception):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise VerificationError(message)


def canonical_digest(rows: list) -> str:
    encoded = sorted(
        json.dumps(row, sort_keys=True, separators=(",", ":"), ensure_ascii=False,
                   allow_nan=False).encode("utf-8")
        for row in rows
    )
    return hashlib.sha256(b"".join(row + b"\n" for row in encoded)).hexdigest()


def toc_tables(toc: str, kind: str) -> set[str]:
    return {
        match.group(3)
        for line in toc.splitlines()
        if (match := TOC_ENTRY.match(line)) and match.group(1) == kind and match.group(2) == "public"
    }


def sql_identifier(value: bytes) -> bytes:
    return value[1:-1] if value.startswith(b'"') else value.lower()


class CustomArchive:
    """Read the PostgreSQL custom archive framing, TOC, and every data block."""

    def __init__(self, stream):
        self.stream = stream
        self.size = stream.seek(0, 2)
        stream.seek(0)

    def read(self, length: int) -> bytes:
        require(0 <= length <= self.size - self.stream.tell(), "truncated custom archive")
        data = self.stream.read(length)
        require(len(data) == length, "truncated custom archive")
        return data

    def byte(self) -> int:
        return self.read(1)[0]

    def integer(self) -> int:
        sign = self.byte()
        require(sign in (0, 1), "invalid custom archive integer sign")
        value = int.from_bytes(self.read(self.int_size), "little")
        return -value if sign else value

    def string(self) -> str | None:
        length = self.integer()
        require(length >= -1, "invalid custom archive string length")
        if length == -1:
            return None
        data = self.read(length)
        require(b"\0" not in data, "invalid custom archive string")
        try:
            return data.decode("utf-8")
        except UnicodeDecodeError as error:
            raise VerificationError("unsupported non-UTF-8 custom archive TOC") from error

    def data(self) -> None:
        decoder = zlib.decompressobj() if self.compression else None
        while True:
            length = self.integer()
            require(length >= 0, "invalid custom archive data block length")
            if not length:
                break
            while length:
                chunk = self.read(min(length, 65536))
                length -= len(chunk)
                if decoder:
                    try:
                        while chunk:
                            decoder.decompress(chunk, 65536)
                            require(not decoder.unused_data, "trailing compressed block data")
                            chunk = decoder.unconsumed_tail
                    except zlib.error as error:
                        raise VerificationError(f"invalid compressed data: {error}") from error
        if decoder:
            require(decoder.eof, "truncated or invalid compressed data")

    def parse(self) -> list[str]:
        require(self.read(5) == b"PGDMP", "archive is empty, truncated, or not a custom dump")
        version = tuple(self.read(3))
        require(version[0] == 1 and 10 <= version[1] <= 16,
                f"unsupported custom archive version {version}")
        self.int_size, off_size = self.byte(), self.byte()
        require(1 <= self.int_size <= 8 and 1 <= off_size <= 8,
                "unsupported custom archive integer or offset size")
        require(self.byte() == 1, "archive is not in custom format")
        self.compression = self.byte() if version >= (1, 15, 0) else int(self.integer() != 0)
        require(self.compression in (0, 1), "unsupported custom archive compression")
        for _ in range(7):
            self.integer()
        for _ in range(3):
            require(self.string() is not None, "invalid custom archive header")

        toc_start = self.stream.tell()
        count = self.integer()
        require(0 <= count <= (self.size - self.stream.tell()) // 20,
                "invalid custom archive TOC count")
        entries = {}
        selected = []
        for _ in range(count):
            dump_id, dumper = self.integer(), self.integer()
            require(dump_id > 0 and dump_id not in entries and dumper in (0, 1),
                    "invalid or duplicate custom archive TOC entry")
            tableoid, oid = self.string(), self.string()
            tag, desc = self.string(), self.string()
            require(tableoid is not None and tableoid.isascii() and tableoid.isdecimal()
                    and oid is not None and oid.isascii() and oid.isdecimal()
                    and tag is not None and desc is not None, "invalid custom archive TOC fields")
            require(desc != "TABLE DATA" or dumper == 1, "TABLE DATA has no archive data")
            if version >= (1, 11, 0):
                require(self.integer() in (1, 2, 3, 4), "invalid custom archive TOC section")
            definition = self.string()
            self.string()  # drop statement
            self.string()  # copy statement
            namespace = self.string()
            if desc == "TABLE" and namespace == "public":
                match = CREATE_TABLE.match((definition or "").encode("utf-8"))
                require(match is not None and match.group("schema") is not None
                        and sql_identifier(match.group("schema")) == b"public"
                        and sql_identifier(match.group("table")) == tag.encode()
                        and definition.rstrip().endswith(";"),
                        f"invalid public CREATE TABLE definition for {tag}")
            self.string()  # tablespace
            if version >= (1, 14, 0):
                self.string()  # table access method
            if version >= (1, 16, 0):
                self.integer()  # relation kind
            owner = self.string()
            require(self.string() in ("true", "false"), "invalid custom archive OIDs flag")
            while True:
                dependency = self.string()
                if dependency is None:
                    break
                require(dependency.isascii() and dependency.isdecimal() and int(dependency) > 0,
                        "invalid custom archive dependency")
            offset_position = self.stream.tell()
            state = self.byte()
            offset = int.from_bytes(self.read(off_size), "little")
            require(state in (1, 2, 3), "invalid custom archive data offset state")
            require((dumper and state in (1, 2)) or (not dumper and state == 3),
                    "custom archive data offset does not match TOC")
            entries[dump_id] = (state, offset, desc, offset_position)
            special = desc in ("ENCODING", "STDSTRINGS", "SEARCHPATH", "DATABASE", "DATABASE PROPERTIES") or (
                desc == "<Init>" and tag == "Max OID")
            database_property = desc in ("ACL", "COMMENT", "SECURITY LABEL") and tag.startswith("DATABASE ")
            data_entry = dumper or desc in ("SEQUENCE SET", "BLOB", "BLOB METADATA") or (
                desc in ("ACL", "COMMENT", "SECURITY LABEL") and tag.startswith("LARGE OBJECT"))
            schema_entry = bool(definition) and not definition.startswith("-- load via partition root ")
            if not special and not database_property and (data_entry or schema_entry):
                clean = lambda text: text.replace("\n", " ").replace("\r", " ")
                selected.append(f"{dump_id}; {int(tableoid)} {int(oid)} {desc} "
                                f"{clean(namespace) if namespace is not None else '-'} "
                                f"{clean(tag)} {clean(owner or '')}".strip())

        toc_end = self.stream.tell()
        found = {}
        while self.stream.tell() < self.size:
            position = self.stream.tell()
            kind = self.byte()
            if kind not in (1, 3):
                # Some seekable outputs opened in append mode contain pg_dump's
                # rewritten TOC at EOF rather than in its original location.
                self.stream.seek(position)
                require(all(state != 2 for state, _, _, _ in entries.values())
                        and self.size - position == toc_end - toc_start,
                        "invalid trailing custom archive data")
                trailing = self.read(toc_end - toc_start)
                self.stream.seek(toc_start)
                expected = bytearray(self.read(toc_end - toc_start))
                for dump_id, block_pos in found.items():
                    state, _, _, offset_position = entries[dump_id]
                    require(state == 1, "invalid rewritten custom archive TOC")
                    start = offset_position - toc_start
                    expected[start:start + 1 + off_size] = bytes([2]) + block_pos.to_bytes(off_size, "little")
                require(trailing == expected, "invalid rewritten custom archive TOC")
                self.stream.seek(self.size)
                break
            dump_id = self.integer()
            require(kind in (1, 3) and dump_id in entries and dump_id not in found,
                    "invalid or duplicate custom archive data block")
            state, offset, desc, _ = entries[dump_id]
            require(state in (1, 2) and (state != 2 or offset == position),
                    "custom archive data block offset mismatch")
            require((kind == 3) == (desc in ("BLOBS", "BLOB DATA")),
                    "custom archive data block type mismatch")
            found[dump_id] = position
            if kind == 1:
                self.data()
            else:
                oids = set()
                while True:
                    oid = self.integer()
                    require(oid >= 0 and oid not in oids, "invalid large object ID")
                    if not oid:
                        break
                    oids.add(oid)
                    self.data()
        require(found.keys() == {key for key, (state, _, _, _) in entries.items() if state in (1, 2)},
                "custom archive is missing data blocks")
        return selected


def run_restore(binary: str, *args: str) -> str:
    try:
        result = subprocess.run([binary, *args], text=True, capture_output=True, check=False)
    except OSError as error:
        raise VerificationError(f"cannot run pg_restore: {error}") from error
    require(result.returncode == 0, f"pg_restore failed: {result.stderr.strip()}")
    return result.stdout or ""


def verify_restore_sql(binary: str, archive: Path, required_tables=CURRENT_TABLES) -> None:
    try:
        process = subprocess.Popen([binary, "-f", "-", str(archive)],
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError as error:
        raise VerificationError(f"cannot run pg_restore: {error}") from error

    stderr = bytearray()

    def drain_stderr() -> None:
        while chunk := process.stderr.read(65536):
            if len(stderr) < 65536:
                stderr.extend(chunk[:65536 - len(stderr)])

    reader = threading.Thread(target=drain_stderr)
    reader.start()
    header = False
    tables = set()
    public_path = False
    in_copy = False
    continuation = False
    pending_table = None

    try:
        while line := process.stdout.readline(65536):
            if not continuation:
                if in_copy:
                    if line.rstrip(b"\r\n") == b"\\.":
                        in_copy = False
                else:
                    if line.strip() == b"-- PostgreSQL database dump":
                        header = True
                    if match := SEARCH_PATH.match(line):
                        path_schema = PATH_SCHEMA.match(match.group(1))
                        public_path = bool(path_schema and sql_identifier(path_schema.group(1)) == b"public")
                    if match := CREATE_TABLE.match(line):
                        schema = match.group("schema")
                        pending_table = None
                        if (schema is not None and sql_identifier(schema) == b"public") or (
                                schema is None and public_path):
                            pending_table = sql_identifier(match.group("table")).decode("ascii")
                    elif CREATE_HEAD.match(line):
                        pending_table = None
                    if re.match(rb"^[ \t]*COPY[ \t]+", line, re.IGNORECASE):
                        pending_table = None
                        in_copy = True
            if pending_table and not in_copy and (line.endswith(b"\n") or len(line) < 65536):
                if not line.lstrip().startswith(b"--") and line.rstrip().endswith(b";"):
                    tables.add(pending_table)
                    pending_table = None
            continuation = not line.endswith(b"\n")
    finally:
        process.stdout.close()
        returncode = process.wait()
        reader.join()
        process.stderr.close()
    error = stderr.decode("utf-8", errors="replace").strip()
    require(returncode == 0, f"pg_restore failed: {error}")
    require(header, "pg_restore SQL output lacks PostgreSQL database dump header")
    missing = set(required_tables) - tables
    require(not missing, f"pg_restore SQL output missing public CREATE TABLE statements: {sorted(missing)}")
    require(tables == set(required_tables),
            f"pg_restore SQL output has public tables absent from archive: {sorted(tables - set(required_tables))}")


def verify_archive(archive: Path, toc: str, restore_bin: str | None,
                   schema_era: str = "current") -> tuple[str, ...]:
    require(any(line.strip() in ("; PostgreSQL database dump", "-- PostgreSQL database dump")
                for line in toc.splitlines()), "TOC lacks PostgreSQL database dump header")
    with archive.open("rb") as stream:
        actual_entries = CustomArchive(stream).parse()
    supplied_entries = [line.strip() for line in toc.splitlines() if re.match(r"^\s*\d+;", line)]
    require(supplied_entries == actual_entries, "TOC does not match the archive")
    archive_toc = "\n".join(actual_entries)
    archive_tables = toc_tables(archive_toc, "TABLE") | toc_tables(archive_toc, "TABLE DATA")
    require(schema_era in ("current", "historical"),
            f"unknown schema era: {schema_era}")
    required_base = CURRENT_TABLES if schema_era == "current" else TABLES
    require(set(required_base) <= archive_tables,
            f"export TOC missing TABLE entries: {sorted(set(required_base) - archive_tables)}")
    required_tables = tuple(sorted(archive_tables))
    for kind in ("TABLE", "TABLE DATA"):
        missing = set(required_tables) - toc_tables(archive_toc, kind)
        require(not missing, f"export TOC missing {kind} entries: {sorted(missing)}")
    binary = restore_bin if restore_bin is not None else shutil.which("pg_restore")
    require(binary is not None, "pg_restore not found on PATH")
    actual = run_restore(binary, "--list", str(archive))
    pg_entries = [line.strip() for line in actual.splitlines() if re.match(r"^\s*\d+;", line)]
    require(supplied_entries == pg_entries, "TOC does not match pg_restore output")
    verify_restore_sql(binary, archive, required_tables)
    return required_tables


def verify_snapshots(manifest: dict, task: str | None, required_tables=CURRENT_TABLES) -> None:
    require(manifest.get("deleted_poc_disk_recoverable") is False,
            "deleted POC disk must not be claimed recoverable")
    snapshots = []
    for side in ("source", "target"):
        snapshot = manifest.get(side)
        require(isinstance(snapshot, dict) and isinstance(snapshot.get("tables"), dict),
                f"{side} tables are missing")
        tables = snapshot["tables"]
        unexpected = set(tables) - set(required_tables)
        require(not unexpected, f"{side} tables absent from archive: {sorted(unexpected)}")
        missing = set(required_tables) - tables.keys()
        require(not missing, f"{side} schema missing tables: {sorted(missing)}")
        for name in required_tables:
            entry = tables[name]
            require(isinstance(entry, dict), f"{side}.{name} must be an object")
            count, digest = entry.get("row_count"), entry.get("sha256")
            require(type(count) is int and count >= 0, f"{side}.{name} has invalid row count")
            require(isinstance(digest, str) and SHA256.fullmatch(digest) is not None,
                    f"{side}.{name} has invalid SHA-256")
            require(count != 0 or digest == hashlib.sha256(b"").hexdigest(),
                    f"{side}.{name} has invalid empty-table digest")
            if "rows" in entry or (task and name in EVIDENCE_TABLES):
                rows = entry.get("rows")
                require(isinstance(rows, list) and all(isinstance(row, dict) for row in rows),
                        f"{side}.{name} requires complete row objects")
                require(len(rows) == count and canonical_digest(rows) == digest,
                        f"{side}.{name} rows do not match count and digest")
        snapshots.append(tables)
    for name in required_tables:
        require(
            (snapshots[0][name]["row_count"], snapshots[0][name]["sha256"])
            == (snapshots[1][name]["row_count"], snapshots[1][name]["sha256"]),
            f"{name} source/restore count or digest mismatch",
        )
    if task:
        task_names = manifest.get("task_names", {})
        require(isinstance(task_names, dict), "task_names must be an object")
        verify_task(snapshots[1], task, task_names)


def verify_task(tables: dict, name: str, task_names: dict) -> None:
    rows = {table: tables[table]["rows"] for table in EVIDENCE_TABLES}
    for table in EVIDENCE_TABLES:
        require(bool(rows[table]), f"task evidence missing {table} rows")
    mapped_id = task_names.get(name)
    require(mapped_id is None or (isinstance(mapped_id, str) and bool(mapped_id)),
            "task name mapping must identify a durable task")
    matches = [row for row in rows["tasks"] if row.get("id") == name
               or row.get("submission_key") == name or (mapped_id is not None and row.get("id") == mapped_id)]
    require(len(matches) == 1 and matches[0].get("phase") == "Completed",
            "required task is missing, ambiguous, or not Completed")
    parent = matches[0]
    task_id = parent.get("id")
    require(isinstance(task_id, str) and bool(task_id), "task ID is missing")
    require(any(row.get("id") == parent.get("policy_snapshot_id") and row.get("id")
                for row in rows["policy_snapshots"]), "task policy snapshot is missing")
    attempts = {row.get("fence") for row in rows["attempts"] if row.get("task_id") == task_id
                and type(row.get("fence")) is int}
    require(bool(attempts), "task attempt is missing")
    child_ids = {row.get("id") for row in rows["tasks"] if row.get("id") and row.get("id") != task_id}
    linked_children = {row.get("child_task_id") for row in rows["parent_child_links"]
                       if row.get("parent_task_id") == task_id and row.get("child_task_id") in child_ids}
    require(bool(linked_children), "task delegation link is missing")
    attempt_keys = {(row.get("task_id"), row.get("fence")) for row in rows["attempts"]
                    if type(row.get("fence")) is int}
    require(any(row.get("task_id") in linked_children | {task_id}
                and (row.get("task_id"), row.get("fence")) in attempt_keys
                and row.get("status") == "Completed" for row in rows["operations"]),
            "completed task or child operation is missing")
    require(any(row.get("task_id") == task_id and row.get("fence") in attempts
                for row in rows["results"]), "task result is missing")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--toc", required=True, type=Path)
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--require-completed-task")
    parser.add_argument("--pg-restore-bin", help="pg_restore executable (defaults to PATH)")
    parser.add_argument("--schema-era", choices=("current", "historical"),
                        default="current", help="source schema era (default: current)")
    args = parser.parse_args()
    try:
        require(args.require_completed_task != "", "required task identifier must not be empty")
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
        require(isinstance(manifest, dict), "manifest must be an object")
        required_tables = verify_archive(args.archive, args.toc.read_text(encoding="utf-8"),
                                         args.pg_restore_bin, args.schema_era)
        verify_snapshots(manifest, args.require_completed_task, required_tables)
    except (OSError, ValueError, TypeError, VerificationError) as error:
        print(f"restore verification failed: {error}", file=sys.stderr)
        return 1
    print("PostgreSQL restore verification passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
