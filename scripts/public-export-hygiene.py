#!/usr/bin/env python3
"""Audit licenses and create or verify a clean-history public export."""

import argparse
import io
import json
import os
from pathlib import Path
import posixpath
import re
import subprocess
import sys
import tarfile
import tomllib
from urllib.parse import unquote, urlsplit

from markdown_it import MarkdownIt
import yaml


ALLOWED_LICENSES = {
    "Apache-2.0", "MIT", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Unicode-3.0",
    "Zlib", "MPL-2.0", "CC0-1.0", "BSL-1.0", "0BSD", "Unlicense",
    "BlueOak-1.0.0", "Python-2.0", "CC-BY-4.0", "CDLA-Permissive-2.0",
}
NPM_LICENSE_EXCEPTIONS = {
    # These exact published artifacts declare Apache-2.0 WITH LLVM-exception upstream.
    ("examples/researcher-ts/package-lock.json", "node_modules/@bytecodealliance/componentize-js",
     "0.23.0", "sha512-Qc2+lrwJHU7lq4CBMyVVYE8ASyUFeegMYdRnMVG0wNpNiATzGDF/mWpjDNTeVZeT8L9chhK3vuLaQE9FVANvfw=="),
    ("examples/researcher-ts/package-lock.json", "node_modules/@bytecodealliance/componentize-js-0-19-3",
     "0.19.3", "sha512-ju7Y4WeF0B9uMkSPHJgmT6ouEfSwbe9M1uR/YOnYZjBpxJjH9qzxIkJg/kf8NycVDyFJ2/lscmJ1E1uPiDQVRQ=="),
}
SKIP_DIRS = {".git", ".beads", "node_modules", "target", "dist", "__pycache__"}
INTERNAL_NAMES = {".beads", "AGENTS.md", "CONTEXT.md"}
REQUIRED_FILES = {"LICENSE", "SECURITY.md", "CONTRIBUTING.md", "CHANGELOG.md", "README.md"}
# SQLx migration checksums are immutable. Only these four historical files
# retain removed identifiers; all other content checks apply to them.
HISTORICAL_MIGRATIONS = {
    "migrations/0004_" + "browser" + "_bridge.sql",
    "migrations/0005_" + "synthetic" + "_summary.sql",
    "migrations/0006_" + "saved" + "_form_lifecycle.sql",
    "migrations/0008_" + "owned" + "_call_summary.sql",
}
LEGACY_IDENTIFIERS = tuple(
    "".join(parts) for parts in (
        ("wasm", "pilotrequests"), ("owned", "-call-summary"),
        ("owned", "_call_summary"), ("owned", "callsummary"),
        ("saved", "-form-v1"), ("saved", "_form"), ("saved", "formbridge"),
        ("synthetic", "_summary"), ("synthetic", "-summary"),
        ("synthetic", "summary"), ("browser", "_bridge"),
        ("browser", "-bridge"), ("browser", "bridge"),
        ("aif", "-callagent-voice"), ("aks", "-shared-platform"),
        ("aks", "-wasm-prod"),
    )
)
GUID = r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
SENSITIVE_PATTERNS = {
    "private key": re.compile(rb"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----", re.I),
    "GitHub token": re.compile(rb"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,}\b"),
    "GitHub fine-grained token": re.compile(rb"\bgithub_pat_[A-Za-z0-9_]{40,}\b"),
    "AWS access key": re.compile(rb"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b"),
    "embedded credential": re.compile(
        rb"\b(?:api[_-]?key|client[_-]?secret|password|access[_-]?token)"
        rb"['\"]?\s*[:=]\s*(?:['\"][A-Za-z0-9_+/.=-]{16,}['\"]|"
        rb"[A-Za-z0-9_+/.=-]{16,}(?![A-Za-z0-9_+/.=-]))", re.I
    ),
    "subscription GUID": re.compile(
        (r"(?:/subscriptions/|subscription(?:[_ -]?(?:id|guid))?['\"]?\s*[=:]\s*['\"]?)" + GUID).encode(), re.I
    ),
    "Azure resource hostname": re.compile(
        rb"(?<![a-z0-9-])(?!(?:(?:kubernetes|cognitiveservices|2fcognitiveservices)"
        rb"\.azure\.com|cluster\.azmk8s\.io)\b)"
        rb"[a-z0-9][a-z0-9_-]*(?:\.[a-z0-9_-]+)*\."
        rb"(?:azure\.com|azure\.net|windows\.net|azurecr\.io|azurewebsites\.net|"
        rb"azurecontainer\.io|cloudapp\.net|azmk8s\.io)\b", re.I
    ),
}


