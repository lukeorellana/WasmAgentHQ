{{- if not (kindIs "bool" .Values.metrics.enabled) }}
{{- fail "metrics.enabled must be a boolean" }}
{{- end }}
{{- if .Values.metrics.enabled }}
{{- if or (not (kindIs "bool" .Values.networkPolicy.enabled)) (not .Values.networkPolicy.enabled) }}
{{- fail "metrics.enabled requires networkPolicy.enabled" }}
{{- end }}
{{- $namespace := required "metrics.allowedNamespace is required" .Values.metrics.allowedNamespace }}
{{- if or (gt (len $namespace) 63) (not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" $namespace)) }}
{{- fail "metrics.allowedNamespace must be a DNS label" }}
{{- end }}
{{- $port := .Values.metrics.port }}
{{- if or (not (or (kindIs "int64" $port) (kindIs "float64" $port) (kindIs "int" $port))) (not (regexMatch "^[0-9]{1,5}$" (toString $port))) (lt (int $port) 1) (gt (int $port) 65535) }}
{{- fail "metrics.port must be an integer from 1 to 65535" }}
{{- end }}
{{- if or (eq (int $port) (int .Values.controller.port)) (and .Values.retirement.enabled (eq (int $port) 8443)) }}
{{- fail "metrics.port must not collide with another listener" }}
{{- end }}
{{- if not (hasSuffix (printf ":%d" (int $port)) .Values.metrics.bindAddr) }}
{{- fail "metrics.bindAddr port must equal metrics.port" }}
{{- end }}
{{- if not (kindIs "map" .Values.metrics.allowedPodLabels) }}
{{- fail "metrics.allowedPodLabels must be a map" }}
{{- end }}
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-metrics-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
      app.kubernetes.io/component: control-plane
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: {{ $namespace | quote }}
          {{- if .Values.metrics.allowedPodLabels }}
          podSelector:
            matchLabels:
              {{- toYaml .Values.metrics.allowedPodLabels | nindent 14 }}
          {{- end }}
      ports:
        - { protocol: TCP, port: {{ $port }} }
{{- end }}
