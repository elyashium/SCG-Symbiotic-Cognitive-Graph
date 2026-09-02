# Architecture

## System boundary

SCG is a single-process, in-memory fraud/abuse-ring detector. It turns updates to a graph of `User`, `Device`, `Ip`, `Card`, and `Transaction` entities into local, explainable risk decisions.

The central architectural claim is narrow and testable: a topology change should trigger reasoning inside the affected neighbourhood, not a central polling service that scans the entire graph.

```text
HTTP/batch ingest
      │
      ▼
Graph facade ──► GraphRegistry (mailbox directory only)
                      │
                      ▼
          CognitiveNode actor per entity
           ├─ exclusive local state
           ├─ local scoring context
           ├─ per-node audit log
           └─ mailbox event handling
                      │
        ┌─────────────┴─────────────┐
        ▼                           ▼
Inference worker pool          broadcast audit stream
(dedicated OS threads)             │
                                   ▼
                         WebSocket / dashboard
```

## Actor isolation

A `CognitiveNode` owns all mutable state for one entity: confidence, edges, neighbour disclosures, hard signals, audit entries, and last activity. The node processes one mailbox message at a time.

`GraphRegistry` is deliberately not a graph store. It is a shared directory of mailbox addresses and immutable entity-type metadata. It may route a message, but it may not expose one node’s state to another node.

This prevents two invalid shortcuts:

1. A node reaching through a global lock to inspect or mutate a peer.
2. A synchronous REST request traversing live node state to answer “is this ring fraudulent?”

Both bypass the hypothesis under test. External code may ask a node for an immutable snapshot through its mailbox; actors never use this ask pattern against peers.

## Event-driven local reasoning

Observed relationships create explicit edges such as `UsedDevice`, `UsedIp`, `UsedCard`, `Initiated`, and `Involved`. A node reacts to events such as:

- `EdgeAdded` and `EdgeRemoved`;
- `HardSignal`, including a chargeback or analyst report;
- `NeighborConfidenceChanged`, including bounded context voluntarily disclosed by the neighbour; and
- `ImplicitEdgeDetected`, proposed by the epistemic reorganizer.

A confidence change may be propagated, but the cascade is bounded by a propagation depth and an epsilon. Each node also has a diagnosis budget so a noisy loop cannot become unbounded model cost. New external evidence renews that budget; it must not permanently blind a long-lived hub.

## Local scoring context

The scorer sees an explicitly bounded `ScoringContext`, not the entire graph. It includes local edge counts, own and disclosed fan-in, nearby confidence, hard signals, implicit links, activity age, and the hop distance to known hard evidence.

The hard-evidence distance is important for precision. Shared infrastructure alone can look like a small ring. A node may receive high confidence from a neighbour without knowing whether that confidence follows a chargeback or a coincidence. Neighbours disclose the nearest hard-evidence hop count; only actual evidence can originate hop `0`. Uncorroborated scores remain below a structural ceiling, while evidence within the configured horizon may support a flag.

## Inference boundary

The baseline is a deterministic rule scorer. The local LLM scorer in `scg-inference` implements the same interface and receives the exact same `ScoringContext`, and the prompt deliberately withholds the rule engine's weights and thresholds — a prompt that restated them would report instruction-following as detection.

Inference is CPU-bound and blocking. Model loading happens once per process; requests flow to a small `std::thread` worker pool. The Tokio runtime remains responsible for mailbox concurrency and must not execute model prediction.

Failure is a domain result:

```text
malformed output / timeout / unavailable model
                 │
                 ▼
      InferenceOutcome::NeedsHumanReview
                 │
                 ▼
  audit event + unchanged belief (no invented score)
```

No parsing path involving model or external input may panic.

## Audit log and observability

Every local transition appends an audit entry containing:

- the triggering event;
- the local neighbour context used;
- whether the local gate opened and why;
- scorer backend, latency, and result when invoked; and
- confidence before and after the transition.

The audit log is the source of observability. The server forwards its broadcast mirror to clients rather than maintaining a second event pipeline. A lagging dashboard may drop events and then request a fresh snapshot; it must never apply backpressure to detection.

## Metabolism

Metabolism periodically decays untouched confidence toward neutral using elapsed time, not a fixed amount per tick. It can prune a stale actor only when its confidence is low, it has been idle long enough, and it was previously suspicious. This last condition prevents routine clean entities from being garbage-collected simply because their confidence is already zero.

## Epistemic reorganizer

The reorganizer indexes structural embeddings and proposes high-similarity implicit edges between currently unconnected nodes. Its fingerprint intentionally excludes confidence, preventing a node’s prior score from creating a feedback loop that manufactures supporting edges.

The index is exact cosine similarity over every stored fingerprint. At 24 dimensions and thousands of nodes that is a few million floating-point operations per sweep, off the critical path of any decision, with no recall loss to account for — so no approximate index is shipped. The `VectorIndex` trait is the seam if node count ever makes that trade worth taking. In either case, the reorganizer may only send `ImplicitEdgeDetected` events to endpoints; it never mutates node state directly.

## Explicit non-goals

This build does not implement persistence, distributed coordination, Raft, WAL recovery, Merkle-protected audit logs, compute-token economics, 3D visualization, or autonomous “theory generation.” Those are not shortcuts left unfinished; they are deliberately outside the Track 02 scope.