def git(repo, *args, **kwargs):
    return subprocess.run(
        ["git", "-C", str(repo), *args], check=True, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, timeout=60, **kwargs,
    )


def files(root, skip=SKIP_DIRS, reject_internal=False):
    for directory, dirs, names in os.walk(root, followlinks=False):
        dirs.sort()
        names.sort()
        for name in list(dirs):
            path = Path(directory) / name
            if path.is_symlink():
                raise ValueError(f"symlink directory is not allowed: {path}")
            if reject_internal and name in INTERNAL_NAMES:
                raise ValueError(f"internal directory present: {path.relative_to(root)}")
            if reject_internal and name == ".git" and path.parent != root:
                raise ValueError(f"nested Git directory present: {path.relative_to(root)}")
            if name in skip:
                dirs.remove(name)
        for name in names:
            path = Path(directory) / name
            if path.is_symlink():
                raise ValueError(f"symlink file is not allowed: {path}")
            if reject_internal and name == ".git" and path.parent != root:
                raise ValueError(f"nested Git file present: {path.relative_to(root)}")
            yield path


def compatible_license(expression):
    """Evaluate the permitted subset of SPDX, respecting AND/OR precedence."""
    if not isinstance(expression, str):
        return False
    tokens = re.findall(r"[A-Za-z0-9.+-]+|[()/]", expression)
    if "".join(tokens) != re.sub(r"\s+", "", expression):
        return False
    pos = 0

    def atom():
        nonlocal pos
        if pos >= len(tokens):
            raise ValueError("missing SPDX operand")
        token = tokens[pos]
        pos += 1
        if token == "(":
            value = disjunction()
            if pos >= len(tokens) or tokens[pos] != ")":
                raise ValueError("unclosed SPDX expression")
            pos += 1
            return value
        if token in {"AND", "OR", "WITH", ")"}:
            raise ValueError("invalid SPDX operand")
        value = token.removesuffix("+") in ALLOWED_LICENSES
        if pos < len(tokens) and tokens[pos] == "WITH":
            pos += 1
            if pos >= len(tokens):
                raise ValueError("missing SPDX exception")
            value = value and token == "Apache-2.0" and tokens[pos] == "LLVM-exception"
            pos += 1
        return value

    def conjunction():
        nonlocal pos
        value = atom()
        while pos < len(tokens) and tokens[pos] == "AND":
            pos += 1
            operand = atom()
            value = value and operand
        return value

    def disjunction():
        nonlocal pos
        value = conjunction()
        while pos < len(tokens) and tokens[pos] in {"OR", "/"}:
            pos += 1
            operand = conjunction()
            value = value or operand
        return value

    try:
        result = disjunction()
        return result and pos == len(tokens)
    except ValueError:
        return False


