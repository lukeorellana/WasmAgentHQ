#!/usr/bin/env python3
"""Fail when a repo-owned executable container reference is mutable."""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import runpy
import subprocess
import sys

import yaml

DIGEST = r"sha256:[0-9a-f]{64}"
PINNED_REFERENCE = re.compile(rf"^[^\s@]+@{DIGEST}$")
IMAGE_FLAG_NAME = r"--(?:[a-z0-9][a-z0-9_-]*-)?image"
LITERAL_IMAGE_FLAG = re.compile(
    r"(?ix)(?<![\w-])"
    r"(?P<option_quote>[\"']?)"
    rf"(?P<option>{IMAGE_FLAG_NAME})"
    r"(?P=option_quote)"
    r"(?:=|\s+)"
    r"(?P<quote>[\"']?)"
    r"(?P<reference>[a-z0-9][a-z0-9._/:@+-]*)"
    r"(?P=quote)(?![a-z0-9._/:@+-])"
)

# These are write destinations, not deployment references. The pushed tags are
# resolved through ACR immediately afterward and only tag@digest references are
# emitted for deployment.
ACR_PUSH_DESTINATION_ALLOWLIST = (
    (
        "scripts/build-push.sh",
        r'agent_tag="\$\{ACR_LOGIN_SERVER\}/\$\{AGENT_REPOSITORY\}:\$\{IMAGE_TAG\}"[\s\S]*?spin registry push "\$\{agent_tag\}"',
        "Spin registry push destination; deployment consumes the resolved ACR digest",
    ),
    (
        "scripts/build-push.sh",
        r'az acr build[\s\S]*?--image "\$\{CONTROLLER_REPOSITORY\}:\$\{IMAGE_TAG\}"',
        "ACR Tasks build/push destination; deployment consumes the resolved ACR digest",
    ),
)


def workflow_service_images(text: str) -> list[tuple[str, str, str]]:
    """Return executable image references from a GitHub Actions workflow."""
    document = yaml.safe_load(text)
    if not isinstance(document, dict):
        return []
    jobs = document.get("jobs", {})
    if not isinstance(jobs, dict):
        return []

    images: list[tuple[str, str, str]] = []
    for job_name, job in jobs.items():
        if not isinstance(job, dict):
            continue
        container = job.get("container")
        container_image = container.get("image") if isinstance(container, dict) else container
        if isinstance(container_image, str):
            images.append((str(job_name), "container", container_image))
        steps = job.get("steps", [])
        if isinstance(steps, list):
            for index, step in enumerate(steps, 1):
                use = step.get("uses") if isinstance(step, dict) else None
                if isinstance(use, str) and use.startswith("docker://"):
                    images.append((str(job_name), f"steps/{index}", use.removeprefix("docker://")))
        services = job.get("services", {})
        if not isinstance(services, dict):
            continue
        for service_name, service in services.items():
            if not isinstance(service, dict):
                continue
            reference = service.get("image")
            if isinstance(reference, str):
                images.append((str(job_name), str(service_name), reference))
    return images


def literal_image_flags(text: str) -> list[tuple[str, str]]:
    """Return concrete image values passed to image-taking CLI flags."""
    return [
        (match.group("option"), match.group("reference"))
        for match in LITERAL_IMAGE_FLAG.finditer(text)
    ]


def strip_shell_comments(text: str) -> str:
    """Remove Bash comments outside quotes before inspecting script flags."""
    lines = []
    for line in text.splitlines():
        quote = None
        escaped = False
        for index, character in enumerate(line):
            if escaped:
                escaped = False
            elif character == "\\" and quote != "'":
                escaped = True
            elif character in ("'", '"'):
                if quote == character:
                    quote = None
                elif quote is None:
                    quote = character
            elif character == "#" and quote is None and (index == 0 or line[index - 1].isspace()):
                line = line[:index]
                break
        lines.append(line)
    return "\n".join(lines)


