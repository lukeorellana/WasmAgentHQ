{{- range $name, $provider := dict "generalModelProvider" .Values.generalModelProvider "webSearchProvider" .Values.webSearchProvider }}
{{- if not (kindIs "bool" $provider.enabled) }}{{ fail (printf "%s.enabled must be a boolean" $name) }}{{ end }}
{{- if not (kindIs "bool" $provider.killSwitch) }}{{ fail (printf "%s.killSwitch must be a boolean" $name) }}{{ end }}
{{- if and (eq $name "generalModelProvider") (not (has $provider.authMode (list "azure_workload_identity" "openai_compatible"))) }}{{ fail "invalid generalModelProvider.authMode" }}{{ end }}
{{- $limit := ternary $provider.hourlyTokenLimit $provider.hourlyCallLimit (eq $name "generalModelProvider") }}
{{- if not (regexMatch "^(0|[1-9][0-9]{0,18})$" (toString $limit)) }}{{ fail (printf "%s hourly limit must be a nonnegative integer" $name) }}{{ end }}
{{- if $provider.enabled }}
{{- if or (not (kindIs "bool" $.Values.networkPolicy.enabled)) (not $.Values.networkPolicy.enabled) }}{{ fail (printf "%s requires networkPolicy.enabled" $name) }}{{ end }}
{{- if not (regexMatch "^https://[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?(\\.[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?)*(:443)?(/[^?#[:space:]]*)?(\\?[^#[:space:]]*)?$" $provider.endpoint) }}{{ fail (printf "%s requires a valid https:// endpoint" $name) }}{{ end }}
{{- if eq $name "generalModelProvider" }}
{{- if eq $provider.authMode "azure_workload_identity" }}
{{- range list $provider.workloadIdentity.clientId $provider.workloadIdentity.tenantId }}
{{- if not (regexMatch "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$" .) }}{{ fail "generalModelProvider workload identity requires canonical client and tenant UUIDs" }}{{ end }}
{{- end }}
{{- if or (not (kindIs "slice" $provider.workloadIdentity.azureActiveDirectoryCidrs)) (not $provider.workloadIdentity.azureActiveDirectoryCidrs) }}{{ fail "generalModelProvider workload identity requires Azure Active Directory CIDRs" }}{{ end }}
{{- range $provider.workloadIdentity.azureActiveDirectoryCidrs }}
{{- if not (regexMatch "^([0-9]{1,3}\\.){3}[0-9]{1,3}/32$" .) }}{{ fail "workload identity egress must use exact IPv4 /32 CIDRs" }}{{ end }}
{{- range (splitList "." (trimSuffix "/32" .)) }}
{{- if or (gt (int .) 255) (and (gt (len .) 1) (hasPrefix "0" .)) }}{{ fail "workload identity egress CIDR contains invalid IPv4 octet" }}{{ end }}
{{- end }}
{{- end }}
{{- if not (regexMatch "^[a-zA-Z0-9_-]{1,128}$" $provider.reasoningDeployment) }}{{ fail "invalid reasoning deployment" }}{{ end }}
{{- if not (regexMatch "^[a-zA-Z0-9_-]{1,128}$" $provider.fastDeployment) }}{{ fail "invalid fast deployment" }}{{ end }}
{{- if not (regexMatch "^https://[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?(\\.[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?)*(:443)?/?$" $provider.endpoint) }}{{ fail "model endpoint must be an HTTPS origin" }}{{ end }}
{{- else }}
{{- range list $provider.reasoningDeployment $provider.fastDeployment }}
{{- if or (not (regexMatch "^[a-zA-Z0-9._:/-]{1,128}$" .)) (contains ".." .) }}{{ fail "invalid compatible model name" }}{{ end }}
{{- end }}
{{- if not (regexMatch "^https://[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?(\\.[a-zA-Z0-9]([a-zA-Z0-9-]*[a-zA-Z0-9])?)*(:443)?(/|/v1/?)?$" $provider.endpoint) }}{{ fail "compatible model endpoint must be an HTTPS origin or /v1" }}{{ end }}
{{- if not (regexMatch "^[a-zA-Z0-9._-]+$" $provider.secretKey) }}{{ fail "generalModelProvider requires a valid secret key" }}{{ end }}
{{- if or (has $provider.secretKey (list "postgres-password" "database-url" "task-token-secret")) (and $.Values.webSearchProvider.enabled (eq $provider.secretKey $.Values.webSearchProvider.secretKey)) (and $.Values.appApi.enabled (has $provider.secretKey (list $.Values.appApi.secretKey $.Values.appApi.oidcConfigSecretKey))) }}{{ fail "generalModelProvider secret key must not collide with other credentials" }}{{ end }}
{{- end }}
{{- end }}
{{- if and (eq $name "webSearchProvider") (not (regexMatch "^[a-zA-Z0-9._-]+$" $provider.secretKey)) }}{{ fail "webSearchProvider requires a valid secret key" }}{{ end }}
{{- if and (eq $name "webSearchProvider") (or (has $provider.secretKey (list "postgres-password" "database-url" "task-token-secret")) (and $.Values.appApi.enabled (has $provider.secretKey (list $.Values.appApi.secretKey $.Values.appApi.oidcConfigSecretKey)))) }}{{ fail "webSearchProvider secret key must not collide with other credentials" }}{{ end }}
{{- if or (not (kindIs "slice" $provider.cidrs)) (not $provider.cidrs) }}{{ fail (printf "%s requires exact IPv4 /32 CIDRs" $name) }}{{ end }}
{{- range $provider.cidrs }}
{{- if not (regexMatch "^([0-9]{1,3}\\.){3}[0-9]{1,3}/32$" .) }}{{ fail "provider egress must use exact IPv4 /32 CIDRs" }}{{ end }}
{{- range (splitList "." (trimSuffix "/32" .)) }}
{{- if or (gt (int .) 255) (and (gt (len .) 1) (hasPrefix "0" .)) }}{{ fail "provider egress CIDR contains invalid IPv4 octet" }}{{ end }}
{{- end }}
{{- end }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" $ }}-{{ $name | lower }}-egress
  namespace: {{ $.Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/name: {{ include "wasmagenthq.name" $ }}
      app.kubernetes.io/instance: {{ $.Release.Name }}
      app.kubernetes.io/component: control-plane
  policyTypes: ["Egress"]
  egress:
    - to:
        {{- range $provider.cidrs }}
        - ipBlock:
            cidr: {{ . | quote }}
        {{- end }}
      ports:
        - { protocol: TCP, port: 443 }
{{- end }}
{{- end }}
{{- if and .Values.generalModelProvider.enabled (eq .Values.generalModelProvider.authMode "azure_workload_identity") }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-workload-identity-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
      app.kubernetes.io/component: control-plane
  policyTypes: ["Egress"]
  egress:
    - to:
        {{- range .Values.generalModelProvider.workloadIdentity.azureActiveDirectoryCidrs }}
        - ipBlock:
            cidr: {{ . | quote }}
        {{- end }}
      ports:
        - { protocol: TCP, port: 443 }
{{- end }}
