---
status: accepted
---

# Prove SpinKube directly before controller reconciliation

The AKS POC first runs one digest-pinned SpinApp through a private ClusterIP service. The same conformance case then runs through WasmAgent and AgentTask reconciliation. This sequence separates AKS and SpinKube failures from controller failures.

The POC pins Kubernetes 1.34 on Ubuntu nodes, Spin Operator 0.6.1, Runtime Class Manager 0.2.0, containerd-shim-spin 0.26.0, and Spin 4.1.0. AKS 1.35 defaults to Ubuntu 24.04 with containerd 2.x. The shim installer does not currently configure the containerd 2.x CRI path correctly. Deployment must fail before shim installation when a selected node does not use containerd 1.6 or 1.7.
