{{- $agentPriority := default .Values.priorityClassName ((.Values.agent | default dict).priorityClassName) -}}
{{- if and $agentPriority (not .Values.retirement.enabled) }}
{{- fail "priorityClassName / agent.priorityClassName requires retirement.enabled=true so the pod mutating webhook can inject priorityClassName onto SpinKube Pods" }}
{{- end }}
{{- if .Values.retirement.enabled }}
{{- if not (kindIs "bool" .Values.retirement.namespacedWebhookName) }}
{{- fail "retirement.namespacedWebhookName must be a boolean" }}
{{- end }}
{{- if not .Values.networkPolicy.enabled }}
{{- fail "runtime retirement requires networkPolicy.enabled=true" }}
{{- end }}
{{- if not (kindIs "bool" .Values.retirement.aksKonnectivityIngress) }}
{{- fail "retirement.aksKonnectivityIngress must be a boolean" }}
{{- end }}
{{- if not (or .Values.retirement.apiServerIngressCidrs .Values.retirement.aksKonnectivityIngress) }}
{{- fail "retirement.apiServerIngressCidrs must contain verified exact API server source CIDRs" }}
{{- end }}
{{- range .Values.retirement.apiServerIngressCidrs }}
{{- if not (or (hasSuffix "/32" .) (hasSuffix "/128" .)) }}
{{- fail "retirement API server ingress must use exact /32 or /128 source addresses" }}
{{- end }}
{{- end }}
{{- end }}
{{- if .Values.retirement.enabled }}
apiVersion: cert-manager.io/v1
kind: Issuer
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-admission
  namespace: {{ .Release.Namespace }}
spec:
  selfSigned: {}
---
apiVersion: cert-manager.io/v1
kind: Certificate
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-admission
  namespace: {{ .Release.Namespace }}
spec:
  secretName: {{ include "wasmagenthq.fullname" . }}-admission-tls
  duration: 2160h
  renewBefore: 360h
  dnsNames:
    - {{ include "wasmagenthq.fullname" . }}-controller.{{ .Release.Namespace }}.svc
    - {{ include "wasmagenthq.fullname" . }}-controller.{{ .Release.Namespace }}.svc.cluster.local
  issuerRef:
    name: {{ include "wasmagenthq.fullname" . }}-admission
    kind: Issuer
{{- end }}
{{- if .Values.retirement.enabled }}
{{- range $validating := list false true }}
---
apiVersion: admissionregistration.k8s.io/v1
kind: {{ if $validating }}ValidatingWebhookConfiguration{{ else }}MutatingWebhookConfiguration{{ end }}
metadata:
  name: {{ include "wasmagenthq.admissionConfigurationName" $ }}
  labels:
    admissions.enforcer/disabled: "true"
  annotations:
    cert-manager.io/inject-ca-from: {{ $.Release.Namespace }}/{{ include "wasmagenthq.fullname" $ }}-admission
    {{- if $.Values.retirement.namespacedWebhookName }}
    wasmagenthq.io/controller-service: "{{ include "wasmagenthq.fullname" $ }}-controller"
    {{- end }}
webhooks:
  - name: {{ if $validating }}validate{{ else }}mutate{{ end }}.runtime.wasmagenthq.io
    admissionReviewVersions: ["v1"]
    failurePolicy: Fail
    matchPolicy: Equivalent
    namespaceSelector: {}
    objectSelector: {}
    sideEffects: NoneOnDryRun
    timeoutSeconds: 10
    matchConditions:
      - name: managed-namespace
        expression: "request.namespace == '{{ $.Release.Namespace }}'"
    clientConfig:
      service:
        namespace: {{ $.Release.Namespace }}
        name: {{ include "wasmagenthq.fullname" $ }}-controller
        port: 8443
        path: {{ if $validating }}/validate{{ else }}/mutate{{ end }}
    rules:
      - apiGroups: ["agents.wasmagenthq.io"]
        apiVersions: ["v1alpha1"]
        resources: ["agenttasks", "wasmagents"]
        operations: ["CREATE", "UPDATE"]
        scope: Namespaced
      - apiGroups: ["core.spinkube.dev"]
        apiVersions: ["v1alpha1"]
        resources: ["spinapps"]
        operations: {{ if $validating }}["CREATE", "UPDATE", "DELETE"]{{ else }}["CREATE"]{{ end }}
        scope: Namespaced
  {{- if and (not $validating) $.Values.priorityClassName }}
  - name: mutate-pods.runtime.wasmagenthq.io
    admissionReviewVersions: ["v1"]
    failurePolicy: Fail
    matchPolicy: Equivalent
    namespaceSelector: {}
    objectSelector:
      matchExpressions:
        - key: core.spinkube.dev/app-name
          operator: Exists
    sideEffects: NoneOnDryRun
    timeoutSeconds: 10
    matchConditions:
      - name: managed-namespace
        expression: "request.namespace == '{{ $.Release.Namespace }}'"
    clientConfig:
      service:
        namespace: {{ $.Release.Namespace }}
        name: {{ include "wasmagenthq.fullname" $ }}-controller
        port: 8443
        path: /mutate-pod
    rules:
      - apiGroups: [""]
        apiVersions: ["v1"]
        resources: ["pods"]
        operations: ["CREATE"]
        scope: Namespaced
  {{- end }}
{{- end }}
---
# The controller can read only its own admission configurations, never modify them.
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-admission-reader-{{ .Release.Namespace }}
rules:
  - apiGroups: ["admissionregistration.k8s.io"]
    resources: ["mutatingwebhookconfigurations", "validatingwebhookconfigurations"]
    resourceNames: [{{ include "wasmagenthq.admissionConfigurationName" . | quote }}]
    verbs: ["get"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-admission-reader-{{ .Release.Namespace }}
subjects:
  - kind: ServiceAccount
    name: {{ include "wasmagenthq.fullname" . }}-controller
    namespace: {{ .Release.Namespace }}
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: {{ include "wasmagenthq.fullname" . }}-admission-reader-{{ .Release.Namespace }}
{{- if .Values.networkPolicy.enabled }}
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-admission-ingress
  namespace: {{ .Release.Namespace }}
spec:
  podSelector:
    matchLabels:
      app.kubernetes.io/component: control-plane
  policyTypes: ["Ingress"]
  ingress:
    - from:
        {{- range .Values.retirement.apiServerIngressCidrs }}
        - ipBlock:
            cidr: {{ . }}
        {{- end }}
        {{- if .Values.retirement.aksKonnectivityIngress }}
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
          podSelector:
            matchLabels:
              app: konnectivity-agent
        {{- end }}
      ports:
        - { protocol: TCP, port: 8443 }
{{- end }}
{{- end }}