def rendered_podspec_images(
    text: str, surface: str
) -> tuple[list[tuple[str, str]], list[tuple[str, str]]]:
    """Parse rendered YAML and return container and dynamic PodSpec images."""
    images: list[tuple[str, str]] = []
    dynamic: list[tuple[str, str]] = []
    container_groups = ("containers", "initContainers", "ephemeralContainers")

    def visit(value: object, document: str) -> None:
        if isinstance(value, list):
            for item in value:
                visit(item, document)
            return
        if not isinstance(value, dict):
            return

        if any(isinstance(value.get(group), list) for group in container_groups):
            for group in container_groups:
                containers = value.get(group, [])
                if not isinstance(containers, list):
                    continue
                for index, container in enumerate(containers, 1):
                    if not isinstance(container, dict):
                        continue
                    container_name = container.get("name", f"#{index}")
                    reference = container.get("image")
                    if isinstance(reference, str):
                        images.append(
                            (
                                f"{surface} rendered image {document} {group}/{container_name}",
                                reference,
                            )
                        )
                    env = container.get("env", [])
                    if isinstance(env, list):
                        for variable in env:
                            if not isinstance(variable, dict):
                                continue
                            name = variable.get("name")
                            reference = variable.get("value")
                            if (
                                isinstance(name, str)
                                and re.fullmatch(r"(?:[A-Z0-9_]+_)?IMAGE", name)
                                and isinstance(reference, str)
                            ):
                                dynamic.append((f"{surface} dynamic image {name}", reference))
                    args = container.get("args", [])
                    if isinstance(args, list):
                        for argument_index, argument in enumerate(args):
                            if not isinstance(argument, str):
                                continue
                            match = re.fullmatch(
                                rf"(?i)({IMAGE_FLAG_NAME})=([^\s]+)",
                                argument,
                            )
                            if match:
                                dynamic.append(
                                    (f"{surface} dynamic image {match.group(1)}", match.group(2))
                                )
                            elif (
                                re.fullmatch(
                                    rf"(?i){IMAGE_FLAG_NAME}",
                                    argument,
                                )
                                and argument_index + 1 < len(args)
                                and isinstance(args[argument_index + 1], str)
                            ):
                                dynamic.append(
                                    (
                                        f"{surface} dynamic image {argument}",
                                        args[argument_index + 1],
                                    )
                                )
                            else:
                                for option, reference in literal_image_flags(argument):
                                    dynamic.append((f"{surface} dynamic image {option}", reference))

        for child in value.values():
            visit(child, document)

    for index, document in enumerate(yaml.safe_load_all(text), 1):
        if document is None:
            continue
        if isinstance(document, dict):
            kind = document.get("kind", "document")
            metadata = document.get("metadata", {})
            name = metadata.get("name", "unnamed") if isinstance(metadata, dict) else "unnamed"
            label = f"document #{index} {kind}/{name}"
        else:
            label = f"document #{index}"
        visit(document, label)
    return images, dynamic


def add_reference(
    checked: list[tuple[str, str]], errors: list[str], role: str, reference: str
) -> None:
    checked.append((role, reference))
    if not PINNED_REFERENCE.fullmatch(reference):
        errors.append(f"{role}: {reference!r} is not digest pinned")


def run(command: list[str], root: Path) -> tuple[str, str | None]:
    result = subprocess.run(command, cwd=root, text=True, capture_output=True)
    if result.returncode:
        return "", f"{' '.join(command)} failed: {result.stderr.strip()}"
    return result.stdout, None


