# Build plan

The order below is a dependency order. Each stage produces evidence for the next one; it is not a feature checklist to be completed from the most visually impressive item backward.

## 1. Core actor engine

Owner: `crates/scg-core`

- Define `CognitiveNode`, `GraphRegistry`, edge/event protocol, and node snapshots.
- Keep all node state private to the actor that owns it.
- Start with deterministic rules, confidence propagation, audit logging, and bounded cascades.
- Put the structural fingerprint and its index behind a `VectorIndex` trait, and keep exact cosine similarity until a measured number depends on something faster. The fingerprint must exclude confidence, or similarity becomes the graph agreeing with itself.
- Test edge delivery, propagation, quiescence, duplicate-edge handling, metabolism, pruning, review routing, and reorganizer event behaviour.

Exit criterion: fast, deterministic core tests pass without model loading, network I/O, or disk persistence.

## 2. Evaluation harness

Owner: `crates/scg-eval`

- Generate labelled synthetic rings and innocent-overlap controls.
- Implement stable tuning and held-out splits.
- Ingest through the same `scg-core` event path used by the live system.
- Calculate node and ring metrics, print configuration and seeds, and list misses.

Exit criterion: a rule-based run produces valid held-out metrics and records its seed and configuration. The generated data is reproducible; concurrent actor scheduling can make measured results vary between runs, so each report is a run-specific result rather than a bit-for-bit replay.

## 3. In-process inference

Owner: `crates/scg-inference`

- Implement the existing scorer boundary with a local quantized model.
- Load the model once and use a small dedicated OS-thread pool.
- Parse structured results defensively and route all unusable output to `NeedsHumanReview`.

Exit criterion: the exact same eval harness can compare rule and local-model scorers.

## 4. Server and observability

Owner: `crates/scg-server`

- Own a running engine and expose batch ingest, graph snapshot, node snapshot, metrics, health, and WebSocket endpoints.
- Stream the audit broadcast; do not introduce a second observability system.
- Add a scripted malformed-input scenario for the graceful-failure demonstration.

Exit criterion: a browser client can ingest a scenario and observe an audit event stream.

## 5. Dashboard

Owner: `frontend`

- First prove the WebSocket by logging events.
- Render the graph with one imperative `vis-network` instance and mutable `DataSet` references.
- Colour nodes by confidence and provide a visible legend.
- On selection, show the node’s audit log and reasoning context.
- Freeze graph physics after stabilization to keep the demo readable.

Exit criterion: a live scripted ingest visibly changes the graph and exposes an explanation for the selected decision.

## 6. Honest comparison and demo material

- Run the same held-out dataset through each implemented backend.
- Record latency, quality metrics, operational cost assumptions, and failure behaviour.
- Capture the metrics and known misses in the demo script; do not replace them with a cherry-picked story.

## Repository ownership

```text
crates/scg-core       pure engine logic; no HTTP, model, or frontend dependencies
crates/scg-eval       dataset and metric harness
crates/scg-inference  model worker pool, prompt construction, output parsing
crates/scg-server     API and audit-stream bridge
frontend              presentation only
models                ignored local weights
examples/scenarios    small labelled demo fixtures
scripts               non-secret developer helpers
docs                  decision records and runbooks
```

## Do not add during the buildathon

Do not add WAL persistence, Raft, distributed nodes, Merkle audit chains, resource-starvation economics, 3D graph rendering, central polling, or any offense-oriented functionality. Each expands scope without advancing the judged Track 02 result.
