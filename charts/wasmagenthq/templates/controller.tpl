{{- $pullSecrets := .Values.imagePullSecrets }}
{{- if and (kindIs "string" $pullSecrets) (eq $pullSecrets "[]") }}
{{- $pullSecrets = list }}
{{- end }}
{{- if and $pullSecrets (not (kindIs "slice" $pullSecrets)) }}
{{- fail "imagePullSecrets must be a list" }}
{{- end }}
{{- if not (kindIs "bool" .Values.appApi.enabled) }}
{{- fail "appApi.enabled must be a boolean" }}
{{- end }}
{{- if .Values.appApi.enabled }}
{{- if not (kindIs "bool" .Values.networkPolicy.enabled) }}
{{- fail "networkPolicy.enabled must be a boolean when appApi is enabled" }}
{{- end }}
{{- if not .Values.networkPolicy.enabled }}
{{- fail "appApi.enabled requires networkPolicy.enabled" }}
{{- end }}
{{- $port := .Values.appApi.port }}
{{- if or (not (or (kindIs "int" $port) (kindIs "int64" $port) (kindIs "float64" $port))) (not (regexMatch "^[0-9]{1,5}$" (toString $port))) (lt (int $port) 1) (gt (int $port) 65535) }}
{{- fail "appApi.port must be an integer from 1 to 65535" }}
{{- end }}
{{- if or (eq (int $port) (int .Values.controller.port)) (eq (int $port) (int .Values.metrics.port)) (eq (int $port) 8443) }}
{{- fail "appApi.port must not collide with another listener" }}
{{- end }}
{{- if not (hasSuffix (printf ":%d" (int $port)) .Values.appApi.bindAddr) }}
{{- fail "appApi.bindAddr must use appApi.port" }}
{{- end }}
{{- if not (or .Values.appApi.secretKey .Values.appApi.oidcConfigSecretKey) }}{{ fail "appApi requires an authentication Secret key" }}{{- end }}
{{- if and .Values.secrets.appApiCallersJson (not .Values.appApi.secretKey) }}{{ fail "appApi.secretKey is required for callers JSON" }}{{- end }}
{{- if and .Values.secrets.appApiOidcConfigJson (not .Values.appApi.oidcConfigSecretKey) }}{{ fail "appApi.oidcConfigSecretKey is required" }}{{- end }}
{{- $appKeys := list }}
{{- range list .Values.appApi.secretKey .Values.appApi.oidcConfigSecretKey }}
{{- if . }}
{{- if not (regexMatch "^[a-zA-Z0-9._-]+$" .) }}{{ fail "invalid appApi Secret key" }}{{- end }}
{{- if or (has . $appKeys) (has . (list "postgres-password" "database-url" "task-token-secret")) }}{{ fail "appApi Secret key must not collide with other credentials" }}{{- end }}
{{- $appKeys = append $appKeys . }}
{{- end }}
{{- end }}
{{- if not (kindIs "map" .Values.appApi.allowedPodLabels) }}{{ fail "appApi.allowedPodLabels must be a map" }}{{- end }}
{{- if hasKey .Values.appApi.allowedPodLabels "core.spinkube.dev/app-name" }}{{ fail "appApi.allowedPodLabels must not select SpinApp pods" }}{{- end }}
{{- if not .Values.appApi.allowedNamespace }}{{ fail "appApi.allowedNamespace is required" }}{{- end }}
{{- if and .Values.secrets.create (not (or .Values.secrets.appApiCallersJson .Values.secrets.appApiOidcConfigJson)) }}{{ fail "appApi requires authentication configuration" }}{{- end }}
{{- if and .Values.secrets.create .Values.appApi.oidcConfigSecretKey (not .Values.secrets.appApiOidcConfigJson) }}{{ fail "secrets.appApiOidcConfigJson is required for the configured OIDC key" }}{{- end }}
{{- end }}
apiVersion: v1
kind: Service
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
    app.kubernetes.io/component: control-plane
