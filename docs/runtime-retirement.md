# Safe runtime retirement

## Approved scope

Luke approved safe runtime retirement in Discord message 1555912714541334529.
Keep one AKS node. Do not create issues, replace pools, delete PostgreSQL data,
or deploy unverified retirement code. Stack this change on the existing POC branch.

## Acceptance criteria

1. Kubernetes admission records each new runtime reference before permitting the
   task, agent specification, or managed SpinApp creation. It rejects references to retiring revisions.
2. A durable runtime state coordinates admission, direct PostgreSQL submissions,
   delegation, runtime creation, and retirement. Existing tasks retain their
   exact revision and can finish during retirement.
3. Retirement refuses current agent revisions, unjournaled Kubernetes tasks,
   nonterminal journal tasks, any remaining lease, in-flight operations, and
   unresolved admission reservations. Database and Kubernetes read failures
   prevent deletion.
4. The operator selects an exact namespace and revision-named SpinApp. The
   collector checks immutable identity and uses UID/resourceVersion deletion
   preconditions. It never removes task history or database volumes.
5. A persistent tombstone prevents the controller from recreating a retired
   revision. A finalizer protects managed SpinApps during deletion. The operator
   can repeat retirement after a process crash or failed Kubernetes write.
6. The admission server shares the controller Pod. TLS certificates come from
   cert-manager. The chart supplies fail-closed admission, namespace-scoped
   rules, narrow permissions, and separate admission ingress. Agents receive
   no admission or provider credentials.
7. Tests cover successful retirement, each refusal condition, both submission
   race orders, delegation, accepted-but-unobserved tasks, lost responses,
   restart recovery, dry runs, forged annotations, malformed admission requests,
   current desired revisions, identity changes, and unavailable dependencies.
   Named removal-fault tests must fail on assertions, not compilation errors.

## Webhook request and reservation identifiers

Kubernetes generates a separate `AdmissionRequest.uid` for each webhook call.
The mutating webhook uses its request UID to create the durable reservation
and places that reservation identifier in the object annotation. The validating
webhook returns its own request UID, but verifies the annotation against the
exact stored kind, namespace, name, specification, revision, and service.
A different validation request UID is normal, not a forged reservation.
Unknown tokens and modified object bindings remain refused.

The upstream implementation creates a fresh UUID in `CreateAdmissionObjects`:
https://github.com/kubernetes/apiserver/blob/master/pkg/admission/plugin/webhook/request/admissionreview.go

## Conservative admission recovery

An observed WasmAgent retains a durable source reference. Observation does not
remove its retirement blocker. Before each consistent Kubernetes source list,
the collector records the already-observed source UIDs and observation generations.
It releases only those unchanged references whose UIDs are absent from that list.
A late observation or changed observation generation remains a deletion blocker.
The ledger retains the source-release evidence.

Kubernetes admission and PostgreSQL do not share a transaction. A successful
admission reservation can survive a later Kubernetes rejection or lost response.
The controller resolves a reservation only after observing its unique admission
annotation and registering the corresponding durable task or runtime.

Unobserved reservations never expire automatically. They block retirement rather
than risking a delayed accepted task. This first implementation does not claim
bounded cleanup of orphan admission reservations. An operator must investigate
such a blocker; the collector supplies no force-delete or timeout bypass.

## Deployment boundary

Local tests and CI do not prove live admission or released AKS Pod capacity.
Before live retirement, verify the exact controller image, TLS endpoint, both
admission webhooks, network reachability, source-object finalizers, and a real
submission/retirement refusal probe. Do not infer readiness from a green build.

## Operator command and release order

The chart defaults `retirement.enabled` to false. Retirement requires
`networkPolicy.enabled=true`; the chart refuses activation when network
protection is disabled, even if API-server source CIDRs are supplied. The deployment script still
retains all SpinApps. Retirement is explicit, not an automatic background timer.

The deployment script uses `--reset-then-reuse-values`. Helm applies new chart
defaults and retains the existing release's activation settings. An initial
installation still defaults to disabled retirement. A deployment must not
silently remove verified admission protection from an active cluster.

1. Build and verify the new controller image.
2. Replace the controller Pod without adding an AKS node. Preserve the agent
   revisions and PostgreSQL PVC. Use a verified deployment strategy that does
   not require an extra Pod slot on the full node.
3. Enable `retirement.enabled` with verified exact API-server ingress source
   CIDRs for external sources. AKS can instead send requests through
   `kube-system` Pods with `app=konnectivity-agent`. Verify this route from live
   connection evidence, then enable `retirement.aksKonnectivityIngress`.
   That opt-in admits only the named namespace and proxy Pod label together,
   on TCP 8443. Cilium does not match these cluster Pod identities through
   address-only CIDR peers. Do not widen ingress to all Pods or all addresses.
   Do not confuse the API-server destination with its webhook source.
   Cert-manager creates the TLS Secret and injects the CA.
4. Verify the new controller, TLS endpoint, configurations, and reference gates.
   AKS normally inserts namespace-label exclusions into webhook configurations.
   This chart disables that modification only for its two webhook resources with
   `admissions.enforcer/disabled: "true"`. Empty selectors and the exact namespace
   match condition retain the intended scope. The collector still refuses any
   nonempty selectors; it does not trust an exclusion merely because AKS added it.
   See https://learn.microsoft.com/en-us/azure/aks/faq for this resource-scoped opt-out.
   During bootstrap, fail-closed webhooks can briefly block new task/agent
   creation until the certificate, CA, and server are ready. Existing tasks
   continue through their durable journal.
5. Invoke the binary inside the trusted controller Pod:

   `wasmagenthq-control-plane --retire-runtime wa-<48 lowercase hex characters>`

   The binary reads the existing namespace, database, runtime configuration, and
   `RUNTIME_ADMISSION_CONFIGURATION`. It checks the exact webhook configurations,
   creates only a dry-run task, and requests only a dry-run deletion before any
   real deletion. A permission error is not accepted as an admission proof.
6. Read the exact SpinApp, its Pods, and durable retirement state after execution.
   A nonzero exit leaves the revision fenced and requires investigation or retry.

The collector deletes only the selected managed SpinApp with UID and
resourceVersion preconditions. Spin Operator removes its owned workload objects.
The collector confirms that the SpinApp and selected Pods are absent before
recording `Retired`. Task rows, results, checkpoints, and policy snapshots remain.

A new process can resume `Deleting` after a failed Kubernetes write or readback.
The collector provides no force option. A retired revision cannot accept new
references or reappear through controller reconciliation while admission remains
active. Cluster administrators can remove these controls; this is not protection
against a hostile administrator or direct privileged database edits.

A current or desired WasmAgent revision cannot retire. Remove the old logical
source or publish a different source before selecting its old runtime. Source
specifications remain immutable; this change does not permit in-place edits.

## Evidence boundary

The integration tests use real PostgreSQL and the production Rust Kubernetes
client against a local HTTP API fixture. They exercise the actual collector and
binary process. The TLS test exercises HTTPS with certificate verification.
These tests do not prove that AKS reaches the webhook or that Spin Operator
releases a live Pod slot. The retained live SpinApp fixture has its namespace
normalized and volatile metadata removed; its actual spec and identity remain.
