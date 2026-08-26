# SCG — Symbiotic Cognitive Graph

SCG is a single-process, in-memory fraud-ring detector built around an actor graph. Each entity owns its state and reacts to mailbox events; the graph does not rely on a central polling loop to decide what to score.

This repository is being built for the Razorpay AI Buildathon, Track 02: AI Risk Manager. The deliverable is a defense-only detector with held-out evaluation, per-decision audit records, and graceful degradation when inference is unusable.

## Repository layout

| Path | Responsibility |
| --- | --- |
| `crates/scg-core` | Actor graph, event protocol, local rule scorer, audit log, metabolism, and epistemic-edge interface. No model loading or network I/O. |
| `crates/scg-eval` | Synthetic labelled scenarios and held-out precision/recall evaluation. |
| `crates/scg-inference` | In-process inference and embeddings. CPU-bound model calls run on dedicated OS threads, never Tokio workers. |
| `crates/scg-server` | HTTP/WebSocket API and dashboard event bridge. |
| `frontend` | Vite/React dashboard using `vis-network`. |
| `docs` | Architecture, evaluation protocol, and demo notes. |
| `examples/scenarios` | Small static demo inputs only; no attack tooling. |
| `models` | Local model download destination; weights are deliberately Git-ignored. |
| `scripts` | Developer and demo convenience scripts. |

## Design constraints

- A node never reads or mutates another node’s state. Every cross-node interaction is a message through `GraphRegistry`.
- Any malformed or unavailable inference result becomes `NeedsHumanReview`; it must never panic or silently default to clean.
- Metrics come from the full held-out split. No cherry-picked examples or tuned-on-test thresholds.
- The graph is defense-only. Synthetic data exists solely to measure detection behaviour.

## Current status

`scg-core` is the active implementation area. The evaluation, inference, server, and frontend areas are intentionally separated so their dependencies cannot leak into the core actor engine.

The repository is currently scaffolded locally and has not yet been connected to a GitHub remote.

## Development workflow

Once all workspace crates have their initial manifests and sources:

```powershell
cargo test -p scg-core
cargo run -p scg-eval -- --help
```

Evaluation results must identify the dataset seed, split, thresholds selected on the tuning split, and the final held-out precision, recall, F1, and false-positive rate.

## Limitations

This is intentionally a single-process, in-memory prototype. It does not yet provide persistence, distributed coordination, or cryptographic audit-log sealing.
