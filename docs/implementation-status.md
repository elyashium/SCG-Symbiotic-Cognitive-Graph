# Implementation status

Last updated 2026-09-04.

## The one thing to read first

**No part of this repository has ever been compiled or run.** Not `cargo build`, not
`cargo test`, not `npm install`. Every crate and every frontend module was written without
a compiler available in the authoring environment.

That has a specific consequence: this repository currently makes **no** claim about
precision, recall, latency, cost, or throughput, and it does not yet have the standing to
make one. It also means the first build will almost certainly surface errors. The
verification that *was* possible was done — every type mirrored across the Rust/TypeScript
boundary was checked against its definition, borrows and drop-check were reasoned through
by hand, and the axum 0.8 extractor and route-syntax changes were applied deliberately —
but hand-checking is not a compiler and should not be reported as one.

The first commands, in order:

```bash
cargo build --workspace
cargo test -p scg-core
cargo test -p scg-inference
cargo test -p scg-ingest
cargo test -p scg-eval
cargo test -p scg-server
cargo test -p scg-cli
```

Then the one that makes it an application:

```bash
cargo run -p scg-cli
```

Then the one that produces the deliverable:

```bash
cargo run --release -p scg-eval
```

And the frontend, which has its own never-installed caveat in
[`frontend/README.md`](../frontend/README.md):

```bash
cd frontend && npm install && npm run typecheck
```

Three known compile-time exposures, all stated rather than discovered later:

- `crates/scg-inference/src/llama.rs` is behind `#[cfg(feature = "llama")]`, so
  `cargo build --workspace` never typechecks it. It needs
  `cargo build -p scg-inference --features llama`, plus CMake and a C++ toolchain. Same for
  `src/api.rs` under `--features api`. See
  [`crates/scg-inference/README.md`](../crates/scg-inference/README.md).
- The workspace requires **Rust 1.82** (`rust-version` in the root `Cargo.toml`). axum 0.8
  needs ≥1.78; 1.82 is the floor that was set. An older toolchain fails with a resolver
  message rather than a useful one.
- `llama-cpp-2` is pinned at `0.1`, which is a range, and that crate has made breaking API
  changes inside `0.1.x`. Whichever patch version first resolves here is the one
  `src/llama.rs` was actually written against, and the lockfile is what records it —
  `Cargo.lock` is committed for that reason. Tightening the manifest to a patch version
  guessed before the first build would look like provenance without being it.

`crates/scg-ingest` and `crates/scg-cli` add no gated code and no toolchain requirement:
both are fully typechecked by `cargo build --workspace`, and `scg-cli`'s defaults
(`--scorer rules --reasoner extractive --embedder hash`) reach a working application with
no model, no CMake, and no network. The plain-HTTP model backend that `--reasoner
ollama:<model>` uses is also unconditional — it is `std::net`, so there is no dependency a
feature flag could spare anyone. See [`BUILD.md`](../BUILD.md).

## Written, against the build order

The plan's build order was followed, and code exists for every step.

| # | step | where |
| --- | --- | --- |
| 1 | `CognitiveNode` + `GraphRegistry`, hardcoded rules, no LLM | `crates/scg-core` |
| 2 | synthetic dataset generator + eval harness | `crates/scg-eval` |
| 3 | in-process LLM worker pool behind the same `Scorer` seam | `crates/scg-inference` |
| 4 | audit log | `crates/scg-core/src/audit.rs` |
| 5 | metabolism | `crates/scg-core/src/metabolism.rs` |
| 6 | epistemic reorganizer over a vector index | `crates/scg-core/src/epistemic.rs` |
| 7 | dual-path comparison (local vs. API), identical harness both sides | `crates/scg-eval`, `scg-inference` `api` feature |
| 8 | dashboard | `frontend/` |

Steps 2 and 3 are *written*, not *done*. A step whose deliverable is a measurement is not
complete until the measurement exists: step 2 closes when `scg-eval` has run against a
genuine held-out split, and step 3 closes when the identical harness has been re-run
against `ModelScorer` and both columns come from the same code path.

## Written, beyond the build order

The plan's eight steps are the fraud detector. Four things were added after them, for a
runnable application that ingests documents, files them where they belong, and answers
questions using a small language model. Each had to earn its place against the locality
constraint rather than being exempted from it.

