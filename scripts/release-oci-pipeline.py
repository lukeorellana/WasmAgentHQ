#!/usr/bin/env python3
"""Create an OCI release plan or verify a packaged Helm chart offline."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import tempfile

SEMVER = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
)
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
NAME = re.compile(r"[a-z0-9]+(?:[._-][a-z0-9]+)*")
MATRIX = {
    "kubernetes": ">=1.29.0",
    "spinkube": {
        "runtime_class_manager": "0.2.0",
        "spin_operator": "0.6.1",
        "containerd_shim_spin": "0.26.0",
    },
    "cert_manager": "1.20.0",
    "cilium": "1.16.6",
    "postgresql": "17.6",
}


def version_arg(value: str) -> str:
    if not SEMVER.fullmatch(value):
        raise ValueError(f"invalid SemVer: {value!r}")
    return value


def digest_arg(value: str) -> str:
    if not DIGEST.fullmatch(value):
        raise ValueError(f"expected a lowercase sha256 digest: {value!r}")
    return value


def repository_arg(value: str) -> tuple[str, str, str]:
    parts = value.split("/")
    if len(parts) == 2:
        parts.insert(0, "ghcr.io")
    if len(parts) != 3:
        raise ValueError("repository must be owner/repo or ghcr.io/owner/repo")
    registry, owner, repo = parts
    if registry != "ghcr.io":
        raise ValueError("only the ghcr.io registry is permitted")
    if not NAME.fullmatch(owner) or not NAME.fullmatch(repo):
        raise ValueError("repository owner and name must be lowercase OCI names")
    return registry, owner, repo


def write_atomic(path: Path, content: str) -> None:
    """Replace a regular file atomically without traversing symlink components."""
    absolute = Path(os.path.abspath(path))
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    directory = os.open("/", flags)
    temporary = None
    created = False
    try:
        for component in absolute.parent.parts[1:]:
            next_directory = os.open(component, flags, dir_fd=directory)
            os.close(directory)
            directory = next_directory
        try:
            target = os.stat(absolute.name, dir_fd=directory, follow_symlinks=False)
        except FileNotFoundError:
            target = None
        if target is not None and not stat.S_ISREG(target.st_mode):
            raise ValueError("output must not be a symlink or non-regular file")
        temporary = f".{absolute.name}.{secrets.token_hex(16)}.tmp"
        fd = os.open(
            temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
            0o600, dir_fd=directory,
        )
        created = True
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            output.write(content)
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, absolute.name, src_dir_fd=directory, dst_dir_fd=directory)
        temporary = None
        os.fsync(directory)
    finally:
        if created and temporary is not None:
            try:
                os.unlink(temporary, dir_fd=directory)
            except FileNotFoundError:
                pass
        os.close(directory)


def plan(args: argparse.Namespace) -> None:
    version = version_arg(args.version)
    registry, owner, repo = repository_arg(args.repository)
    controller = digest_arg(args.controller_digest)
    rust = digest_arg(args.rust_starter_digest)
    ts = digest_arg(args.ts_starter_digest)
    worker = digest_arg(args.wasm_worker_digest) if args.wasm_worker_digest is not None else None
    chart_digest = digest_arg(args.chart_digest) if args.chart_digest is not None else None
    base = f"{registry}/{owner}/{repo}"
    chart = f"{registry}/{owner}/charts/wasmagenthq"
    manifest = {
        "version": version,
        "dependencies": MATRIX,
        "controller": f"{base}/controller@{controller}",
        "researcher_rust_wasm": f"{base}/researcher-rust@{rust}",
        "researcher_ts_wasm": f"{base}/researcher-ts@{ts}",
        "helm_chart": {
            "repository": f"oci://{chart}",
            "version": version,
            "digest": chart_digest,
            "reference": f"oci://{chart}@{chart_digest}" if chart_digest else None,
        },
    }
    if worker is not None:
        manifest["wasm_worker"] = f"{base}/wasm-worker@{worker}"
    write_atomic(args.out, json.dumps(manifest, indent=2, sort_keys=True) + "\n")


def run_helm(command: list[str]) -> str:
    result = subprocess.run(command, capture_output=True, text=True, check=False, timeout=60)
    if result.returncode:
        raise ValueError(f"{' '.join(command)} failed: {result.stderr.strip()}")
    return result.stdout


def load_yaml(content: str, *, all_documents: bool = False):
    import yaml

    try:
        return list(yaml.safe_load_all(content)) if all_documents else yaml.safe_load(content)
    except yaml.YAMLError as error:
        raise ValueError(f"invalid chart YAML: {error}") from error


def verify_images(value) -> None:
    if isinstance(value, dict):
        for key, child in value.items():
            if key in ("containers", "initContainers"):
                if not isinstance(child, list):
                    raise ValueError(f"{key} must be a list")
                for container in child:
                    image = container.get("image") if isinstance(container, dict) else None
                    if not isinstance(image, str) or not re.fullmatch(r".+@sha256:[0-9a-f]{64}", image):
                        raise ValueError(f"{key} image is not digest-pinned: {image!r}")
            verify_images(child)
    elif isinstance(value, list):
        for child in value:
            verify_images(child)


def one_resource(documents: list[dict], kind: str, component: str) -> dict:
    matches = [
        doc for doc in documents
        if doc.get("kind") == kind
        and doc.get("metadata", {}).get("labels", {}).get("app.kubernetes.io/component")
        == component
    ]
    if len(matches) != 1:
        raise ValueError(f"expected one {component} {kind}, found {len(matches)}")
    return matches[0]


def verify_render(
    package: Path, digest: str, existing_claim: str | None, upgrade: bool = False
) -> None:
    command = [
        "helm", "template", "release-check", str(package),
        "--namespace", "wasmagenthq-system",
        "--set-string", "controller.image.repository=ghcr.io/example/project/controller",
        "--set-string", f"controller.image.digest={digest}",
        "--set-string", "networkPolicy.kubernetesApiCidrs[0]=192.0.2.1/32",
    ]
    if existing_claim:
        command.extend(["--set-string", f"postgresql.existingClaim={existing_claim}"])
    if upgrade:
        command.append("--is-upgrade")
    rendered = load_yaml(run_helm(command), all_documents=True)
    verify_images(rendered)
    documents = [doc for doc in rendered if isinstance(doc, dict)]
    controller = one_resource(documents, "Deployment", "control-plane")
    containers = controller["spec"]["template"]["spec"]["containers"]
    images = [item["image"] for item in containers if item.get("name") == "controller"]
    if images != [f"ghcr.io/example/project/controller@{digest}"]:
        raise ValueError(f"controller image is not the expected digest pin: {images}")
    pg = one_resource(documents, "StatefulSet", "postgresql")["spec"]
    policy = pg.get("persistentVolumeClaimRetentionPolicy", {})
    if policy.get("whenDeleted") != "Retain" or policy.get("whenScaled") != "Retain":
        raise ValueError("PostgreSQL PVC retention policy must Retain on deletion and scaling")
    pod = pg["template"]["spec"]
    mounts = [
        mount for container in pod["containers"] if container.get("name") == "postgresql"
        for mount in container.get("volumeMounts", []) if mount.get("name") == "data"
    ]
    if len(mounts) != 1 or mounts[0].get("mountPath") != "/var/lib/postgresql/data":
        raise ValueError("PostgreSQL data volume mount is missing or ambiguous")
    if existing_claim:
        volumes = [volume for volume in pod.get("volumes", []) if volume.get("name") == "data"]
        if pg.get("volumeClaimTemplates") or volumes != [
            {"name": "data", "persistentVolumeClaim": {"claimName": existing_claim}}
        ]:
            raise ValueError("existing PostgreSQL claim is not bound cleanly")
    else:
        if any(volume.get("name") == "data" for volume in pod.get("volumes", [])):
            raise ValueError("PostgreSQL data volume conflicts with the claim template")
        claims = pg.get("volumeClaimTemplates", [])
        if len(claims) != 1 or claims[0].get("metadata", {}).get("name") != "data":
            raise ValueError("expected one PostgreSQL data claim template")
        if claims[0]["metadata"].get("annotations", {}).get("helm.sh/resource-policy") != "keep":
            raise ValueError("PostgreSQL claim template must carry the Helm keep annotation")


def verify_chart(args: argparse.Namespace) -> None:
    version = version_arg(args.version)
    digest = digest_arg(args.controller_digest)
    chart = load_yaml((args.chart_dir / "Chart.yaml").read_text(encoding="utf-8"))
    if not isinstance(chart, dict) or chart.get("name") != "wasmagenthq" or chart.get("version") != version:
        raise ValueError("chart name or version does not match the release")
    if chart.get("annotations", {}).get("artifacthub.io/license") != "Apache-2.0":
        raise ValueError("chart must declare the Apache-2.0 Artifact Hub license")
    with tempfile.TemporaryDirectory(prefix="wasm-oci-chart-") as directory:
        run_helm(["helm", "package", os.path.abspath(args.chart_dir), "--destination", directory])
        package = Path(directory) / f"wasmagenthq-{version}.tgz"
        verify_render(package, digest, None)
        verify_render(package, digest, None, upgrade=True)
        verify_render(package, digest, "data-postgresql-0")
        verify_render(package, digest, "data-postgresql-0", upgrade=True)
    print("Verified packaged chart, digest pin, PVC retention and existing claim")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--plan", action="store_true")
    mode.add_argument("--verify-chart", action="store_true")
    parser.add_argument("--version", required=True)
    parser.add_argument("--controller-digest", required=True)
    parser.add_argument("--repository")
    parser.add_argument("--rust-starter-digest")
    parser.add_argument("--ts-starter-digest")
    parser.add_argument("--wasm-worker-digest")
    parser.add_argument("--chart-digest")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--chart-dir", type=Path)
    args = parser.parse_args()
    if args.plan:
        if any(value is None for value in (args.repository, args.rust_starter_digest, args.ts_starter_digest, args.out)):
            parser.error("--plan requires --repository, both starter digests, and --out")
        if args.chart_dir is not None:
            parser.error("--chart-dir is only valid with --verify-chart")
    elif args.chart_dir is None or any(value is not None for value in (args.repository, args.rust_starter_digest, args.ts_starter_digest, args.wasm_worker_digest, args.chart_digest, args.out)):
        parser.error("--verify-chart requires --chart-dir and does not accept plan options")
    try:
        plan(args) if args.plan else verify_chart(args)
    except (ValueError, OSError, KeyError, TypeError, subprocess.TimeoutExpired) as error:
        print(f"release verification failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
