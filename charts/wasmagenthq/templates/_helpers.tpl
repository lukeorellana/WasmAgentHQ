{{- define "wasmagenthq.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "wasmagenthq.postgresqlName" -}}
{{- if .Values.postgresql.nameOverride -}}
{{- .Values.postgresql.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-postgresql" (include "wasmagenthq.fullname" .) -}}
{{- end -}}
{{- end }}

{{- define "wasmagenthq.postgresqlLabel" -}}
{{- default (include "wasmagenthq.name" .) .Values.postgresql.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end }}

{{- define "wasmagenthq.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name (include "wasmagenthq.name" .) | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "wasmagenthq.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "wasmagenthq.secretName" -}}
{{- if .Values.secrets.create }}{{ include "wasmagenthq.fullname" . }}{{ else }}{{ required "secrets.existingSecret is required when secrets.create=false" .Values.secrets.existingSecret }}{{ end }}
{{- end }}

{{- define "wasmagenthq.controllerImage" -}}
{{- printf "%s@%s" (required "controller.image.repository is required" .Values.controller.image.repository) (required "controller.image.digest is required" .Values.controller.image.digest) -}}
{{- end }}

{{- define "wasmagenthq.admissionConfigurationName" -}}
{{- if .Values.retirement.namespacedWebhookName -}}
{{- printf "%s-%s-runtime-admission" (include "wasmagenthq.fullname" .) .Release.Namespace -}}
{{- else -}}
{{- printf "%s-runtime-admission" (include "wasmagenthq.fullname" .) -}}
{{- end -}}
{{- end }}
