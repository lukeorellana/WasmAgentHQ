# Foreground / Background Capacity Isolation

Bead: `wasm-i4c.10.2`
Branch: `wave2/w03-media-queue-isolation`

## Scope and trust boundary

This design separates interactive foreground turns from background evaluation,
batch, and delegated work at the control-plane scheduler.  Foreground work has
dedicated reserved capacity and FIFO priority over background work.  Background
admission is bounded while foreground pressure is present, and every tenant
has an active-concurrency ceiling.

The media plane is host-brokered.  Wasm workers receive turn/tool invocations
over the existing HTTP/WIT boundary and receive no provider credentials.  This
work does not add streaming WIT, bidirectional PCM, or application-specific
wire or policy types.

## Scheduler contract

`WorkloadClass` has two values:

- `Foreground`: realtime turns and tool execution.
- `Background`: eval, batch, and other non-interactive work.

Unknown or legacy submissions default to `Background`, preserving safe
backwards compatibility.  The queue implementation:

1. dequeues foreground tasks before background tasks;
2. reserves foreground capacity instead of allowing background-active work to
   consume all 300 active-call slots;
3. rejects background admission while foreground work is queued or foreground
   reserved capacity is occupied;
4. enforces the per-tenant active limit independently of journal state;
5. bounds foreground and background queue depth; and
6. releases active and tenant counters when a task completes.

The Postgres task journal remains the state authority.  Claims, leases, attempts,
checkpoints, cancellation, and commit fences retain existing semantics.  Queue
kill/recovery replays remain at-least-once and depend on the existing attempt
fence to prevent stale duplicate commits.

## One-node capacity envelope

The target one-node Azure VM shape is `D2as_v7`:

| Property | Envelope |
| --- | ---: |
| Nodes | 1 |
| Active calls | 300 |
| Reserved foreground calls | 60 |
| Foreground queue bound | 300 |
| Background queue bound | 3000 |
| Per-tenant active calls | 30 |
| Worker request | 512 MiB |
| Worker limit | 2 GiB |

The 60-call reservation is capacity, not a guaranteed minimum if fewer
foreground calls exist.  It prevents background active work from filling the
entire 300-call node envelope.  These values are scheduler configuration and
are not permission to scale beyond one node or to raise Kubernetes resource
limits.

## Capacity proof

The deterministic benchmark models 20 ms PCM host-brokered turn/tool work at
c10, c50, and c100.  It concurrently saturates the background queue with eval
and batch tasks.  Worker-kill and pod-drain faults are represented in the
same receipt.

Run the offline proof:

```bash
python3 scripts/bench-foreground-isolation.py
python3 scripts/test-foreground-isolation-faults.py
```

The offline mode has no live AKS, cloud credentials, or Kubernetes writes.
It is suitable for CI and is explicitly marked as a deterministic model rather
than a live production certificate.

For a local kind+Cilium entry point:

```bash
python3 scripts/bench-foreground-isolation.py --mode kind
```

The kind entry only reads local cluster/kubeconfig state and refuses non-loopback
targets.  It does not provision, mutate, deploy, or spend Azure resources.

## SLO and evidence

Foreground SLO gates are:

- p95 turn latency <=75 ms;
- p99 turn latency <=100 ms;
- PCM frame-drop rate <=0.1%;
- cold start <=100 ms;
- worker RSS <=512 MiB at c10/c50/c100 synthetic loads.

The committed evidence is:

- [`evidence/w03-foreground-isolation-receipt.json`](evidence/w03-foreground-isolation-receipt.json)

The receipt is a synthetic offline proof.  Live kind or service measurements
must be appended by a separately authorized conformance run; they do not follow
from this local script.
