apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
  {{- if and .Values.generalModelProvider.enabled (eq .Values.generalModelProvider.authMode "azure_workload_identity") }}
  annotations:
    azure.workload.identity/client-id: {{ .Values.generalModelProvider.workloadIdentity.clientId | quote }}
    azure.workload.identity/tenant-id: {{ .Values.generalModelProvider.workloadIdentity.tenantId | quote }}
  {{- end }}
automountServiceAccountToken: true
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-agent
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
automountServiceAccountToken: false
