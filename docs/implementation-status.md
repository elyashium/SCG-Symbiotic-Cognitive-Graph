# Implementation status

## Present in the repository

`scg-core` contains the actor-oriented engine work: mailbox registry, private node state, event protocol, rule-scoring seam, audit records, bounded propagation, metabolism, and a vector-index/reorganizer interface. Its tests are intended to validate actor invariants before model integration.

## Not yet complete

The repository is not yet a complete runnable product. The following areas remain to be implemented or scaffolded:

- `scg-eval`: executable synthetic-data and held-out metric harness;
- `scg-inference`: in-process model/embedding worker pool;
- `scg-server`: HTTP, WebSocket, scenario, and snapshot API;
- `frontend`: dashboard and audit sidebar; and
- measured performance and quality results.

Until `scg-eval` is complete and run, this repository makes no precision, recall, latency, or cost claim.

## Current engineering guardrails

Implementation work must preserve actor isolation, safe `NeedsHumanReview` failure behaviour, dedicated-thread inference, held-out integrity, and defense-only scope. See [Architecture](architecture.md) and [Evaluation protocol](evaluation.md).