def audit_licenses(root, cargo_metadata=False):
    root = root.resolve()
    paths = list(files(root))
    manifests = sorted(path for path in paths if path.name == "Cargo.toml")
    packages = sorted(path for path in paths if path.name == "package.json")
    locks = sorted(path for path in paths if path.name == "package-lock.json")
    charts = sorted(path for path in paths if path.name == "Chart.yaml")
    if not manifests or not packages or not locks or not charts:
        raise ValueError("expected Rust, npm, npm lockfile, and Helm project manifests")
    errors = []
    missing_npm = []

    def check(label, license_value):
        if not compatible_license(license_value):
            errors.append(f"{label}: missing or incompatible license {license_value!r}")

    for path in manifests:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
        check(path.relative_to(root), data.get("package", {}).get("license"))
    for path in packages:
        data = json.loads(path.read_text(encoding="utf-8"))
        check(path.relative_to(root), data.get("license"))
    for path in charts:
        data = yaml.safe_load(path.read_text(encoding="utf-8"))
        check(path.relative_to(root), data.get("annotations", {}).get("artifacthub.io/license"))
    for path in locks:
        data = json.loads(path.read_text(encoding="utf-8"))
        if data.get("lockfileVersion") != 3 or not isinstance(data.get("packages"), dict):
            errors.append(f"{path.relative_to(root)}: expected npm lockfile v3 packages")
            continue
        for name, package in data["packages"].items():
            if not name or not name.startswith("node_modules/"):
                continue
            if package.get("link"):
                # Workspace links point to a separately audited project manifest, not an npm artifact.
                target = package.get("resolved")
                manifest = (path.parent / target / "package.json").resolve() if isinstance(target, str) else None
                if manifest not in packages:
                    errors.append(f"{path.relative_to(root)}:{name}: unaudited npm workspace link")
                continue
            if "license" not in package:
                label = f"{path.relative_to(root)}:{name}"
                identity = (path.relative_to(root).as_posix(), name,
                            package.get("version"), package.get("integrity"))
                if identity not in NPM_LICENSE_EXCEPTIONS:
                    errors.append(f"{label}: missing license metadata without audited exception")
                else:
                    missing_npm.append(label)
            else:
                check(f"{path.relative_to(root)}:{name}", package["license"])

    cargo_packages = set()
    workspace_audited = False
    for manifest in manifests:
        args = ["cargo", "metadata", "--format-version", "1", "--locked",
                "--manifest-path", str(manifest)]
        if not cargo_metadata:
            args += ["--offline", "--no-deps"]
        try:
            result = subprocess.run(args, cwd=root, capture_output=True, text=True, timeout=120)
        except FileNotFoundError:
            if cargo_metadata:
                raise ValueError("cargo is required for transitive Rust license audit")
            break
        if result.returncode:
            if cargo_metadata:
                raise ValueError(f"cargo metadata failed for {manifest.relative_to(root)}: {result.stderr.strip()}")
            continue
        metadata = json.loads(result.stdout)
        workspace_audited = True
        for package in metadata["packages"]:
            if package["id"] in cargo_packages:
                continue
            cargo_packages.add(package["id"])
            check(f"cargo {package['name']} {package['version']}", package.get("license"))
    if errors:
        raise ValueError("\n".join(errors))
    print(json.dumps({
        "project_manifests_audited": len(manifests) + len(packages) + len(charts),
        "npm_lockfiles_audited": len(locks),
        "npm_packages_missing_license_metadata": missing_npm,
        "rust_workspace_metadata_audited": workspace_audited,
        "rust_transitive_audited": cargo_metadata,
    }, sort_keys=True))


def walk_tokens(tokens):
    for token in tokens:
        yield token
        if token.children:
            yield from walk_tokens(token.children)


def check_markdown_links(documents, is_file):
    parser = MarkdownIt("commonmark")
    errors = []
    for path, content in documents:
        env = {}
        tokens = parser.parse(content.decode("utf-8"), env)
        destinations = [
            token.attrGet("href" if token.type == "link_open" else "src")
            for token in walk_tokens(tokens) if token.type in {"link_open", "image"}
        ]
        destinations.extend(ref.get("href") for ref in env.get("references", {}).values())
        for target in filter(None, destinations):
            parts = urlsplit(target)
            if parts.scheme or parts.netloc or not parts.path:
                continue
            target_path = unquote(parts.path)
            resolved = posixpath.normpath(posixpath.join(posixpath.dirname(path), target_path))
            if (resolved == ".." or resolved.startswith("../") or resolved.startswith("/")
                    or not is_file(resolved)):
                errors.append(f"{path}: {target}")
    if errors:
        raise ValueError("broken local Markdown links:\n" + "\n".join(errors))
    print("local Markdown links verified")


