{{- if .Values.networkPolicy.enabled }}
{{- if or (not (kindIs "slice" .Values.networkPolicy.kubernetesApiCidrs)) (not .Values.networkPolicy.kubernetesApiCidrs) }}
{{- fail "networkPolicy.kubernetesApiCidrs must contain at least one exact Kubernetes API CIDR" }}
{{- end }}
{{- range .Values.networkPolicy.kubernetesApiCidrs }}
{{- $cidr := toString . }}
{{- $ipv4 := and (regexMatch `^((25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])/32$` $cidr) (not (regexMatch `^(127\.|0\.0\.0\.0/)` $cidr)) }}
{{- $ipv6 := regexMatch `^(([0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,7}:|([0-9a-fA-F]{1,4}:){1,6}:[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,5}(:[0-9a-fA-F]{1,4}){1,2}|([0-9a-fA-F]{1,4}:){1,4}(:[0-9a-fA-F]{1,4}){1,3}|([0-9a-fA-F]{1,4}:){1,3}(:[0-9a-fA-F]{1,4}){1,4}|([0-9a-fA-F]{1,4}:){1,2}(:[0-9a-fA-F]{1,4}){1,5}|[0-9a-fA-F]{1,4}:((:[0-9a-fA-F]{1,4}){1,6})|:((:[0-9a-fA-F]{1,4}){1,7}|:))/128$` $cidr }}
{{- $v4part := `((25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])` }}
{{- $mixed := printf `^(([0-9a-fA-F]{1,4}:){6}|([0-9a-fA-F]{1,4}:){1,5}:|([0-9a-fA-F]{1,4}:){1}(:[0-9a-fA-F]{1,4}){1,4}:|([0-9a-fA-F]{1,4}:){2}(:[0-9a-fA-F]{1,4}){1,3}:|([0-9a-fA-F]{1,4}:){3}(:[0-9a-fA-F]{1,4}){1,2}:|([0-9a-fA-F]{1,4}:){4}:[0-9a-fA-F]{1,4}:|:((:[0-9a-fA-F]{1,4}){0,5}:))%s/128$` $v4part }}
{{- $ipv6 = or $ipv6 (regexMatch $mixed $cidr) }}
{{- $ipv6 = and $ipv6 (not (regexMatch `^[0:]+/128$` $cidr)) (not (regexMatch `^[0:]+0\.0\.0\.[01]/128$` $cidr)) (not (and (regexMatch `^[01:]+/128$` $cidr) (regexMatch `(^|:)0{0,3}1/128$` $cidr) (eq (regexReplaceAll `[0:]` $cidr "") "1/128"))) }}
{{- if or (not (kindIs "string" .)) (not (or $ipv4 $ipv6)) }}
{{- fail "networkPolicy.kubernetesApiCidrs must contain non-loopback IPv4 /32 or IPv6 /128 CIDRs" }}
{{- end }}
{{- end }}
{{- if or (not (kindIs "slice" .Values.networkPolicy.kubernetesApiPorts)) (not .Values.networkPolicy.kubernetesApiPorts) }}
{{- fail "networkPolicy.kubernetesApiPorts must contain at least one TCP port" }}
{{- end }}
{{- range .Values.networkPolicy.kubernetesApiPorts }}
{{- if or (not (or (kindIs "float64" .) (kindIs "int64" .) (kindIs "int" .))) (lt (int .) 1) (gt (int .) 65535) (ne (float64 (int .)) (float64 .)) }}
{{- fail "networkPolicy.kubernetesApiPorts must contain valid integer ports" }}
{{- end }}
{{- end }}
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-default-deny
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
spec:
  podSelector: {}
  policyTypes: ["Ingress", "Egress"]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-dns-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector: {}
  policyTypes: ["Egress"]
  egress:
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
          podSelector:
            matchLabels:
              k8s-app: kube-dns
      ports:
        - { protocol: UDP, port: 53 }
        - { protocol: TCP, port: 53 }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-direct-gate-client-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      wasmagenthq.io/direct-gate-client: "true"
  policyTypes: ["Egress"]
  egress:
    - to:
        - podSelector:
            matchLabels:
              core.spinkube.dev/app-name: direct-spin-gate
      ports:
        - { protocol: TCP, port: 80 }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-direct-gate-client-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      core.spinkube.dev/app-name: direct-spin-gate
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - podSelector:
            matchLabels:
              wasmagenthq.io/direct-gate-client: "true"
      ports:
        - { protocol: TCP, port: 80 }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchExpressions:
      - key: core.spinkube.dev/app-name
        operator: Exists
  policyTypes: ["Egress"]
  egress:
    - to:
        - podSelector:
            matchLabels:
              app.kubernetes.io/component: control-plane
      ports:
        - { protocol: TCP, port: {{ .Values.controller.port }} }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-postgres-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Egress"]
  egress:
    - to:
        - podSelector:
            matchLabels:
              app.kubernetes.io/component: postgresql
      ports:
        - { protocol: TCP, port: 5432 }
---
# AKS API endpoints are outside the application namespace. This policy selects
# only the trusted controller; runtime-created agent pods have no public egress.
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-kube-api-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Egress"]
  egress:
    - to:
        {{- range .Values.networkPolicy.kubernetesApiCidrs }}
        - ipBlock:
            cidr: {{ if contains ":" . }}{{ . | quote }}{{ else }}{{ . }}{{ end }}
        {{- end }}
      ports:
        {{- range .Values.networkPolicy.kubernetesApiPorts }}
        - { protocol: TCP, port: {{ . }} }
        {{- end }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-agent-runtime-egress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Egress"]
  egress:
    - to:
        - podSelector:
            matchExpressions:
              - key: core.spinkube.dev/app-name
                operator: Exists
      ports:
        - { protocol: TCP, port: 80 }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-control-plane-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - podSelector:
            matchExpressions:
              - key: core.spinkube.dev/app-name
                operator: Exists
      ports:
        - { protocol: TCP, port: {{ .Values.controller.port }} }
{{- if .Values.appApi.enabled }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-app-api-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: {{ .Values.appApi.allowedNamespace | quote }}
          podSelector:
            {{- if .Values.appApi.allowedPodLabels }}
            matchLabels:
              {{- toYaml .Values.appApi.allowedPodLabels | nindent 14 }}
            {{- end }}
            matchExpressions:
              - key: core.spinkube.dev/app-name
                operator: DoesNotExist
      ports:
        - { protocol: TCP, port: {{ .Values.appApi.port }} }
{{- end }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-postgres-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: postgresql
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - podSelector:
            matchLabels:
              app.kubernetes.io/component: control-plane
      ports:
        - { protocol: TCP, port: 5432 }
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-agent-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchExpressions:
      - key: core.spinkube.dev/app-name
        operator: Exists
  policyTypes: ["Ingress"]
  ingress:
    - from:
        - podSelector:
            matchLabels:
              app.kubernetes.io/component: control-plane
      ports:
        - { protocol: TCP, port: 80 }
{{- end }}
