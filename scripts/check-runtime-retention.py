#!/usr/bin/env python3
"""Reject deployment-time SpinApp deletion, regardless of helper naming."""
from __future__ import annotations

from pathlib import Path
import re
import shlex
import sys


ALLOWED_DELETE_STATEMENTS = frozenset(
    {
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete '
            "serviceaccount/direct-spin-gate --ignore-not-found --wait=true >/dev/null"
        ),
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete pod direct-spin-gate-client '
            "--ignore-not-found >/dev/null"
        ),
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete pod direct-spin-gate-client '
            "--wait=false >/dev/null"
        ),
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete agenttask/poc-deployment-gate '
            "--ignore-not-found --wait=true >/dev/null"
        ),
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete wasmagent/coordinator '
            "--ignore-not-found --wait=true >/dev/null"
        ),
        (
            '"${KUBECTL}" -n "${NAMESPACE}" delete wasmagent/researcher '
            "--ignore-not-found --wait=true >/dev/null"
        ),
    }
)


def executable_statements(text: str) -> list[tuple[int, str]]:
    """Return logical, non-comment shell statements with line numbers."""
    statements: list[tuple[int, str]] = []
    pending = ""
    start = 0
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if not pending:
            start = number
        pending += (" " if pending else "") + line.removesuffix("\\").rstrip()
        if not line.endswith("\\"):
            statements.append((start, pending))
            pending = ""
    if pending:
        statements.append((start, pending))
    return statements


def kubectl_action_is_dynamic(statement: str) -> bool:
    """Reject a SpinApp command whose Kubernetes action comes from a variable."""
    if "spinapp" not in statement.lower():
        return False
    try:
        words = shlex.split(statement)
    except ValueError:
        return "kubectl" in statement.lower()
    for index, word in enumerate(words):
        if word not in {"kubectl", "${KUBECTL}"}:
            continue
        action = index + 1
        while action < len(words):
            option = words[action]
            if option in {"-n", "--namespace", "--context", "--kubeconfig"}:
                action += 2
            elif option.startswith("-"):
                action += 1
            else:
                break
        if action >= len(words) or words[action].startswith("$"):
            return True
    return False


def forbidden_deletions(text: str) -> list[tuple[int, str]]:
    """Reject every delete command except exact, static deployment-gate cleanup."""
    findings = []
    for line, statement in executable_statements(text):
        unquoted = statement.replace('"', "").replace("'", "")
        if statement not in ALLOWED_DELETE_STATEMENTS and (
            re.search(r"(?:^|[;&|{}()]|\s)delete(?:\s|$)", unquoted)
            or kubectl_action_is_dynamic(statement)
        ):
            findings.append((line, statement))
    return findings


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {Path(sys.argv[0]).name} DEPLOY_SCRIPT", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    try:
        findings = forbidden_deletions(path.read_text(encoding="utf-8"))
    except OSError as error:
        print(f"runtime-retention check failed: {error}", file=sys.stderr)
        return 1
    if findings:
        for line, statement in findings:
            print(
                f"unapproved kubectl delete statement at {path}:{line}: {statement}",
                file=sys.stderr,
            )
        return 1
    print(
        "SpinApps retained unconditionally: AgentTask lists cannot see PG-only delegated "
        "children or close late AgentTask admission races."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