| what | where | how it stays inside the constraint |
| --- | --- | --- |
| document ingestion | `crates/scg-ingest` | the chunker degrades in *recorded* steps (paragraph → sentence → word → hard cut) and never silently truncates; placement is a `StoreChunk` message and the receiving node decides whether to accept it |
| memory nodes | `crates/scg-core/src/memory.rs` | `MemoryIndex` holds one centroid per node and nothing else. The chunks live inside the node. The index knows where to ask, not what is there, and a node that refuses says so |
| bounded agents | `crates/scg-core/src/agent.rs` | an agent reads only through `Inspect` and `Retrieve`, writes nothing back, and is capped on depth (2), children (3), wall-clock (90 s), and inference calls (8) |
| the runtime | `crates/scg-cli` | a shell over a live engine — `ingest`, `ask`, `signal`, `link`, `trace`, `node`, `stats` — that settles the graph between commands rather than reading it mid-cascade |

An agent is the one thing in this system that *pulls*. It is allowed to exist because a
person asked a question, and it is kept structurally incapable of becoming the orchestrator
the whole design argues against: it cannot enumerate the graph, it cannot subscribe to
topology change, and every budget above is checked before a child is spawned rather than
after.

`scg-inference` grew two further uses for a model alongside scoring, sharing the same
worker pool because there is one memory ceiling on a machine and two pools each sized
"small" are together sized large: `reasoner.rs` answers a question from retrieved text, and
`embedder.rs` turns a chunk into a vector. `openai.rs` is the wire shape both HTTP backends
share — one request builder and one response reader, so the two columns of the local-vs-
hosted comparison cannot differ by which parser was more forgiving. `http.rs` and
`ollama.rs` are the transport: an HTTP/1.1 client over `std::net::TcpStream`, plain
`http://` only, compiled unconditionally. That is what makes a small language model
reachable on a machine with no C toolchain, and it is the reason `--reasoner ollama:<model>`
is a runtime flag rather than a feature.

**None of this half is measured either.** `scg-eval` scores the fraud detector against a
labelled split; there is no equivalent harness for chunking, placement, or retrieval
quality, and no claim about any of them is made anywhere in this repository. The chunker
and the placement rules have unit tests that pin their invariants — a chunk never exceeds
its cap, a rejected placement leaves the index untouched — which is a different and much
weaker thing than knowing the retrieval is any good.

## Test census

308 test functions exist. **None has ever been run.** The count is reproducible:

```bash
grep -rE '^[[:space:]]*#\[(test|tokio::test)\]' crates/*/src | wc -l
```

| crate | tests | where they are |
| --- | --- | --- |
| `scg-core` | 95 | `tests.rs` 42, `agent.rs` 24, `memory.rs` 12, `embed.rs` 11, `reason.rs` 6 |
| `scg-inference` | 119 | 109 of them in the default build; `llama.rs` (5) and `api.rs` (5) need their features |
| `scg-ingest` | 36 | `chunk.rs` 24, `lib.rs` 12 |
| `scg-cli` | 25 | `command.rs` 15, `exec.rs` 5, `main.rs` 5 |
| `scg-eval` | 11 | all in `metrics.rs` |
| `scg-server` | 22 | `api.rs` 8, `state.rs` 5, `main.rs` 5, `scenarios.rs` 3, `ws.rs` 1 |

A test count is not coverage and is certainly not a passing suite. It is here because the
smallest number in the column is the honest part: `scg-eval` produces the judged deliverable
and has tests in one file of four.

## What hand-verification has found

Reading is not compiling, but it is not nothing either. A file-by-file pass over `scg-core`,
`scg-inference`, and `scg-eval` found three code defects, two claims that were false as
written, one latent metric overflow, one file with no tests, and one whole crate with no
tests. A later pass over the memory subsystem found one more defect, one dead method whose
documentation described a mechanism it was not part of, and one planned test that could not
reach the branch it was named after. Every code defect would have compiled and passed the
existing tests, and none is observable in a **default** `scg-eval` run — the honest version
of this section says so rather than implying the pass rescued numbers that do not yet exist.