def scan_repository(root: Path) -> tuple[list[tuple[str, str]], list[str]]:
    checked: list[tuple[str, str]] = []
    errors: list[str] = []

    dockerfiles = sorted(path for path in root.rglob("Dockerfile") if ".git" not in path.parts)
    required_dockerfiles = {
        "crates/control-plane/Dockerfile",
        "benchmarks/rust-container-agent/Dockerfile",
    }
    found_dockerfiles = {str(path.relative_to(root)) for path in dockerfiles}
    for missing in sorted(required_dockerfiles - found_dockerfiles):
        errors.append(f"Dockerfile required but missing: {missing}")
    for path in dockerfiles:
        docker_references = re.findall(
            r"(?m)^FROM\s+([^\s]+)(?:\s+AS\s+\S+)?\s*$",
            path.read_text(encoding="utf-8"),
        )
        if str(path.relative_to(root)) in required_dockerfiles and len(docker_references) != 2:
            errors.append(f"{path.relative_to(root)}: expected two bases, found {len(docker_references)}")
        if not docker_references:
            errors.append(f"{path.relative_to(root)}: no Dockerfile bases found")
        for index, reference in enumerate(docker_references):
            role = ("Dockerfile builder base" if index == 0 else
                    "Dockerfile runtime base" if index == 1 else "Dockerfile additional base")
            add_reference(checked, errors, f"{role} {path.relative_to(root)}", reference)

    workflows = root / ".github" / "workflows"
    for path in sorted((*workflows.glob("*.yml"), *workflows.glob("*.yaml"))):
        try:
            service_images = workflow_service_images(path.read_text(encoding="utf-8"))
        except yaml.YAMLError as parse_error:
            errors.append(f"GitHub workflow {path.relative_to(root)} is invalid YAML: {parse_error}")
            continue
        for job_name, service_name, reference in service_images:
            role = (
                f"GitHub workflow service {path.relative_to(root)} "
                f"jobs/{job_name}/services/{service_name}"
            )
            add_reference(checked, errors, role, reference)

    local_render, error = run(
        [
            "helm", "template", "image-contract", str(root / "charts" / "wasmagenthq"),
            "--namespace", "wasmagenthq-system",
            "--set-string", "controller.image.repository=example.invalid/controller:contract",
            "--set-string", "controller.image.digest=sha256:" + "a" * 64,
            "--set-string", "networkPolicy.kubernetesApiCidrs[0]=203.0.113.42/32",
        ],
        root,
    )
    if error:
        errors.append(error)
    else:
        try:
            rendered_images, dynamic_images = rendered_podspec_images(local_render, "Helm")
        except yaml.YAMLError as parse_error:
            errors.append(f"Helm chart rendered invalid YAML: {parse_error}")
            rendered_images, dynamic_images = [], []
        if not rendered_images:
            errors.append("Helm chart rendered no executable images")
        for role, reference in rendered_images:
            add_reference(checked, errors, role, reference)
        for marker in ("example.invalid/controller", "postgres:"):
            matches = [reference for _, reference in rendered_images if marker in reference]
            if len(matches) != 1:
                errors.append(f"Helm required image {marker}: expected one, found {matches}")
        for role, reference in dynamic_images:
            add_reference(checked, errors, role, reference)

    for script_name, role in (
        ("deploy-poc.sh", "deploy curl gate"),
        ("conformance.sh", "conformance curl gate"),
        ("direct-egress-conformance.sh", "ephemeral curl gate"),
    ):
        text = (root / "scripts" / script_name).read_text(encoding="utf-8")
        match = re.search(r'^CURL_IMAGE="\$\{CURL_IMAGE:-([^"}]+)\}"$', text, re.MULTILINE)
        if not match:
            errors.append(f"{role}: CURL_IMAGE literal is missing")
        else:
            add_reference(checked, errors, role, match.group(1))

    for script_name in ("deploy-poc.sh", "conformance.sh"):
        text = (root / "scripts" / script_name).read_text(encoding="utf-8")
        match = re.search(r'^POSTGRES_IMAGE="\$\{POSTGRES_IMAGE:-([^"}]+)\}"$', text, re.MULTILINE)
        if not match:
            errors.append(f"{script_name}: POSTGRES_IMAGE default is missing")
        else:
            add_reference(checked, errors, f"{script_name} postgres default", match.group(1))

    for path in sorted((root / "scripts").glob("*.sh")):
        text = strip_shell_comments(path.read_text(encoding="utf-8"))
        for option, reference in literal_image_flags(text):
            add_reference(
                checked,
                errors,
                f"deployment script {path.relative_to(root)} {option}",
                reference,
            )

    spinkube_render, error = run(
        [str(root / "scripts" / "bootstrap-spinkube.sh"), "--render"], root
    )
    if error:
        errors.append(error)
    else:
        try:
            rendered_images, dynamic = rendered_podspec_images(spinkube_render, "SpinKube")
        except yaml.YAMLError as parse_error:
            errors.append(f"SpinKube charts rendered invalid YAML: {parse_error}")
            rendered_images, dynamic = [], []
        if not rendered_images:
            errors.append("SpinKube charts rendered no executable images")
        for role, reference in rendered_images:
            add_reference(checked, errors, role, reference)
        for role, reference in dynamic:
            add_reference(checked, errors, role, reference)
        required_dynamic = {"SHIM_DOWNLOADER_IMAGE", "SHIM_NODE_INSTALLER_IMAGE"}
        observed_dynamic = {
            role.removeprefix("SpinKube dynamic image ") for role, _ in dynamic
        }
        if not required_dynamic <= observed_dynamic:
            errors.append(
                f"SpinKube dynamic images missing: {sorted(required_dynamic - observed_dynamic)}"
            )

    pinning_script = root / "scripts" / "pin-cert-manager-images.py"
    try:
        pinning_globals = runpy.run_path(str(pinning_script))
        cert_images = pinning_globals["PINNED_IMAGES"]
        cert_argument_images = pinning_globals["PINNED_ARGUMENT_IMAGES"]
    except (OSError, KeyError) as error:
        errors.append(f"cert-manager pin map unavailable: {error}")
        cert_images = {}
        cert_argument_images = {}
    expected_cert_roles = {
        "cert-manager-cainjector": "cert-manager cainjector",
        "cert-manager-controller": "cert-manager controller",
        "cert-manager-webhook": "cert-manager webhook",
    }
    for tagged, digest in cert_images.items():
        matches = [role for marker, role in expected_cert_roles.items() if marker in tagged]
        if len(matches) != 1:
            errors.append(f"cert-manager: unexpected image key {tagged}")
        else:
            add_reference(checked, errors, matches[0], f"{tagged}@{digest}")
    if len(cert_images) != len(expected_cert_roles):
        errors.append(f"cert-manager: expected three pinned images, found {len(cert_images)}")
    for tagged, digest in cert_argument_images.items():
        add_reference(checked, errors, "cert-manager dynamic solver", f"{tagged}@{digest}")
    if len(cert_argument_images) != 1:
        errors.append(
            f"cert-manager: expected one dynamic solver image, found {len(cert_argument_images)}"
        )

    build = (root / "scripts" / "build-push.sh").read_text(encoding="utf-8")
    for path, construct, rationale in ACR_PUSH_DESTINATION_ALLOWLIST:
        if path != "scripts/build-push.sh" or "push destination" not in rationale.lower():
            errors.append(f"invalid mutable-image allowlist entry: {path}: {rationale}")
        if len(re.findall(construct, build)) != 1:
            errors.append(f"ACR push allowlist construct must occur exactly once: {construct}")
    for role, construct in (
        ("controller deployment output", '${ACR_LOGIN_SERVER}/${CONTROLLER_REPOSITORY}:${IMAGE_TAG}@${CONTROLLER_DIGEST}'),
        ("agent deployment output", '${ACR_LOGIN_SERVER}/${AGENT_REPOSITORY}:${IMAGE_TAG}@${AGENT_DIGEST}'),
    ):
        if build.count(construct) != 1:
            errors.append(f"{role}: readable tag@digest construction is missing")
        else:
            checked.append((role, construct))

    return checked, errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    checked, errors = scan_repository(args.root.resolve())
    for role, reference in checked:
        print(f"PASS {role}: {reference}")
    if errors:
        for error in errors:
            print(f"FAIL {error}", file=sys.stderr)
        return 1
    print(
        f"Verified {len(checked)} repo-owned executable image references; "
        f"{len(ACR_PUSH_DESTINATION_ALLOWLIST)} ACR push destinations allowlisted"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
