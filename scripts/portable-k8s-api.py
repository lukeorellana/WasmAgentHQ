#!/usr/bin/env python3
"""Discover the in-cluster Kubernetes API addresses and ports for NetworkPolicy."""
import argparse
import ipaddress
import json
import socket
import subprocess
import sys
from urllib.parse import urlparse


def exact_cidr(value):
    try:
        network = ipaddress.ip_network(value, strict=True)
    except ValueError as error:
        raise ValueError(f"invalid Kubernetes API CIDR {value!r}") from error
    if network.prefixlen != network.max_prefixlen or network.network_address.is_loopback or network.network_address.is_unspecified:
        raise ValueError(f"Kubernetes API CIDR must be a non-loopback IPv4 /32 or IPv6 /128: {value!r}")
    return str(network)


def get_json(kubectl, resource):
    result = subprocess.run(
        [kubectl, "-n", "default", "get", resource, "kubernetes", "-o", "json"],
        text=True, capture_output=True, check=True,
    )
    return json.loads(result.stdout)


def discover(kubectl, server, override):
    parsed = urlparse(server)
    if parsed.scheme != "https" or not parsed.hostname:
        raise ValueError("kubeconfig server must be an HTTPS URL with a hostname")
    endpoints = get_json(kubectl, "endpoints")
    service = get_json(kubectl, "service")
    addresses = []
    ports = set()
    for subset in endpoints.get("subsets", []):
        for item in subset.get("addresses", []):
            ip = ipaddress.ip_address(item["ip"])
            if not ip.is_loopback and not ip.is_unspecified:
                addresses.append(f"{ip}/{ip.max_prefixlen}")
        for item in subset.get("ports", []):
            if item.get("protocol", "TCP") == "TCP":
                port = item["port"]
                if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
                    raise ValueError("invalid Kubernetes API endpoint port")
                ports.add(port)
    service_spec = service.get("spec", {})
    for item in service_spec.get("ports", []):
        if item.get("protocol", "TCP") == "TCP":
            for index, port in enumerate((item["port"], item.get("targetPort"))):
                if index == 1 and (port is None or isinstance(port, str)):
                    continue
                if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
                    raise ValueError("invalid Kubernetes API service port")
                ports.add(port)
    for ip in service_spec.get("clusterIPs", [service_spec.get("clusterIP")]):
        if ip and ip != "None":
            address = ipaddress.ip_address(ip)
            if not address.is_loopback and not address.is_unspecified:
                addresses.append(f"{address}/{address.max_prefixlen}")
    if override:
        addresses = [exact_cidr(part.strip()) for part in override.split(",")]
    else:
        try:
            host = ipaddress.ip_address(parsed.hostname)
        except ValueError:
            host = None
        if host is None:
            try:
                entries = socket.getaddrinfo(parsed.hostname, None, socket.AF_UNSPEC, socket.SOCK_STREAM)
            except socket.gaierror:
                if not addresses:
                    raise
                entries = []
            for entry in entries:
                ip = ipaddress.ip_address(entry[4][0])
                if not ip.is_loopback and not ip.is_unspecified:
                    addresses.append(f"{ip}/{ip.max_prefixlen}")
        elif not host.is_loopback and not host.is_unspecified:
            addresses.append(f"{host}/{host.max_prefixlen}")
    if not addresses:
        raise ValueError("no non-loopback Kubernetes API addresses discovered")
    if not ports:
        raise ValueError("no Kubernetes API TCP ports discovered")
    return {"cidrs": sorted(set(map(exact_cidr, addresses))), "ports": sorted(ports)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kubectl", default="kubectl")
    parser.add_argument("--server", required=True)
    parser.add_argument("--cidrs", default="")
    args = parser.parse_args()
    try:
        print(json.dumps(discover(args.kubectl, args.server, args.cidrs)))
    except (ValueError, KeyError, TypeError, OSError, subprocess.CalledProcessError) as error:
        print(f"Kubernetes API discovery failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
