apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
rules:
  - apiGroups: ["agents.wasmagenthq.io"]
    resources: ["wasmagents", "agenttasks"]
    verbs: ["get", "list", "watch", "create", "update", "patch"]
  - apiGroups: ["agents.wasmagenthq.io"]
    resources: ["wasmagents/status", "agenttasks/status"]
    verbs: ["get", "update", "patch"]
  - apiGroups: ["core.spinkube.dev"]
    resources: ["spinapps"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  {{- if .Values.retirement.enabled }}
  - apiGroups: [""]
    resources: ["pods"]
    verbs: ["get", "list"]
  {{- end }}
  - apiGroups: [""]
    resources: ["events"]
    verbs: ["create", "patch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
subjects:
  - kind: ServiceAccount
    name: {{ include "wasmagenthq.fullname" . }}-controller
    namespace: {{ .Release.Namespace }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: {{ include "wasmagenthq.fullname" . }}-controller