The modules written afterwards have had a narrower pass. `scg-core/src/{agent,embed,reason}.rs`,
all of `scg-ingest`, all of `scg-cli`, and `scg-inference`'s `{http,openai,ollama,reasoner,
embedder}.rs` postdate the original pass and have not had one. Their invariants were reasoned
through and pinned with tests as they were written, which is what the pass did retroactively
for the older files, but a second reader has not been over them and this document should not
imply one has.

Two subsystems are exceptions. The memory subsystem — `memory.rs`, `Graph::store_chunk`, and
`CognitiveNode::{store_chunk,retrieve,depart}` — was read end to end while writing the
graph-level tests, which is where the three memory findings below came from. `scg-server` has
now had the same treatment: all five of its files were read, and the eighteen tests that came
out of it are described in their own section below. That pass found no defect. What it found
was that the crate's
load-bearing properties were all *unpinned* — the label-collision rule, the display line being
inclusive on two independent code paths, the ordering that keeps a failed scorer build from
destroying a live graph, and `--fast-decay` leaving `prune_requires_peak` alone. Each was
correct and each would have stayed correct only by accident.

### `scg-core`, where the concurrency invariants live

**Exit accounting.** `GraphRegistry::send` increments the in-flight counter before a message
enters the mailbox, and only `message_handled` decrements it — the ordering that makes
`quiesce` sound, since the count cannot bottom out mid-cascade. But `CognitiveNode` exited by
dropping its receiver, abandoning the increment of every message still queued behind the one
it was handling. `in_flight` then keeps a permanent floor above zero and `quiesce` can never
observe the zero it requires.

Where that bites depends on whether nodes leave *while the graph is still reacting*:

| path | affected? |
| --- | --- |
| default `scg-eval` run | no. Metabolism ticks hourly so nothing is collected mid-run, and `run_split` builds a fresh engine per split and snapshots `stats` *before* `shutdown()`. The stranded counts land on a registry about to be dropped. |
| `scg-eval --metabolism-stress` | **yes.** Tick 200 ms and half-life 800 ms against a split that takes far longer, so prunes fire during the cascade. Stranded counts mean phase 2 never settles, `settled: false`, and the run exits non-zero — on the one flag documented for measuring what forgiveness costs in recall. |
| `scg-server`, live | **yes.** Metabolism is on by default there. A prune racing a cascade strands counts on the *live* session's registry, and `run_scenario` waits on `quiesce` before returning. `--fast-decay` makes it likely rather than possible. |
| `scg-server` reset | no. `reset` swaps in a fresh session and only then stops the old engine, so nothing carries over. |

Fixed by draining on exit (`CognitiveNode::abandon_queued`), with the ordering constraint
written down where the drain happens. `registry.rs` had already documented `shutdown_all` as
"nodes decrement in-flight as they drain" — the comment described a drain that did not exist.

**`pruned` counted teardowns as prunes.** `deregister` incremented the counter, and three
unrelated things deregister: a metabolic prune, a broadcast shutdown, and a node whose
senders have all gone away. So `stats().pruned` meant "nodes ever torn down". This one was
latent rather than observable — every current read site happens before a teardown on that
registry — but the counter fed a report line, and a metric that means two things is a metric
waiting to be quoted wrong. It moved to the prune path alone. Since the eval config ticks
metabolism hourly precisely so no sweep fires mid-measurement, the figure is now expected to
be `0`; the report says so and warns when it is not, except under `--metabolism-stress`,
where decay is the measurement and the renderer conditions on the configured tick rather
than on the count.

Neither defect was reachable from the existing tests, because both need a graph torn down
while a cascade is still in flight. `shutdown_accounts_for_the_messages_it_abandons` and
`a_settled_graph_can_still_be_measured_after_a_reset` cover that shape now, and both
deliberately skip the usual `settle` first — settling before shutdown is what hides it.

**A duplicate chunk was retried onto a fresh node.** `store_chunk`'s fallback treats a
node's refusal as "not here, try elsewhere" and spawns a new node for the chunk. That is
right for every reason but one. A duplicate id means *already in the graph*, and a freshly
spawned node holds nothing, so it accepts the copy — leaving one chunk id naming text in
two places, which makes every citation to it ambiguous and returns it twice from every
retrieval. `StoreResult::Rejected`'s own doc comment already forbade exactly this
("ingesting the same document twice should report that it was already there, not quietly
double the corpus"); the node held up its half and the caller undid it. The refusal string
is now `types::DUPLICATE_CHUNK_REASON`, shared rather than written twice, because the
distinction is load-bearing at two sites and a reworded sentence in one of them would
silently re-enable duplicate storage. `re_ingesting_a_document_reports_it_rather_than_
doubling_the_corpus` pins it.

Finding that needed the reachability question answered, and the answer moved a second test.
`memory::decide` passes over a full node at placement time, because a node discloses its
count after every write and placement reads that count. So the graph-level fallback is not
reachable by filling a node sequentially at all — it is a race path, for a count that went
stale between disclosure and delivery. The test that was going to exercise it through a
full node now asserts the guarantee one step earlier, where it actually holds, and says in
its own comment why the fallback is not what it is testing. A test whose setup cannot reach
the branch it names is worse than no test: it reports green for a path nothing ran.

**`Graph::forget_memory` was dead, and its doc comment was wrong about the mechanism.** One
match repository-wide: its own definition. It claimed to be "called when a memory node is
pruned", but a pruned memory node removes itself by clearing its chunks and disclosing an
empty centroid on the push-only channel (`CognitiveNode::depart`), which
`memory::apply_disclosure` reads as a removal. It was deleted rather than wired up, and the
absence is now commented where the method was: an external eviction could tell the index a
node is gone while that node is still running and still disclosing, and the next disclosure
would silently put it back. The one caller that genuinely must force an eviction —
`store_chunk`, when a node did not answer at all — holds the `MemoryIndex` directly.
`a_pruned_memory_node_stops_being_a_placement_candidate` covers the disclosure path, which
had no test at the graph level despite being the operative one.

The same pass confirmed the guardrail that matters most. Across all five `scg-core` files,
the only registry methods a node calls are `send`, `emit`, `deregister`, and the counters:
no `inspect`, no `entity_type`, no `contains`, no `ids`. A node has no way to read another
node's state even accidentally. `metabolism.rs` only broadcasts a tick, so each node decays
itself; `epistemic.rs` reads registry metadata (liveness and the immutable entity type) and
fingerprints that nodes pushed voluntarily, then *tells* both endpoints and lets each decide.

### `scg-inference`, where constraints 2 and 3 live

All eight files read. Constraint 3 holds in `pool.rs`: workers are `std::thread::Builder`,
not `tokio::spawn` and not `spawn_blocking`; the queue is bounded and sheds with `try_send`;
the mutex guard is scoped to release before `complete()`; and `blocking_recv` is sound
because a tokio context is thread-local and a fresh OS thread never inherits one. A
`ready_tx`/`ready_rx` handshake read exactly `handles.len()` times means a worker that panics
before reporting becomes an `Unavailable` error rather than a silently short pool.

Constraint 2 holds in `scorer.rs` and `parse.rs`. All five non-score paths — queue shed,
timeout, worker dropped the reply, backend error, unparseable completion — resolve to
`NeedsHumanReview` with a distinguishable reason, there is no fallback to the rule engine,
and `parse_outcome` is total. The supporting claim is now checkable instead of asserted:

```bash
grep -rnE '\.unwrap\(|\.expect\(|panic!' crates/scg-inference/src
```

Non-test code produces **no** hits. The 21 hits it does produce are all inside `#[cfg(test)]`
modules, plus one `unwrap_or_else` supplying a default model name from the environment, which
has no panicking branch. Three places previously claimed this was "verifiable with `grep`"
while printing a grep that returns those 21 hits — so a reader who ran the check concluded
the guarantee was false. All three now state the expected output, and one of them omitted
`panic!` from the pattern.

