---
status: accepted
---

# Separate user intent from execution authority

Kubernetes resource specifications and object identifiers define user intent and identity. PostgreSQL is authoritative for the Execution Journal. Kubernetes status is a bounded projection from PostgreSQL. This split avoids large etcd records while preserving the Kubernetes operator experience. The controller repairs status drift from the journal after partial writes or restarts.
