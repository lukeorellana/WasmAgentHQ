#!/usr/bin/env python3
"""Replace cert-manager release image tags with verified index digests."""
from pathlib import Path
import re
import sys

PINNED_IMAGES = {
    "quay.io/jetstack/cert-manager-cainjector:v1.20.0": "sha256:6a620381d99583d886e8ce745c872f638bcfc854964ad95d657eec2048a6dca1",
    "quay.io/jetstack/cert-manager-controller:v1.20.0": "sha256:b9009aa6b45b59da1363a26dab15aee7d77c7ce01ac2c1cf05ecd1121462db16",
    "quay.io/jetstack/cert-manager-webhook:v1.20.0": "sha256:2133daae1f08ad54bcfd317f4a19b48e2bba1c490dbf04e74c4666b3d5d6a69b",
}
PINNED_ARGUMENT_IMAGES = {
    "quay.io/jetstack/cert-manager-acmesolver:v1.20.0": "sha256:5b8f5c747bf4b966eaa244260ac7c6b513871bc3b7c6e2c4a06c3b143d7c8a75",
}
IMAGE_LINE = re.compile(r"(?m)^(\s*(?:-\s*)?image:\s*[\"']?)([^\s\"']+)([\"']?\s*)$")
SOLVER_ARGUMENT = re.compile(r"(?m)^\s*-\s*--acme-http01-solver-image=([^\s]+)\s*$")


def pin_manifest(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    for tagged, digest in PINNED_IMAGES.items():
        pinned = f"{tagged}@{digest}"
        occurrences = text.count(tagged)
        if occurrences != 1:
            raise ValueError(f"expected exactly one {tagged}, found {occurrences}")
        text = text.replace(tagged, pinned)
    for tagged, digest in PINNED_ARGUMENT_IMAGES.items():
        pinned = f"{tagged}@{digest}"
        occurrences = text.count(tagged)
        if occurrences != 1:
            raise ValueError(f"expected exactly one dynamic solver image {tagged}, found {occurrences}")
        text = text.replace(tagged, pinned)

    images = [match.group(2) for match in IMAGE_LINE.finditer(text)]
    expected = {f"{tagged}@{digest}" for tagged, digest in PINNED_IMAGES.items()}
    if set(images) != expected or len(images) != len(expected):
        raise ValueError(f"unexpected cert-manager images after pinning: {images}")
    solver_images = SOLVER_ARGUMENT.findall(text)
    expected_solvers = [
        f"{tagged}@{digest}" for tagged, digest in PINNED_ARGUMENT_IMAGES.items()
    ]
    if solver_images != expected_solvers:
        raise ValueError(f"unexpected cert-manager solver images after pinning: {solver_images}")
    path.write_text(text, encoding="utf-8")


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {Path(sys.argv[0]).name} MANIFEST", file=sys.stderr)
        return 2
    try:
        pin_manifest(Path(sys.argv[1]))
    except (OSError, ValueError) as error:
        print(f"cert-manager image pinning failed: {error}", file=sys.stderr)
        return 1
    print(f"Pinned cert-manager images: {len(PINNED_IMAGES) + len(PINNED_ARGUMENT_IMAGES)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