spec:
  type: ClusterIP
  selector:
    app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
    app.kubernetes.io/instance: {{ .Release.Name }}
    app.kubernetes.io/component: control-plane
  ports:
    - name: http
      port: {{ .Values.controller.port }}
      targetPort: http
    {{- if .Values.retirement.enabled }}
    - name: admission
      port: 8443
      targetPort: admission
    {{- end }}
    {{- if .Values.metrics.enabled }}
    - name: metrics
      port: {{ .Values.metrics.port }}
      targetPort: metrics
    {{- end }}
    {{- if .Values.appApi.enabled }}
    - name: app-api
      port: {{ .Values.appApi.port }}
      targetPort: app-api
    {{- end }}
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: {{ include "wasmagenthq.fullname" . }}-controller
  namespace: {{ .Release.Namespace }}
  labels:
    {{- include "wasmagenthq.labels" . | nindent 4 }}
    app.kubernetes.io/component: control-plane
spec:
  replicas: {{ .Values.controller.replicas }}
  {{- if .Values.controller.strategy }}
  strategy:
    {{- toYaml .Values.controller.strategy | nindent 4 }}
  {{- end }}
  selector:
    matchLabels:
      app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
      app.kubernetes.io/instance: {{ .Release.Name }}
      app.kubernetes.io/component: control-plane
  template:
    metadata:
      labels:
        app.kubernetes.io/name: {{ include "wasmagenthq.name" . }}
        app.kubernetes.io/instance: {{ .Release.Name }}
        app.kubernetes.io/component: control-plane
        {{- if and .Values.generalModelProvider.enabled (eq .Values.generalModelProvider.authMode "azure_workload_identity") }}
        azure.workload.identity/use: "true"
        {{- end }}
    spec:
      serviceAccountName: {{ include "wasmagenthq.fullname" . }}-controller
      automountServiceAccountToken: true
      {{- if .Values.priorityClassName }}
      priorityClassName: {{ .Values.priorityClassName | quote }}
      {{- end }}
      {{- if $pullSecrets }}
      imagePullSecrets:
        {{- toYaml $pullSecrets | nindent 8 }}
      {{- end }}
      securityContext:
        runAsNonRoot: true
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: controller
          {{- $image := include "wasmagenthq.controllerImage" . }}
          image: {{ if hasPrefix "[" $image }}{{ $image | quote }}{{ else }}{{ $image }}{{ end }}
          imagePullPolicy: {{ .Values.controller.image.pullPolicy }}
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: ["ALL"]
            readOnlyRootFilesystem: true
          ports:
            - name: http
              containerPort: {{ .Values.controller.port }}
            {{- if .Values.retirement.enabled }}
            - name: admission
              containerPort: 8443
            {{- end }}
            {{- if .Values.metrics.enabled }}
            - name: metrics
              containerPort: {{ .Values.metrics.port }}
            {{- end }}
            {{- if .Values.appApi.enabled }}
            - name: app-api
              containerPort: {{ .Values.appApi.port }}
            {{- end }}
          env:
            - name: DATABASE_URL
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: database-url
            - name: TASK_TOKEN_SECRET
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: task-token-secret
            - name: AGENT_NAMESPACE
              value: {{ .Release.Namespace | quote }}
            - name: CAPABILITY_GATEWAY_URL
              value: "http://{{ include "wasmagenthq.fullname" . }}-controller:{{ .Values.controller.port }}"
            - name: AGENT_SERVICE_ACCOUNT
              value: "{{ include "wasmagenthq.fullname" . }}-agent"
            - name: AGENT_IMAGE_PULL_SECRET
              value: {{ if $pullSecrets }}{{ (index $pullSecrets 0).name | quote }}{{ else }}""{{ end }}
            {{- if .Values.priorityClassName }}
            - name: POD_PRIORITY_CLASS
              value: {{ .Values.priorityClassName | quote }}
            {{- end }}
            - name: BIND_ADDR
              value: "0.0.0.0:{{ .Values.controller.port }}"
            {{- if .Values.metrics.enabled }}
            - name: METRICS_ENABLED
              value: "true"
            - name: METRICS_BIND_ADDR
              value: {{ .Values.metrics.bindAddr | quote }}
            {{- end }}
            {{- if .Values.appApi.enabled }}
            - name: APP_API_ENABLED
              value: "true"
            - name: APP_API_BIND_ADDR
              value: {{ .Values.appApi.bindAddr | quote }}
            {{- if .Values.appApi.secretKey }}
            - name: APP_API_CALLERS_JSON
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: {{ .Values.appApi.secretKey | quote }}
                  {{- if .Values.appApi.oidcConfigSecretKey }}
                  optional: true
                  {{- end }}
            {{- end }}
            {{- if .Values.appApi.oidcConfigSecretKey }}
            - name: APP_API_OIDC_CONFIG_JSON
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: {{ .Values.appApi.oidcConfigSecretKey | quote }}
            {{- end }}
            {{- end }}
            {{- if .Values.generalModelProvider.killSwitch }}
            - name: GENERAL_MODEL_KILL_SWITCH
              value: "true"
            {{- end }}
            {{- if ne (toString .Values.generalModelProvider.hourlyTokenLimit) "0" }}
            - name: GENERAL_MODEL_HOURLY_TOKEN_LIMIT
              value: {{ .Values.generalModelProvider.hourlyTokenLimit | quote }}
            {{- end }}
            {{- if .Values.webSearchProvider.killSwitch }}
            - name: WEB_SEARCH_KILL_SWITCH
              value: "true"
            {{- end }}
            {{- if ne (toString .Values.webSearchProvider.hourlyCallLimit) "0" }}
            - name: WEB_SEARCH_HOURLY_CALL_LIMIT
              value: {{ .Values.webSearchProvider.hourlyCallLimit | quote }}
            {{- end }}
            {{- if .Values.generalModelProvider.enabled }}
            - name: GENERAL_MODEL_PROVIDER_ENABLED
              value: "true"
            - name: GENERAL_MODEL_AUTH_MODE
              value: {{ .Values.generalModelProvider.authMode | quote }}
            - name: GENERAL_MODEL_ENDPOINT
              value: {{ .Values.generalModelProvider.endpoint | quote }}
            - name: GENERAL_MODEL_REASONING_DEPLOYMENT
              value: {{ .Values.generalModelProvider.reasoningDeployment | quote }}
            - name: GENERAL_MODEL_FAST_DEPLOYMENT
              value: {{ .Values.generalModelProvider.fastDeployment | quote }}
            {{- if eq .Values.generalModelProvider.authMode "openai_compatible" }}
            - name: GENERAL_MODEL_API_KEY
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: {{ .Values.generalModelProvider.secretKey | quote }}
            {{- end }}
            {{- end }}
            {{- if .Values.webSearchProvider.enabled }}
            - name: WEB_SEARCH_PROVIDER_ENABLED
              value: "true"
            - name: WEB_SEARCH_ENDPOINT
              value: {{ .Values.webSearchProvider.endpoint | quote }}
            - name: WEB_SEARCH_API_KEY
              valueFrom:
                secretKeyRef:
                  name: {{ include "wasmagenthq.secretName" . }}
                  key: {{ .Values.webSearchProvider.secretKey | quote }}
            {{- end }}
            {{- if .Values.retirement.enabled }}
            - name: RUNTIME_ADMISSION_BIND_ADDR
              value: "0.0.0.0:8443"
            - name: RUNTIME_ADMISSION_CERT
              value: /var/run/wasmagenthq-tls/tls.crt
            - name: RUNTIME_ADMISSION_KEY
              value: /var/run/wasmagenthq-tls/tls.key
            {{- end }}
            {{- if .Values.retirement.enabled }}
            - name: RUNTIME_ADMISSION_CONFIGURATION
              value: {{ include "wasmagenthq.admissionConfigurationName" . | quote }}
            {{- end }}
            - name: RUST_LOG
              value: info
          readinessProbe:
            httpGet:
              path: /healthz
              port: http
            periodSeconds: 5
            timeoutSeconds: 3
          livenessProbe:
            httpGet:
              path: /healthz
              port: http
            initialDelaySeconds: 10
            periodSeconds: 10
            timeoutSeconds: 3
          {{- if .Values.retirement.enabled }}
          volumeMounts:
            - name: runtime-admission-tls
              mountPath: /var/run/wasmagenthq-tls
              readOnly: true
          {{- end }}
          resources:
            {{- toYaml .Values.controller.resources | nindent 12 }}
      {{- if .Values.retirement.enabled }}
      volumes:
        - name: runtime-admission-tls
          secret:
            secretName: {{ include "wasmagenthq.fullname" . }}-admission-tls
      {{- end }}