Two substantive findings:

- **`llama.rs` could index at `-1`.** The sampling index is `batch.n_tokens() - 1`, which is
  correct on both the prompt pass and each single-token pass — but nothing rejected an empty
  token vector, and an empty batch makes that `-1` into `candidates_ith`, i.e. out-of-range
  indexing on the C++ side. `AddBos::Always` should make it unreachable, which is the point:
  it was an assumption about the binding, sitting in the one module the default build never
  typechecks. It is now an explicit `RuntimeError::Backend`.
- **`api.rs` had no tests,** alone in the crate. Its `name()` deliberately reduces the base
  URL to host-only so a credential cannot reach an audit entry — a security-relevant claim
  that existed only as a comment. Five tests now cover redaction, path/query stripping,
  empty-base-url refusal, trailing-slash normalisation, and blank-credential handling. The
  last needed a three-line predicate extracted out of `ApiConfig::new`, because asserting it
  through the process environment is racy under a parallel runner and `unsafe` from Rust 2024
  on.

Both of those files are feature-gated (`--features llama`, `--features api`), so the fixes in
them are *reasoned*, not compiled — the same caveat as the rest of this document, and sharper
here, because these two are the only files where no compiler has ever run even in principle.

`scorer.rs` also carried a false invariant: `review()`'s doc claimed every non-score path
routed through it, when the parse path increments the counter directly. The counts were
correct — `calls == scored + review` holds on all five paths, and a test pins it at 6 for 6
malformed calls — but the stated invariant was not, and a refactor that believed it would
double-count. The comment now says which path is separate and why it has to be.

