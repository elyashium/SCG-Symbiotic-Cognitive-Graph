# scg dashboard

A view of the graph. Not a control plane, and not the source of any number that gets
quoted as a result.

```bash
cargo run -p scg-server           # terminal 1
cd frontend && npm install && npm run dev   # terminal 2, then open http://localhost:5173
```

## Status: built and smoke-tested

`npm install`, `npm run typecheck`, and `npm run build` all pass. `node
scripts/dashboard-smoke.mjs` then drives headless Edge against the dev server through all six
scenarios and the memory-to-action workflow. It checks that the household signal stays localized,
waits for the twin-ring reorganizer sweep, verifies review-only inference for every malformed-path
node, and fails on console errors or failed requests. Existing captures are `docs/dashboard.png` (sharded ring) and
`docs/dashboard-malformed.png` (the review path).

The build emits one warning: the JavaScript chunk is 808.22 kB, over Vite's 500 kB
advisory. That is a bundle-size warning, not a runtime failure; `vis-network` is the bulk of
it. If it ever matters, the fix is a dynamic import of the canvas, not a different graph
library.

The dashboard includes a **Graph memory & agents** card for document ingestion, bounded
agent questions, generation-backed fact suggestions, and the offline deterministic action scan.
Selected facts must cite a stored chunk and name a subject that appears in the excerpt. Node
detail shows stored memory chunks; agent answers show source IDs,
reasoner identity, child count, and a coordination trace. With the default
`extractive-no-model` reasoner, child count is normally zero; pass
`--agent-reasoner <spec>` to `scg-server` to enable a planning model.

The one thing that is still only reasoned about is the `vis-network` options object in
`src/GraphCanvas.tsx`: its types are strict about nested option groups, but the typecheck
passes, so a future mismatch will be a compile error rather than a demo surprise.

## What it reads, and when

Two sources, in a fixed relationship:

- **`/ws`** — the primary source. Every node spawn, edge, confidence change, diagnosis,
  and audit append arrives here, pushed by the node that did it.
- **`/api/graph`** — the recovery path, fetched on three occasions and no others: on
  first load, when the server sends `Lagged` (the broadcast channel dropped events
  destined for this client), and when it sends `GraphReplaced` (a reset or a new
  scenario). Plus once after any button on the page, because a button caused a change and
  the response is more authoritative than the events that describe it.

**There is no timer anywhere in `frontend/src`.** No `setInterval`, no polling loop, no
"refresh every second". This is not a performance decision. A dashboard that polled
`/api/graph` on a schedule would render exactly the same picture while demonstrating a
central reader pulling node state on a clock — inside the demo of the argument against
doing that. Every fetch in `src/api.ts` is either a consequence of a click or a response
to the server saying the stream has a hole in it.

The two timers that do exist are debounces, both of them reducing load rather than
creating it: `NodePanel`'s 150 ms trailing debounce on refetch (a cascade can append
twenty audit entries to one node in a few milliseconds, and one `Inspect` per entry would
mean the observer adding traffic to the mailboxes it is observing), and `useStream`'s
reconnect backoff.

## What the picture means

**Fill colour is what the graph concluded. Border colour is what the scenario labelled.**
They are deliberately separate channels, because the interesting cases are where they
disagree — a green-bordered red node is a false alarm, a gold-bordered slate node is a
miss, and both are visible without reading a number.

Fill is **banded, not a gradient**. Five bands, each one an actual constant in the engine:
`needs human review` (no score at all), at or above the display line, between the
corroboration ceiling and the line, up to the ceiling, and quiet. A smooth gradient would
look better and imply a precision these numbers do not have — 0.61 versus 0.68 is not a
distinction a human should read off a canvas, whereas "crossed the line" is. Magnitude is
carried by node size, which is continuous and obviously approximate.

Edges are grey when both endpoints hold them, thin-dashed grey when only one does (a
cascade mid-flight, not a bug), and **violet dashed when implicit** — proposed by the
epistemic reorganizer, labelled with its cosine. That is the only coloured edge on the
canvas, so a relation the system hypothesised can never be mistaken for one that was
observed. The client-side counterpart is on the server: `/api/ingest` refuses an
`Implicit` edge with a 400.

## The number this page does not have

The line the canvas draws at 0.55 is `contagion_threshold`, reused as a rendering
threshold because it is a meaningful place to put a visual boundary. **It is not a
measured operating point.** Precision and recall come from `scg-eval`, at a threshold
selected on the tuning split and applied to a held-out split, and they are printed in its
report. Nothing on this page is that figure, and the "Against the scenario's labels"
block says so in its own `note` field, which comes from the server verbatim.

The demo scenarios are six graphs with hand-written labels. They are for showing
behaviour — including `malformed_input`, which pins a deliberately broken scorer to
demonstrate that unparseable output lands in `NeedsHumanReview` instead of a panic or a
plausible-looking 0.0. They are not an evaluation.

## Honest gaps

- **The client can miss events.** The server's observability channel drops rather than
  applying backpressure, because a slow dashboard must never be able to slow down
  detection. When that happens you get a `Lagged` frame, a warning line in the feed, and
  a running count of dropped events in the sidebar. The graph is then correct (it came
  from a snapshot); the feed has gaps, and says so.
- **Incremental `degree` is the client's count, not the node's.** `EdgeAdded` bumps it
  locally and the next snapshot replaces it with the node's own figure.
- **`EdgeAdded` does not carry the edge weight**, so a new edge draws at width 0 until a
  snapshot fills in the real value. A plausible default was the alternative and it would
  have been a made-up number.
- **`EdgeRemoved` does not carry a kind**, so removing a pair drops every relation
  between those two nodes. Only the reorganizer removes edges, and only implicit ones, so
  in practice this is exact — but guessing a kind to keep a line on screen would be
  inventing an edge.
- **Nodes seen on the stream before any snapshot** show an all-zero fan-in and say
  `(seen on the stream only; some fields fill in on the next snapshot)` in the tooltip.
- **`/api/graph` truncates** on large graphs. When it does, the sidebar reports the total,
  how many were drawn, and what they were kept by.
- `React.StrictMode` is off. It double-invokes effects in development, which would open
  two websockets and put two `Network` instances on one div. The problems it looks for are
  handled explicitly instead — every effect here has a teardown, and `useStream` guards
  against reconnecting into a component that is gone.

## Files

| file | what it is |
| --- | --- |
| `src/types.ts` | hand-written mirrors of the server's response types; `crates/scg-server/src/api.rs` is the authority |
| `src/api.ts` | the sixteen endpoints, including memory, candidate extraction, knowledge facts, deterministic solver proposals, approval, and local simulation, plus an `ApiError` that carries the server's `hint` |
| `src/useStream.ts` | one websocket, backoff reconnect, frames dispatched on `type` |
| `src/graphState.ts` | the reducer for one frame, and the snapshot loader |
| `src/GraphCanvas.tsx` | `vis-network`, mutated by signature-diff so the layout does not reset per event |
| `src/NodePanel.tsx` | the audit trail; renders the server's own summary lines, not its own |
| `src/App.tsx` | wiring, controls, legend, event feed |
