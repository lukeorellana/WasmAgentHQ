---
status: accepted
---

# Keep agents outside the trusted control plane

WasmAgentHQ treats agent code, model output, prompts, and external tool results as untrusted. Agents receive signed Attempt tokens and can reach only the Capability Gateway. The trusted control plane owns provider credentials, PostgreSQL access, policy, task identity, and Kubernetes access. This boundary prevents a compromised agent from bypassing capability policy through broad credentials.
