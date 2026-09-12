# SCG — the whole system, as a pitch and as an interview

**Symbiotic Cognitive Graph.** A fraud-ring detector in which detection is triggered by
topology change and computed locally on each entity, rather than pulled by an orchestrator
on a schedule.

This document is written to be **read out loud under questioning**. It moves from first
principles, to what exists, to the internals with real code, to a bank of questions an
interviewer will actually ask — with answers you can defend, including the ones where the
honest answer is "we haven't measured that yet."

---

## How to use this document

| If you have | Read |
| --- | --- |
| 60 seconds | [§1.1 The one-paragraph pitch](#11-the-one-paragraph-pitch) |
| 3 minutes | [§1](#part-i--the-pitch-from-first-principles) |
| 15 minutes | §1, §2, §3 |
| An interview tomorrow | All of it, then §6 as flashcards |

Three rules for using it in the room:

1. **Lead with the problem, not the architecture.** Nobody is impressed by "actor model"
   as an opener. They are impressed by "the reason your detector is slow is that it is
   asking a question nobody asked it to ask, four million times an hour."
2. **Never state a number you have not measured.** This system currently has *zero*
   measured precision, recall, or latency figures, and §2.3 says so explicitly. Saying
   "we expect X" is fine. Saying "we got X" is the one mistake you cannot recover from.
3. **The interesting parts are the negative ones.** What the system *cannot* detect,
   what it *refuses* to answer, where it *degrades* — those are the answers that separate
   a person who built something from a person who read about something.

---

# Part I — The pitch from first principles

## 1.1 The one-paragraph pitch

> Fraud stopped being a property of transactions and became a property of *groups* — the
> collusion ring, the bust-out network, the device farm. But detection systems still treat
> the graph as storage and the reasoning as a separate batch job: write rows, then every N
> minutes have an orchestrator scan everything and score it. That design has a structural
> flaw, which is that **the scan has to look at everything to find the thing that changed**,
> and the thing that changed already announced itself. When a fourth user attaches to a
> device, that edge *is* the event. SCG inverts the arrangement: every entity is a live
> actor with its own mailbox, an incoming edge wakes the entity it touches, the entity
> reasons about its own neighbourhood — with a small language model when the local evidence
> warrants the cost — and pushes a bounded summary to its neighbours. Detection is a
> cascade that stops on its own, not a sweep that runs on a clock. The discipline that makes
> that claim real rather than decorative is a single rule enforced by Rust's privacy system:
> **no node may read or mutate another node's state, ever.**

## 1.2 The problem, derived rather than asserted

Start from what fraud actually is now, and let the architecture fall out.

**Observation 1 — the unit of abuse is a group.** A single stolen card used once is a
solved problem; issuers have handled it for thirty years. What is not solved is five
accounts, three devices, two cards and one payout destination arranged so that no single
account looks wrong. Each member of a bust-out ring, examined alone, is a customer with a
short history and normal behaviour. The signal exists *only* in the relationships.

**Observation 2 — the evidence arrives sparsely and late.** In a ring of five, you do not
get five chargebacks. You get *one* — from the one member whose victim noticed first. The
detection task is therefore not "classify this user" but "given one confirmed piece of
evidence, recover the rest of the structure it belongs to." That is a propagation problem,
not a classification problem.

**Observation 3 — the trigger already exists and is being thrown away.** The moment a
fourth account attaches to a device is a discrete, timestamped, causally meaningful event.
The conventional pipeline writes that edge to a table and forgets it, then re-discovers it
later by scanning. Every scheduled scan is an admission that the system deleted its own
trigger.

From those three, the conventional design's costs are not implementation problems, they are
consequences:

| Conventional pipeline | The cost, stated precisely |
| --- | --- |
| Graph DB + cron scan every N minutes | **Latency is a property of the schedule, not of the evidence.** A ring that completes at 3:05 is found at 4:00 because that is when the job fires. Nothing about the ring caused that delay. |
| The scan is global | **You examine O(all nodes) to find O(changed nodes).** The ratio is often 10⁵:1. The work is not just wasted, it sets the floor on how often you can afford to run at all — which feeds straight back into the latency above. |
| Reasoning is remote from the data | **Context has to be reassembled.** A query, a join, a feature vector. Every reassembly is lossy, and the loss is invisible: the model sees a flattened row where the node saw a neighbourhood. |
| One central model, one central queue | **A single hot path.** Everything queues behind everything else, and the model call is the slowest step in the system. |

## 1.3 The inversion

If the trigger already exists, stop deleting it. If the context is already assembled at the
node, stop reassembling it elsewhere.

> **Put the compute where the data is, and let the change itself wake the computation.**

Concretely, that means:

- Every entity — user, device, card, IP, transaction, and each holder of ingested document
  text — is a **live task** with a **mailbox**, not a row.
- An edge arriving is a **message** to both endpoints.
- A node, on being woken, evaluates a cheap local statistic (`local_pressure`) over *its
  own* state. That statistic is a **gate**.
- If the gate opens, the node escalates to a language model — with a context it assembled
  about itself, which required no join.
- The node then **discloses** a bounded summary to its neighbours, who may in turn gate.
- The cascade is depth-capped, epsilon-bounded, and budgeted, so it **terminates on its
  own**. Nothing polls, nothing schedules, nothing sweeps.

## 1.4 The one rule, and why it is the whole project

Here is the trap. It is extremely easy to build something that *looks* like the above and
is, underneath, the thing it claims to replace. Put all node state in an
`Arc<RwLock<HashMap<NodeId, NodeState>>>`, give each node a `tokio::spawn`, and let node A
grab a read guard and look at node B. You now have an "actor system" whose actors share
memory, whose reasoning is not local, and whose behaviour under contention is a central
lock. Every benchmark still passes. The thesis is dead and the code looks fine.

So the rule is not stylistic:

> **No node ever reads or mutates another node's state directly. All cross-node interaction
> happens through the `Event` / mailbox system in `GraphRegistry`.**

And it is not enforced by discipline. `CognitiveNode` is **not publicly constructible** and
its fields are **private to its own module**. There is no API through which the rule can be
broken by accident, which is why it survives contact with a deadline.

```rust
//! ## The one rule
//!
//! No node ever reads or mutates another node's state. All cross-node
//! interaction goes through `Message` and the mailbox directory in
//! [`registry::GraphRegistry`]. `CognitiveNode` is not publicly constructible,
//! and its fields are private to its own module, so there is no API through which
//! that rule can be broken by accident.
```
<sub>— `crates/scg-core/src/lib.rs`</sub>

**What the rule costs, stated honestly.** It costs global views, and that is not a small
thing. A `User` genuinely *cannot* see how many other users share its device. Only the
`Device` can. So the signal has to be computed at the device and *pushed* to its users in a
`NeighborDisclosure`. That single constraint shapes the entire detection strategy — it is
the reason the system is push-based and the reason evidence carries provenance. It is a
real design constraint the architecture pays for, not an inconvenience worked around.

```rust
//! It costs global views. A `User` cannot see how many other users share its
//! device — only the `Device` can. The signal therefore has to be computed at the
//! device and *disclosed* in the message it pushes to its users. That is a real
//! constraint that shapes the detection strategy rather than an inconvenience
//! worked around; see [`types::NeighborDisclosure`].
```
<sub>— `crates/scg-core/src/lib.rs`</sub>

## 1.5 The second half: documents in the same graph

The buildathon brief is a risk manager, and a risk manager that cannot read a policy
document is half a product. So the same substrate carries text:

- Ingested documents are chunked, embedded, and **placed** on `Memory` nodes by similarity
  to each node's centroid.
- The corpus is **never copied into a central index.** `MemoryIndex` holds only centroids
  and node ids. A query is scored *by each memory node against its own chunks* — the same
  locality rule, applied to retrieval.
- An **agent** is a bounded reasoning loop that reads the graph through `Inspect` and
  `Retrieve`, decomposes a goal into sub-questions, spawns children, and **writes nothing
  back.**

That last clause is deliberate and defensible: an agent *is* a pull, and it is allowed to
exist only because a human asked a question. It is kept structurally incapable of becoming
the orchestrator this whole design exists to avoid — **no node can create one**, and agent
mailboxes live in `AgentRegistry`, deliberately *not* in `GraphRegistry`.

## 1.6 What makes this defensible rather than a demo

Four things, and they map onto the four ways this kind of project usually dies:

| Usual death | What was done instead |
| --- | --- |
| "Cool demo, but the numbers are made up." | Every number must come out of `scg-eval` against a held-out split. Leakage is prevented **by the type system**: the threshold selector accepts only a `TuningSplit`, so handing it held-out data does not compile. |
| "It works until the model returns garbage." | `Scorer::score` returns `InferenceOutcome`, **not** `Result`. Malformed output resolves to `NeedsHumanReview` with a reason. There is a shipped `malformed` backend and a test asserting it never produces a score. |
| "Nice graph, but why is this node flagged?" | Every decision writes an `AuditEntry`: trigger, neighbour context, the gate (including when it *didn't* open), the model call and its latency, and confidence before/after. |
| "It's an actor system in name only." | The locality rule is enforced by Rust privacy, not convention, and the one place a pull is legal (`Graph`, agents) is argued for explicitly and is unreachable from inside a node. |

---

# Part II — What exists, and what does not

**Be able to say this section from memory.** The fastest way to lose an interviewer is to
be vague about status.

## 2.1 The shape of the thing

Six crates, one Cargo workspace, ~24,505 lines of Rust, ~308 tests.

| Crate | Lines (approx) | What it is | Dependencies of note |
| --- | --- | --- | --- |
| `scg-core` | the bulk | The actor graph. Nodes, registry, events, scoring, memory, agents, audit, metabolism, self-organisation. | **No I/O, no network, no model loading.** |
| `scg-inference` | medium | Everything that talks to a model. Blocking worker pool, 5 backends, output parsing. | `llama-cpp-2` (opt), `reqwest` (opt), `std::net` (always) |
| `scg-eval` | medium | Synthetic dataset generator, eval harness, metrics, report. | — |
| `scg-ingest` | small | Document chunking. | — |
| `scg-server` | small | HTTP + WebSocket facade for the dashboard. | `axum 0.8`, `tower-http` |
| `scg-cli` | small | Interactive REPL and one-shot runner. | `clap 4` |

`scg-core` having **no I/O at all** is not tidiness. It means the entire concurrency model
is testable in milliseconds, so the plumbing is provably correct before a model is anywhere
near the loop:

```rust
//! This crate has no I/O, no network, and no model loading — which is not
//! tidiness for its own sake. It means the whole concurrency model can be tested
//! in milliseconds, so the plumbing is provably correct before a model is
//! anywhere near the loop. `cargo test -p scg-core` is the fast feedback loop
//! everything else is built on top of.
```
<sub>— `crates/scg-core/src/lib.rs`</sub>

## 2.2 Built, in build order

The implementation plan specified an order. Here is what landed against it:

| # | Step | Status |
| --- | --- | --- |
| 1 | `CognitiveNode` + `GraphRegistry`, hardcoded rules, no LLM | **Written.** Mailboxes, in-flight accounting, quiescence, contagion, corroboration bound, `RuleScorer`. |
| 2 | Synthetic dataset generator + eval harness | **Written, not done.** The code exists; the *deliverable is a measurement*, and no measurement has been produced. |
| 3 | In-process LLM worker pool, re-run identical harness | **Written, not done.** Same reason. The pool, 5 backends and the parser exist; the comparison run has not happened. |
| 4 | Audit log | **Written.** `AuditEntry` with gate, trigger, neighbour context, inference record, before/after. 512-entry ring per node. |
| 5 | Metabolism | **Written.** Time-scaled decay, grace period, prune floor. ~37 lines, deliberately. |
| 6 | Self-organisation (epistemic reorganiser) | **Written.** Structural embeddings, exact cosine index, push-only implicit-edge proposals to both endpoints. |
| 7 | Honest dual-path benchmark | **Written, not done.** Both sides run the identical dataset through the identical harness — by construction, since both scorers consume the same `ScoringContext`. |
| 8 | Dashboard | **Written.** 8 REST endpoints + `/ws`, 6 scenarios, `AppState` holds no node data. Frontend TypeScript has never been typechecked. |

Plus, from the follow-up requirement ("a proper ingestion system, spawns agents itself"):

| Extra | Status |
| --- | --- |
| Chunking ladder (paragraph → sentence → word → hard), overlap, boundary reporting | **Written**, 22 tests |
| Memory placement by centroid, per-node chunk caps, duplicate detection | **Written**, 12 tests |
| Bounded agent loop with sub-question decomposition and child spawning | **Written**, 25 tests |
| Zero-toolchain HTTP client over `std::net::TcpStream` for local model servers | **Written** |

## 2.3 What does *not* exist — say this plainly

1. **No part of this repository has ever been compiled or run.** Not `cargo build`, not
   `cargo test`, not `npm install`. Every crate was written without a compiler available in
   the authoring environment. This is stated in `README.md`, `BUILD.md`, and
   `docs/implementation-status.md` rather than buried.
2. **Therefore: no measured precision, recall, latency, or cost figure exists anywhere in
   the repository.** Not a conservative one, not an estimate presented as a result. The
   first place any such number should appear is the stdout of
   `cargo run --release -p scg-eval`.
3. No approximate-nearest-neighbour index. `BruteForceIndex` is exact cosine. This is a
   position, not a gap — see [Q-I2](#q-i2-brute-force-cosine-search-really).
4. No persistence. Single process, in memory. Process death is data loss, and that is an
   accepted, stated tradeoff.
5. No distribution, no Raft, no WAL, no Merkle audit chain, no token economy. All
   explicitly out of scope, and the metabolism module names the token-economy idea and
   rejects it by name.
6. `scg-eval`'s `dataset.rs`, `harness.rs`, `report.rs`, `main.rs` have no unit tests. The
   named gap: nothing asserts `add_ring` keeps its minimum ring size at 3, which is a fact
   `MIN_COMPONENT` was reasoned against.

**How to say this in the room, without deflating:**

> "The system is written and hand-verified; it has not been compiled, because I didn't have
> a toolchain in the authoring environment. So there are no measured numbers yet, and I've
> deliberately not put estimates in the repo where results should go. What I can walk you
> through is the measurement *apparatus* — including the part where the leakage prevention
> is enforced by the compiler rather than by me remembering — and exactly which numbers it
> will produce."

That answer is stronger than a fabricated 0.87 precision, and an interviewer who has
reviewed real ML work will know it.

---

# Part III — The architecture, with the code

## 3.1 The layer diagram

```
                        ┌───────────────┐        ┌────────────────┐
   human / API  ───────▶│    scg-cli    │        │   scg-server   │──▶ HTTP+WS ──▶ frontend
                        │   (REPL)      │        │  (axum 0.8)    │
                        └───────┬───────┘        └────────┬───────┘
                                │                         │
                                │  AppState holds NO node state.
                                │  Every read is an Inspect message.
                                ▼                         ▼
                   ┌──────────────────────────────────────────────┐
                   │  Graph  — the only facade, the only legal     │
                   │  pull. Holds no node state; unreachable from  │
                   │  inside a node handler.                       │
                   │  ingest_edge · signal · snapshot · store ·    │
                   │  ask · retrieve · quiesce                     │
                   └──────────────────────┬───────────────────────┘
                                          │  Message
                   ┌──────────────────────▼───────────────────────┐
                   │  GraphRegistry                               │
                   │   NodeId → UnboundedSender<Message>          │
                   │   AtomicUsize in-flight counter              │
                   │   broadcast::Sender<ObservabilityEvent>      │
                   └───┬──────────┬──────────┬──────────┬─────────┘
                       │          │          │          │
        ┌──────────────▼┐  ┌──────▼───────┐ ┌▼────────┐ ┌▼──────────────┐
        │ CognitiveNode │  │CognitiveNode │ │  ...    │ │ CognitiveNode │
        │  user-1       │◀▶│  dev-9       │ │         │ │ mem-docs#2    │
        │  (own state)  │  │  (own state) │ │         │ │ (own chunks)  │
        └───────┬───────┘  └──────┬───────┘ └─────────┘ └───────────────┘
                │                 │
                │   Scorer / Reasoner seam (trait objects)
                ▼                 ▼
        ┌───────────────────────────────────────────┐
        │ scg-inference :: BlockingPool             │
        │  2–4 std::thread workers                  │
        │  NEVER tokio::spawn, NEVER spawn_blocking │
        │  bounded queue, sheds on full             │
        └───────────────────┬───────────────────────┘
                            │
     ┌──────────┬───────────┼───────────┬────────────┐
     ▼          ▼           ▼           ▼            ▼
  RuleScorer  llama.cpp  local HTTP   remote API   malformed
  (no model)  (in-proc)  (std::net)   (reqwest)    (fixture)


   ┌──────────────── background, both push-only ────────────────┐
   │  metabolism  — broadcasts MetabolicTick every 5s           │
   │  epistemic   — proposes ImplicitEdgeDetected every 30s     │
   └────────────────────────────────────────────────────────────┘
```

**Two things to point at on this diagram in an interview:**

1. The arrow from `scg-server` does **not** reach into the node boxes. `AppState` holds an
   `Arc<RwLock<Arc<Session>>>` and nothing else about node state; every read is an `Inspect`
   message through `Graph`. That is the locality rule surviving contact with a REST API.
2. The inference box is **below** the nodes and on its own threads. That placement is the
   whole of constraint 3 and is the single most common thing this kind of system gets wrong.

## 3.2 The data model — `types.rs`

Six entity types, seven edge types. The interesting part is an **asymmetry**.

```rust
pub fn aggregating_edge(self) -> Option<EdgeType> {
    match self {
        EntityType::Device => Some(EdgeType::UsedDevice),
        EntityType::Card => Some(EdgeType::UsedCard),
        EntityType::Ip => Some(EdgeType::UsedIp),
        EntityType::User | EntityType::Transaction | EntityType::Memory => None,
    }
}
```

A `Device` accumulates users via `UsedDevice`, so its own `fan_in.users` is a **collusion
count**. A `User` accumulates devices, so *its* `fan_in.users` is meaningless — always zero
— and must not be read as a fan-in signal. This function is the machine-checkable statement
of which nodes are allowed to interpret their fan-in as evidence. It is also precisely why
the architecture must be push-based: the aggregating side is the only side that can see the
aggregate.

### The single most important line of domain judgement in the system

```rust
pub fn default_weight(self) -> f32 {
    match self {
        EdgeType::UsedCard => 1.00,
        EdgeType::UsedDevice => 0.90,
        EdgeType::UsedIp => 0.35,
        EdgeType::Initiated => 0.60,
        EdgeType::Involved => 0.50,
        EdgeType::Implicit => 0.35,
        EdgeType::Related => 0.00,
    }
}
```

> A shared IP is nearly worthless on its own — every café, office, and carrier NAT produces
> thousands of them — and weighting it as if it were evidence is the single most common way
> a graph-based detector manufactures false positives.

If you remember one code snippet, make it this one. It is where domain knowledge enters the
system, it is defensible line by line, and it is the direct answer to "how do you avoid
flagging everyone on airport wifi."

### Provenance: the field that stops belief laundering

```rust
pub hard_evidence_hops: Option<u8>,
```

> Belief is just a number, so a node receiving `0.8` from a neighbour has no way to tell
> whether that traces back to a chargeback or to nothing more than shared infrastructure.
> Without provenance, structural coincidence and real evidence are indistinguishable one hop
> out.

The asymmetry that makes it safe: `Some(0)` can **only** originate at a node actually
holding a hard signal. No amount of propagation between clean nodes can manufacture one.
Each hop min-reduces over neighbours' disclosures and increments, so it settles to true hop
distance exactly the way a distance-vector routing table does.

### Three total functions that keep model output from panicking

```rust
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() { return 0.0; }
    // ...
    if !denom.is_finite() || denom <= f32::EPSILON { return 0.0; }
    let sim = dot / denom;
    if sim.is_finite() { sim.clamp(-1.0, 1.0) } else { 0.0 }
}

pub fn clamp01(x: f32) -> f32 {
    if x.is_nan() { 0.0 } else { x.clamp(0.0, 1.0) }
}

pub fn clip_chars(s: &str, max: usize) -> String {
    let mut cut = None;
    for (n, (byte_idx, _)) in s.char_indices().enumerate() {
        if n == max { cut = Some(byte_idx); break; }
    }
    match cut { Some(idx) => format!("{}…", &s[..idx]), None => s.to_string() }
}
```

`clip_chars` is the one to explain aloud, because it is a bug nobody expects:

> By character, not by byte. `&s[..400]` panics when byte 400 lands inside a multi-byte
> sequence. So the obvious version of this function is a panic on valid input, reached
> without a single `unwrap`.

That is the real content of "no `.unwrap()` on model output": the rule is not about the
literal token `unwrap`, it is about every operation that can panic — and string slicing is
the one that gets past code review.

### `EMBED_DIM`, derived rather than written down

```rust
pub const EMBED_DIM: usize = SCALAR_BASE + SCALAR_SLOTS;
const EDGE_HIST_BASE: usize = EntityType::ALL.len();            // 6
const SCALAR_BASE: usize = EDGE_HIST_BASE + EdgeType::ALL.len(); // 13
const SCALAR_SLOTS: usize = 11;                                  // → 24
```

> Derived from `EntityType::ALL` and `EdgeType::ALL` rather than written down, because the
> hand-written version is an index-out-of-bounds panic waiting for whoever adds the next
> variant — and it would fire from inside a node's handler, where a panic takes the actor
> down and every message queued behind it with it.

The second clause is the point. In an actor system, a panic is not a crash, it is a **silent
partial outage**: one node stops existing and everything routed to it queues forever.

## 3.3 The actor mechanics — `registry.rs`, `node.rs`

### Mailboxes are unbounded, and that is a deliberate correctness choice

```rust
tokio::sync::mpsc::unbounded_channel()
```

Unbounded looks like sloppiness. It is the opposite. Two properties fall out of it that a
bounded channel would destroy:

1. **No node-to-node send can ever block**, so **no two-node deadlock is possible.** With a
   bounded channel, A's mailbox full and B's mailbox full, each sending to the other, is a
   permanent stall. In a cascade where disclosures flow both ways along every edge, that is
   not a corner case, it is Tuesday.
2. **`send` stays synchronous**, which means a lock guard **provably** never spans an
   `.await`. This is not a style point: `send().await` inside a scope holding a guard is the
   canonical Rust async deadlock, and making the send synchronous removes the possibility
   rather than relying on review to catch it.

The load ceiling that a bounded channel would have provided is instead placed where the
scarce resource actually is — the inference pool, which *is* bounded and *does* shed.
That is the right place for backpressure, because that is the thing that costs money.

### The in-flight counter, and why quiescence is sound

The eval harness needs to know when the graph has *stopped reacting*. Getting that wrong
means measuring a race. The invariant:

> The counter is incremented by the **sender, before enqueue**, and decremented by the
> **receiver, after the handler returns.**

Trace it. A node's handler sends three messages. Before the handler returns, the counter has
gone 1 → 4 (its own, plus three). Only then does it drop to 3. **The counter can never
bottom out mid-cascade**, so `quiesce` observing zero genuinely means no message is in
flight and no handler is running. The increment-before-enqueue order is the whole proof; the
reverse order has a window where the count reads zero while work is pending.

`abandon_queued()` drains messages on exit paths so a pruned or shut-down node cannot strand
the counter above zero and hang `quiesce` forever.

### Cascade bounding — three independent limits

| Limit | Value | What it stops |
| --- | --- | --- |
| `max_propagation_depth` | 4 | A disclosure chain walking the entire connected component |
| `propagation_epsilon` | 0.02 | Infinitesimal belief updates ping-ponging forever |
| `max_diagnoses_per_node` | 64 | One node in a hot region burning the inference budget |

The third has a subtlety worth volunteering, because it is the kind of thing an interviewer
probes for: the budget **resets on a hard signal** (new real evidence deserves a fresh look)
but `gate_capped` **stays set**, so the audit trail still reports that the cap was hit. A
limit that silently forgets it was hit is a limit you cannot debug.

### `Graph` may pull. Nodes may not. Here is why that is consistent.

This is the most common "gotcha" question, and it has a clean answer:

- `Graph` is the **boundary** between the outside world and the graph.
- It holds **no node state**.
- It is **unreachable from inside a node's handler**. A node holds an
  `Arc<GraphRegistry>`, and `GraphRegistry` has no way back to `Graph`.

So the pull is structurally confined to the edge of the system. There is no path by which a
node can acquire a `Graph` and start orchestrating. The rule is "no node pulls," not "no
code anywhere pulls" — the latter would make the system unobservable.

**And why can agents use `Inspect` when nodes cannot?** Because two nodes asking each other
would deadlock: each actor handles exactly one message at a time, so A blocking on a reply
from B while B blocks on a reply from A is a permanent stall. An agent is **not a node** — it
holds no graph state, nothing propagates from it, no node can create one, and its mailbox
lives in `AgentRegistry`, which is owned by the supervisor and deliberately *not* part of
`GraphRegistry`.

## 3.4 Detection logic — `scorer.rs`

### The gate

```rust
local_pressure:  +1.0  per hard signal
                 +1.2 × contagion
                 +2.0 × fan_in_suspicion
                 +0.12 per implicit link
                 +0.15 if already suspected
                 capped at 4.0
```

Cheap, local, no model. Compared against `diagnose_pressure_threshold` (0.30). This is the
economics of the whole system: a model call is ~10⁶ times more expensive than this
arithmetic, so the arithmetic decides when to spend.

### `fan_in_suspicion` — band-limited, not monotonic

```rust
per-head:  0.22 card  /  0.18 device  /  0.05 ip
zero below fan 3
rises to fan ≈ 8, then decays
.min(0.45)
```

**This is the single best answer to "how do you not flag the coffee shop."** A monotonic
fan-in term says 400 users on one IP is 400× more suspicious than 4. It isn't. It is
*infrastructure*. Real collusion rings are small — 3 to 6 users — because they have to be
coordinated by people. So suspicion **rises and then falls**, and the peak sits where actual
rings live.

The dataset generator plants `InnocentKind::PublicWifi` with **25–60 users** specifically to
punish anyone who gets this wrong: "Larger than any ring by an order of magnitude, which is
exactly why a monotonic fan-in term makes this the top false positive."

### The corroboration bound — structure cannot manufacture evidence

```rust
pub const UNCORROBORATED_CEILING: f32 = 0.45;
pub const CORROBORATION_HORIZON: u8 = 3;
```

A node with no hard evidence within 3 hops **cannot exceed 0.45 confidence**, no matter how
suspicious its structure looks. Since every usable flag threshold is above 0.45 (enforced,
see §3.9), pure structural coincidence can never produce a flag.

And the squash is **asymptotic, not a clamp**:

```rust
UNCORROBORATED_CEILING * (1.0 - (-raw / 0.5).exp())
```

Why this matters, and it is a genuinely good interview answer: a hard clamp (`min(0.45)`)
destroys ordering. Every uncorroborated node above the ceiling becomes exactly 0.45, and now
you cannot rank them, cannot sweep a threshold over them, and cannot tell "structurally
odd" from "structurally catastrophic." The asymptotic squash **compresses without
flattening** — 0.6 and 0.9 both land below 0.45 but remain distinguishable.

Two more properties worth knowing:

- It is **deliberately not idempotent**. Applying it twice gives a different answer. That is
  fine *because* it is called from exactly one place — `normalize_outcome`.
- `normalize_outcome` is called by the **node**, not by the scorer. A backend therefore
  **cannot opt out of the bound.** If each scorer applied it, a new scorer could forget, and
  the guarantee would be a convention. Here it is a property.

## 3.5 Inference — `pool.rs`, and constraint 3

This is the module to walk through if you get "tell me about a hard technical decision."
The reasoning is three-way, and both rejected options are ones a competent person would pick.

```
//! `tokio::spawn` schedules a future onto the runtime's worker threads. A future
//! that blocks for two seconds inside `poll` does not yield — it *occupies* one of
//! those threads for two seconds... The graph appears to deadlock, and the cause is
//! invisible in a flamegraph because nothing is spinning.
//!
//! `tokio::task::spawn_blocking` is the usual answer, and it would work, but its
//! pool grows to 512 threads by default. Handing a CPU-bound model an unbounded
//! thread count is how you get a machine that thrashes rather than one that queues.
//!
//! [`BlockingPool::submit`] is synchronous and returns a `oneshot::Receiver`. The
//! awaiting tokio task is *parked on a channel*, not blocking a runtime thread, so
//! the executor stays free to run every other node while one waits. That is the
//! whole trick.
```
<sub>— `crates/scg-inference/src/pool.rs`</sub>

Three points to land:

1. **`tokio::spawn` is catastrophic and invisible.** N blocking calls on an N-thread runtime
   and the entire graph stops. No CPU spike, no spinning, nothing in a flamegraph. The
   symptom is "it got slow" and the cause is unfindable.
2. **`spawn_blocking` works but is wrong.** 512 threads of CPU-bound model inference is
   thrashing, not concurrency. For CPU-bound work you want roughly `n_cores` workers and a
   *queue*, not unbounded threads.
3. **The actual design:** synchronous `submit` → `oneshot::Receiver`. The awaiting task is
   parked on a channel, not occupying a thread. 2–4 `std::thread` workers, bounded queue.

### Shed, don't queue forever

```rust
match self.jobs.try_send(job) {
    Ok(()) => Ok(rx),
    Err(TrySendError::Full(_)) => {
        self.counters.shed.fetch_add(1, Ordering::Relaxed);
        Err(RuntimeError::Overloaded { queued: self.queue_depth })
    }
    Err(TrySendError::Closed(_)) => Err(RuntimeError::ShuttingDown),
}
```

And the honest accounting that goes with it — this is the kind of remark that demonstrates
you thought about measurement, not just mechanism:

> A non-zero `shed` is not an error, it is the load ceiling doing its job — but it does mean
> some nodes escalated for capacity reasons rather than evidential ones, which the eval
> report has to separate out or the precision figure is measuring the wrong thing.

### Two correctness details in the worker loop

```rust
let job = {
    let mut guard = match rx.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.blocking_recv()
};
```

**The scope braces are load-bearing.** The guard is released *before* the prediction runs.
Holding it across the model call would serialise the pool into a single worker — while
looking, in the code, exactly like a pool. That is a bug that shows up only as
"why is throughput flat in the worker count."

**`blocking_recv` panics if a tokio runtime context is present on the calling thread.** There
is none here: these are `std::thread` workers and tokio's context is thread-local. Which
means moving this loop to `tokio::spawn` would *both* reintroduce executor starvation *and*
turn that note into a live panic. The design and the API agree with each other.

And abandonment, because a node may have timed out or been pruned while queued:

```rust
if job.reply.is_closed() {
    counters.abandoned.fetch_add(1, Ordering::Relaxed);
    continue;
}
```

Checking this *before* spending 2 seconds of CPU is free. Not checking it is how a shedding
system spends all its capacity on answers nobody is listening for.

## 3.6 Parsing model output — `parse.rs`, where the no-panic rule is kept or broken

The stance, verbatim, because it is unusually well-defined for a thing most projects
hand-wave:

> **Wrappers are tolerated; schema drift is not.** A response using `score` where the prompt
> asked for `fraud_score` is not a wrapper problem — it is a model that did not follow the
> schema, and repairing that by guessing at aliases has no bottom (`score`, `risk`,
> `probability`, `rating`, …).

> **Out-of-range is escalated, not rescaled.** A `fraud_score` of `7.5` might be a 0–10
> scale, a percentage, or a typo. Dividing by ten would be inventing the answer, and it
> would invent it in the direction of a confident accusation.

> **`needs_review` is a valid model answer, not only a failure state.**

That middle one is the best single sentence in the codebase for an interview. "We do not
rescale, because we don't know which of three things it meant, and every guess biases toward
accusing someone."

The error string the user actually sees:

```
`fraud_score` is 7.5, outside 0.0..=1.0 — not rescaled, because whether that
means a 0-10 scale, a percentage, or a mistake is a guess
```

And the top-level function — note the last arm:

```rust
pub fn parse_outcome(raw: &str) -> InferenceOutcome {
    let text = raw.trim();
    if text.is_empty() { return InferenceOutcome::review("backend returned an empty completion"); }
    let candidates = json_candidates(text);
    if candidates.is_empty() { /* review, naming the first 100 chars */ }
    let mut first_reason: Option<String> = None;
    for candidate in &candidates {
        match parse_one(candidate) {
            Ok(outcome) => return outcome,
            Err(reason) => { if first_reason.is_none() { first_reason = Some(reason); } }
        }
    }
    match first_reason {
        Some(reason) => InferenceOutcome::review(reason),
        // Unreachable given `candidates` is non-empty, but expressed as a value
        // rather than as an `unwrap` so that staying unreachable is not load-bearing.
        None => InferenceOutcome::review("backend output could not be parsed"),
    }
}
```

> "so that staying unreachable is not load-bearing"

That comment is the whole philosophy in eight words. The branch *is* unreachable today. The
code does not depend on it staying that way.

Caps, all of which exist because the input is adversarial-by-accident: `MAX_RATIONALE = 400`,
`MAX_SIGNALS = 8`, `MAX_SIGNAL_LEN = 120`, `MAX_CANDIDATES = 8`, `MAX_SCANS = 64`. And
`json_candidates` does string- and escape-aware brace matching, because "brace matching has
to respect string literals or a rationale containing `}` truncates the object mid-way."

## 3.7 Audit — the explainability deliverable

```rust
pub struct AuditEntry {
    pub seq: u64,
    pub node: NodeId,
    pub timestamp: DateTime<Utc>,
    pub trigger: Event,
    pub neighbor_context: Vec<NeighborRef>,
    pub gate: GateRecord,
    pub inference: Option<InferenceRecord>,
    pub confidence_before: f32,
    pub confidence_after: f32,
    pub note: Option<String>,
}

pub struct GateRecord {
    pub local_pressure: f32,
    pub threshold: f32,
    pub opened: bool,
    pub reason: String,
}
```

Two design choices worth stating:

**`GateRecord` is logged even when the gate does *not* open.** "Why didn't you look at this
node" is as much an audit question as "why did you flag it" — and in a fraud review it is
often the more expensive one, because it is the question asked after a loss.

**`InferenceRecord` stores the `ScoringContext`, not the rendered prompt.** That keeps the
entry small while still making the decision reproducible: you can re-render the prompt from
the context, and you can also re-run a *different* backend against the identical context,
which is exactly what the dual-path benchmark needs.

512-entry ring buffer per node (`AUDIT_RETENTION`). And, stated in the module doc:
**deliberately not Merkle-hashed.** Tamper-evidence was scoped out; claiming it without
building it would be worse than not having it.

## 3.8 Metabolism — 37 lines, and a rejected idea

The whole module:

```rust
pub fn spawn_metabolism(registry: Arc<GraphRegistry>, cfg: Arc<EngineConfig>) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !cfg.metabolism.enabled { return; }
        let mut interval = tokio::time::interval(cfg.metabolism.tick);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;  // consume the immediate first tick
        loop {
            interval.tick().await;
            let delivered = registry.broadcast_to_all(|| Message::Event(Event::MetabolicTick));
            tracing::trace!(delivered, "metabolic sweep");
        }
    })
}
```

Confidence decays with a 120s half-life after a 20s grace period; below 0.05 and idle for
180s, a node that never peaked above 0.50 is pruned.

**The point to make: a false positive fades by itself.** Nobody has to remember to clear it.
That is a real operational property for about thirty lines of code.

**And the rejected idea, named in the module doc**, which is worth quoting because it shows
scope discipline:

```
//! An earlier design gave each node an energy budget it spent on reasoning and had
//! to earn back, which sounds appealing and has a failure mode nobody wants to debug
//! at a demo: starvation cascades, where a busy region of the graph runs out of
//! budget and stops detecting precisely when it matters most. Decay-and-prune buys
//! the thing that actually matters — a false positive fades instead of being
//! permanent — for about thirty lines.
```

`MissedTickBehavior::Skip` rather than the default burst: a catch-up burst would fire several
sweeps back to back, and while the decay maths is time-scaled and would survive it, the
in-flight counter would spike and confuse quiescence detection — which would corrupt the
eval harness.

## 3.9 Self-organisation — `epistemic.rs`

Every node has a 24-dimensional **structural fingerprint**: edge-type histogram, log-degree,
shared-infrastructure fraction, hard-signal count, four log fan-ins, log implicit count, log
age, mean edge weight, a constant bias term, L2-normalised.

**It deliberately excludes confidence.** Otherwise the index measures how suspicious nodes
are and then proposes edges between suspicious nodes — a feedback loop that manufactures its
own evidence. The fingerprint is *behavioural*, not evaluative.

Every 30s, nodes above 0.95 cosine similarity get an implicit-edge proposal — **pushed to
both endpoints**:

```rust
for (neighbor_id, sim) in neighbors {
    if sim < cfg.epistemic.similarity_threshold { break; }  // sorted desc
    let Some(neighbor_type) = registry.entity_type(&neighbor_id) else {
        index.remove(&neighbor_id); continue;
    };
    registry.send(&p.node_id, Message::Event(Event::ImplicitEdgeDetected {
        neighbor: neighbor_id.clone(), neighbor_type, similarity: sim }));
    registry.send(&neighbor_id, Message::Event(Event::ImplicitEdgeDetected {
        neighbor: p.node_id.clone(), neighbor_type: p.entity_type, similarity: sim }));
    proposed += 1;
}
```

> Both endpoints are told. The receiving node decides whether to accept (it may already be
> connected, or at its cap) — that decision belongs to the node, not to this loop.

The reorganiser **proposes**; it does not connect. It never writes node state. Even the
background sweep obeys the one rule.

Note also `Implicit` edges carry weight **0.35** — the same as a shared IP. A machine-inferred
edge is explicitly weaker evidence than an observed one, which is the correct epistemic
position and stops the self-organiser from bootstrapping confidence out of its own output.

## 3.10 Documents — chunking, placement, retrieval, reasoning

### The chunking ladder — `scg-ingest/src/chunk.rs`

Four levels, degrading one step at a time, and **every chunk records the weakest level it
reached**:

```rust
pub enum Boundary {
    Paragraph,  // a blank line — the author's own division
    Sentence,   // terminating punctuation, or a newline inside a paragraph
    Word,       // whitespace. Reached by a sentence longer than the target.
    Hard,       // a character boundary and nothing more.
}
```

Why report it rather than just do it:

> `Boundary::Hard` in an ingest report means the text was cut somewhere meaningless, and
> knowing that is the difference between "retrieval is poor on this document" and "retrieval
> is poor."

And the detail that shows the ladder was thought about rather than copied:

> The two descents have deliberately different triggers. A sentence longer than the *target*
> descends to words: words are a real unit, and a 700-character chunk against a
> 900-character target is seven times too big for no reason. A word only descends when it
> exceeds the *hard cap*: the level below a word is arbitrary characters, so cutting a
> 300-character URL into three pieces is worse than one oversized-but-intact unit.

Defaults: target 900 chars, overlap 150, min 120, cap 4,000 (`MAX_CHUNK_CHARS`).

Two termination proofs live in this file, both as comments on the code that provides them:

```rust
// The termination guarantee. A unit at exactly `target_chars` added to a buffer holding
// an overlap exceeds the target, so a flush condition of "the buffer is non-empty"
// would emit the overlap alone, re-seed it from itself, and never consume a unit.
// Requiring a unit in the buffer makes every iteration consume one.
let mut units_in_buf = 0usize;
```

```rust
// Half the target, at most: past that, each chunk is mostly a copy of the one
// before it, which inflates the corpus and makes every centroid an average of
// near-duplicates.
let overlap_chars = self.overlap_chars.min(target_chars / 2);
```

Config is **clamped rather than validated**, because it comes from a command-line flag and
"the failure modes are not slightly odd chunks" — an overlap ≥ target makes the chunker
re-emit the same text forever.

Sentence splitting handles two scripts, and the tests name the classic failures:

```rust
let unconditional = matches!(c, '。' | '！' | '？' | '\n');
let latin = matches!(c, '.' | '!' | '?' | '…');
```

Latin punctuation only ends a sentence when whitespace or end-of-text follows — otherwise
`127.0.0.1` is four sentences and `report.md` is two. CJK punctuation is unambiguous and
ends unconditionally, which matters *because* CJK text has no spaces for the
"followed-by-whitespace" rule to find. A bare newline ends a sentence too, because a bulleted
list has no blank lines and packing it into one run loses the only structure it had.

The property test that matters most: `every_word_of_the_input_survives_chunking`.

### Placement — `memory.rs`

Chunks are placed on the `Memory` node whose centroid they best match, above 0.72. Full
nodes (12 chunks) are **passed over rather than overflowed**:

> A node's centroid is the mean of its chunks; letting it grow without limit drifts that
> mean toward the average of everything it swallowed, which matches every query weakly and
> none of them well.

**Two disjoint vector spaces**, and conflating them is the trap:

| Space | Dim | Purpose |
| --- | --- | --- |
| Structural fingerprint | 24 | "Does this node *behave* like that node" |
| Content embedding | 256 (default) | "Does this text *mean* what that text means" |

> Both are similarity searches over vectors, and reusing one for the other is the obvious
> economy. It is also wrong in a way that is quiet rather than loud, which is worse.

Specifically: two memory nodes "are behaviourally identical — same type, same edge histogram,
same degree — so they score ~1.0 against each other no matter what they say."

**Determinism over `select!`:**

```rust
let mut drained = false;
while let Ok(d) = disclosures.try_recv() {
    apply_disclosure(&mut *index, &mut meta, &mut stats, &mut dim, d);
    drained = true;
}
if drained { continue; }
tokio::select! { biased; /* disclosures first, then requests */ }
```

> Under `select!` both branches are polled and one is chosen at random, which would make
> placement nondeterministic in exactly the case that matters: two chunks of the same
> document arriving back to back.

**`dim_mismatches` is counted, not absorbed**, and this is the single best illustration of
"failures must be loud":

> `cosine_similarity` returns 0.0 on a length mismatch, so absorbing it would look exactly
> like a corpus in which nothing resembles anything, and every chunk would silently spawn
> its own node.

Hence the operational rule: **a corpus belongs to its embedder.** Embed with `hash` and
query with `ollama` and you get a system that is confidently, silently useless. So the
mismatch count is surfaced in `memories` and `stats`.

### Reasoning — `reason.rs`, and why it is not `Scorer`

```rust
#[async_trait::async_trait]
pub trait Reasoner: Send + Sync + 'static {
    fn name(&self) -> String;
    async fn reason(&self, task: &ReasoningTask) -> ReasoningOutcome;
}
```

Two seams because there are two questions:

> Reusing `Scorer` for that would mean smuggling a question into `node_id` and reading an
> answer out of `rationale`, and the first consequence would be `normalize_outcome` applying
> the corroboration bound to a number that is not a fraud score.

That is a concrete, mechanical consequence — not "separation of concerns" as an aesthetic.

Same failure contract: returns `ReasoningOutcome`, not `Result`. Failure is
`NeedsHumanReview { reason }` — "never a panic, a `None` the caller has to interpret, or an
empty string that renders as a confident blank answer."

`MAX_FRAGMENTS = 6`, and the reason is empirical rather than arbitrary:

> a small model's useful context is much shorter than its nominal one: past roughly this much
> retrieved text a 3B model starts answering from the first fragment and ignoring the rest,
> which looks like retrieval working and is not.

Fragment ranking uses `total_cmp`, with a test explaining why:

```rust
ranked.sort_by(|a, b| match (a.relevance.is_nan(), b.relevance.is_nan()) {
    (true, true) => std::cmp::Ordering::Equal,
    (true, false) => std::cmp::Ordering::Greater,
    (false, true) => std::cmp::Ordering::Less,
    (false, false) => b.relevance.total_cmp(&a.relevance),
});
```

> `partial_cmp` with a fallback makes the comparator inconsistent, and `sort_by` with an
> inconsistent comparator is allowed to produce **any permutation**.

### `ExtractiveReasoner` — the no-model tier, built so it cannot be mistaken for a model

```rust
text.push_str("No model is configured, so this is the stored text that matched, \
               quoted verbatim and ranked — not a generated answer.\n");
```

`name()` is `extractive-no-model`, and that string lands next to every answer it produces.

> It does not paraphrase, it does not summarise, and it does not compose a sentence: it
> quotes. An extractive answer presented as a generated one would be the retrieval
> equivalent of a fabricated metric.

And there is a test asserting you cannot screenshot it and call it a model:

```rust
assert!(text.contains("No model is configured"), "{text}");
```

This is the honest-metrics constraint applied to the *document* half of the system, and it
is worth pointing at: the same rule that forbids fabricated precision forbids a no-model
answer that looks generated.

## 3.11 Agents — `agent.rs`, the largest file, 25 tests

The framing, which you should deliver before the mechanics:

> An agent is not a node, and that is load-bearing. An agent *is* a pull. It is allowed to
> exist because a person asked a question, and it is kept structurally incapable of becoming
> the orchestrator: **no node can create one**, and **an agent never writes to a node.**

**Bounded four ways**, because each bound catches a different runaway:

| Bound | Default | Catches |
| --- | --- | --- |
| `max_concurrent` | 2 | breadth — too many at once |
| `max_total` | 256 | total spend across the process lifetime |
| `max_depth` | 2 | recursion — agents spawning agents |
| `deadline` | 90s | wall-clock, when everything else is technically within limits |

Plus `max_inference_calls = 8` per agent tree.

### The concurrency bug that isn't there

```rust
fn reserve(&self) -> Option<u64> {
    if self.shutting_down.load(Ordering::SeqCst) { return None; }
    self.started.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        if (n as usize) < self.max_total { Some(n + 1) } else { None }
    }).ok().map(|_| self.seq.fetch_add(1, Ordering::SeqCst))
}
```

> `fetch_update` rather than `fetch_add` then compare: with `fetch_add`, two concurrent
> callers at the limit both increment and both see a number over it, and whichever of them
> "gives back" its increment has already let the other through.

This is a great answer to "tell me about a race condition you avoided," because the naive
version is *almost* right and fails only under contention — i.e., exactly when the limit
matters.

### The most important negative path in the system

```rust
if fragments.is_empty() {
    return AgentOutcome::review(format!(
        "nothing stored or in the graph matched {:?}; ingest a document covering it, \
         or name a node with `about`", clip_chars(&goal, 120)));
}
```

> Spending a model call here would be asking a model to answer from nothing, and a fluent
> answer built from nothing is the exact failure mode this system is meant not to have.

And it is **tested as a behaviour, not as a string**:

```rust
// nothing_retrieved_and_no_node_named_is_a_review_not_an_invented_answer
assert_eq!(scripted.calls, 0);
```

The assertion is that **zero model calls were made**. You cannot hallucinate if you never
asked.

### Fan-out that is actually fan-out

```rust
handles.push(tokio::spawn(start(ctx.clone(), child, Some(deadline))));
```

> `start` returns a lazy future, so collecting them and awaiting in turn would run the
> children strictly one after another — a fan-out in shape only.

And the permit is **not** held across the child await:

> A parent parked on its children while holding one of `max_concurrent` slots is a deadlock
> as soon as the number of waiting parents reaches the permit count.

Child spend is charged back to the parent:

```rust
for _ in 0..spent { let _ = scratch.claim_inference(max_calls); }
```

> or `max_inference_calls` bounds one agent while the tree it starts is unbounded.

### Two small things that prevent a class of bug

```rust
pub fn answer_text(&self) -> Option<&str>  // None for BOTH non-answer cases
```

> Named so that a caller writing `.unwrap_or_default()` on it produces an empty string rather
> than accidentally rendering a review's *reason* as though it were an answer.

And:

```rust
candidate.get(..SUBQ_MARKER.len())   // not candidate[..SUBQ_MARKER.len()]
```

> a line starting with a multi-byte character would panic on a byte range that lands inside
> it.

Model output is external input. Every slice of it is a potential panic, and the codebase
treats it that way consistently.

---

# Part IV — Measurement, which is the actual deliverable

A detector without a measurement apparatus is an opinion. This part is what turns the pitch
into a claim that can be falsified — and it is where most buildathon projects are weakest,
so it is where you have the most to gain.

## 4.1 The eval pipeline

```
  GenConfig { seed: 20260830, cohorts: 30, ... }
        │
        ▼
  ┌──────────────────────────────────────────────┐
  │ dataset.rs — synthetic, seeded, adversarial   │
  │  5 ring kinds × 3 innocent kinds × 30 cohorts │
  │  + background users with real chargebacks     │
  └───────────────────┬──────────────────────────┘
                      │  split on WHOLE COHORTS (20%)
        ┌─────────────┴─────────────┐
        ▼                           ▼
  ┌──────────────┐            ┌──────────────┐
  │ TuningSplit  │            │ HeldOutSplit │
  │ (newtype)    │            │ (newtype)    │
  └──────┬───────┘            └──────┬───────┘
         │                            │
         │  select_threshold(&TuningSplit, ...)
         │  ── held-out here DOES NOT COMPILE ──
         ▼                            │
     threshold τ ────────────────────▶│
                                      ▼
                         ┌──────────────────────────┐
                         │ harness.rs               │
                         │  1. structure → quiesce  │
                         │  2. evidence  → quiesce  │
                         │  3. snapshot             │
                         └────────────┬─────────────┘
                                      ▼
                         ┌──────────────────────────┐
                         │ metrics.rs               │
                         │  node-level P/R/F1        │
                         │  component-level (Jaccard)│
                         │  per-ring-kind recall     │
                         │  recall_all + addressable │
                         └────────────┬─────────────┘
                                      ▼
                                 report.rs
```

Run once with `rules`, once with a model, **identical dataset, identical harness**. That is
the section-7 benchmark, and it is apples-to-apples by construction rather than by promise —
because both scorers consume exactly the same `ScoringContext` struct.

## 4.2 The dataset is built to be *hard*, on purpose

This is the part to lead with when someone asks about synthetic data, because the obvious
criticism ("you generated data your detector can find") is the one the generator was
designed to defeat.

```rust
impl Default for GenConfig {
    fn default() -> Self {
        GenConfig {
            seed: 20260830, cohorts: 30,
            rings_per_cohort: 5, innocents_per_cohort: 3,
            background_users_per_cohort: 15,
            dark_ring_rate: 0.0,
            innocent_chargeback_rate: 0.35,
            background_chargeback_rate: 0.12,
            holdout_fraction: 0.20,
        }
    }
}
```

**Three adversarial choices, each defeating a specific cheat:**

1. **Innocent overlaps get chargebacks too** — 35% of them.
   > A family sharing one device and one card, where one member genuinely disputes a charge,
   > is structurally indistinguishable from a two-instrument collusion ring. If innocent
   > groups were always clean, the corroboration bound would clear every false positive for
   > free and the reported precision would be meaningless.

   This one is worth saying slowly. Without it, the headline safety mechanism
   (`UNCORROBORATED_CEILING`) would be doing all the work and the measurement would be
   circular.

2. **Ring sizes and innocent group sizes overlap deliberately.** Rings are 3–6 users;
   families are 3–5. There is **no size threshold that separates them.** Any detector that
   works by "groups bigger than N are bad" scores at chance.

3. **Two ring kinds are near-undetectable by construction and are planted anyway** —
   `NoSharedInfra` and `SharedIpOnly`. They drag recall down. They are still in the dataset,
   and recall is reported **per ring kind**, so the report says *what* was missed instead of
   averaging it into a single flattering number.

Each ring gets **exactly one chargeback**:

> That single piece of evidence is the entire input the detector gets: the task is to recover
> the *rest* of the ring from it.

`5 rings / 3 innocents` per cohort is not arbitrary — it matches the number of *kinds* of
each, so global round-robin gives every cohort exactly one of each. Consequence: **both
splits are guaranteed to cover every shape**, and a per-kind recall figure is never computed
over zero examples.

## 4.3 Leakage prevention, enforced by the compiler

```rust
pub fn select_threshold(split: &TuningSplit, outcome: &RunOutcome) -> ThresholdChoice
```

> The `TuningSplit` parameter is not decoration. It is the only split type this function
> accepts, so handing it held-out data **does not compile**. The hard constraint — no
> reported number was tuned on the data it was measured on — is therefore enforced by the
> type system rather than by remembering.

This is the single strongest thing in the eval crate and the answer to "how do I know you
didn't tune on the test set." The answer is not "I was careful." The answer is **"the
program that does that is not a valid Rust program."**

The split itself is on **whole cohorts**, never individual nodes:

> Splitting on individual nodes would put some members of a ring in tuning and the rest in
> held-out, and the threshold would then have been chosen while looking at part of every ring
> it is later evaluated on. That is leakage, and it is the specific mistake this function
> exists to avoid.

And the split uses an independent RNG stream — `self.config.seed ^ 0x5f1e_a71c` — "so
changing the split fraction does not perturb the graphs themselves." Otherwise every
experiment comparing 10% vs 20% holdout would also be comparing two different datasets.

## 4.4 The threshold floor is tied to the safety ceiling

```rust
pub fn sweep_start_pct() -> i32 { (UNCORROBORATED_CEILING * 100.0).floor() as i32 + 1 }
pub const SWEEP_END_PCT: i32 = 95;

pub fn validate_threshold(t: f32) -> anyhow::Result<f32> {
    if !t.is_finite() { anyhow::bail!("threshold must be a finite number, got {t}"); }
    if t <= UNCORROBORATED_CEILING {
        anyhow::bail!("threshold {t} is at or below UNCORROBORATED_CEILING ({UNCORROBORATED_CEILING}); \
             below the ceiling, a node with no hard evidence in range can be flagged, which \
             is the exact failure mode the ceiling exists to prevent");
    }
    if t >= 1.0 { anyhow::bail!("threshold {t} would flag nothing"); }
    Ok(t)
}
```

The sweep **cannot** explore below 0.45, because a threshold there would let a node with no
corroborating evidence be flagged — defeating the mechanism. Note that the floor is
*computed from* the constant rather than written as `0.46`: move the ceiling and the sweep
floor moves with it, automatically.

## 4.5 Metrics that refuse to flatter

**Undefined is not zero:**

```rust
pub fn precision(&self) -> Option<f64> {
    let d = self.tp + self.fp;
    (d > 0).then(|| self.tp as f64 / d as f64)
}
```

> `None` when nothing was flagged — undefined, not zero. Printing 0.0 for "flagged nothing"
> invites reading it as "was wrong about everything", which is a different and much worse
> claim.

**Both recalls, always:**

- `recall_all` — over every planted ring, including the undetectable ones.
- `recall_addressable` — over rings that share infrastructure at all.

Both are reported, never one instead of the other. Reporting only `recall_addressable` is
technically defensible and practically dishonest; reporting only `recall_all` hides where
the loss actually is.

**Component matching is greedy one-to-one:**

> without exclusivity, one large sprawling component could be credited with finding every
> ring it happened to touch.

`MATCH_JACCARD = 0.5`. A reported component counts as finding a ring only if their Jaccard
overlap is at least half.

**And the honest note about a latent bug:**

```rust
pub const MATCH_JACCARD: f64 = 0.5;
const MIN_COMPONENT: usize = 2;
```

> Applied at all three sites — matching, the component count, and the false-alarm list —
> because `component_precision` divides matches by reported components, and drawing those
> from different populations lets it exceed 1.0. Today that is unreachable for an arithmetic
> reason rather than a structural one: the smallest core the generator plants is 3 nodes…
> That is a coincidence between three constants that are free to move independently.

Volunteering this is a strong move. It says: I found a bug, I fixed it at all three call
sites, and I documented that the fix currently rests on a coincidence between constants that
nothing forces to stay aligned.

The test module's own doc:

> they are weighted toward the directions that *flatter* the detector.

Tests written to catch the errors that would make you look good, not the ones that would
make you look bad.

## 4.6 The harness: measuring a system that has stopped moving

```rust
const POLL: Duration = Duration::from_millis(5);
const STABLE_POLLS: usize = 6;

pub fn settled(&self) -> bool {
    self.structure.quiesce.settled && self.evidence.quiesce.settled
}
```

> Every metric derived from this run is conditional on it. A graph still reacting when it was
> snapshotted has confidences in mid-flight, and reporting precision over those would be
> reporting a race.

Two more load-bearing properties:

**Ingest goes through `Graph`, never around it.**
> If a number here were achievable only by privileged access, it would not be a number about
> the system.

**Structure lands before evidence, and the two phases are timed separately.** Which gives you
"how long to absorb the graph" and "how long to react to evidence" as distinct figures —
and the second is the one that matters for the latency claim.

And a subtle one:

```rust
if i % 256 == 0 { tokio::task::yield_now().await; }
```

> A device that crosses its fan-in threshold while its neighbours are still unconnected
> reasons about a different neighbourhood than one that crosses it later.

Without the yield, ingestion runs to completion before any node processes anything, and the
arrival-order semantics the whole design depends on would be an artifact of scheduling.

`EngineConfig::for_eval()` also disables agents during evaluation — **an agent is a pull**,
and it would contend for inference-pool slots, which would make latency figures measure
queueing rather than detection.

## 4.7 What the report will contain

When `cargo run --release -p scg-eval` runs, these are the numbers it produces:

| Figure | Note |
| --- | --- |
| Node-level precision / recall / F1 | `Option`, undefined when nothing flagged |
| Component-level precision / recall | Greedy 1:1, Jaccard ≥ 0.5 |
| `recall_all` and `recall_addressable` | Both, always |
| Per-ring-kind recall | 5 kinds, so `NoSharedInfra` misses are visible not averaged |
| Top false positives | Expect `PublicWifi` groups at the top |
| Structure-phase and evidence-phase latency | Separately |
| Inference calls, shed count, abandoned count | Shed count separated out of precision |
| `needs_review` count | Escalations, not failures |

Run it twice — `rules`, then `ollama:qwen2.5:3b-instruct` — and the delta is the honest answer
to "does the language model actually help." **It might not.** That result would still go in
the report.

## 4.8 The server, and why it holds no state

```rust
pub struct AppState {
    session: Arc<RwLock<Arc<Session>>>,
    scorer_builder: Box<dyn ScorerBuilder>,
    default_spec: String,
    config: Arc<EngineConfig>,
    generation: AtomicU64,
}
```

**Holds no node data.** Every read — `/api/graph`, `/api/node/{id}`, `/api/metrics` — is an
`Inspect` message through `Graph`. A REST handler reading node state directly would be
exactly the central-orchestrator pattern the project exists to reject, arriving through the
back door, and it would look completely reasonable in a code review.

`reset()` builds the new session **to completion**, swaps it under the write lock, *then*
stops the old engine. So the window where `/api/graph` could observe a half-built graph does
not exist.

Six scenarios: `ShardedRing`, `SharedTablet`, `CafeWifi`, `DarkRing`, `TwinRings`,
`MalformedInput`. The last pins its backend to `"malformed"` — **the graceful-failure demo is
a button on the dashboard**, not a story.

`DISPLAY_FLAG_LINE = 0.55` is a *rendering* choice and is named to make that unambiguous: it
decides what the UI colours red, not what the system believes.

---

# Part V — The Q&A bank

Grouped by what the interviewer is actually probing for. The **bolded lead sentence** of each
answer is the one to say first; the rest is depth if they pull on it.

## A. Premise and framing

### Q-A1. "In one sentence, what is this?"

**A graph-native fraud-ring detector where every entity is a live actor that reasons about
its own neighbourhood the moment the topology around it changes, instead of a database that
gets scanned on a schedule.**

### Q-A2. "Why not just use Neo4j and a cron job? Be specific."

**Because the cron job has to examine everything to find the thing that changed, and the
thing that changed already announced itself.**

Three costs, in order of how much they matter:

1. **Latency is bound to the schedule, not the evidence.** A ring that completes at 3:05 is
   found at 4:00 because that is when the job fires. Nothing about the ring caused that hour.
2. **Work is O(all nodes) to find O(changed nodes)** — often a 10⁵:1 ratio. And that cost
   sets the floor on scan frequency, which feeds straight back into point 1.
3. **Context gets reassembled.** The node already has its neighbourhood; a query rebuilds a
   flattened approximation of it. The loss is invisible because the model never sees what it
   didn't get.

And the honest boundary: **for a static historical dataset, a graph DB plus a scan is a
perfectly good answer and simpler than this.** The inversion pays off when edges arrive
continuously and detection latency matters. If they push on that, agree — it is a real
tradeoff, not a weakness in your understanding.

### Q-A3. "Isn't 'compute where the data is' just a slogan?"

**It's falsifiable here, and the falsifying condition is written into the code: no node may
read another node's state.**

If a node could read its neighbours, "local reasoning" would be marketing — the node would
be doing a query with extra steps. Because it can't, the fan-in signal *has* to be computed
at the device and pushed. The design is shaped by the constraint rather than decorated with
it. `CognitiveNode` is not publicly constructible and its fields are module-private, so
there is no API through which the claim can quietly become false.

### Q-A4. "What's the actual novel idea? Actors aren't new."

**The novelty isn't actors. It's the gating economics: a cheap local statistic decides when
to spend a language model call, and the model reasons over context that was never
reassembled.**

Actor-per-entity graphs exist. Graph fraud detection exists. The specific combination —
topology change as the trigger, a local arithmetic gate as the spend decision, provenance
tracked so structure can't manufacture evidence, and the model reasoning *at* the node —
is the thing. If someone says "this is just Akka plus an LLM," the answer is: the interesting
part is `local_pressure` deciding when to call the LLM at all, and `hard_evidence_hops`
making sure the call is about something real.

### Q-A5. "Why Rust?"

**Because the central design rule needed to be enforced by a compiler rather than by code
review.**

`CognitiveNode`'s fields being module-private is what makes "no node reads another node's
state" a property instead of a convention. In Python or Go I'd have the same design and no
way to prevent the shortcut. Secondary reasons: no GC pauses in a latency-sensitive cascade,
and `Send`/`Sync` catching the class of concurrency bug I'd otherwise be hand-checking across
24k lines.

Honest cost: **it is slower to write**, and this project never got compiled, which a garbage-
collected language would have made less painful to iterate on.

## B. Architecture

### Q-B1. "Walk me through what happens when a fourth user attaches to a device."

1. `Graph::ingest_edge` sends `EdgeAdded` to **both** endpoints. (`Graph` is the only legal
   pull, and it holds no node state.)
2. The `Device` node's handler updates its own edges and its `fan_in`. It is the aggregating
   side, so `fan_in.users` is meaningful *for it*.
3. It computes `local_pressure` — cheap, local, no model. Fan-in of 4 with
   `fan_in_suspicion` at ~0.18/head clears `diagnose_pressure_threshold` of 0.30.
4. The gate opens. A `GateRecord` is written **whether or not it opened**.
5. The node assembles a `ScoringContext` about *itself* — no join needed, it already has it —
   and calls `Scorer::score`. If that's a model backend, the call goes to the `BlockingPool`
   on `std::thread` workers and the node's tokio task parks on a `oneshot`.
6. The outcome goes through `normalize_outcome` — called by the **node**, so the
   corroboration bound cannot be skipped.
7. The node pushes `NeighborDisclosure` to its users: its belief, plus
   `hard_evidence_hops`.
8. Each user updates, min-reduces the hops, increments, and may gate itself — depth-capped
   at 4, epsilon 0.02.
9. Everything lands in the audit ring. `quiesce` returns when the in-flight counter is zero.

**Nothing polled. Nothing scanned. The cascade stopped by itself.**

### Q-B2. "Why unbounded mailboxes? That sounds like a memory leak."

**Two correctness properties, and the backpressure is moved to where the scarce resource
actually is.**

- Unbounded means **no send can block**, so no two-node deadlock. In a cascade where
  disclosures flow both ways along every edge, mutual-full is not a corner case.
- Unbounded means **`send` stays synchronous**, so a lock guard provably never spans an
  `.await`. That's the canonical async deadlock, removed by construction rather than review.

The real scarce resource is inference, not mailbox slots. So *that* is bounded, and it sheds
with a counter. Bounding mailboxes would add deadlock risk to protect memory that isn't the
constraint.

**If they push — "what if a node goes berserk?"** — then the bounds are `max_propagation_depth`
(4), `propagation_epsilon` (0.02), and `max_diagnoses_per_node` (64). The cascade is bounded
at the source rather than at the queue.

### Q-B3. "How do you know the graph has finished reacting?"

**An in-flight counter, incremented by the sender before enqueue and decremented by the
receiver after the handler returns.**

The order is the proof. A handler that sends three messages drives the count 1 → 4 before
dropping to 3, so it **can never bottom out mid-cascade**. Zero means no message is queued
and no handler is running. Reverse the order and there's a window where it reads zero while
work is pending — and the eval harness would silently measure a race.

`abandon_queued()` drains messages on exit paths, so a pruned node can't strand the counter
above zero and hang `quiesce` forever.

### Q-B4. "`Graph` pulls. Isn't that a violation of your own rule?"

**No, and the reason is structural rather than a matter of intent.**

`Graph` is the boundary between the outside and the graph. It holds no node state. And it is
**unreachable from inside a node's handler** — a node holds an `Arc<GraphRegistry>`, which
has no path back to `Graph`. So the pull is confined to the edge of the system by
construction.

The rule is "no node pulls," not "no code anywhere pulls." The latter would make the system
unobservable, which is not a virtue.

### Q-B5. "Agents use `Inspect`. Same question."

**Two nodes asking each other would deadlock; an agent is not a node.**

Each actor handles one message at a time. A blocking on B's reply while B blocks on A's is a
permanent stall — that's *why* nodes may not ask, not just a rule.

An agent holds no graph state, nothing propagates from it, it writes nothing back, and
**no node can create one**. Its mailbox lives in `AgentRegistry`, owned by the supervisor and
deliberately kept out of `GraphRegistry` — so there is no address a node could send to even
if it wanted one.

### Q-B6. "What happens if a node panics?"

**Worse than a crash — a silent partial outage**, which is exactly why the codebase treats
panics as the primary failure mode rather than an edge case.

The actor dies, and every message routed to it queues forever. There's no error, no log, no
spike. So: `EMBED_DIM` is *derived* from `EntityType::ALL` and `EdgeType::ALL` rather than
hardcoded, because the hardcoded version is an index-out-of-bounds waiting for the next
variant. `clip_chars` slices by character, because `&s[..400]` panics on an em-dash. Agent
sub-question parsing uses `.get(..n)` rather than `[..n]`. And `Scorer::score` returns
`InferenceOutcome` rather than `Result`, so there is no `?` to be tempted by and no `unwrap`
to forget.

## C. Detection quality — the questions that decide whether you get hired

### Q-C1. "How do you avoid flagging everyone on a coffee-shop wifi?"

**Three independent mechanisms, and I'd argue the second one is the interesting one.**

1. **Edge weights.** `UsedIp` is 0.35 against `UsedCard` at 1.00. A shared IP is nearly
   worthless as evidence — every café, office and carrier NAT produces thousands — and
   weighting it as if it mattered is the most common way graph detectors manufacture false
   positives.
2. **`fan_in_suspicion` is band-limited, not monotonic.** It's zero below fan 3, rises to
   about 8, then **decays**. 400 users on one IP is infrastructure, not a ring. Real rings are
   small because people have to coordinate them.
3. **The corroboration bound.** No hard evidence within 3 hops → confidence capped at 0.45,
   and every valid flag threshold is above 0.45 by compiler-enforced validation.

And the measurement closes the loop: the generator plants `PublicWifi` groups of **25–60
users** precisely to punish a monotonic fan-in term, and the report lists top false positives
so you can see whether it worked.

### Q-C2. "Couldn't a ring just avoid sharing anything?"

**Yes. Then I can't detect it, and I plant those cases in the dataset anyway and report the
miss.**

`NoSharedInfra` and `SharedIpOnly` are two of the five planted ring kinds. They're
near-undetectable by construction. They stay in, they drag recall down, and recall is
reported **per ring kind** so the failure is named rather than averaged away.

That's also why there are two recall figures — `recall_all` over everything, and
`recall_addressable` over rings that share infrastructure at all. Reporting only the second
would be technically defensible and practically dishonest.

**The real-world caveat**: a ring that shares nothing also loses the economics of sharing —
separate devices, separate cards, separate everything. That raises their cost, which is a
partial win, but I wouldn't claim it as detection.

### Q-C3. "What stops belief propagation from becoming a rumour mill?"

**`hard_evidence_hops`, and the asymmetry that makes it sound.**

Belief is just a number. A node receiving 0.8 from a neighbour cannot tell whether that traces
to a chargeback or to shared airport wifi. So every disclosure carries the hop distance to the
nearest real evidence: min-reduced over neighbours, incremented per hop, settling like a
distance-vector table.

The key property: **`Some(0)` can only originate at a node actually holding a hard signal.**
No amount of propagation among clean nodes manufactures one. Beyond 3 hops
(`CORROBORATION_HORIZON`), confidence is squashed under 0.45 — below every valid threshold.

### Q-C4. "Why an asymptotic squash rather than `min(0.45)`?"

**Because a hard clamp destroys ordering, and ordering is what a threshold sweep operates
on.**

```rust
UNCORROBORATED_CEILING * (1.0 - (-raw / 0.5).exp())
```

Under `min()`, every uncorroborated node above 0.45 becomes exactly 0.45. You can no longer
rank them, no longer sweep a threshold meaningfully over them, and no longer distinguish
"slightly odd" from "structurally alarming." The exponential **compresses without
flattening**: 0.6 and 0.9 both land under 0.45 and remain distinguishable.

Two properties I'd volunteer: it's deliberately **not idempotent** — which is safe only
because it's called from exactly one place — and that place is `normalize_outcome`, which the
**node** calls, not the scorer. So a backend **cannot opt out of the bound**. If each scorer
applied it, a new scorer could forget, and the guarantee would degrade into a convention.

### Q-C5. "Your thresholds look hand-tuned. Are they?"

**The gate constants are judgement. The flag threshold is swept on a tuning split and
validated.**

Split it honestly:

- Edge weights and `fan_in_suspicion` shape are **domain judgement**, chosen before any
  measurement and defensible line by line — that's the `UsedIp = 0.35` argument.
- The **flag threshold** is selected by sweeping the tuning split. `select_threshold` accepts
  only a `TuningSplit`, so tuning on held-out data does not compile.
- The sweep floor is **computed from** `UNCORROBORATED_CEILING`, not written as a literal, so
  it cannot drift out of alignment with the safety mechanism.

The honest gap: the gate constants haven't been sensitivity-tested, because nothing has been
run yet. That's the first experiment I'd want — sweep `fan_in_suspicion`'s peak location and
see how much recall moves.

### Q-C6. "What's your biggest source of false positives, before you've run it?"

**Large innocent shared-infrastructure groups — `PublicWifi` — and family groups that have a
genuine chargeback.**

The second is the nastier one and it's deliberate. 35% of innocent groups get a real
chargeback, which means they have hard evidence in range and the corroboration bound
**doesn't save them**. They're structurally near-identical to a two-instrument ring: 3–5
people, shared device, shared card, one dispute.

That's the case that has to be separated by *reasoning* rather than by a bound — which is
exactly the case the language model is there for, and exactly what the dual-path benchmark
measures. If the model doesn't beat the rules there, it isn't earning its cost.

## D. LLM integration — where most projects are sloppy

### Q-D1. "Why does the model call need its own thread pool? Isn't tokio enough?"

**Because `llama.cpp` prediction is a blocking CPU-bound call, and a blocking call on an
async executor doesn't slow it down — it stops it.**

Walk the three options, because both rejected ones are what a competent person would reach
for:

1. **`tokio::spawn`.** A future that blocks for two seconds inside `poll` doesn't yield; it
   *occupies* a runtime worker thread. N concurrent model calls on an N-thread runtime and
   the entire graph stops. The worst part: **invisible in a flamegraph**, because nothing is
   spinning. The symptom is "it got slow" with no cause.
2. **`tokio::task::spawn_blocking`.** Correct in shape, wrong in sizing — its pool grows to
   **512 threads** by default. Handing CPU-bound inference an unbounded thread count gives
   you a machine that thrashes instead of one that queues.
3. **What's actually there:** 2–4 `std::thread` workers, bounded queue. `submit` is
   **synchronous** and returns a `oneshot::Receiver`. The awaiting tokio task is *parked on a
   channel*, not holding a thread, so the executor stays free to run every other node.

That's the whole trick, and it's why the constraint is phrased as "inference never runs on
the async executor" rather than "be careful with blocking calls."

### Q-D2. "What happens when the model returns garbage?"

**It resolves to `NeedsHumanReview` with a reason. It cannot panic, and it cannot produce a
score.**

The type signature is what makes that enforceable rather than aspirational:

```rust
async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome   // not Result
```

There is no `Result`, so there is no `?` to reach for and no `unwrap` to forget. Failure is a
**domain outcome**, which means every caller must handle it — the compiler says so.

And it's **demonstrated, not asserted**: there's a shipped `malformed` backend whose every
response is unparseable, a dashboard scenario that selects it, and a test named
`the_malformed_fixture_never_produces_a_score`.

### Q-D3. "The model returns `fraud_score: 7.5`. What do you do?"

**Escalate to review. I don't rescale.**

> whether that means a 0-10 scale, a percentage, or a mistake is a guess

Dividing by ten would be inventing the answer — and inventing it **in the direction of a
confident accusation**, which is the worst available direction in a fraud system. The error
string says exactly that, so the operator sees the reasoning rather than a silently
normalised number.

Same policy on schema drift: a response using `score` where the prompt asked for
`fraud_score` is escalated, not repaired. Alias-guessing has no bottom — `score`, `risk`,
`probability`, `rating` — and each alias is a place where a future model's different meaning
gets silently accepted.

**Wrappers are tolerated** — markdown fences, prose around the JSON, multiple candidate
objects — because those are transport noise, not semantic drift. The line is: fix how it was
packaged, never guess what it meant.

### Q-D4. "Why small local models rather than GPT-4?"

**Cost per decision and data residency, and the architecture makes the cost question
concrete.**

If every gated node escalates, call volume scales with graph activity, not with user count.
At that volume a hosted frontier model is the dominant line item — and payments data going to
a third party is a compliance conversation, not a technical one.

But the honest version: **I don't know yet whether a 3B model is good enough.** That's what
the dual-path benchmark is for, and the specs support `rules`, local GGUF, any
OpenAI-compatible local server, and a remote HTTPS provider — all consuming the **identical**
`ScoringContext`, so the comparison is apples-to-apples by construction.

If the 3B model loses badly, that goes in the report. A benchmark I'd only publish if it won
isn't a benchmark.

### Q-D5. "How does the model get a local model server without a C++ toolchain?"

**A hand-written HTTP/1.1 client over `std::net::TcpStream`, and it's a runtime flag rather
than a cargo feature.**

The insight is a supply-chain one: `reqwest` with `rustls` looks pure-Rust, but rustls's
default crypto provider builds C and assembly, so it's *not* a zero-toolchain path. A local
model server on `http://127.0.0.1` needs **no TLS at all**. No TLS → no `ring`, no
`aws-lc-rs`, no `cc`, no CMake.

So that backend costs nothing to compile in and is therefore **not behind a feature flag** —
it's always present, and `--scorer` picks it at runtime. `llama` (in-process GGUF) and `api`
(remote HTTPS) are the only two flags in the whole workspace, both off by default, because
each drags in a toolchain requirement.

The related discipline: a spec naming a backend the binary wasn't built with is an **error**,
never a silent downgrade to the stub. "A run that quietly measured a stub and reported it as
a model is the worst outcome available here."

### Q-D6. "How do you stop one slow model call from stalling everything?"

**Four layers, and shedding is counted rather than hidden.**

1. The awaiting node is parked on a `oneshot`, not holding a runtime thread — every other
   node keeps running.
2. `inference_timeout` is 30s; a timeout is a `NeedsHumanReview`, not a hang.
3. The queue is bounded at `QUEUE_PER_WORKER = 4`; on full, `submit` returns
   `RuntimeError::Overloaded` immediately rather than queueing forever.
4. Abandoned jobs are dropped **before** prediction: `if job.reply.is_closed() { continue; }`.
   Checking that is free; not checking it means a shedding system spends its capacity on
   answers nobody is waiting for.

And the measurement discipline attached to it:

> A non-zero `shed` is not an error, it is the load ceiling doing its job — but it does mean
> some nodes escalated for capacity reasons rather than evidential ones, which the eval report
> has to separate out or the precision figure is measuring the wrong thing.

## E. Measurement and honesty

### Q-E1. "What's your precision and recall?"

**I don't have those numbers yet, and I've deliberately not put estimates where results
should go.**

The system is written and hand-verified but has never been compiled — I didn't have a
toolchain in the authoring environment. So the repository states **no** precision, recall,
latency, or cost figure anywhere, and says so explicitly in three files.

What I can walk you through is the apparatus: a seeded adversarial generator, a whole-cohort
split, a threshold sweep whose leakage prevention is **enforced by the type system**, and a
report format that separates `recall_all` from `recall_addressable` and breaks recall out per
ring kind. The first place a number should appear is that command's stdout.

**Then pivot to something they can evaluate:** "If it'd be useful, I can walk you through
exactly which numbers it produces and which ones I expect to be bad — I think
`NoSharedInfra` recall will be near zero, and I think large innocent groups will dominate the
false positives."

That answer is stronger than a fabricated 0.87. Anyone who has reviewed real ML work knows
which one is which.

### Q-E2. "How do I know you didn't tune on the test set?"

**The program that does that doesn't compile.**

```rust
pub fn select_threshold(split: &TuningSplit, outcome: &RunOutcome) -> ThresholdChoice
```

`TuningSplit` is a distinct newtype and the only type this function accepts. Passing
held-out data is a type error, not a review finding.

And the split is on **whole cohorts**, never individual nodes — splitting per-node would put
part of a ring in tuning and the rest in held-out, so the threshold would have been chosen
while looking at part of every ring it's later scored on. The split also uses an independent
RNG stream (`seed ^ 0x5f1e_a71c`) so changing the holdout fraction doesn't perturb the graphs
themselves.

### Q-E3. "Synthetic data is easy mode. Why should I believe any of this?"

**Because the generator is built to defeat the detector, and I can name the three specific
cheats it closes.**

1. **Innocent groups get chargebacks too** — 35%. So they have hard evidence in range and the
   corroboration bound doesn't rescue them. Without this, the bound would clear every false
   positive for free and the precision figure would be circular.
2. **Ring and innocent group sizes overlap deliberately** — rings 3–6, families 3–5. There is
   no size threshold that separates them. "Groups bigger than N" scores at chance.
3. **Undetectable rings are planted anyway** and reported per kind, so the miss is visible
   rather than averaged away.

Plus: each ring gets **exactly one** chargeback. The task is to recover the rest of the
structure from a single piece of evidence, which is the actual real-world shape.

**The honest limitation**, which I'd volunteer: synthetic data encodes my assumptions about
what rings look like. If real rings differ structurally, my numbers transfer poorly. The
mitigation is that the generator is seeded and the config is explicit, so anyone can change
the assumptions and re-run — but it's not a substitute for real labelled data, and I wouldn't
present it as one.

### Q-E4. "Why report two recall numbers? Isn't that hedging?"

**The opposite — one number would be the hedge.**

`recall_addressable` (over rings that share infrastructure) is the fair measure of the
detection logic. `recall_all` (over everything planted, including the impossible ones) is the
fair measure of the *product*. Reporting only the first is technically defensible and
practically misleading; reporting only the second hides where the loss is.

Both, always. Plus per-ring-kind breakdown so "we miss `NoSharedInfra` almost entirely" is a
visible fact rather than a dilution.

### Q-E5. "Tell me about a bug you found in your own evaluation code."

**`component_precision` could exceed 1.0.**

It divides matched components by reported components. Those two populations were being drawn
with different minimum-size filters, so the numerator could count things the denominator
didn't. A precision above 1.0 is the kind of bug that makes every other number suspect.

Fixed with a named `MIN_COMPONENT = 2` applied at **all three** sites — matching, the
component count, and the false-alarm list.

And the part I'd volunteer without being asked: **the fix currently rests on a coincidence.**
It's unreachable today for an arithmetic reason — the smallest core the generator plants is 3
nodes — not a structural one. Three constants have to stay aligned and nothing forces them
to. That's documented in the code, and there's no test asserting `add_ring` keeps its minimum
at 3, which is the test I'd write first.

### Q-E6. "What's `settled` and why does it gate every metric?"

**It's the assertion that the graph had stopped reacting when I snapshotted it. Without it
I'd be reporting a race.**

```rust
pub fn settled(&self) -> bool {
    self.structure.quiesce.settled && self.evidence.quiesce.settled
}
```

A graph still propagating has confidences in flight. Precision computed over those is a
measurement of scheduler timing, not of detection. Quiescence is sound because of the
in-flight counter's increment-before-enqueue ordering (see [Q-B3](#q-b3-how-do-you-know-the-graph-has-finished-reacting)).

Structure and evidence phases are also **quiesced and timed separately**, which gives "how
long to absorb the graph" and "how long to react to evidence" as distinct figures. The second
is the one the latency claim rests on.

## F. Explainability and operations

### Q-F1. "A node is flagged. Convince me the decision is auditable."

**`node dev-9 audit` returns the entry, and it includes the case where the gate didn't
open.**

```rust
pub struct AuditEntry {
    pub seq: u64, pub node: NodeId, pub timestamp: DateTime<Utc>,
    pub trigger: Event,                      // what woke it
    pub neighbor_context: Vec<NeighborRef>,  // what it could see
    pub gate: GateRecord,                    // pressure, threshold, opened, why
    pub inference: Option<InferenceRecord>,  // backend, latency, outcome, context
    pub confidence_before: f32,
    pub confidence_after: f32,
    pub note: Option<String>,
}
```

Two choices worth defending:

**The gate is logged even when it doesn't open.** "Why didn't you look at this node" is an
audit question too, and in fraud review it's the more expensive one, because it's the
question asked after a loss.

**`InferenceRecord` stores the `ScoringContext`, not the rendered prompt.** Smaller, and
still reproducible — you can re-render the prompt, and you can re-run a *different* backend
against the identical context, which is precisely what the dual-path benchmark needs.

**What it isn't:** not Merkle-hashed, not tamper-evident, 512 entries per node ring buffer.
Tamper-evidence was scoped out, and claiming it without building it would be worse than not
having it.

### Q-F2. "Show me a graceful failure."

**It's a button on the dashboard, not a story.**

The `MalformedInput` scenario pins the backend to `malformed`, which returns unparseable
output for every call. The graph keeps running; affected nodes resolve to
`NeedsHumanReview` with a reason naming what came back; no node panics; no score is
produced. The test `the_malformed_fixture_never_produces_a_score` asserts the demo actually
degrades.

The general principle: every failure has **one** named destination. Empty completion,
unparseable JSON, schema drift, out-of-range score, timeout, pool overload, nothing
retrieved — all of them land in `NeedsHumanReview { reason }`. The reason distinguishes them,
because "you haven't ingested anything about this" and "the model server is down" have
different fixes.

### Q-F3. "What happens to a false positive over time?"

**It fades on its own. Nobody has to remember to clear it.**

Metabolism: 120s half-life after a 20s grace period; below 0.05 confidence and idle for 180s,
a node that never peaked above 0.50 is pruned. About thirty lines.

The `prune_requires_peak` condition is the careful bit — a node that *was* genuinely
suspicious doesn't get quietly deleted just because it went quiet.

**And the idea I rejected**, which I think is the more interesting half of the answer: an
earlier design gave each node an energy budget it spent on reasoning and had to earn back.
It has a failure mode nobody wants to debug live — **starvation cascades**, where a busy
region of the graph runs out of budget and stops detecting precisely when it matters most.
Decay-and-prune buys the thing that actually matters for a fraction of the complexity.

### Q-F4. "How would you deploy this?"

**Honestly: I wouldn't, not as it stands, and the gaps are specific.**

Single process, in memory. Process death is data loss — an accepted, stated tradeoff for a
buildathon, not for production. Missing: persistence, distribution, and any story for
rebuilding state after a restart.

What I'd do first, in order:

1. **Run it.** Nothing has been compiled. Everything below is speculation until that happens.
2. **A write-ahead log of ingested edges**, so a restart replays rather than loses. Actor
   state is derived from edges, so the edge log is the only thing that genuinely needs to be
   durable.
3. **Shard by entity id.** The actor model is already the hard part of distribution — nodes
   only talk by message, so the mailbox directory becomes a routing table rather than a
   rewrite. `hard_evidence_hops` already tolerates asynchronous convergence, which is the
   property that makes cross-shard propagation viable.
4. **Real labelled data.** Everything above is worthless if the synthetic structure doesn't
   match reality.

## G. Documents, memory, and agents

### Q-G1. "Why are documents in the same graph? Isn't this two systems bolted together?"

**They're one system because the retrieval obeys the same locality rule, and that isn't
cosmetic — it changes the data structure.**

The corpus is **never copied into a central index**. `MemoryIndex` holds only centroids and
node ids. A query is scored **by each memory node against its own chunks**, and the node
returns its best few. That's the same push/ask discipline, applied to text.

The product reason: a risk manager that can't read the chargeback policy is half a product.
An analyst asking "what's our policy on X" and "why is this device flagged" is one person
with one question, and the audit trail and the citations come out of the same substrate.

### Q-G2. "You have two vector spaces. Why not one?"

**Because they answer different questions, and merging them fails quietly rather than
loudly — which is worse.**

| Space | Dim | Question |
| --- | --- | --- |
| Structural fingerprint | 24 | "Does this node *behave* like that node?" |
| Content embedding | 256 | "Does this text *mean* what that text means?" |

The concrete failure: two memory nodes are **behaviourally identical** — same type, same edge
histogram, same degree — so they score ~1.0 structurally no matter what text they hold. Use
one space for both and every memory node looks like every other one, and you'd never see an
error; you'd just see mediocre retrieval.

Related, and the same shape of bug: the structural fingerprint **excludes confidence**. If it
included it, the index would measure how suspicious nodes are and then propose edges between
suspicious nodes — a feedback loop that manufactures its own evidence.

### Q-G3. "Walk me through ingestion."

**Chunk → embed → place → disclose, and the chunker reports how badly it had to degrade.**

The ladder: paragraph → sentence → word → hard character cut. Every chunk records the
**weakest** boundary it reached, because `Boundary::Hard` in a report is the difference
between "retrieval is poor on this document" and "retrieval is poor."

The two descents have deliberately different triggers, which is the detail that shows it was
designed rather than copied: a sentence over the *target* descends to words (a 700-char chunk
against a 900 target is 7× too big for no reason), but a word only descends when it exceeds
the *hard cap* (cutting a 300-char URL into three pieces is worse than one intact oversized
unit).

Then: 900-char target, 150 overlap snapped forward to a word boundary, short tails merged
back unless the merge would breach the cap — because silently clipping text is worse than a
small chunk.

Placement is by centroid similarity above 0.72, max 12 chunks per node. Full nodes are
**passed over rather than overflowed**: a centroid is the mean of its chunks, so unbounded
growth drifts it toward the average of everything it swallowed, matching every query weakly
and none well.

### Q-G4. "What does the system do when asked something it has no information about?"

**It refuses, and it spends zero model calls doing so.**

```rust
if fragments.is_empty() {
    return AgentOutcome::review(format!(
        "nothing stored or in the graph matched {:?}; ingest a document covering it, \
         or name a node with `about`", clip_chars(&goal, 120)));
}
```

> Spending a model call here would be asking a model to answer from nothing, and a fluent
> answer built from nothing is the exact failure mode this system is meant not to have.

And the test asserts the **behaviour**, not the message:

```rust
assert_eq!(scripted.calls, 0);
```

You cannot hallucinate if you never asked.

### Q-G5. "Your agents spawn agents. What stops that exploding?"

**Four independent bounds, because each one catches a different runaway.**

| Bound | Default | Catches |
| --- | --- | --- |
| `max_concurrent` | 2 | breadth |
| `max_total` | 256 | lifetime spend |
| `max_depth` | 2 | recursion |
| `deadline` | 90s | wall-clock, when everything else is technically in-limits |

Plus `max_inference_calls = 8`, and **child spend is charged back to the parent** — otherwise
the bound covers one agent while the tree it starts is unbounded.

Two implementation details I'd offer if they want depth:

**`fetch_update`, not `fetch_add`-then-compare.** With `fetch_add`, two concurrent callers at
the limit both increment, both see an over-limit number, and whichever "gives back" its
increment has already let the other through. The naive version is *almost* right and fails
only under contention — which is when the limit matters.

**The permit isn't held across the child await.** A parent parked on its children while
holding one of `max_concurrent` slots deadlocks as soon as the number of waiting parents
reaches the permit count.

### Q-G6. "With no model configured, what does `ask` actually do?"

**It quotes. And it's built so you cannot screenshot it and call it a model.**

`ExtractiveReasoner` returns the ranked, attributed stored text, and its `name()` is
`extractive-no-model`, which lands next to every answer. The answer text itself begins:

```
No model is configured, so this is the stored text that matched, quoted verbatim
and ranked — not a generated answer.
```

There's a test asserting that sentence is present.

> An extractive answer presented as a generated one would be the retrieval equivalent of a
> fabricated metric.

That's the honest-metrics constraint applied to the document half of the system. Everything
except the final synthesis step — chunking, embedding, placement, retrieval, agent spawn,
audit — is **real** at that tier, which matters because it's the tier anyone gets on a fresh
clone.

## H. The hard ones

### Q-H1. "This seems over-engineered for a hackathon. Convince me it isn't."

**Fair challenge. Let me separate what's load-bearing from what I'd cut.**

Load-bearing, because the thesis is false without it:
- The locality rule and its enforcement — without it, this is a scan wearing a costume.
- The inference pool being off the executor — without it, the system deadlocks under load.
- The corroboration bound — without it, structure manufactures evidence.
- The eval apparatus — without it, none of the above is a claim.

What I'd cut under time pressure: the self-organising epistemic layer (30s sweep, structural
fingerprints) is the most speculative part and contributes least to the core detection claim.
The agent recursion could be depth-1. The six dashboard scenarios could be two.

What I got wrong on effort allocation: I wrote 24,000 lines and compiled **zero** of them.
That's the real over-engineering, and it's a sequencing mistake rather than a scope one — I
should have had step 1 building and tested before writing step 6.

### Q-H2. "You never compiled it. Isn't that disqualifying?"

**It's the main weakness, and I'd rather state it than have it found.**

The environment I was authoring in didn't have a working toolchain. Rather than fake results,
I did three things: wrote the honest caveat into `README.md`, `BUILD.md`, and
`docs/implementation-status.md`; stated **no** performance number anywhere in the repo; and
wrote `BUILD.md` to make the first build as productive as possible —
`cargo check -p scg-server --all-targets` first, because `check` doesn't link (so on Windows
without MSVC you get real type errors rather than one message about `link.exe`), and
`--all-targets` because all ~308 tests live in `#[cfg(test)]` modules that a plain `check`
doesn't compile at all.

My expectation for the first build: trait-bound and borrow errors, which are exactly what
hand-checking is worst at. I don't expect the design to be wrong; I expect the code to be.

**What I'd say next:** "If you want, the most useful thing would be to run
`cargo check --workspace --all-targets` and walk through the first error block together — I'd
rather debug it live than claim it works."

That reframes the weakness as a thing you can do in the room.

### Q-H3. "Your language model is the slowest part. Why not just use a GNN?"

**A GNN would probably be faster and might be more accurate. It also can't produce the
artifact this system is for.**

Three reasons I went this way, and the first is the real one:

1. **The output is an explanation, not just a score.** `InferenceRecord` carries a rationale
   and named signals. A fraud analyst has to act on it and sometimes defend it to a regulator
   or a customer. A GNN embedding-space score isn't that, and post-hoc attribution over a GNN
   is an approximation of a reason rather than a reason.
2. **No labelled training data.** A GNN needs a labelled ring corpus. I have one confirmed
   chargeback per ring and a synthetic generator — training on my own generator's assumptions
   would produce a model that learns the generator.
3. **Cold start.** Rules plus a language model work on day one. A GNN works after you have
   enough labels to train it, and the period before that is exactly when you need something.

**The honest concession**: at steady state with real labels, a GNN for scoring plus a language
model only for explaining the top-k would likely beat this on both cost and accuracy. That's
a reasonable evolution of the design, not a refutation of it.

### Q-H4. "What's the weakest part of the design?"

**Three, in order.**

1. **Nothing has been measured.** Every claim is a design claim.
2. **`local_pressure`'s constants are unjustified by data.** They're informed judgement —
   defensible line by line, but the weights and the `fan_in_suspicion` band position have not
   been sensitivity-tested. The first experiment I'd run is sweeping the peak location and
   seeing how much recall moves.
3. **Cross-shard propagation is asserted, not demonstrated.** I claim the actor model makes
   distribution tractable because nodes only talk by message. That's true of the *interface*.
   It says nothing about convergence time or message volume across a real network, and
   `hard_evidence_hops` settling like a distance-vector table also means it can **count to
   infinity** in the same conditions a distance-vector protocol does — which I haven't
   analysed.

The fourth, if they want it: `MIN_COMPONENT`'s correctness rests on a coincidence between
three constants nothing forces to stay aligned.

### Q-H5. "If I gave you two more weeks, what would you do?"

**Week one: compile it, run it, and delete whatever the numbers say doesn't earn its
place.**

Days 1–2 — `cargo check --workspace --all-targets`, fix the error cascade, get all ~308 tests
green. Days 3–4 — run `scg-eval` with `rules` and get the first real numbers, fill in the
README's `## Status` section and remove every "written, not done." Day 5 — run it again with
`ollama:qwen2.5:3b-instruct` and produce the honest comparison, **including if the model
loses**.

Week two, in priority order: sensitivity-test the gate constants; write the `add_ring`
minimum-size test that `MIN_COMPONENT` depends on; typecheck the frontend, which has never
had `npm install` run against it; then either a WAL for edges or cross-shard routing,
depending on which the numbers say matters.

What I would **not** do: add features. The system has more surface area than evidence right
now, and the correct next move is to convert surface area into measurements.

### Q-H6. "Explain the thing you're least confident about."

**The self-organising epistemic layer.**

Every 30s it embeds nodes structurally, finds pairs above 0.95 cosine, and proposes implicit
edges to both endpoints. I believe the safeguards are right — confidence is excluded from the
fingerprint so it can't feed back on itself; implicit edges carry weight 0.35, the same as a
shared IP, so machine-inferred structure is explicitly weaker evidence than observed
structure; the reorganiser proposes and the node decides.

What I can't tell you is whether it **finds anything useful**. It might propose edges that
add recall on sharded rings. It might propose noise at 0.95 similarity that costs precision.
Nothing has measured it, and the honest experiment is to run the eval with
`epistemic.enabled` true and false and diff the two reports. That's a half-day of work I
haven't done, and if it costs precision it should be deleted rather than defended.

## I. Scale and systems

### Q-I1. "How does this scale past one machine?"

**The interface is already right; the convergence behaviour is unproven.**

What's genuinely in place: nodes interact only by message, so the mailbox directory becomes a
routing table rather than a rewrite. `hard_evidence_hops` tolerates asynchronous convergence.
The cascade is depth- and epsilon-bounded, so cross-shard traffic is bounded too.

What I haven't done: sharding, a network transport, or any convergence analysis. And the
specific thing I'd want to check first — a distance-vector-shaped algorithm can **count to
infinity** under partition. `CORROBORATION_HORIZON = 3` bounds the damage, but I haven't
proven it eliminates it.

So the answer is: the design doesn't *preclude* distribution, which is a much weaker claim
than "it scales," and I'd rather make the weak claim accurately.

### Q-I2. "Brute-force cosine search? Really?"

**Yes, and it's a position rather than a gap.**

> An ANN structure buys sublinear search at the cost of recall, and nothing here is
> search-bound.

The vector search runs on a 30s background sweep over a graph that fits in one process's
memory. The hot path is message passing and inference, and inference is ~10⁶× more expensive
per call. Adding an HNSW dependency would buy nothing measurable.

> Adding a dependency that no measured result depends on would make the system look bigger
> without making it better.

If the sweep ever shows up in a profile, HNSW is a contained change behind the existing
`VectorIndex` trait. But adding it *now* would be optimising a thing I've never measured —
which is the same error as reporting a metric I've never computed.

### Q-I3. "What's your throughput?"

**Unmeasured. Here's what bounds it and where I'd expect it to break.**

Message passing is unbounded-channel `mpsc` — cheap, and not the bottleneck. Inference is
2–4 workers with 4 queued each, which is a hard ceiling of ~8–24 in-flight escalations; past
that, `submit` sheds and returns `Overloaded`.

So throughput is **gate-rate bound**: the question is what fraction of ingested edges open a
gate. If it's 1%, inference keeps up easily. If it's 30%, shedding dominates and the
precision figure gets contaminated by capacity-driven escalations — which is exactly why the
report separates the shed count out.

The `--release` profile matters for any figure here: the metabolic sweep and the vector scan
are hot loops, and a debug build is roughly 20× slower, which would distort every latency
number in the report.

### Q-I4. "Why does the eval config disable agents?"

**Because an agent is a pull, and it would contend for inference-pool slots.**

```rust
EngineConfig::for_eval()  // metabolism tick 3600s, epistemic 250ms, agents disabled
```

If agents ran during evaluation, some of the inference latency I'm measuring would be agent
queries competing with node escalations — I'd be measuring queueing rather than detection.

Same reasoning for the other two: metabolism is pushed to an hour so decay doesn't move
confidences mid-measurement, and the epistemic interval is dropped to 250ms so
self-organisation actually converges within a short eval run instead of firing twice.

Each of those is the *opposite* of the production default, and the reason is the same in all
three cases: the eval measures the detector, so everything that isn't the detector is either
stilled or accelerated to completion.

## J. Process and reflection

### Q-J1. "What would you do differently?"

**Compile continuously. That's the whole answer and everything else is downstream of it.**

I wrote all eight build steps before running any of them. The plan I was working from
explicitly ordered step 1 (actor graph, no LLM) before step 2 (eval) before step 3 (models) —
and the reason for that order is that each step's deliverable *validates* the previous one.
I preserved the order on paper and broke it in practice, because I kept writing when I should
have stopped and got a toolchain working.

The concrete cost: ~24,000 lines whose trait bounds and borrows have never been checked, and
two steps marked "written, not done" because their deliverable is a **measurement** rather
than code — which is exactly the distinction I'd have been forced to respect if I'd been
running things.

### Q-J2. "How did you decide what *not* to build?"

**By asking whether a measured result would depend on it.**

Things I cut and why:

- **Merkle-hashed audit chain** — tamper-evidence is a real requirement in some deployments
  and I'd be claiming it rather than building it. The module doc says "deliberately *not*
  Merkle-hashed" so nobody mistakes the omission for an oversight.
- **Energy/ATP token economy** — appealing, and it has a failure mode nobody wants to debug
  live: starvation cascades, where a busy region stops detecting precisely when it matters.
  Decay-and-prune gets the property that matters in ~30 lines.
- **HNSW** — no measured result depends on it (see [Q-I2](#q-i2-brute-force-cosine-search-really)).
- **Distribution, Raft, WAL** — single process, in memory, process death is data loss. Stated
  as an accepted tradeoff rather than a gap.
- **3D graph visualisation** — pure demo surface.

The general rule: a dependency or a subsystem that no number depends on makes the system look
bigger without making it better.

### Q-J3. "Track 02 is defence-only. How did you respect that?"

**Nothing in the system can execute an attack, and I deliberately didn't build the thing that
would have been tempting.**

The obvious "for realism" addition is an attack simulator. I didn't build one. The generator
produces **labelled synthetic data for the eval harness** and nothing else — it doesn't
interact with a live system, doesn't probe anything, and has no execution path.

Every capability in the system is detect-or-score: ingest edges, compute local pressure,
escalate to a model, propagate bounded belief, write audit entries, answer questions from
ingested documents. There's no action surface at all — no blocking, no freezing, no outbound
calls except to a model endpoint you configure.

### Q-J4. "What did you learn?"

**That the interesting constraints are the ones that cost you something.**

The locality rule cost me global views. That's not a tidiness tax — it's why a `User` can't
see its own device's fan-in, which forced the entire push-based disclosure design, which
forced provenance tracking, which is what stops belief laundering. A rule that had cost
nothing would have changed nothing.

Same shape elsewhere: `Scorer::score` returning `InferenceOutcome` instead of `Result` cost
me the `?` operator everywhere, and bought a no-panic guarantee the compiler enforces.
`select_threshold` taking only a `TuningSplit` cost me flexibility in the eval harness, and
bought leakage prevention that doesn't depend on my memory.

The meta-lesson, learned the expensive way: **a measurement is a deliverable, and code that
produces a measurement is not the same as the measurement.** Steps 2 and 3 are marked "written,
not done" for exactly that reason, and I'd rather carry that label than blur it.

---

# Part VI — Cheat sheets

## 6.1 Every constant that might come up

**Detection**

| Constant | Value | Meaning |
| --- | --- | --- |
| `contagion_threshold` | 0.55 | Belief above which contagion propagates |
| `max_propagation_depth` | 4 | Cascade depth cap |
| `propagation_epsilon` | 0.02 | Below this delta, stop propagating |
| `diagnose_pressure_threshold` | 0.30 | Gate — `local_pressure` above this escalates |
| `belief_blend_alpha` | 0.65 | New vs. prior belief weighting |
| `hard_signal_floor` | 0.70 | Confidence floor from a hard signal |
| `max_diagnoses_per_node` | 64 | Per-node inference budget (resets on hard signal; `gate_capped` persists) |
| `inference_timeout` | 30s | → `NeedsHumanReview` |
| `UNCORROBORATED_CEILING` | 0.45 | Cap without hard evidence in range |
| `CORROBORATION_HORIZON` | 3 | Hops within which evidence counts |

**Edge weights** — `UsedCard` 1.00 · `UsedDevice` 0.90 · `Initiated` 0.60 · `Involved` 0.50 ·
`UsedIp` 0.35 · `Implicit` 0.35 · `Related` 0.00

**`local_pressure`** — +1.0/hard signal · +1.2×contagion · +2.0×fan · +0.12/implicit link ·
+0.15 if already suspected · cap 4.0

**`fan_in_suspicion`** — 0.0 below fan 3 · per-head 0.22 card / 0.18 device / 0.05 ip · peaks
≈ fan 8 then decays · `.min(0.45)`

**Background loops**

| | Value |
| --- | --- |
| Metabolism tick / half-life / grace | 5s / 120s / 20s |
| Prune floor / idle / requires-peak | 0.05 / 180s / 0.50 |
| Epistemic interval / similarity / k | 30s / 0.95 / 5 |
| Max implicit edges per node | 4 |

**Inference** — `DEFAULT_WORKERS` 2 · `QUEUE_PER_WORKER` 4 · `MAX_WORKERS` 8

**Memory & documents** — placement 0.72 · max 12 chunks/node · related 0.55 ·
retrieve 4 nodes × 3 chunks · `MAX_CHUNK_CHARS` 4,000 · chunk target 900 / overlap 150 /
min 120 · `MAX_FRAGMENTS` 6 · `MAX_FRAGMENT_CHARS` 900

**Agents** — concurrent 2 · total 256 · depth 2 · children 3 · deadline 90s ·
inference calls 8

**Eval** — seed 20260830 · 30 cohorts · 5 rings + 3 innocents + 15 background per cohort ·
innocent chargeback 35% · background 12% · holdout 20% · `MATCH_JACCARD` 0.5 ·
`MIN_COMPONENT` 2 · sweep floor 46% → 95%

**Embeddings** — structural `EMBED_DIM` 24 · content `DEFAULT_EMBED_DIM` 256

**Other** — `AUDIT_RETENTION` 512 · `CONTEXT_NEIGHBORS` 8 · `OBSERVER_CAPACITY` 16,384 ·
`MAX_GRAPH_NODES` 1,500 · `DISPLAY_FLAG_LINE` 0.55

## 6.2 Glossary — use these words, not metaphors

| Term | Meaning |
| --- | --- |
| **CognitiveNode** | One entity as a live task owning its own state. Not publicly constructible. |
| **Mailbox** | `mpsc::UnboundedSender<Message>`. The only cross-node interface. |
| **self_diagnose** | The node's local reasoning step, behind the pressure gate. |
| **Metabolism** | Time-scaled confidence decay and idle pruning. |
| **Epistemic reorganizer** | The background sweep proposing implicit edges from structural similarity. |
| **Audit log** | Per-node ring of `AuditEntry`, 512 deep. |
| **Held-out split** | Cohorts never seen during threshold selection. Type-enforced. |

**Say:** *local reasoning, topology-triggered, disclosure, gate, corroboration bound,
escalation, quiescence.*

**Don't say:** *cognitive resonance, consciousness, the graph "thinks", neurons, emergent
intelligence.* Biological metaphors read as a credibility risk to this audience — the
mechanical description is both more accurate and more impressive.

## 6.3 The five-minute live demo

```bash
cargo run -p scg-cli
```

```text
link user-1:user dev-9:device
link user-2:user dev-9:device
link user-3:user dev-9:device
signal user-1 chargeback
nodes
node dev-9 audit
stats
```

**Narrate it like this:**

- After the third `link` — "the device just crossed its fan-in threshold. Nothing scanned;
  the edge woke it."
- After `signal` — "one chargeback on one user. Watch it reach the other two."
- On `nodes` — "users 2 and 3 are elevated and neither has any evidence of its own. That
  came from the device disclosing its fan-in."
- On `node dev-9 audit` — "here's the trigger, the gate with its pressure value, the
  neighbour context, and confidence before and after. This is the artifact an analyst acts
  on."

Then the document half:

```text
ingest docs
ask what stops one node from reading another node's state
```

- "That answer is quoted, not generated — the trailer says `extractive-no-model`. It's built
  so it can't be mistaken for a model answer."

Then the failure:

```text
ask what is the capital of france
```

- "Nothing ingested matches, so it refuses — and it spent **zero** model calls doing it. You
  can't hallucinate if you never asked."

## 6.4 Traps, and the one-line escape

| Trap | Say this |
| --- | --- |
| "So what's your F1?" | "Unmeasured — nothing's been compiled. Here's the apparatus and here's which numbers it produces." |
| "Isn't this just Akka + an LLM?" | "The interesting part is the gate deciding *when* to call the LLM, and provenance making sure the call is about real evidence." |
| "Actors are overkill." | "For a static dataset, yes — a graph DB and a scan is simpler and I'd use it. This pays off when edges arrive continuously." |
| "You'd flag my whole office." | "Band-limited fan-in — suspicion peaks at ~8 and decays. And `UsedIp` is weighted 0.35 against `UsedCard` at 1.00." |
| "What if the model lies?" | "It resolves to `NeedsHumanReview`. `score` returns `InferenceOutcome`, not `Result`, so no caller can skip it." |
| "Sounds like you tuned on the test set." | "That doesn't compile — `select_threshold` only accepts `TuningSplit`." |
| "This is a lot of code for a weekend." | "It is, and I compiled none of it. That's my sequencing mistake, not a scope one." |

## 6.5 Drill questions — cover the answers

1. Why unbounded mailboxes? *(two correctness properties, plus where backpressure went)*
2. Why is quiescence sound? *(increment before enqueue)*
3. Why `std::thread` and not `spawn_blocking`? *(512 threads for CPU-bound work)*
4. Why doesn't `min(0.45)` work? *(destroys ordering the sweep needs)*
5. Why is `normalize_outcome` called by the node? *(a backend can't opt out)*
6. Why doesn't a `User` read its device's fan-in? *(it can't — hence push disclosure)*
7. Why `Some(0)` only at a hard signal? *(clean nodes can't manufacture evidence)*
8. Why `TuningSplit` as a newtype? *(leakage is a compile error)*
9. Why split on cohorts, not nodes? *(half a ring in each split is leakage)*
10. Why do innocent groups get chargebacks? *(or the bound clears every FP for free)*
11. Why is `fan_in_suspicion` band-limited? *(400 users on an IP is infrastructure)*
12. Why two vector spaces? *(memory nodes are behaviourally identical)*
13. Why exclude confidence from the fingerprint? *(feedback loop manufacturing evidence)*
14. Why `fetch_update` over `fetch_add`? *(both callers pass at the limit)*
15. Why zero model calls on empty retrieval? *(a fluent answer from nothing)*
16. Why `clip_chars` by character? *(byte slicing panics on an em-dash)*
17. Why derive `EMBED_DIM`? *(panic in a handler is a silent partial outage)*
18. Why is `precision()` an `Option`? *(undefined ≠ wrong about everything)*
19. Why both recall figures? *(one would be the hedge)*
20. Why no HNSW? *(no measured result depends on it)*

---

## Closing

The one-sentence version, for the end of the conversation:

> **It's a fraud-ring detector built on the premise that the event you're looking for has
> already announced itself — so instead of scanning for it, every entity is a live actor that
> reasons about its own neighbourhood when the topology around it changes. The rule that makes
> that real rather than decorative is that no node may read another node's state, enforced by
> Rust's privacy system rather than by discipline. It's written, hand-verified, and not yet
> compiled — so there are no measured numbers, and I've deliberately left the places where
> results go empty rather than filling them with estimates.**

Everything else in this document is detail behind that paragraph.