### `scg-eval`, where constraint 4 lives, and where there were no tests

This is the crate that produces the judged deliverable, and at the time of the pass it had
**zero tests**. Eighty existed in the workspace, and none of them was in the crate whose
output is the thing anybody will read. That is a larger gap than `api.rs` was: `metrics.rs`
is where "no fabricated or cherry-picked numbers" stops being a policy and becomes
arithmetic.

The pass found one defect there. In `ring_metrics`, the "a component needs at least two
non-transaction nodes to be reported" filter was applied to the component count and the
false-alarm list but **not** to the ring-matching loop, so a single flagged node could win a
match while being absent from `component_precision`'s denominator — a precision above 1.0 in
the report.

It is worth being exact about severity: **this is latent, not observable.** `Ring::core()` is
`users ∪ shared_infra` and `add_ring` draws `size` from `3..=6`, so the smallest core the
generator plants is 3 nodes, at which one flagged node scores `1/3` and cannot clear
`MATCH_JACCARD = 0.5`. The overflow was held off by an arithmetic coincidence between three
constants that are free to move independently, not by anything the metric enforced — add a
two-user ring kind, which is a real fraud pattern, and one flagged node becomes a recovered
ring. The filter is now a named `MIN_COMPONENT` applied at all three sites.

It was applied to the *match* rather than to the component list on purpose. `best_jaccard` is
computed before matching and is reported even for misses, because "found a third of it" and
"found nothing" are different failures; filtering the components upstream would have made the
precision safe by deleting that diagnostic. Guarding the match instead leaves `matched ≤
reportable_components` true structurally, so `component_precision ≤ 1.0` is now an invariant
rather than a coincidence.

Eleven tests were added, weighted toward the directions that *flatter* the detector, since
those are the ones a reader cannot catch by inspection:

- a lone flagged node is not a recovered ring, and `best_jaccard` still reports the partial
  overlap
- `component_precision` cannot exceed 1.0 (the case above, constructed rather than hoped for)
- one sprawling component cannot be credited with every ring it touches — the greedy
  one-to-one exclusivity, without which flagging everything scores perfect ring recall
- transactions are dropped from the comparison on both sides
- an undefined rate is `None`, never `0.0`
- a threshold at or below `UNCORROBORATED_CEILING` is refused, and **every** threshold the
  sweep can select clears it

That last one earns its place on an f32 detail. `sweep_start_pct()` is
`(UNCORROBORATED_CEILING * 100.0).floor() as i32 + 1`, and `0.45f32` is really
`0.4499999880790710…`. The exact product is `44.99999880790710…`, which is within half an ulp
of `45.0` and so rounds *up* to exactly `45.0` in f32 — giving `floor() == 45` and a sweep
floor of `0.46`. Had it rounded the other way, the floor would be `0.45`, which
`validate_threshold` rejects, and the sweep's first candidate would be a threshold the
validator refuses. Nothing in the code states that dependency; the test does.