def check_links(root):
    root = root.resolve()
    if not root.is_dir():
        raise ValueError(f"Markdown root is not a directory: {root}")
    documents = ((path.relative_to(root).as_posix(), path.read_bytes())
                 for path in files(root, skip=SKIP_DIRS - {".beads"})
                 if path.suffix.lower() == ".md")
    check_markdown_links(documents, lambda name: (root / name).resolve().is_relative_to(root)
                         and (root / name).is_file())


def export(source, out, message):
    source = source.resolve()
    raw_out = out.absolute()
    norm_out = Path(os.path.normpath(raw_out))
    for candidate in (raw_out, norm_out):
        if os.path.lexists(candidate):
            raise ValueError(f"export destination already exists: {candidate}")
        if any(path.is_symlink() for path in candidate.parents):
            raise ValueError(f"symlink in export destination: {candidate}")
    out = norm_out.resolve()
    if out.is_relative_to(source) or source.is_relative_to(out):
        raise ValueError("export destination must be outside the source repository")
    archive = git(source, "archive", "--format=tar", "HEAD").stdout
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        all_members = tar.getmembers()
        if any(member.issym() or member.islnk() for member in all_members):
            raise ValueError("archive contains a symlink or hardlink")
        members = [member for member in all_members
                   if not any(part in INTERNAL_NAMES for part in Path(member.name).parts)]
        out.mkdir(parents=True)
        tar.extractall(out, members=members, filter="data")
    env = os.environ.copy()
    env.update({
        "GIT_AUTHOR_NAME": "WasmAgentHQ", "GIT_AUTHOR_EMAIL": "opensource@wasmagenthq.invalid",
        "GIT_COMMITTER_NAME": "WasmAgentHQ", "GIT_COMMITTER_EMAIL": "opensource@wasmagenthq.invalid",
        "GIT_AUTHOR_DATE": "2000-01-01T00:00:00+00:00",
        "GIT_COMMITTER_DATE": "2000-01-01T00:00:00+00:00",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
    })
    git(out, "init", "--initial-branch=main", env=env)
    git(out, "-c", "core.autocrlf=false", "add", "--force", "--all", env=env)
    git(out, "-c", "core.hooksPath=/dev/null", "commit", "-m", message, env=env)
    print(f"exported {out}")


def scan_content(label, content, legacy=True):
    for description, pattern in SENSITIVE_PATTERNS.items():
        if pattern.search(content):
            raise ValueError(f"{label}: {description} detected")
    if legacy:
        lower = content.lower()
        for identifier in LEGACY_IDENTIFIERS:
            if identifier.encode() in lower:
                raise ValueError(f"{label}: removed legacy identifier detected")


