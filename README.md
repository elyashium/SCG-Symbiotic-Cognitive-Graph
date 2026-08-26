# SCG — Symbiotic Cognitive Graph

**Razorpay AI Buildathon · Track 02: AI Risk Manager**

> An in-memory actor graph where every user, device, IP, card, and transaction is a live task rather than a row. Fraud reasoning is triggered by local topology change, producing an audit record for every decision.

SCG is a defense-only prototype for detecting synthetic fraud and abuse rings. Its goal is not to make a generic “AI database” claim; it is to test one concrete proposition:

> Detection improves when a chargeback or risk signal causes affected entities to reason locally through mailbox events, rather than waiting for an external scheduled service to scan the whole graph.

The buildathon deliverable is a working detector with held-out precision/recall, a per-decision audit trail, and a demonstrated safe failure path.

## What makes SCG different

Traditional systems separate data storage, graph traversal, reasoning, and orchestration. SCG fuses the first two layers that matter for this prototype: an entity owns its current state **and** its local reaction logic.

```text
chargeback → transaction actor → connected device / card / user actors
                                      ↓
                         local gate + scorer + audit entry
                                      ↓
                         confidence updates and neighbour events
```

There is no central loop that repeatedly asks “which nodes should I score now?” A node reacts only when its mailbox receives an event. The registry stores mailbox addresses, not shared node state.

## Non-negotiable constraints

- **Actor isolation:** a node never reads or mutates another node’s state. Cross-node interaction is exclusively through `Event` messages sent by `GraphRegistry`.
- **Safe inference failure:** malformed, unavailable, or unparseable inference resolves to `NeedsHumanReview`; it never panics or silently marks an entity clean.
- **Inference outside Tokio:** model inference is CPU-bound and must run on a dedicated `std::thread` pool, never on the async executor.
- **Honest evaluation:** thresholds are selected on the tuning split only. Every reported metric comes from the complete held-out split.
- **Defense-only scope:** synthetic scenarios exist for detection evaluation, never to execute or operationalize fraud.

## Repository map

| Path | Role |
| --- | --- |
| [`crates/scg-core`](crates/scg-core) | Actor engine, event protocol, local rule scorer, audit log, metabolism, and epistemic-reorganization interface. No model loading or network I/O. |
| [`crates/scg-eval`](crates/scg-eval) | Synthetic labelled dataset generation and held-out evaluation harness. |
| [`crates/scg-inference`](crates/scg-inference) | In-process LLM and embedding worker pools; CPU-bound calls are kept off Tokio. |
| [`crates/scg-server`](crates/scg-server) | Axum HTTP/WebSocket boundary and dashboard event bridge. |
| [`frontend`](frontend) | Vite/React dashboard using `vis-network` as an imperative live graph. |
| [`docs`](docs) | Architecture, evaluation protocol, build plan, and demo runbook. |
| [`examples/scenarios`](examples/scenarios) | Small labelled demonstration fixtures only. |
| [`models`](models) | Local model download location; weights are Git-ignored. |

## How detection works

1. Ingest creates actors for users, devices, IPs, cards, and transactions, then links them with observed edges.
2. A hard signal, such as a chargeback, changes the affected actor’s confidence and begins a bounded local cascade.
3. Each recipient uses only its own state and summaries voluntarily disclosed by neighbours. A cheap local gate decides whether scoring is warranted.
4. The scorer returns either a fraud score or `NeedsHumanReview`; the node records the trigger, local context, result, and confidence change in its audit log.
5. Metabolism decays stale suspicion over time and can prune a node that was previously suspicious but has settled back to neutral.
6. The epistemic reorganizer may propose a high-similarity implicit edge, but it can only send an event to each endpoint; it never reaches into node state.

Read [Architecture](docs/architecture.md) for the actor boundaries and [Evaluation](docs/evaluation.md) for the held-out measurement protocol.

## Evidence expected from a run

SCG should report, from the same reproducible evaluation harness:

- precision, recall, F1, and false-positive rate on the held-out split;
- latency for a fixed workload and the exact configuration used;
- a list of missed rings and the reason each was missed;
- how many nodes reached their diagnosis budget;
- an audit record for a flagged decision; and
- a malformed-inference demonstration that ends in `NeedsHumanReview`.

No performance or quality values are claimed here until they are measured by `scg-eval`.

## Scope and limitations

SCG is intentionally single-process and in-memory. Process restart loses graph state. It does not attempt distributed consensus, durable WAL persistence, cryptographic audit-chain sealing, an ATP/resource economy, or 3D visualization. Those are excluded to keep the build focused on the Track 02 outcome.

The current structural signal cannot reliably detect rings that share no device, IP, card, or other observable topology. Those misses must be stated in the evaluation report rather than hidden.

## Build sequence

1. Prove actor plumbing and rules in `scg-core`.
2. Build synthetic ground truth and a held-out evaluation loop.
3. Add the in-process inference implementation behind the existing scorer boundary.
4. Wire audit events through the server and dashboard.
5. Add metabolism, self-organization, and an honest local-vs-API comparison.

See the full [build plan](docs/build-plan.md).

## Local development

The intended checks once the remaining workspace crates are scaffolded are:

```powershell
cargo test -p scg-core
cargo run -p scg-eval -- --help
```

Keep model files, API keys, generated reports, and frontend dependencies out of Git. See [`.gitignore`](.gitignore).