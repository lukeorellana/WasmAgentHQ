#!/usr/bin/env python3
"""Verify an image tag resolves to its pinned OCI index and linux/amd64."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys
from urllib.error import HTTPError
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit
from urllib.request import Request, urlopen

REFERENCE = re.compile(r"^(?P<tag>[^\s@]+:[^\s@]+)@(?P<digest>sha256:[0-9a-f]{64})$")
INDEX_MEDIA_TYPES = {
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
}


def _registry_parts(tag: str) -> tuple[str, str, str]:
    repository_name, separator, image_tag = tag.rpartition(":")
    if not separator or not repository_name or not image_tag:
        raise ValueError(f"image tag must include a repository and tag: {tag}")

    components = repository_name.split("/")
    first = components[0]
    has_explicit_registry = len(components) > 1 and (
        "." in first or ":" in first or first == "localhost"
    )
    if has_explicit_registry:
        registry = first
        repository = "/".join(components[1:])
    else:
        registry = "docker.io"
        repository = repository_name

    if registry in {"docker.io", "index.docker.io"}:
        registry = "registry-1.docker.io"
        if "/" not in repository:
            repository = f"library/{repository}"
    return registry, repository, image_tag


def _bearer_token(challenge: str) -> str:
    if not challenge.startswith("Bearer "):
        raise ValueError(f"unsupported registry authentication challenge: {challenge}")
    parameters = dict(
        (key, value.strip().strip('"'))
        for key, value in re.findall(r'(\w+)=("[^"]*"|[^,]+)', challenge[7:])
    )
    realm = parameters.pop("realm", None)
    if not realm:
        raise ValueError("registry bearer challenge has no realm")
    parsed = urlsplit(realm)
    query = dict(parse_qsl(parsed.query))
    query.update(parameters)
    token_url = urlunsplit((parsed.scheme, parsed.netloc, parsed.path, urlencode(query), ""))
    with urlopen(Request(token_url), timeout=30) as response:
        document = json.load(response)
    token = document.get("token") or document.get("access_token")
    if not token:
        raise ValueError("registry token response has no token")
    return token


def load_online(tag: str) -> bytes:
    registry, repository, image_tag = _registry_parts(tag)
    url = f"https://{registry}/v2/{repository}/manifests/{image_tag}"
    headers = {"Accept": ", ".join(sorted(INDEX_MEDIA_TYPES))}
    request = Request(url, headers=headers)
    try:
        with urlopen(request, timeout=30) as response:
            return response.read()
    except HTTPError as error:
        if error.code != 401:
            raise ValueError(f"registry query failed for {tag}: HTTP {error.code}") from error
        challenge = error.headers.get("WWW-Authenticate", "")
    token = _bearer_token(challenge)
    request = Request(url, headers={**headers, "Authorization": f"Bearer {token}"})
    with urlopen(request, timeout=30) as response:
        return response.read()


def verify(reference: str, payload: bytes) -> None:
    match = REFERENCE.fullmatch(reference)
    if not match:
        raise ValueError(f"reference must be tag@sha256: {reference}")
    resolved = "sha256:" + hashlib.sha256(payload).hexdigest()
    expected = match.group("digest")
    if resolved != expected:
        raise ValueError(f"{match.group('tag')} tag resolved to {resolved}, not {expected}")
    try:
        manifest = json.loads(payload)
    except json.JSONDecodeError as error:
        raise ValueError(f"registry returned invalid JSON: {error}") from error
    if manifest.get("mediaType") not in INDEX_MEDIA_TYPES:
        raise ValueError(
            f"{match.group('tag')} is not a multi-architecture OCI index: "
            f"{manifest.get('mediaType')!r}"
        )
    platforms = {
        (entry.get("platform", {}).get("os"), entry.get("platform", {}).get("architecture"))
        for entry in manifest.get("manifests", [])
    }
    if ("linux", "amd64") not in platforms:
        raise ValueError(f"{match.group('tag')} index has no linux/amd64 manifest")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", help="readable tag@sha256:index-digest reference")
    parser.add_argument(
        "--manifest-file",
        type=Path,
        help="deterministic offline OCI index fixture; otherwise query the registry",
    )

    args = parser.parse_args()
    try:
        match = REFERENCE.fullmatch(args.reference)
        if not match:
            raise ValueError(f"reference must be tag@sha256: {args.reference}")
        payload = (
            args.manifest_file.read_bytes()
            if args.manifest_file
            else load_online(match.group("tag"))
        )
        verify(args.reference, payload)
    except (OSError, ValueError) as error:
        print(f"registry image verification failed: {error}", file=sys.stderr)
        return 1
    print(f"PASS {args.reference}: tag digest and linux/amd64 verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