The rest of the crate was read and is sound on the points that matter most.
`select_threshold(split: &TuningSplit, …)` accepts only the tuning split, so handing it
held-out data does not compile — the no-leakage constraint is enforced by the type system
rather than by remembering. The generator is adversarial rather than flattering, which is the
same constraint seen from the data side: innocent groups take chargebacks at 35% so the
corroboration bound cannot clear false positives for free; ring sizes (3–6) overlap `Family`
sizes (3–5) so nothing separates on size; `PublicWifi` puts 25–60 users behind one IP
specifically to punish a monotonic fan-in term; `SharedIpOnly` and `NoSharedInfra` are
near-undetectable by construction, planted anyway, and reported per kind; `finish()` shuffles
the structural records because leaving them grouped by ring would flatter the detector; and
kinds round-robin globally so both splits cover every shape and no per-kind recall is computed
over zero examples.

Only `metrics.rs` has tests. `dataset.rs`, `harness.rs`, `report.rs`, and `main.rs` still have
none, so the crate is no longer untested but is not covered either. The largest remaining gap
is `dataset.rs`: it was read closely and the reachability argument above depends on it, but
nothing asserts that `add_ring` keeps its minimum size at 3, which is the fact `MIN_COMPONENT`
was reasoned against.

### `scg-server`, where nothing was wrong and nothing was pinned

The read-through of all five files found **no defect**. What it found was four load-bearing
properties that were correct only by inspection, in a crate that had 4 tests and none in the
two files holding the logic. The distinction matters for what this section is worth: nothing
here is a bug report, and the tests are not regression tests for anything that broke. They are
the difference between a property being true and a property being *enforced*.

**A contested label resolves to fraudulent.** `TwinRings` merges two `Planted` sets, and
`label_map` inserts `expected_clean` first so `expected_flagged` wins a collision. Reverse the
two loops — a plausible tidy-up, since neither ordering looks significant — and a caught ring
member silently becomes an uncounted one, which *lowers* the number on screen. A demo whose
mistakes flatter it is the failure mode worth guarding first, so the two directions where a
change would be invisible are both asserted: which label wins, and that unlabelled nodes are
counted in neither total. `cafe` labels 31 of its 91 nodes, so the unlabelled case is the
normal one, not an edge case.

**The display line is inclusive on two independent paths.** `NodeView::above_line` and
`agreement_of` each compare `confidence` against `DISPLAY_FLAG_LINE` with their own `>=`.
Nothing forces them to agree, and a node exactly on the line is the only input that can tell
them apart — at which point the sidebar contradicts the tally beside it. Both are now pinned
against a snapshot constructed at exactly the line.

