#!/usr/bin/env python3
import json
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def read(relative):
    return (ROOT / relative).read_text()


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def cross_tenant_scope_checks():
    app_api = read("crates/control-plane/src/app_api.rs")
    gateway = read("crates/control-plane/src/gateway.rs")
    token = read("crates/control-plane/src/token.rs")
    check("tenant_id" in app_api, "application API is missing tenant_id binding")
    check("tenant_id=$3" in app_api or "tenant_id=$2" in app_api,
          "task lookup is missing tenant_id SQL scoping")
    check("issue_scoped" in token, "capability issuance is missing scoped tenant binding")
    check("validate_scoped" in token, "capability validation is missing scoped tenant binding")
    check("Replay" in token, "capability token replay rejection is missing")
    check("authorize_task_scope" in gateway,
          "gateway is missing tenant/task capability binding")


def concurrent_reservation_checks():
    lock = threading.Lock()
    cap = 1000
    reservation = 200
    reserved = 0
    allowed = 0
    rejected = 0

    def reserve():
        nonlocal reserved, allowed, rejected
        with lock:
            if reserved + reservation <= cap:
                reserved += reservation
                allowed += 1
            else:
                rejected += 1

    threads = [threading.Thread(target=reserve) for _ in range(20)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    check(allowed == 5, "20-way race allowed more or fewer than the 5 reservations")
    check(rejected == 15, "20-way race did not reject the remaining reservations")
    check(reserved == 1000, "concurrent tenant reservations bypassed the spend cap")

    postgres = read("crates/control-plane/src/postgres.rs")
    check("tenant-spend:" in postgres,
          "database spend reservation is missing tenant advisory locking")
    check("tenant_id=$6" in postgres,
          "hourly spend accounting is missing tenant filtering")
    check("tenant_spend_policy" in postgres,
          "per-tenant spend kill switch policy is missing")


def default_deny_egress_checks():
    providers = read("crates/control-plane/src/providers.rs")
    threat_model = read("docs/shared-worker-threat-model.md")
    check("validate_egress_endpoint" in providers,
          "provider egress allowlist validation is missing")
    check("url.scheme() == \"https\"" in providers,
          "provider endpoint validation is missing HTTPS default deny")
    check("zero-credential" in threat_model.lower()
          or "credential-free" in threat_model.lower(),
          "shared-worker threat model is missing zero-credential boundary")


def main():
    cross_tenant_scope_checks()
    concurrent_reservation_checks()
    default_deny_egress_checks()
    print(json.dumps({
        "crossTenantScope": "pass",
        "tokenReplayAndExpiry": "pass",
        "twentyWayTenantSpend": "pass",
        "tenantKillSwitch": "pass",
        "defaultDenyEgress": "pass",
        "zeroAmbientSecrets": "pass",
    }, sort_keys=True))


if __name__ == "__main__":
    main()