def verify_export(root):
    root = root.resolve()
    if Path(os.fsdecode(git(root, "rev-parse", "--show-toplevel").stdout.strip())).resolve() != root:
        raise ValueError("export path must be the repository root")
    if git(root, "rev-parse", "--is-shallow-repository").stdout.strip() != b"false":
        raise ValueError("shallow export history is not allowed")
    refs = git(root, "for-each-ref", "--format=%(refname)").stdout.decode().splitlines()
    if refs != ["refs/heads/main"]:
        raise ValueError(f"unexpected refs: {refs}")
    if git(root, "symbolic-ref", "--short", "HEAD").stdout.strip() != b"main":
        raise ValueError("HEAD must point to main")
    git_dir = Path(os.fsdecode(git(root, "rev-parse", "--git-dir").stdout.strip()))
    if not git_dir.is_absolute():
        git_dir = (root / git_dir).resolve()
    if os.path.lexists(git_dir / "info" / "grafts") or os.path.lexists(git_dir / "shallow"):
        raise ValueError("graft or shallow metadata is not allowed in export")
    if git(root, "--no-replace-objects", "rev-list", "--count", "HEAD").stdout.strip() != b"1":
        raise ValueError("export must have exactly one commit")
    raw_commit = git(root, "--no-replace-objects", "cat-file", "commit", "HEAD").stdout
    commit_headers = raw_commit.split(b"\n\n", 1)[0].splitlines()
    if any(line.startswith(b"parent ") for line in commit_headers):
        raise ValueError("export HEAD commit must not have parent commits")
    if git(root, "status", "--porcelain", "--untracked-files=all").stdout:
        raise ValueError("export working tree and index must be clean")
    entries = []
    for record in git(root, "ls-tree", "-r", "-z", "--full-tree", "HEAD").stdout.split(b"\0"):
        if not record:
            continue
        metadata, raw_path = record.split(b"\t", 1)
        mode, kind, oid = metadata.split()
        relative = os.fsdecode(raw_path)
        if any(part in INTERNAL_NAMES or part == ".git" for part in relative.split("/")):
            raise ValueError(f"internal file present in commit: {relative}")
        if mode in {b"120000", b"160000"} or kind != b"blob":
            raise ValueError(f"symlink or gitlink present in commit: {relative}")
        entries.append((relative, oid))
    missing = REQUIRED_FILES - {name for name, _ in entries}
    if missing:
        raise ValueError(f"missing required file in commit: {sorted(missing)[0]}")
    result = git(root, "cat-file", "--batch", input=b"".join(oid + b"\n" for _, oid in entries))
    batch = io.BytesIO(result.stdout)
    documents = []
    for relative, oid in entries:
        header = batch.readline().split()
        if len(header) != 3 or header[:2] != [oid, b"blob"]:
            raise ValueError(f"invalid Git blob response: {relative}")
        size = int(header[2])
        content = batch.read(size)
        if len(content) != size or batch.read(1) != b"\n":
            raise ValueError(f"truncated Git blob: {relative}")
        legacy = relative not in HISTORICAL_MIGRATIONS
        scan_content(relative, os.fsencode(relative), legacy=legacy)
        scan_content(relative, content, legacy=legacy)
        if relative.lower().endswith(".md"):
            documents.append((relative, content))
    for path in files(root, skip={".git"}, reject_internal=True):
        relative = path.relative_to(root).as_posix()
        if any(part in INTERNAL_NAMES for part in path.relative_to(root).parts):
            raise ValueError(f"internal file present: {relative}")
        legacy = relative not in HISTORICAL_MIGRATIONS
        scan_content(relative, os.fsencode(relative), legacy=legacy)
        scan_content(relative, path.read_bytes(), legacy=legacy)
    scan_content("commit log", git(root, "log", "--format=fuller", "--all").stdout)
    committed = {name for name, _ in entries}
    check_markdown_links(documents, committed.__contains__)
    print("public export verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    audit = commands.add_parser("audit-licenses")
    audit.add_argument("--root", type=Path, default=Path.cwd())
    audit.add_argument("--cargo-metadata", action="store_true")
    links = commands.add_parser("check-links")
    links.add_argument("--root", type=Path, default=Path.cwd())
    create = commands.add_parser("export")
    create.add_argument("--source", type=Path, required=True)
    create.add_argument("--out", type=Path, required=True)
    create.add_argument("--commit-message", default="Initial public release")
    verify = commands.add_parser("verify-export")
    verify.add_argument("--repo", type=Path, required=True)
    args = parser.parse_args()
    try:
        if args.command == "audit-licenses":
            audit_licenses(args.root, args.cargo_metadata)
        elif args.command == "check-links":
            check_links(args.root)
        elif args.command == "export":
            export(args.source, args.out, args.commit_message)
        else:
            verify_export(args.repo)
    except (ValueError, OSError, subprocess.SubprocessError, yaml.YAMLError) as exc:
        print(f"public export hygiene: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