**A failed scorer build must not destroy a running graph.** `AppState::reset` calls
`new_session` to completion *before* taking the write lock, so a typo'd `--scorer
llama:models/typo.gguf` returns 400 with the old graph still serving. That ordering is the
whole guarantee, it is two statements apart, and reordering them looks like a simplification.
The test asserts more than presence: it asserts the graph still *answers*, via an `Inspect`
round-trip to a live node, which fails if the node tasks were stopped even though
`registry.len()` would still read the same. It also asserts `Arc::ptr_eq` on the session and
that the generation counter did not advance.

**`--fast-decay` must not relax `prune_requires_peak`.** The flag compresses half-life, grace,
and idle so decay is visible in front of an audience. `prune_requires_peak` is the condition
that a node was once believed before it can be pruned, and it is what stops metabolism from
garbage-collecting the whole graph; lowering it would make pruning easier to demonstrate by
turning it into the bug it is designed not to be. The test pins that it is untouched, and — the
broader claim — that every demo-timing flag leaves `contagion_threshold`,
`diagnose_pressure_threshold`, `hard_signal_floor`, and the epistemic similarity threshold
identical to the library defaults. Timing changes when the graph reasons, never what it
concludes.

Four smaller ones came out of the same read. A zero `--epistemic-interval-secs` is clamped to
one second, because `tokio::time::interval` panics on a zero period and the process would die
at startup complaining about a timer rather than about the flag. `collect_edges` keys on the id
pair *and* the edge kind, so a pair sharing both a device and a card stays two lines — the
single distinction separating `ShardedRing` from `SharedTablet`, which collapsing by pair alone
would erase. A one-sided edge renders with `mutual: false` rather than being unified or
dropped, because a cascade in flight is a real state of the graph and the consistency model is
the thing on display. And the `Implicit`-edge refusal names all five relations a client may
send instead, since a 400 with no way forward is where a live demo stops.

The whole suite runs with no model, no network, and no feature flag: the `rules` and
`always-review` backends need no inference pool, and `state.rs`'s test ladder deliberately
omits `malformed` so that the degradation scenario's pinned backend can be checked to *fail
loudly* rather than silently falling back to the rule engine and reporting that nothing
degraded. `api.rs`'s tests are pure functions over hand-built `NodeSnapshot`s and bind no
socket. `scg-server` now has 22 tests.

`frontend/` remains unread and has never been typechecked.

## Documentation

Every doc in this repository has been reconciled against the source it describes, and each
claim that names a constant, a flag, or a file was read out of the code before being
asserted. Where a doc previously stated a figure that the code does not produce — a
"500-record latency" row, a cost column, a report template with fields the renderer does
not print — the figure was removed rather than adjusted, because the fix for an invented
number is deletion.

No document in this repository states a precision, recall, latency, or cost value. That is
not a gap to be filled in by hand later: those values come from `scg-eval`'s report, and
the first place any of them should appear is in that report's output.

| doc | what it is |
| --- | --- |
| [`BUILD.md`](../BUILD.md) | how to build and run it, in four tiers by what the machine already has. Tier 1 needs no CMake, no C++ toolchain, no model, and no network |
| [`architecture.md`](architecture.md) | actor boundaries, the locality constraint, and why the reorganizer cannot mutate a node |
| [`build-plan.md`](build-plan.md) | dependency order, and the explicit do-not-add list |
| [`evaluation.md`](evaluation.md) | dataset design, split discipline, metrics, and the honest-comparison rules |
| [`demo-script.md`](demo-script.md) | the seven-step live flow, including the household control |
| this file | what has and has not been run |

## Deliberately absent

Not oversights, and not to be added without being asked:

- No ANN crate. The `VectorIndex` trait is implemented by an exact-cosine
  `BruteForceIndex` over 24-dimensional structural fingerprints. HNSW is the interface's
  reason for existing, but no approximate index ships, and the crate docs say so instead of
  implying otherwise. Document retrieval is exact cosine too, over a separate
  256-dimensional content space that defaults to in-process feature hashing; the two spaces
  are never mixed, and memory nodes are excluded from the structural sweep because they are
  behaviourally identical to each other and would fill their implicit-edge budgets with
  links that carry nothing.
- No Merkle or cryptographic audit chain, no ATP/resource economy, no distributed
  deployment, no Raft, no disk-backed WAL, no 3D visualization.
- Single process, in memory. Process death loses the graph. That is an accepted tradeoff,
  not a gap.
- Nothing in the system can execute an attack. `scg-eval`'s generator produces labelled
  synthetic graphs for measurement and nothing else.

## Guardrails that constrain any further work

1. **Actor isolation.** No node reads or mutates another node's state. Every cross-node
   interaction is an `Event` through a mailbox. A `Device` *discloses* its fan-in; a `User`
   cannot go and look.
2. **No `unwrap` on model or external input.** Unusable output resolves to
   `InferenceOutcome::NeedsHumanReview` with a reason. Never a panic, never a silent `0.0`,
   never a quiet fallback to the rule engine.
3. **Inference off the async executor.** A small fixed `std::thread` pool with a bounded
   queue. Not `tokio::spawn`, not `spawn_blocking`.
4. **No fabricated or cherry-picked metrics.** Every number shown to anyone comes from
   `scg-eval` against a held-out split that was not used for tuning. Both sides of any
   comparison run the identical dataset and the identical harness.
5. **Defense only.** Detect and score; never execute.

The one place a threshold appears outside the harness is the dashboard's display line,
which is `contagion_threshold` reused as a rendering boundary. It is labelled as a
rendering choice in the UI, in `frontend/README.md`, and in the server's own response
fields, because a number on a screen next to a graph is the number people will quote.

See [Architecture](architecture.md) and the [Evaluation protocol](evaluation.md).
