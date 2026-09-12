# SCG — Symbiotic Cognitive Graph

> An in-memory actor graph where every user, device, IP, card, and transaction is a live task rather than a row. Fraud reasoning is triggered by local topology change, producing an audit record for every decision.

SCG is a defense-only prototype for detecting synthetic fraud and abuse rings. Its goal is not to make a generic “AI database” claim; it is to test one concrete proposition:

> Detection improves when a chargeback or risk signal causes affected entities to reason locally through mailbox events, rather than waiting for an external scheduled service to scan the whole graph.

## Status

**Nothing in this repository has been compiled or run yet.** All six crates and the
dashboard are written; no `cargo build`, no `cargo test`, and no `npm install` has happened.
Consequently there is no precision, recall, latency, or cost figure anywhere in this repo,
and there should not be one until `scg-eval` has produced it. See
[implementation status](docs/implementation-status.md) for what that means in practice, and
which two files the default build does not even typecheck.

<img width="1312" height="812" alt="image" src="https://github.com/user-attachments/assets/02c00f58-e825-4b8d-8383-5e21556cfb3e" />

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
| [`crates/scg-cli`](crates/scg-cli) | The runnable application: a shell over a live graph. Ingest documents, ask questions that spawn bounded agents, deliver hard signals, read any node's audit trail. Runs with no model installed. |
| [`crates/scg-core`](crates/scg-core) | Actor engine, event protocol, local rule scorer, audit log, metabolism, epistemic-reorganization interface, memory nodes, and the bounded agent supervisor. No model loading or network I/O. |
| [`crates/scg-ingest`](crates/scg-ingest) | Document ingestion: a chunker that degrades in recorded steps (paragraph → sentence → word → hard cut), and placement that lets each memory node decide what it holds. Depends on `scg-core` alone — it does not know which backend produced its vectors. |
| [`crates/scg-eval`](crates/scg-eval) | Synthetic labelled dataset generation and held-out evaluation harness. Every number reported about SCG comes from here. |
| [`crates/scg-inference`](crates/scg-inference) | Model worker pool on dedicated OS threads, prompt construction, and a total parser that resolves unusable output to `NeedsHumanReview`. The local-model-server backend is plain HTTP over `std::net` and is always compiled in; in-process GGUF and HTTPS are behind features and off by default. |
| [`crates/scg-server`](crates/scg-server) | Axum HTTP/WebSocket boundary. Holds no node state: every read is an `Inspect` message the node answers itself. |
| [`frontend`](frontend) | Vite/React dashboard using `vis-network` as an imperative live graph. Stream-driven; no polling. |
| [`docs`](docs) | Architecture, evaluation protocol, build plan, demo runbook, and current status. |
| [`examples/scenarios`](examples/scenarios) | Small labelled demonstration fixtures only. |
| [`models`](models) | Local model download location; weights are Git-ignored. The structural fingerprint the reorganizer indexes is 24 floats computed in-process from a node's own topology — that one never needs a model. Document retrieval is a separate vector space and defaults to in-process hashing. |

[BUILD.md](BUILD.md) is the build and run guide, in four tiers by what your machine has
installed. Tier 1 — `cargo build --workspace && cargo run -p scg-cli` — needs no CMake, no
C++ toolchain, and no model.

## How detection works

1. Ingest creates actors for users, devices, IPs, cards, and transactions, then links them with observed edges.
2. A hard signal, such as a chargeback, changes the affected actor’s confidence and begins a bounded local cascade.
3. Each recipient uses only its own state and summaries voluntarily disclosed by neighbours. A cheap local gate decides whether scoring is warranted.
4. The scorer returns either a fraud score or `NeedsHumanReview`; the node records the trigger, local context, result, and confidence change in its audit log.
5. Metabolism decays stale suspicion over time and can prune a node that was previously suspicious but has settled back to neutral.
6. The epistemic reorganizer may propose a high-similarity implicit edge, but it can only send an event to each endpoint; it never reaches into node state.

Read [Architecture](docs/architecture.md) for the actor boundaries and [Evaluation](docs/evaluation.md) for the held-out measurement protocol.

[Interview prep](docs/interview-prep.md) is the same material in question-and-answer form: the design derived from first principles, the internals with the code that implements them, and the questions this design invites — including the ones where the honest answer is that nothing has been measured yet.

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

Requires **Rust 1.82** or newer (`rust-version` in the root `Cargo.toml`; axum 0.8 needs
≥1.78) and Node 18+ for the dashboard.

```bash
cargo build --workspace
cargo test -p scg-core
```

The measurement — a labelled synthetic graph, a tuning/held-out split, and a report:

```bash
cargo run --release -p scg-eval
```

`--help` lists every knob, including the ones that would inflate a result if quietly
adjusted (`--innocent-chargeback-rate`, `--dark-ring-rate`, `--threshold`). They are flags
so that anyone can check a figure was not obtained by moving them.

The dashboard, in two terminals:

```bash
cargo run -p scg-server
```

```bash
cd frontend && npm install && npm run dev
```

Then open <http://localhost:5173>. The vite dev server proxies both `/api` and `/ws`, so
the page and the API share an origin and CORS stays out of the normal path.

A model is optional and off by default. `cargo build --workspace` compiles without one, and
the demo scenarios — including the graceful-degradation one — need no weights:

```bash
./scripts/fetch-models.sh list
cargo run --release -p scg-eval --features llama -- --scorer 'llama:models/<file>.gguf#chatml'
```

Keep model files, API keys, generated reports, and frontend dependencies out of Git. See
[`.gitignore`](.gitignore).
