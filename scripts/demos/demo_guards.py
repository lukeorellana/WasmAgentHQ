"""Fail closed when the local demo evidence does not prove its checks."""


def validate_evidence(evidence):
    if evidence["deniedCapabilityStatus"] != 403:
        raise RuntimeError("capability denial was not enforced")
    if evidence["directEgressBlocked"] is not True:
        raise RuntimeError("direct egress was not blocked")
    if evidence["recoveryOperationCount"] != 2:
        raise RuntimeError("recovery did not preserve exactly two operations")
