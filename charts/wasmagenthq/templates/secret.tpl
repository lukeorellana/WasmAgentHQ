{{- if .Values.secrets.create }}
apiVersion: v1
kind: Secret
metadata:
  name: {{ include "wasmagenthq.fullname" . }}
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
type: Opaque
stringData:
  postgres-password: {{ required "secrets.postgresPassword is required when creating the Secret" .Values.secrets.postgresPassword | quote }}
  database-url: {{ required "secrets.databaseUrl is required when creating the Secret" .Values.secrets.databaseUrl | quote }}
  task-token-secret: {{ required "secrets.taskTokenSecret is required when creating the Secret" .Values.secrets.taskTokenSecret | quote }}
  {{- if and .Values.appApi.enabled .Values.secrets.appApiCallersJson }}
  {{ .Values.appApi.secretKey | quote }}: {{ .Values.secrets.appApiCallersJson | quote }}
  {{- end }}
  {{- if and .Values.appApi.enabled .Values.secrets.appApiOidcConfigJson }}
  {{ .Values.appApi.oidcConfigSecretKey | quote }}: {{ .Values.secrets.appApiOidcConfigJson | quote }}
  {{- end }}
  {{- if .Values.webSearchProvider.enabled }}
  {{ .Values.webSearchProvider.secretKey | quote }}: {{ required "secrets.webSearchApiKey is required" .Values.secrets.webSearchApiKey | quote }}
  {{- end }}
  {{- if and .Values.generalModelProvider.enabled (eq .Values.generalModelProvider.authMode "openai_compatible") }}
  {{ .Values.generalModelProvider.secretKey | quote }}: {{ required "secrets.generalModelApiKey is required" .Values.secrets.generalModelApiKey | quote }}
  {{- end }}
{{- end }}
