# Architecture

SCG treats an entity as an actor, not a row. A `CognitiveNode` owns its mutable state and a mailbox. `GraphRegistry` stores only mailbox addresses and immutable entity type metadata.

```text
ingest event → mailbox → CognitiveNode → local gate → scorer → audit entry
                    │                          │
                    └──── neighbour events ────┘
```

The core invariant is locality: no actor may inspect peer memory. A neighbour can disclose a bounded summary—such as its confidence, observed fan-in, and hard-evidence distance—through an event. This allows local reasoning without shared mutable graph state.

The audit log is the observability source. The server and dashboard consume its mirrored broadcast events; they do not add a parallel detection path.

## Background processes

- **Metabolism:** decays stale confidence toward neutral and prunes only nodes that were previously suspicious, preventing a temporary false positive from becoming permanent.
- **Epistemic reorganizer:** proposes high-similarity implicit edges from structural embeddings. It only sends events to endpoints and excludes confidence from the embedding to avoid feedback loops.
- **Inference:** when added, model prediction is CPU-bound and runs on a small dedicated OS-thread pool, never on the Tokio executor.
