# SCG — Symbiotic Cognitive Graph

> An in-memory actor graph where every user, device, IP, card, and transaction is a live task rather than a row. Fraud reasoning is triggered by local topology change, producing an audit record for every decision.

SCG is a defense-only prototype for detecting synthetic fraud and abuse rings. Its goal is not to make a generic “AI database” claim; it is to test one concrete proposition:

Fraud remains the measured reference domain. Healthcare, cybersecurity, and supply-chain
fixtures show how the graph topology, memory, metabolism, and agents can be reused; they do
not yet have domain-specific accuracy results.

Documents are chunked into graph memory. Evidence-linked candidate facts can be checked
against exact stored excerpts and passed through deterministic rules that create allowlisted,
approval-gated action proposals. A configured generation reasoner can suggest general fact
triples; the server checks each quote and subject against the stored chunk. Without a model,
a deterministic allowlist scan still suggests operational actions. A person reviews every
candidate and confirms the fact. Approved proposals can run through a deterministic local
simulator; no external actions are executed.

> Detection improves when a chargeback or risk signal causes affected entities to reason locally through mailbox events, rather than waiting for an external scheduled service to scan the whole graph.

## Status

The workspace builds, the tests pass, and the evaluation report exists. Verified on
2026-11-26 with Rust 1.100.0 on Ubuntu 24.04 (WSL). Windows Smart App Control blocks newly
linked unsigned executables on this machine, so the Rust checks run under WSL.

| check | result |
| --- | --- |
| `cargo check --workspace --all-targets` | pass |
| `cargo test --workspace` | **321 passed, 0 failed** |
| `cargo test -p scg-inference --features api` | 115 passed, 0 failed |
| `cargo test -p scg-inference --features llama` | 115 passed, 0 failed |
| `scripts/wsl-build.sh` | pass: release CLI, server, and eval binaries |
| `npm run typecheck` / `npm run build` | pass (one 808.22 kB chunk warning) |
| `node scripts/ws-smoke.mjs` | pass: required frames, no lag, no residual in-flight |
| `node scripts/dashboard-smoke.mjs` | pass: six scenarios plus dashboard ingest, extraction, citation, solve, approval, and no console/network errors |
| `node scripts/domain-scenario-smoke.mjs` | pass: healthcare, cyber, and supply-chain fixture imports |
| `node scripts/presentation-smoke.mjs` | pass: supply-chain graph, cited fact, deterministic proposal, approval, local simulation, cited agent answer |

The current rules-baseline report is [`reports/heldout.txt`](reports/heldout.txt), with its
machine-readable sibling at [`reports/heldout.json`](reports/heldout.json). It uses a
seeded synthetic dataset, but the actors process messages concurrently, so a repeated run
can produce different metrics even with the same seed. Read and quote the report generated
for the presentation rather than copying a previous run's numbers. These are not
real-world results. The local-vs-API model comparison has not been run because no model
server or GGUF weights are installed here; the `api` and `llama` backends compile and their
tests pass. Server agents default to the no-model extractive reasoner; pass
`--agent-reasoner <spec>` to use a planning model and enable child-agent coordination.

<img width="1424" height="812" alt="SCG dashboard after the sharded-ring scenario" src="docs/dashboard.png" />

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

[BUILD.md](BUILD.md) is the build and run guide, in five tiers by what your machine has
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

[Interview prep](docs/interview-prep.md) covers the design and implementation in question-and-answer form. Its historical status statements predate the verification summarized here; use this README and the current run report for present status.

## Evidence from the run

`scg-eval` produced [`reports/heldout.txt`](reports/heldout.txt) (and its JSON sibling) from
a seeded synthetic dataset with a tuning/held-out split. The generated dataset is
reproducible from its seed; the concurrent actor cascade is not bit-for-bit reproducible,
so metric values should be taken from the specific report being presented:

- node precision, recall, and F1 on the held-out split, with false positives broken out
  by legitimate pattern;
- latency and diagnosis counts for the fixed workload, with the exact configuration;
- every missed ring, with a cause read from the audit log;
- how many nodes reached their diagnosis budget;
- audit records for flagged decisions; and
- a malformed-inference demonstration that ends in `NeedsHumanReview`.

Nothing in this repository states a real-world or model-backed result: the comparison
column requires a model run, and there is none yet.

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

With both processes running, the two smoke tests exercise the parts a build cannot:

```bash
node scripts/ws-smoke.mjs          # connects to :8080/ws, plants a scenario, checks the stream
node scripts/dashboard-smoke.mjs   # headless Edge: renders the page and checks all six scenarios
```

On this Windows machine, use the WSL runners instead of native `cargo`: Smart App Control
blocks freshly compiled unsigned executables with `os error 4551`.

```bash
wsl -d Ubuntu-24.04 -- bash scripts/wsl-check.sh
wsl -d Ubuntu-24.04 -- bash scripts/wsl-test.sh
wsl -d Ubuntu-24.04 -- bash scripts/wsl-server.sh --bind 127.0.0.1:8080
```

A model is optional and off by default. `cargo build --workspace` compiles without one, and
the demo scenarios — including the graceful-degradation one — need no weights:

```bash
./scripts/fetch-models.sh list
cargo run --release -p scg-eval --features llama -- --scorer 'llama:models/<file>.gguf#chatml'
```

Keep model files, API keys, generated reports, and frontend dependencies out of Git. See
[`.gitignore`](.gitignore).
