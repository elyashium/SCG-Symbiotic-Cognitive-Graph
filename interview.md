# SCG — from first principles to the last line of Rust

A single document in question-and-answer form, ordered by difficulty rather than by
file layout. It starts from "what is a fraud ring" and ends at "defend the memory
ordering on that atomic."

Every code block is copied verbatim from the repository. Where a number is quoted it
is a constant in the source, not a measurement — **nothing in this repository has
been compiled or run**, so there is no precision, recall, latency, or cost figure
anywhere in here. That is itself an answer you will have to give, and it is covered
in [Q104](#q104-you-have-never-run-this-why-should-i-believe-any-of-it).

---

## How this document is laid out

| Part | Level | What it covers | Read it if |
| --- | --- | --- | --- |
| [I](#part-i--level-0-the-problem-and-the-claim) | 0 | Fraud rings, graphs, actors, what SCG is | You want the pitch, or you are starting cold |
| [II](#part-ii--level-1-rust-taught-through-this-codebase) | 1 | Ownership, `Arc`, traits, enums, visibility | The interviewer says "walk me through the Rust" |
| [III](#part-iii--level-1-continued-types-errors-and-the-build) | 1 | `Option`, no-panic discipline, collections, Cargo | They ask about error handling or project layout |
| [IV](#part-iv--level-2-async-threads-and-the-concurrency-argument) | 2 | tokio, futures, channels, atomics, deadlock | They ask "why is this not just a thread pool" |
| [V](#part-v--level-3-the-engine-itself) | 3 | The node loop, the gate, propagation, memory | They want the detection logic |
| [VI](#part-vi--level-4-measurement) | 4 | The dataset, the split, the metrics | They ask "how do you know it works" |
| [VII](#part-vii--level-5-defending-the-design) | 5 | The hard questions, the honest gaps | The last fifteen minutes of the interview |
| [VIII](#part-viii--reference) | — | Constants, glossary, file map | Mid-answer, when you need a number |

There is a companion document, [`docs/interview-prep.md`](docs/interview-prep.md),
which covers the same system as a *pitch* — opening paragraph, demo script, trap
table. This document is the *teaching* version: it assumes nothing, including Rust,
and its job is that you understand the machine rather than that you can quote it.

A note on how to read the answers. Most are in three beats:

1. **What it is** — the concept, in plain terms, no project jargon.
2. **Where it is here** — the actual code, with the file it lives in.
3. **Why this and not the alternative** — the defense. This is the beat that
   matters in an interview, because anybody can describe a design and only the
   author can say what it beat.

---

# Part I — Level 0: the problem and the claim

### Q1. What is this project, in one sentence?

An in-memory graph where every user, device, IP, card, and transaction is a live
concurrent task that owns its own state and its own fraud-reasoning logic, so that a
chargeback causes the affected entities to reason locally, each producing an audit
record, instead of being picked up later by a service that scans the whole graph.

### Q2. What is a fraud ring, concretely?

A small group of accounts controlled by one operator, behaving like independent
customers. The operator has to reuse *something*: a phone, a browser profile, a
payment card, a residential IP, a shipping address. Maintaining fully disjoint
identities is expensive, so reuse is the economic constraint the attacker lives
under, and the reuse is the thing you can see.

The key property is that **no single account looks bad**. Each one makes a few
ordinary purchases. One of them eventually disputes a charge. If you score accounts
one at a time, the ring is invisible — every member is unremarkable on its own
features. The signal only exists in the relationships.

### Q3. So why a graph?

Because the signal is the relationships, and a graph is the data structure where
relationships are first-class. In a table, "which other users have used this device"
is a join; in a graph it is an edge list you already hold.

The model here is deliberately plain — five entity types and a handful of edge kinds:

```rust
pub enum EntityType {
    User,
    Device,
    Ip,
    Card,
    Transaction,
    Memory,
}
```

`Memory` is the odd one out and is covered in [Q85](#q85-what-is-a-memory-node);
it holds ingested document text rather than a payment entity.

### Q4. What would the conventional way to build this be?

Four separate layers, which is how essentially every production system does it:

1. **Storage** — Postgres, or a graph database like Neo4j.
2. **Traversal** — a query language: Cypher, Gremlin, recursive CTEs.
3. **Reasoning** — a scoring service: a gradient-boosted model, a rules engine, or
   an LLM call.
4. **Orchestration** — a scheduler that decides *when* to score *what*. A cron job,
   an Airflow DAG, a Kafka consumer with a windowed trigger.

This works. It is not a strawman, and you should say so before you criticise it. It
scales horizontally, it survives process death, it has twenty years of operational
tooling, and a team can hire for every layer.

### Q5. What is wrong with it, then?

One specific thing: **layer 4 decides when thinking happens, and layer 4 does not
know anything.** The scheduler is the least informed component in the stack, and it
holds the trigger.

That has three consequences you can name:

- **Latency is a scheduling artefact.** A ring is detectable the moment the
  chargeback lands. Whether you detect it in 200ms or 6 hours is a property of the
  cron interval, not of the evidence.
- **Cost scales with graph size, not with activity.** A sweep that scores every
  account costs the same on a quiet day as on a busy one. So you make the sweep
  cheaper, which means a worse model, which means worse detection — and the
  cost/quality trade is being forced on you by the *architecture*, not by the
  problem.
- **The interesting context has to be re-fetched.** The scoring service gets an
  entity id, then issues queries to rebuild the neighbourhood that the storage layer
  already had in memory. Every scoring call pays for a round trip to reconstruct
  something that existed a layer below.

### Q6. And SCG's claim?

Invert the trigger. Put the reasoning *inside* the entity, and let the entity decide
to think when its own neighbourhood changes.

```text
chargeback → transaction actor → connected device / card / user actors
                                      ↓
                         local gate + scorer + audit entry
                                      ↓
                         confidence updates and neighbour events
```

There is no loop anywhere that asks "which nodes should I score now?" A node runs
when a message arrives in its mailbox and at no other time. The registry holds
mailbox *addresses*, not node state.

That is a testable proposition, not a slogan, and the honest framing is that the
repository exists to test it rather than to have proven it.

### Q7. What is an actor?

A unit of concurrency that owns private state and communicates only by messages.
Three properties define it:

1. It has state nothing else can touch.
2. It has a mailbox — a queue other things can put messages into.
3. It processes one message at a time, to completion.

Property 3 is what buys you the thing that matters: **inside a handler, the actor's
state cannot change underneath it.** No locks, no atomics, no races, because there
is only ever one thread of control in that state. The model is from Carl Hewitt in
1973 and is best known from Erlang/OTP and Akka.

Here, one actor per entity. Its state is an ordinary struct and its lifecycle is an
ordinary loop:

```rust
async fn live(mut self) {
    loop {
        let Some(msg) = self.inbox.recv().await else {
            break;
        };
        match msg {
            // ...
        }
    }
    self.registry.deregister(&self.id);
}
```

`self` is moved into `live` — it is not borrowed, not shared, not behind a lock. The
task *is* the state. There is no handle anywhere in the program that can reach
`confidence` except this loop. That is enforced by the compiler, not by convention,
and [Q30](#q30-how-is-the-no-cross-node-reads-rule-actually-enforced) is where that
enforcement gets spelled out.

### Q8. What is the single rule the whole project hangs on?

> **No node ever reads or mutates another node's state directly. All cross-node
> interaction happens through the `Event` / mailbox system in `GraphRegistry`.**

Everything interesting in the design is downstream of that rule, including several
things that look like separate features and are actually consequences. Hold onto it;
it comes back in almost every part of this document.

### Q9. Give me the consequence that proves the rule is doing work.

A `User` node cannot see how many other users share its device.

Think about what that means. Fan-in — "five accounts on one phone" — is the single
most important structural signal in the whole problem. And the entity that would
most like to know it, the user, is structurally forbidden from asking.

So the signal has to be computed where the information actually lives: at the
`Device`, which owns its own edge list and can count. The device then *discloses*
its fan-in when it tells its users that its belief has moved:

```rust
pub struct NeighborDisclosure {
    pub entity_type: EntityType,
    pub fan_in_users: usize,
    pub hard_signals: usize,
    pub hard_evidence_hops: Option<u8>,
}
```

That is a **push**, attached to an event the device was already sending. There is no
corresponding pull. The node-level comment states it as the architectural point:

```rust
//! It also has a consequence worth stating plainly, because it shapes the whole
//! detection strategy: a `User` node cannot see how many other users share its
//! device. Only the `Device` node knows that. So the ring signal has to be
//! computed at the device, which then *discloses* its fan-in when it tells its
//! users that its belief moved. Locality forces the signal to be derived at the
//! entity that owns the information, and then travel as a message. That is the
//! architecture doing real work rather than being decoration.
```

This is the answer to give when someone says the actor model is just ceremony here.
The constraint changed where the detection logic had to live. A design constraint
that changes nothing is decoration; one that forces you to restructure your
algorithm is doing work.

### Q10. What does a run actually look like?

Six steps, and you should be able to say them without notes:

1. **Ingest** creates actors for users, devices, IPs, cards, transactions, and links
   them with observed edges. Each endpoint gets its own `EdgeAdded` event — there is
   no shared edge object anywhere.
2. **A hard signal** arrives — a chargeback, or an analyst report. It lands on one
   node, raises that node's belief directly, and starts a bounded cascade.
3. **Each recipient reasons from its own state** plus whatever neighbours have
   disclosed. A cheap local gate decides whether an expensive scoring call is
   justified at all.
4. **The scorer returns** either a fraud score or `NeedsHumanReview`. Either way the
   node appends an audit entry: the trigger, the local context, the gate decision,
   the backend name, the latency, the outcome, and the before/after belief.
5. **Metabolism** decays stale suspicion on a timer and can prune a node that was
   once suspicious and has settled back to neutral.
6. **The epistemic reorganiser** may propose an edge between two structurally
   similar but unconnected nodes. It can only send an event to each endpoint; it
   cannot reach into either.

### Q11. Why Rust?

Four reasons, in descending order of honesty about how much each mattered.

- **The ownership model expresses the one rule.** "Nothing outside this task can
  read `self`" is not a comment in Rust — it is what `async fn live(mut self)`
  *means*. In Go or Java the same design is a convention enforced by code review. In
  Rust, reaching into another node's state is a compile error because there is no
  reference to reach with. The language and the architecture happen to want the same
  thing.
- **No garbage collector, so latency has no cliff.** A fraud decision path with a
  stop-the-world pause in it has a tail latency you cannot explain to a risk team.
- **`Send`/`Sync` catch concurrency mistakes at compile time.** With tens of
  thousands of tasks and a shared registry, data races are the obvious failure mode,
  and the compiler rejects them rather than letting them appear under load.
- **`llama.cpp` has good Rust bindings** and the in-process inference story is
  straightforward.

And the honest caveat, which you should volunteer before being asked: Rust made the
design enforceable and made the development slower. The parts where it cost time are
specific and nameable — see
[Q108](#q108-where-did-rust-actively-make-this-harder).

### Q12. What is actually built?

Six crates, around 24,500 lines of Rust, roughly 308 tests.

| Crate | Role |
| --- | --- |
| `scg-core` | The engine: actors, event protocol, rule scorer, audit log, metabolism, epistemic reorganiser, memory nodes, agent supervisor. No model loading, no network I/O. |
| `scg-ingest` | Document ingestion: the chunker and placement. Depends on `scg-core` alone — it does not know which backend produced its vectors. |
| `scg-inference` | The blocking model worker pool, prompt construction, and a total parser that resolves unusable output to `NeedsHumanReview`. |
| `scg-eval` | Synthetic labelled dataset generation and the held-out harness. Every number about SCG is supposed to come from here. |
| `scg-server` | Axum HTTP/WebSocket boundary. Holds no node state. |
| `scg-cli` | The runnable shell over a live graph. Works with no model installed. |
| `frontend` | Vite/React dashboard, `vis-network`, stream-driven. |

### Q13. What is not built? Say it plainly.

- **Nothing has been compiled.** No `cargo build`, no `cargo test`, no
  `npm install`. There will be compile errors.
- **No measurement exists.** `scg-eval` is written; it has never produced a report.
  So no precision, no recall, no F1, no latency, no cost comparison.
- **No persistence.** Single process, in memory. Process death is total data loss,
  and that is an accepted trade rather than an oversight —
  [Q101](#q101-no-persistence-really).
- **No distribution.** One machine, one process. No Raft, no sharding.
- **`scg-eval` has no tests.** `dataset.rs`, `harness.rs`, `report.rs`, and
  `main.rs` are untested, which is the worst-placed gap in the repository because
  that crate is the one that produces the numbers.
- **The frontend has never been typechecked.**

Volunteering this list is strictly better than being caught by it. An interviewer
who finds an unstated gap stops trusting the stated claims.

### Q14. What was deliberately left out, and why?

Each of these was considered and cut, which is a different thing from not having
thought of it:

| Cut | Why |
| --- | --- |
| Merkle-chained tamper-proof audit log | Solves a threat model nobody proposed — an insider editing history. The actual deliverable is explainability, which a plain append-only log provides. |
| A resource/token economy between nodes | Attractive and unfalsifiable. It would have taken a week and produced no measurable detection improvement. The *scheduling* problem it would solve is already solved by the gate. |
| Distributed deployment, Raft, WAL | Orthogonal to the thesis. The claim is about where reasoning is triggered, and a single process tests that completely. |
| 3D graph visualisation | Demo polish competing with measurement for the same hours. |
| "Conscious node" / "epistemic B-tree" framing | The concrete version is a vector index proposing edges. The framing added mysticism and subtracted credibility. |

The last row generalises into a tone rule worth internalising: **describe the
mechanism, never the metaphor.** "Cognitive resonance between nodes" and "a node
sends its neighbours an event when its belief moves by more than 0.02" describe the
same code, and only one of them survives contact with an engineer.

---

# Part II — Level 1: Rust, taught through this codebase

This part assumes no Rust. If you know the language, skim for the **Why this and not
the alternative** beats — those are the ones you will be asked to defend.

### Q15. What is ownership?

Every value in Rust has exactly one owner. When the owner goes out of scope, the
value is dropped — memory freed, files closed, locks released. There is no garbage
collector deciding this later; it happens at a point you can read off the source.

Assignment *moves* ownership rather than copying it:

```rust
let node = CognitiveNode::new(/* ... */);
tokio::spawn(node.live());   // `node` is moved into the task. It no longer exists here.
```

After that line, `node` is gone from the enclosing scope. Touching it is a compile
error, not a bug that shows up later.

**Why this matters here:** that single move is the entire isolation guarantee. The
node struct is moved into the spawned task, and no reference to it is kept anywhere.
There is no handle to pass around, no pointer in a map, nothing to accidentally
share. An actor system in a language without ownership has to *promise* that nobody
kept a reference. Here there is nothing to keep.

### Q16. What is borrowing, and what is the aliasing rule?

Borrowing is taking a reference instead of taking ownership. Two kinds:

- `&T` — a shared (immutable) borrow. You may have as many as you like.
- `&mut T` — an exclusive (mutable) borrow. You may have exactly one, and no `&T`
  may coexist with it.

That is the aliasing rule: **either one writer or many readers, never both.** It is
checked at compile time by the borrow checker.

You can read the rule straight off the method signatures in `node.rs`:

```rust
fn retrieve(&self, query: &ChunkQuery) -> Vec<RetrievedChunk>
fn store_chunk(&mut self, chunk: MemoryChunk) -> StoreResult
fn set_confidence(&mut self, v: f32)
fn fan_in(&self) -> FanIn
```

`&self` methods observe; `&mut self` methods mutate. A reader can look at the
signature and know whether a call can change the node — which is unusual, because in
most languages that information is in the documentation or in your head.

**Why this matters here:** data races are definitionally two accesses to the same
location where at least one is a write, unsynchronised. The aliasing rule makes that
state unrepresentable in safe Rust. A concurrent system with tens of thousands of
tasks is exactly where that guarantee pays for itself.

### Q17. What is `Arc`, and why is it everywhere in this code?

`Arc<T>` is an **A**tomically **R**eference-**C**ounted shared pointer. It lets many
owners share one value: each clone bumps a counter, each drop decrements it, and the
value is freed when the count hits zero. The counter uses atomic operations, so it
is safe across threads.

`Rc<T>` is the same thing with a non-atomic counter — cheaper, single-threaded only.
It cannot appear in this codebase at all, because every shared value crosses a task
boundary and `Rc` is not `Send`. The compiler enforces that distinction; you do not
have to remember it.

Every node holds three `Arc`s:

```rust
registry: Arc<GraphRegistry>,
scorer: Arc<dyn Scorer>,
cfg: Arc<EngineConfig>,
```

Each for a different reason, and you should be able to separate them:

- **`Arc<GraphRegistry>`** — genuinely shared mutable-ish infrastructure. Every node
  needs to send messages, so every node needs the address book. One registry, N
  references.
- **`Arc<dyn Scorer>`** — shared because a scorer may own something expensive. The
  model-backed scorer owns the worker pool, which owns threads, which own gigabytes
  of weights. Cloning that per node is not an option.
- **`Arc<EngineConfig>`** — shared because it is read constantly and never written.
  Without the `Arc`, every node would hold a full copy of the config struct,
  including the nested metabolism, epistemic, memory, and agent configs.

**Why not just clone the data?** For config, that is thousands of copies of
something nobody mutates. For the scorer it is impossible. **Why not a global
`static`?** Because then the engine is a singleton — two graphs cannot coexist in
one process, which breaks the test suite immediately and breaks the server's
`reset()` path, which deliberately builds a second engine before dropping the first.

### Q18. `Arc<dyn Scorer>` — what is the `dyn` doing?

`dyn Trait` is a **trait object**: a value whose concrete type is not known at
compile time, only its interface. It is a fat pointer — data pointer plus vtable
pointer — and calls through it dispatch dynamically, like a virtual method in C++ or
an interface in Java.

The trait is small on purpose:

```rust
#[async_trait::async_trait]
pub trait Scorer: Send + Sync + 'static {
    /// Backend name, recorded in every audit entry so a stored decision can be
    /// attributed to the thing that made it.
    fn name(&self) -> String;

    /// Score one node's neighbourhood.
    ///
    /// Returns `InferenceOutcome`, not `Result`. Failure is a *domain* outcome
    /// here (`NeedsHumanReview`), not an error a caller might unwrap — the
    /// signature is what makes the no-panic rule enforceable instead of
    /// aspirational.
    async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome;
}
```

Two methods. Everything that scores — the rule engine, a local GGUF model, a local
HTTP model server, a hosted API, a deliberately malformed stub — implements exactly
this.

### Q19. Why a trait object rather than a generic parameter?

This is a real Rust design decision with a real answer, and it is a good question to
be asked.

The generic alternative is `CognitiveNode<S: Scorer>`. That gets you static dispatch
— the compiler monomorphises a separate copy of the node for each scorer type, and
the calls inline. Faster, in principle.

It is wrong here for three reasons:

1. **The scorer is chosen at runtime, from a string.** The spec grammar accepts
   `rules`, `ollama:llama3`, `llama:models/x.gguf#chatml`, `http://127.0.0.1:8080/v1`,
   and more, parsed from a CLI flag or an HTTP query parameter. A generic parameter
   must be known at compile time. You would end up with a `Box<dyn Scorer>` at the
   boundary anyway, having paid for the generics in between.
2. **The type parameter infects everything.** `CognitiveNode<S>` forces
   `GraphRegistry<S>`, then `Graph<S>`, then `AppState<S>`, then every function
   signature in the server. That is a well-known Rust smell: a type parameter that
   exists for one leaf and is threaded through forty signatures.
3. **The dispatch cost is not measurable here.** One virtual call precedes an
   operation that is either a few hundred floating-point operations (the rule path)
   or a model inference measured in hundreds of milliseconds (the model path). The
   vtable indirection is noise on both.

The general principle: **static dispatch when the set of types is known at compile
time and the call is hot; dynamic dispatch when the choice is a runtime input.**
Here it is a runtime input, from a user-supplied string.

### Q20. What is `#[async_trait::async_trait]` and why is it needed?

An `async fn` returns a future. The *size* of that future depends on the function
body, so each implementation of an async trait method returns a differently-sized
type. Rust's native trait objects need a known layout, so plain `async fn` in a
trait cannot be used behind `dyn` — the compiler has no way to lay out the return
value.

The macro rewrites each `async fn` into a function returning
`Pin<Box<dyn Future + Send + '_>>`. Boxing erases the size, so the trait becomes
object-safe.

**What it costs:** one heap allocation per call. On a path that is about to run a
model inference, that is irrelevant — and worth saying out loud, because "you added
an allocation" is the obvious objection and the obvious answer is that it is
invisible next to what follows it.

**Why not avoid async in the trait entirely?** Because the model-backed
implementation genuinely has to await: it submits to a thread pool and awaits a
oneshot reply. A synchronous trait would force that await to become a block, which
is exactly the executor-starvation bug the whole inference crate exists to avoid —
see [Q58](#q59-what-happens-if-you-block-the-async-executor).

Newer Rust has `async fn` in traits natively, but not object-safely in the shape
needed here. `async_trait` remains the right call.

### Q21. What do `Send`, `Sync`, and `'static` mean on that trait bound?

Three bounds, three distinct guarantees. Interviewers like this question because
most people can define two of them.

- **`Send`** — the value can be *transferred* to another thread. Almost everything
  is. `Rc<T>` is not, because two threads cloning a non-atomic counter is a race.
- **`Sync`** — `&T` can be *shared* across threads, i.e. the type is safe to access
  concurrently from multiple threads through shared references. `Cell<T>` and
  `RefCell<T>` are not.
- **`'static`** — the type contains no references with a shorter lifetime than the
  program; it borrows nothing from a caller's stack frame.

All three are required for `Scorer`, and each would fail without the corresponding
bound:

- `Send` — the scorer is moved into spawned tasks.
- `Sync` — one `Arc<dyn Scorer>` is shared by every node *concurrently*, and they
  call `score(&self, ...)` through shared references.
- `'static` — the scorer outlives the function that built it, by an unbounded
  margin.

`Send` and `Sync` are **auto traits**: the compiler derives them structurally. You
do not write `impl Send`; you get it when every field has it. Which means a mistake
— putting an `Rc` in a struct that crosses threads — is a compile error at the
*usage* site, with an error message naming the offending field.

There is a concrete instance of that reasoning in the pool, and it is worth quoting
because it shows the bound changing a decision rather than just being satisfied:

```rust
/// A tokio channel rather than `std::sync::mpsc::sync_channel`, for one
/// specific reason: `Scorer` requires `Send + Sync`, so every field reachable
/// from a shared `&ModelScorer` has to be `Sync`. `tokio::sync::mpsc::Sender`
/// is unambiguously both, and its `try_send` gives exactly the shed-on-full
/// behaviour a bounded queue needs. The receiving end is bridged back to
/// blocking threads with `blocking_recv`.
jobs: mpsc::Sender<Job>,
```

The standard library's `SyncSender` is `Send` but its `Sync` story is weaker than
what is needed here. The trait bound on `Scorer` therefore dictated the channel
type, several layers down. That is the compiler propagating an architectural
requirement into an implementation detail — a good thing to point at when asked what
Rust bought.

### Q22. What is a trait implementation? Show me one.

A trait is an interface; an `impl` block attaches it to a concrete type.

```rust
#[async_trait::async_trait]
impl Scorer for RuleScorer {
    fn name(&self) -> String {
        "rules-v1".to_string()
    }

    async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let (fraud_score, signals, rationale) = Self::evaluate(ctx);
        if !fraud_score.is_finite() {
            return InferenceOutcome::review(rationale);
        }
        InferenceOutcome::Scored {
            fraud_score,
            rationale,
            signals,
        }
    }
}
```

Note three things that are design, not syntax:

- `name()` returns a versioned string, `"rules-v1"`. It goes into every audit entry,
  so a stored decision can be attributed to the thing that made it. If the rules
  change, the name changes, and old audit entries remain truthful about what scored
  them.
- `evaluate` is an **associated function** (`Self::evaluate`, no `self`) — a pure
  function from context to score. So it can be unit-tested with a hand-built context
  and no engine, and reused as the fallback when a model's answer is unusable.
- The `is_finite` check is in the implementation *and* enforced again by the engine.
  Belt and braces, for reasons in [Q75](#q75-why-is-normalize_outcome-called-by-the-node-and-not-by-the-scorer).

### Q23. There is a second trait that looks almost the same. Why not reuse `Scorer`?

`Reasoner` answers questions about ingested documents. The two signatures rhyme:

```rust
#[async_trait::async_trait]
pub trait Reasoner: Send + Sync + 'static {
    fn name(&self) -> String;

    async fn reason(&self, task: &ReasoningTask) -> ReasoningOutcome;
}
```

The temptation to unify them is real, and the argument against is *mechanical*
rather than aesthetic — which is what makes it a good answer:

```rust
//! Reusing `Scorer` for that would mean smuggling a question into `node_id` and
//! reading an answer out of `rationale`, and the first consequence would be
//! `normalize_outcome` applying the corroboration bound to a number that is not a
//! fraud score. Two seams because there are two questions.
```

`normalize_outcome` squashes any uncorroborated fraud score below 0.45. If a
document answer travelled through the same type, that machinery would apply to it.
Not "it would be confusing" — it would be *wrong*, in a specific, nameable way. Two
traits because there are two questions, and sharing the type would silently share
the invariants of one with the other.

This is the right shape for a "why didn't you abstract these together" answer in
general: find the invariant that one type carries and the other must not.

### Q24. What is an enum in Rust, and how is it different from one in Java or C?

A C enum is a named integer. A Rust enum is a **tagged union**: each variant can
carry its own differently-typed payload, and the compiler tracks which variant you
have.

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum Event {
    EdgeAdded {
        peer: NodeId,
        peer_type: EntityType,
        kind: crate::types::EdgeType,
        weight: f32,
    },
    EdgeRemoved {
        peer: NodeId,
    },
    NeighborConfidenceChanged {
        neighbor: NodeId,
        new_confidence: f32,
        depth: u8,
        disclosed: NeighborDisclosure,
    },
    HardSignal {
        kind: HardSignalKind,
        magnitude: f32,
    },
    ImplicitEdgeDetected {
        neighbor: NodeId,
        neighbor_type: EntityType,
        similarity: f32,
    },
    ChunkStored {
        chunk_id: String,
        doc: String,
        ordinal: usize,
        chars: usize,
    },
    RelatedChunkDetected {
        neighbor: NodeId,
        similarity: f32,
    },
    MetabolicTick,
}
```

Eight variants, seven different payload shapes, one with no payload at all. In Java
this is a sealed interface plus eight classes; in C it is a struct with a tag and a
union you have to discipline yourself about.

**Why this matters:** `match` on an enum is **exhaustive**. Add a ninth variant and
every `match` that does not handle it fails to compile. The protocol between all
those actors is therefore a thing the compiler audits. Adding an event type and
forgetting to handle it somewhere is not a class of bug that exists here.

### Q25. Why is the event protocol split between `Event` and `Message`?

Because one is serialisable and the other cannot be.

```rust
pub enum Message {
    Event(Event),
    Inspect {
        include_audit: bool,
        reply: oneshot::Sender<NodeSnapshotBox>,
    },
    StoreChunk {
        chunk: Box<MemoryChunk>,
        reply: Option<oneshot::Sender<StoreResult>>,
    },
    Retrieve {
        query: Box<ChunkQuery>,
        reply: oneshot::Sender<Vec<RetrievedChunk>>,
    },
    Shutdown,
}
```

`Event` derives `Serialize, Deserialize`. That is load-bearing: an event is stored
verbatim as the `trigger` field of an audit entry and shipped to the frontend as
JSON. A `oneshot::Sender` cannot be serialised — it is a live channel endpoint. So
control messages that carry reply channels live in `Message`, and `Message` wraps
`Event` as one of its variants.

```rust
//! `Event` is fully serializable so it can be stored verbatim as the `trigger`
//! field of an audit entry and shipped to the frontend. Non-serializable
//! control messages (the ask-pattern reply channel, shutdown) live in
//! `Message` instead, which keeps `Event` clean.
```

The payoff is that the audit trail's `trigger` field is *the actual event*, not a
rendering of it. There is no second representation to drift.

### Q26. Why is chunk text in a `Message` and not an `Event`?

Same split, different reason — and this one is a memory argument:

```rust
/// Hand a chunk to the node that will own it.
///
/// A `Message` rather than an `Event` because of the payload: chunk text would
/// otherwise be cloned into an audit entry on arrival and kept for the retention
/// window. The node emits a lightweight [`Event::ChunkStored`] for the trail and
/// keeps the text to itself.
```

Every `Event` gets cloned into `AuditEntry::trigger` and held for the whole
retention window, 512 entries per node. Put a kilobyte of document text in an event
and you have stored the corpus 512 times over, in the one place nobody would look
for it. So the heavy payload travels as a `Message`, and the node emits a
*lightweight* event for the trail:

```rust
ChunkStored {
    chunk_id: String,
    doc: String,
    ordinal: usize,
    chars: usize,
},
```

Identity and size, never content. The text lives in exactly one place: the node that
owns it.

### Q27. Why do some enum variants carry a `Box`?

```rust
StoreChunk {
    chunk: Box<MemoryChunk>,
    reply: Option<oneshot::Sender<StoreResult>>,
},
```

An enum is as large as its largest variant. Every `Message` in every mailbox — tens
of thousands of queued messages — is sized for the biggest one. `MemoryChunk`
carries a `String` of up to 4,000 characters and a 256-float vector; without the
`Box`, every queued `MetabolicTick` would occupy that much.

`Box<T>` is a heap allocation with a pointer-sized handle. Boxing the big variant
collapses the enum to roughly the size of its second-largest. One allocation on a
path that just did an embedding, in exchange for every mailbox in the graph getting
smaller.

The same trick appears on `Inspect`'s reply (`Box<NodeSnapshot>` — a snapshot can
carry 512 audit entries) and on `ObservabilityEvent::AuditAppended`.

### Q28. What is `Option<T>`, and where does it earn its place here?

`Option<T>` is `Some(T)` or `None`. It is how Rust expresses "maybe absent" without
a null pointer, and because it is an enum you cannot read the inner value without
handling the empty case.

The best example in this codebase is evidence provenance:

```rust
/// Hops from here to the nearest hard signal this node knows of.
///
/// Zero if it holds one itself, otherwise one more than the closest any
/// neighbour has disclosed. Computed only from the node's own state and its
/// cached disclosures, so it stays inside the locality rule.
fn hard_evidence_hops(&self) -> Option<u8> {
    if !self.hard_signals.is_empty() {
        return Some(0);
    }
    self.disclosures
        .values()
        .filter_map(|d| d.hard_evidence_hops)
        .min()
        .map(|h| h.saturating_add(1))
}
```

`None` means "no hard evidence known to be in range." `Some(0)` means "I am holding
it myself." Those are genuinely different states, and a sentinel like `u8::MAX`
would make them the same type of thing and invite arithmetic on it. The `Option`
makes "I don't know" unforgeable.

Notice the chain: `filter_map` drops the neighbours that have no evidence, `min`
takes the closest, `map` adds a hop. `min` on an empty iterator returns `None`
naturally, so the no-evidence case needs no branch of its own. And
`saturating_add(1)` rather than `+ 1`, because `u8` overflow would silently wrap a
distant hop count to zero — which would read as *this node holds hard evidence*, the
most consequential possible lie.

### Q29. What is a newtype, and what does it buy?

A single-field wrapper struct that exists purely to make the type system distinguish
two things that have the same representation.

The one that matters here is `TuningSplit` in `scg-eval`. The leakage rule is that
thresholds may only be chosen on the tuning split and must be reported on the
held-out split. That is normally a rule in a README that someone eventually breaks.
Here the threshold-sweep function accepts only a `TuningSplit`, and the only way to
get one is the constructor that builds it from the tuning cohorts. Passing the
held-out data to the sweep is not a policy violation — it is a type error.

**Why not a bool flag or a naming convention?** Because `is_tuning: bool` can be
passed `true` by accident and a convention cannot be checked. The general pattern:
when a rule is important enough to write down, consider whether it can be a type
instead. A rule the compiler enforces is a rule you stop having to remember.

### Q30. How is the "no cross-node reads" rule actually enforced?

Three mechanisms, layered. This is the single most important answer in the document,
because the rule is the project.

**1. There is no reference to reach with.** `live(mut self)` takes ownership. The
node struct is consumed by the task. Nothing in the program holds a pointer to it.

**2. The fields are module-private.**

```rust
pub struct CognitiveNode {
    id: NodeId,
    node_type: EntityType,
    confidence: f32,
    peak_confidence: f32,
    edges: Vec<Edge>,
    // ...
}
```

`pub struct`, but not one `pub` field. Rust's default visibility is private-to-module,
so even code elsewhere in `scg-core` cannot read `confidence`.

**3. The constructor is private.** `fn new(...)` — no `pub`. The only way a node
comes into existence is:

```rust
pub(crate) fn spawn_node(
    id: NodeId,
    node_type: EntityType,
    registry: Arc<GraphRegistry>,
    scorer: Arc<dyn Scorer>,
    embeddings: mpsc::UnboundedSender<PendingEmbedding>,
    memory: mpsc::UnboundedSender<MemoryDisclosure>,
    cfg: Arc<EngineConfig>,
) -> bool {
    if registry.contains(&id) {
        return false;
    }
    let (tx, rx) = mpsc::unbounded_channel();
    registry.register(id.clone(), node_type, tx);
    registry.emit(ObservabilityEvent::NodeSpawned {
        id: id.clone(),
        entity_type: node_type,
    });
    let node = CognitiveNode::new(id, node_type, rx, registry, scorer, embeddings, memory, cfg);
    tokio::spawn(node.live());
    true
}
```

`pub(crate)`, so it is not even callable from outside `scg-core`. Note the shape:
the channel is created here, the *sender* goes into the registry, the *receiver*
goes into the node, and the node is immediately moved into a task. The receiver
exists in exactly one place for the whole life of the program.

The three together mean a cross-node read is not a code-review item. There is no
syntax for it.

**The earlier draft that this replaced** is worth mentioning if asked whether the
rule was always like this. It used a shared `RwLock<HashMap<NodeId, NodeState>>`, and
a node's handler mutated a *peer* through a read guard — a correctness bug that the
rule now makes unrepresentable. The registry's module comment is explicit about it:

```rust
//! This is the only shared structure in the engine, and it deliberately holds
//! *no* node state — just an address per node id plus the immutable entity type.
//! That distinction is the whole difference between an actor graph and a graph
//! behind a mutex: a lock over node data serialises every node's updates behind
//! one writer, and invites exactly the bug of mutating a peer through a read
//! guard. There is nothing here to mutate.
```

### Q31. If nodes cannot read each other, how does anything read a node?

Through the ask pattern — a message carrying a reply channel:

```rust
Inspect {
    include_audit: bool,
    reply: oneshot::Sender<NodeSnapshotBox>,
},
```

The node builds its own snapshot and sends it back. The asker never touches node
memory; it receives a value the node chose to construct.

```rust
pub async fn inspect(&self, id: &str, include_audit: bool) -> Option<NodeSnapshot> {
    let (tx, rx) = oneshot::channel();
    if !self.send(
        id,
        Message::Inspect {
            include_audit,
            reply: tx,
        },
    ) {
        return None;
    }
    match tokio::time::timeout(Duration::from_secs(10), rx).await {
        Ok(Ok(snap)) => Some(*snap),
        // Node exited before replying, or took implausibly long. Either way
        // there is no snapshot; the caller decides what that means.
        Ok(Err(_)) | Err(_) => None,
    }
}
```

The double `Ok(Ok(..))` is worth being able to read aloud: the outer `Result` is the
timeout, the inner one is whether the sender was dropped. Both failure modes collapse
to `None`, because in both cases there is no snapshot.

### Q32. Who is allowed to use `Inspect`, and why is that not a loophole?

**Only callers outside the graph**: the eval harness, HTTP handlers, the agent
supervisor. Never a node.

The restriction is documented at the variant, with the mechanical reason:

```rust
/// Only callers *outside* the graph (eval harness, HTTP handlers, the agent
/// supervisor) may use this. A node asking another node would deadlock the
/// moment two nodes ask each other, because each actor processes one message at
/// a time and would be blocked awaiting the other's reply. Node-to-node traffic
/// is fire-and-forget, always.
///
/// Agents can use it because an agent is not a node — it holds no graph state,
/// nothing propagates from it, and no node can create one. See
/// [`crate::agent`]: agent mailboxes live in the supervisor rather than in
/// [`crate::registry::GraphRegistry`], specifically so that a node holding an
/// `Arc<GraphRegistry>` has no way to reach an agent and therefore no way to
/// launder a cross-node read through one.
```

Two separate points there, and the second is the one that makes it airtight.

First, the restriction is not stylistic — node-to-node asking **deadlocks**. A is
blocked awaiting B's reply; B is blocked awaiting A's; neither can process the
other's message because each actor handles one at a time. Not a slow path, a
permanent hang.

Second, the "launder it through an agent" loophole is closed *structurally*. Agents
can inspect, and an agent is a plausible proxy for a node that wants to cheat. So
agent mailboxes live in `AgentRegistry`, owned by the supervisor — deliberately not
in `GraphRegistry`. A node holds `Arc<GraphRegistry>`, and `GraphRegistry` has no
field, method, or path that reaches an agent. The node cannot create one, cannot
address one, cannot ask one for a favour.

That is the difference between a rule and an invariant. A rule says don't; an
invariant removes the path.

### Q33. Why does `Graph` get to pull when a node does not? Isn't that the same violation?

No, and the distinction is sharp enough to state as three properties:

1. **`Graph` holds no node state.** It is a facade over the registry. There is
   nothing in it to be stale or to diverge.
2. **`Graph` is the boundary between outside and inside.** Something has to be. An
   HTTP request arrives from outside the graph; the alternative to a boundary object
   is the HTTP handler reaching into the registry itself, which is worse.
3. **`Graph` is unreachable from inside a node's handler.** A node holds
   `Arc<GraphRegistry>`. `GraphRegistry` has no reference back to `Graph`. So the
   pull capability exists only on the outside of the membrane, and no code path
   inside a handler can get to it.

The rule is about *nodes*, and it is enforced by what a node can reach rather than
by what the codebase promises not to do.

### Q34. What is a macro, and why is there one in the registry?

A macro is compile-time code generation. `macro_rules!` is the declarative kind: a
pattern-matching template expanded before type checking.

```rust
/// Recover the guard from a poisoned lock instead of propagating the panic.
///
/// A poisoned lock here means some other task panicked while holding it. Since
/// the map only ever contains channel senders and a copy of the entity type,
/// there is no invariant a panic could have left half-applied, so continuing is
/// safe and strictly better than taking the whole graph down.
macro_rules! read_guard {
    ($lock:expr) => {
        match $lock.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    };
}
```

**Why a macro and not a function?** Because a function returning a guard has to name
the guard's lifetime, and the signature becomes
`fn read_guard<'a>(lock: &'a RwLock<HashMap<NodeId, MailboxEntry>>) -> RwLockReadGuard<'a, HashMap<NodeId, MailboxEntry>>`
— which is both unreadable and ties the helper to one concrete map type. The macro
expands at the call site, so the guard's lifetime is the caller's scope and no
annotation is needed.

**What it is actually for** is the lock-poisoning decision, which is the real
content. See [Q35](#q35-what-is-lock-poisoning-and-why-recover-from-it).

### Q35. What is lock poisoning, and why recover from it?

In Rust, if a thread panics while holding a `std::sync::Mutex` or `RwLock`, the lock
is marked **poisoned**. Every later `lock()`/`read()`/`write()` returns `Err`. The
rationale is that the panicking thread may have left the protected data in a
half-updated state, so the default is to propagate the failure rather than hand out
possibly-broken data.

Most code writes `.unwrap()` here, which converts a poisoned lock into a cascade of
panics. This codebase recovers, in two places, and both times with an explicit
justification tied to what the lock protects.

The registry (above): the map holds channel senders and a copy of an entity type.
There is no multi-field invariant a panic could half-apply. A poisoned registry lock
would otherwise take down every node in the graph because one unrelated task
panicked.

The worker pool, same shape:

```rust
let mut guard = match rx.lock() {
    Ok(g) => g,
    // A poisoned lock means another worker panicked while holding it.
    // The receiver has no invariant a panic could half-apply, so
    // recovering is strictly better than taking the remaining workers
    // down with it.
    Err(poisoned) => poisoned.into_inner(),
};
```

The defensible position is not "poisoning is annoying, so ignore it." It is: **state
what the lock protects, then say whether a panic could have corrupted it.** Here the
answer is no, twice, for a reason specific to the contents. If the lock protected
something with a cross-field invariant, propagating would be correct.

### Q36. Why `BTreeMap` and not `HashMap` for the node's own maps?

```rust
neighbor_beliefs: BTreeMap<NodeId, f32>,
disclosures: BTreeMap<NodeId, NeighborDisclosure>,
```

`HashMap` has O(1) average lookup with **unspecified iteration order** — and in
Rust, order that varies between runs, because the default hasher is seeded randomly
to resist HashDoS. `BTreeMap` is a sorted tree: O(log n) lookup, **deterministic
iteration order**.

Three reasons the order matters more than the constant factor:

1. **Prompt determinism.** Neighbour context is rendered into a prompt. If
   iteration order varies, the same graph state produces different prompts between
   runs, and the eval harness stops being reproducible — for a reason that would be
   extremely hard to find.
2. **Audit stability.** Audit entries are compared in tests and read by humans.
   Stable order makes a diff meaningful.
3. **The maps are tiny.** Bounded by node degree, which in this graph is single
   digits to low tens. O(log n) on 8 elements is three comparisons.

The same reasoning produced a bug fix elsewhere in the codebase: a `HashSet<EdgeType>`
was replaced with a `BTreeSet<EdgeType>` so that a histogram's order was fixed —
which then exposed that `EdgeType`'s derived `Ord` follows *declaration order*, not
alphabetical order, so `UsedDevice < UsedCard`. See
[Q41](#q41-what-does-derive-actually-do-and-what-is-the-trap-in-it).

### Q37. Why does the node hold `edges: Vec<Edge>` and not a map?

Because the access pattern is iteration, not lookup. Look at what the code does with
it: `fan_in()` walks every edge, `propagate()` walks every edge, `build_context()`
walks every edge, duplicate detection does a linear scan.

```rust
let dup = self
    .edges
    .iter()
    .any(|e| &e.target == peer && e.kind == *kind);
```

A linear scan over a `Vec` of single-digit length is faster than hashing, because it
is contiguous memory and the whole thing fits in one cache line or two. The
duplicate check is also not keyed on target alone — it is `(target, kind)`, since a
user can share both a device and a card with the same peer and those are two
distinct edges. A `HashMap<NodeId, Edge>` could not even represent that.

**The general principle:** choose a collection by access pattern and expected size,
not by asymptotic complexity in the abstract. Big-O with n=8 is a vibe, not a
measurement.

### Q38. Why `VecDeque` for the audit log?

```rust
audit_log: VecDeque<AuditEntry>,
audit_seq: u64,
audit_dropped: u64,
```

The log is append-only with a bounded window: push to the back, drop from the front.
`VecDeque` is a ring buffer, so both are O(1). `Vec::remove(0)` would be O(n),
shifting every remaining entry on every drop.

```rust
fn append_audit(&mut self, entry: AuditEntry) {
    self.audit_seq += 1;
    self.registry.emit(ObservabilityEvent::AuditAppended {
        node: self.id.clone(),
        entry: Box::new(entry.clone()),
    });
    self.audit_log.push_back(entry);
    while self.audit_log.len() > AUDIT_RETENTION {
        self.audit_log.pop_front();
        self.audit_dropped += 1;
    }
}
```

Three separate design points in nine lines, and they are all worth having ready:

- **`audit_seq` keeps counting past the window.** It is the sequence number, not the
  index. Entry 900 is entry 900 even when only entries 389–900 are retained.
- **`audit_dropped` is counted and reported in every snapshot.** A truncated log is
  *visibly* truncated. A log that silently forgets is worse than no log, because it
  looks complete.
- **The entry is emitted to observers before being stored.** So the dashboard's
  stream and the node's log come from the same object — there is no second event
  system to drift out of sync with what actually happened.

`AUDIT_RETENTION` is 512:

```rust
/// Retention window for the per-node audit log.
///
/// The log is append-only, but not unbounded — a long-running demo would
/// otherwise grow it without limit. Oldest entries are dropped first and the
/// drop count is reported in every snapshot, so a truncated log is visibly
/// truncated rather than quietly incomplete.
const AUDIT_RETENTION: usize = 512;
```

### Q39. What is `impl Into<String>` in those constructors?

```rust
pub fn review(reason: impl Into<String>) -> Self {
    ReasoningOutcome::NeedsHumanReview {
        reason: reason.into(),
    }
}
```

`impl Trait` in argument position means "any type implementing this trait," resolved
statically. `Into<String>` is implemented by `&str`, `String`, `Cow<str>`, and
others, so all of these compile:

```rust
InferenceOutcome::review("the model server is down");
InferenceOutcome::review(format!("scorer exceeded {}ms budget", ms));
```

Without it, the first call needs `.to_string()` at every site. It is an ergonomics
choice with no runtime cost — monomorphised, and `impl Into<String> for String` is
the identity.

### Q40. What is `impl FnMut` in `broadcast_to_all`?

```rust
/// Fan a message out to every live node. Used by the metabolic sweep.
pub fn broadcast_to_all(&self, mut make: impl FnMut() -> Message) -> usize {
    let targets: Vec<mpsc::UnboundedSender<Message>> = {
        let g = read_guard!(self.mailboxes);
        g.values().map(|e| e.tx.clone()).collect()
    };
    let mut delivered = 0;
    for tx in targets {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        if tx.send(make()).is_err() {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        } else {
            delivered += 1;
            self.messages_sent.fetch_add(1, Ordering::Relaxed);
        }
    }
    delivered
}
```

A closure, taken as a *factory*. Rust has three closure traits by how they treat
captured state: `Fn` (borrows immutably, callable many times), `FnMut` (borrows
mutably, callable many times), `FnOnce` (consumes, callable once).

**Why a factory rather than a `Message` to clone?** Because `Message` is not `Clone`
— it cannot be. `Inspect` and `Retrieve` carry `oneshot::Sender`s, and a oneshot
sender is by definition single-use. A factory sidesteps that: each call makes a
fresh message. The metabolic sweep passes `|| Message::MetabolicTick`.

There is one subtle thing here worth noticing, because an interviewer might: the
senders are collected into a `Vec` *inside a block*, so the read guard is dropped at
the closing brace, before any `send` happens. Sending while holding the registry
lock would serialise the whole fan-out behind a lock that every node needs in order
to make progress. The explicit scope is doing real work.

### Q41. What does `derive` actually do, and what is the trap in it?

`#[derive(...)]` generates a trait implementation structurally.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default,
         serde::Serialize, serde::Deserialize)]
pub enum Boundary {
    #[default]
    Paragraph,
    Sentence,
    Word,
    Hard,
}
```

The trap: **derived `Ord` on an enum follows declaration order.** Not alphabetical,
not by discriminant value you assigned, not by name — the order the variants are
written in the source.

Here that is exploited deliberately, and the comment says so:

```rust
/// How a chunk's end was chosen. Ordered worst-last, so the weakest boundary inside a
/// chunk is the `max` of its parts.
```

`Paragraph < Sentence < Word < Hard`, so finding the weakest boundary in a merged
chunk is `parts.iter().max()`. The ordering is the algorithm.

And it bit, elsewhere: `EdgeType` is declared in a different order than alphabetical,
so `UsedDevice < UsedCard`. A test that assumed alphabetical ordering of a sorted
edge histogram was wrong for a reason that had nothing to do with the test's subject.
The lesson to state: **a derive is a real implementation with real semantics.** If
you are going to depend on `Ord`, read the variant order and write a test that pins
it.

### Q42. What is `#[serde(tag = "...")]`?

Serde's representation control for enums. By default, an externally-tagged enum
serialises as `{"EdgeAdded": {"peer": "u1", ...}}` — a single-key object wrapping the
payload. That is awkward for a TypeScript consumer, which wants a discriminated
union.

```rust
#[serde(tag = "event")]
pub enum Event { /* ... */ }
```

produces `{"event": "EdgeAdded", "peer": "u1", ...}` — flat, with a discriminant
field. In TypeScript that is directly `switch (e.event)`, and the frontend's union
type maps one-to-one.

`ObservabilityEvent` uses `tag = "type"`. Two different tag names is mild
inconsistency; the reason is that they are consumed in different places — `Event`
inside an audit entry, `ObservabilityEvent` on the WebSocket — and each name reads
better in its own context.

### Q43. Why is `Memory` held inline rather than behind an `Option`?

```rust
/// Non-empty only on [`EntityType::Memory`]. Held inline rather than behind an
/// `Option` because `Vec::new()` does not allocate, so an entity node pays two
/// null pointers for it and no branch.
mem: Memory,
```

`Memory` is two `Vec`s. An empty `Vec` in Rust does not allocate — it is a dangling
pointer, a zero length, and a zero capacity. So a `User` node carrying an unused
`Memory` costs six machine words of stack and **zero heap allocations**.

`Option<Memory>` would add a discriminant and, more importantly, a branch at every
access site. The inline version has the same cost and no unwrapping.

This is a good small answer to "did you think about memory layout," and the honest
framing is that it is a micro-decision with a clear argument — not that it was
measured.

### Q44. What is `pub(crate)`, and how is visibility used as a design tool?

Rust visibility is a ladder: private (default, module-only), `pub(super)`,
`pub(crate)`, `pub`. The codebase uses the rungs deliberately:

| Item | Visibility | Why |
| --- | --- | --- |
| `CognitiveNode::new` | private | Nodes may only be created by `spawn_node`, which registers the mailbox first |
| `spawn_node` | `pub(crate)` | Internal to the engine; outside callers go through `Graph` |
| `GraphRegistry::register` | `pub(crate)` | Only `spawn_node` registers; an outside caller could install a mailbox with no actor behind it |
| `GraphRegistry::message_handled` | `pub(crate)` | Only an actor may decrement the in-flight counter. Public would let anyone corrupt quiescence |
| `GraphRegistry::send` | `pub` | The intended cross-boundary operation |
| `GraphRegistry::note_pruned` | `pub(crate)` | Only the prune path may count a prune |

That last row is the one with a story. Three different things deregister a node: a
metabolic prune, a broadcast shutdown, and a node whose senders all went away.
Counting all three as prunes made `stats().pruned` equal to the number of nodes ever
torn down:

```rust
/// Give up a node's address. Purely a removal — it does **not** count a prune.
///
/// Three different things deregister: a metabolic prune, a broadcast shutdown,
/// and a node whose senders have all gone away. Counting all three as prunes
/// made `stats().pruned` equal to the number of nodes ever torn down, so a
/// report line reading `pruned 4213` described a graph reset rather than
/// anything metabolism did. [`note_pruned`](Self::note_pruned) is the prune
/// counter, and only the prune path calls it.
pub(crate) fn deregister(&self, id: &str) {
    let mut g = write_guard!(self.mailboxes);
    g.remove(id);
}
```

A metric that counted the wrong thing, found by splitting one function into two and
restricting who can call the counter. That is visibility as a correctness tool, not
as encapsulation hygiene.

---

# Part III — Level 1, continued: types, errors, and the build

### Q45. `Option` versus `Result` — when is each right?

Both are enums. The distinction is semantic and the compiler cannot check it for
you, so it is a real design question.

- `Option<T>` — **absence is normal**. Nothing went wrong; there just isn't one.
- `Result<T, E>` — **something failed, and the caller may care why**. There is an
  error value carrying information.

The codebase uses `Result` exactly once in its public inference surface, and it is
instructive where.

`ModelRuntime::complete` returns `Result<String, RuntimeError>`, because a backend
*call* can genuinely fail — a queue is full, a socket is closed, the API returned
403. Those are not domain answers; they are facts about the machinery, and the caller
(the `Scorer` implementation) turns them into a domain answer:

```rust
Err(RuntimeError::Overloaded { queued }) => InferenceOutcome::review(format!(
    "inference queue full ({queued} waiting); refusing to score rather than \
     queueing without bound"
)),
```

At the *domain* boundary — `Scorer::score`, `Reasoner::reason` — there is no
`Result` at all. Failure is an outcome:

```rust
pub enum InferenceOutcome {
    Scored { fraud_score: f32, rationale: String, signals: Vec<String> },
    /// The terminal state for anything unparseable, non-finite, timed out, or
    /// otherwise not trustworthy. Never a panic, never a silent 0.0.
    NeedsHumanReview { reason: String },
}
```

**Why this is the important structural decision:** a `Result` invites `?` and
`.unwrap()`. Both propagate the failure *upward*, out of the decision path, to
somewhere that does not know the entity exists. A fraud decision that fails is not a
failed function call — it is a decision that a human needs to make about a specific
account. Putting it in the type means the compiler will not let the caller proceed
without handling it, and `unwrap` on it is not even expressible without a deliberate
`unreachable!`.

**The rule to state:** `Result` for machinery, a domain enum for outcomes. The
`Result` never escapes the adapter layer.

### Q46. What is the `?` operator, and why is it rare here?

`?` on a `Result` returns early with the error if it is `Err`, or unwraps the `Ok`
value if not. It is the idiomatic way to propagate errors.

It appears in the inference crate — in `TcpStream::connect`, `read_to_string`, and
`serde_json::from_str` calls inside the HTTP adapter — and essentially nowhere in the
engine. That is a deliberate asymmetry: the adapter layer is allowed to give up on a
transport, and the engine is not allowed to give up on a decision.

**A caution worth knowing** because it comes up in reviews: `?` in a loop that the
caller depends on for progress is a subtle early-exit. `retrieve_many` uses an
explicit `Err(_) => break` instead, which reads as the deliberate choice it is:

```rust
match tokio::time::timeout_at(deadline, rx).await {
    Ok(Ok(chunks)) => { /* ... */ }
    Ok(Err(_)) => break,
    Err(_) => break,
}
```

The `retrieve_many` note in the registry says the quiet part: the deadline is
**shared** across all nodes, so one slow node cannot multiply the timeout by the node
count. A per-node `?` here would have been exactly that bug.

### Q47. Rust strings are UTF-8. Where does that bite?

Everywhere text is truncated, and this codebase has a function whose entire existence
is that bite:

```rust
/// Truncate to `max` characters, appending `…` if anything was cut.
///
/// By character, not by byte. `&s[..400]` panics when byte 400 lands inside a
/// multi-byte sequence, and an ingested document containing an em-dash or a
/// non-Latin script is entirely ordinary. So the obvious version of this function
/// is a panic on valid input, reached without a single `unwrap` — which is why
/// every externally-sourced string that goes into a prompt, an audit entry, or a
/// rendered answer passes through here.
pub fn clip_chars(s: &str, max: usize) -> String {
    let mut cut = None;
    for (n, (byte_idx, _)) in s.char_indices().enumerate() {
        if n == max {
            cut = Some(byte_idx);
            break;
        }
    }
    match cut {
        Some(idx) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}
```

Read the mechanism: `char_indices()` yields `(byte_offset, char)` pairs. After `max`
*characters*, you have the byte offset where the next character begins — which is by
construction a character boundary. Slicing there is safe.

**This is the answer to "the project has a no-panic rule, so where could it still
panic?"** — a UTF-8 boundary panic is not reachable through an `unwrap`. It is
reachable through the perfectly reasonable-looking `s[..n]`. That is the class of
failure the rule is really about: not the punctuation, but the assumption.

There is a test pinning it, and the test's comment is the point:

```rust
#[test]
fn an_oversized_fragment_is_clipped_on_a_char_boundary() {
    // Ingested text is external input. The byte-slicing version of this panics
    // on a document containing an em-dash.
    let t = task("q", &[("d#0", &"é".repeat(4_000), 0.9)]);
    let prepared = t.prepared();
    assert!(prepared[0].text.chars().count() <= MAX_FRAGMENT_CHARS + 1);
    assert!(prepared[0].text.ends_with('…'));
}
```

### Q48. What is the difference between `.get(..n)` and `[..n]`?

`[..n]` panics on a bad index or a non-boundary. `.get(..n)` returns `Option<&str>` —
`None` instead of a panic. `clip_chars` uses the index-tracking approach because it
needs to *know* whether it was cut (to append the ellipsis), and `.get` would make
that a second query. Where the code does not need to know, it uses `.get`:

```rust
// `s.get(..n)` rather than `s[..n]`: external text can put a byte
// offset inside a multi-byte character, and indexing there panics.
```

**The general rule:** indexing is for when you have proven the index is valid.
`.get` is for when the index came from outside your control or from arithmetic you
would rather not prove. In a crate whose stated rule is "no panics on external
input," `.get` is the default and `[]` is the exception that needs a reason.

### Q49. What is a `const`, and when is it evaluated?

A `const` is inlined at every use site and evaluated at compile time, in the
const-evaluator. It has no address of its own unless you take a reference.

```rust
pub const EMBED_DIM: usize = SCALAR_BASE + SCALAR_SLOTS;
const EDGE_HIST_BASE: usize = EntityType::ALL.len();
const SCALAR_BASE: usize = EDGE_HIST_BASE + EdgeType::ALL.len();
const SCALAR_SLOTS: usize = 11;
```

`EntityType::ALL.len()` is a compile-time call. So `EMBED_DIM` is 24 — six entity
types plus seven edge kinds plus eleven scalars — computed by the compiler from the
*length of the enum's own array*, not written as a literal.

`static` is the other option: one address, one instance, lazily or eagerly
initialised. `const` is used for these numbers because a `usize` copy is free and
there is nothing to share.

**Why this matters here:** the constant is *derived* from the schema, which means
adding a seventh `EntityType` cannot silently leave `EMBED_DIM` wrong. And the doc
comment says what the hand-written version would have been:

```rust
/// Derived from [`EntityType::ALL`] and [`EdgeType::ALL`] rather than written down,
/// because the hand-written version is an index-out-of-bounds panic waiting for
/// whoever adds the next variant — and it would fire from inside a node's handler,
/// where a panic takes the actor down and every message queued behind it with it.
```

That last clause is the good part of the answer. A panic inside a node's handler does
not just fail one operation — the task unwinds, the mailbox receiver is dropped, and
every message queued behind it is abandoned. The in-flight counter then never reaches
zero and `quiesce` hangs. So a small constant being wrong becomes an engine-level
failure. Derive it instead.

### Q50. What is a *derived* constant, more generally?

The pattern: express a count in terms of the data structure it counts, so the count
cannot drift.

```rust
pub const ALL: [EntityType; 6] = [ /* ... */ ];
```

The array length is checked by the compiler against the initialiser, and `ALL.len()`
feeds `EDGE_HIST_BASE`. There is exactly one place a variant list is written down, and
everything downstream reads it.

The same discipline appears in the eval harness's sweep floor: `SWEEP_END_PCT` is
computed from `UNCORROBORATED_CEILING` rather than set to a literal 95 — see
[Q98](#q98-there-is-a-46-floor-in-the-sweep-what-is-it).

### Q51. `Display` versus `Debug` — why implement both?

`Debug` is for developers; it is what `{:?}` prints and what is derived for most
types. `Display` is for users; it is what `{}` prints.

Both appear on the domain enums because they are displayed *in different places*:

```rust
impl std::fmt::Display for EntityType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
```

Plus an inherent `as_str(self) -> &'static str`. The reason for having both is
allocation:

- `Display` writes directly into the formatter — no allocation, ideal in a loop.
- `as_str` gives a `&'static str` for contexts that need a borrow: serde field
  names, match arms, comparison against a stored string.

`to_string()` on top of `Display` allocates; `as_str` does not. So `as_str` is the
one used in hot paths, and `Display` exists so `format!("{kind}")` works in the
places where readability wins.

`EdgeType` has the same pair, and the `as_str` strings are the exact strings that
appear in `edge_histogram` — which is a `BTreeMap<String, usize>`:

```rust
pub edge_histogram: BTreeMap<String, usize>,
```

That is worth noticing. The histogram is keyed by string rather than by `EdgeType`
because it is serialised into the audit log and sent over the wire, where a string is
self-describing. The cost is that nothing prevents a typo in a key — a real, if small,
trade in favour of a readable audit trail.

### Q52. What is `OnceLock`, and where does it appear?

`OnceLock<T>` is a cell that can be written once and read many times, safely, after
its single initialisation. The first `set` wins; later ones fail and return the value
back. Reads return `Option<&T>`.

The server uses one for the scenario fixture:

```rust
pub struct Session {
    pub graph: Arc<Graph>,
    // ...
    pub planted: OnceLock<Planted>,
}
```

The scenario is planted *after* the engine is built, because building the engine
starts tasks and the planted fixture is data, not construction. But once planted, it
is read-only for the session's life and read from several handlers concurrently.

**Why not `RwLock<Option<Planted>>`?** Because the write happens exactly once, at a
known point, and after that every access is a read. `OnceLock` encodes that — no lock
on the read path, and the "was it ever set" question becomes a type-level question. In
the lock version, a reader has to *think* about whether it might be unset.

**Why not `lazy_static` or a global?** Because the server can hold two sessions
across a `reset()` — a global would make the second one fail or, worse, silently
return the first one's fixture.

### Q53. What is the `Default` trait, and why implement it by hand versus deriving?

`Default` gives a type a "zero-like" value. Deriving it requires every field to have
one.

The configs derive it because their defaults *are* the recommended configuration and
each field's default is meaningful on its own. But `ExtractiveReasoner` implements it
by hand:

```rust
impl Default for ExtractiveReasoner {
    fn default() -> Self {
        Self::new()
    }
}
```

with `new()` setting `fragments: 3`. Deriving would require `usize: Default`, which is
0 — and a reasoner that quotes zero fragments would always return
`NeedsHumanReview`. **A derived default would be a broken default.** The hand-written
version routes to `new()`, so `Default::default()` and `new()` cannot disagree.

**The rule:** derive `Default` when the field-wise zero is the sensible configuration;
write it by hand when the sensible value is not zero, and route it through the
constructor so there is one source of truth.

### Q54. What is `#[cfg(test)]` and `#[cfg(feature = "...")]`?

Compile-time conditional inclusion. `#[cfg(test)]` includes a module only in test
builds; `#[cfg(feature = "llama")]` includes it only when the feature is enabled.

Both are used here, and `#[cfg(feature)]` is the more interesting one because it
governs what the binary can even do:

```rust
#[cfg(feature = "llama")]
pub mod llama;

#[cfg(feature = "api")]
pub mod api;
```

Whereas `ollama` and `http` are unconditional modules, because they are plain HTTP
over `std::net` with no C dependencies — see
[Q56](#q56-why-is-a-local-model-server-included-by-default-but-an-api-client-behind-a-feature).

**The design rule this supports:** a cargo feature changes what is *compiled in*, not
what the program *does at runtime*. Which backend is used is a runtime flag — a spec
string. Those are different axes and conflating them produces the classic "I built it
one way and the docs describe another" bug.

There is a hard rule attached: **a spec naming a backend the binary was not built with
is an error, never a silent downgrade.** Asking for `llama:models/x.gguf` from a
binary without the feature must say so, not quietly fall back to rules. A silent
downgrade would make an evaluation report a lie about what produced it.

Tests are gated on the feature too, which is why `cargo test --workspace` and
`cargo test --workspace --all-features` are different runs and both are in `BUILD.md`.

### Q55. What does `Cargo.toml` at the workspace level actually do?

A virtual manifest: the root `Cargo.toml` declares the members and the shared
dependency versions, then each crate opts in.

```toml
[workspace]
resolver = "2"
members = [
    "crates/scg-cli",
    "crates/scg-core",
    "crates/scg-eval",
    "crates/scg-inference",
    "crates/scg-ingest",
    "crates/scg-server",
]

[workspace.package]
edition = "2021"
rust-version = "1.82"
license = "MIT"
version = "0.1.0"

[workspace.dependencies]
tokio = { version = "1", features = ["full"] }
```

Three things worth being able to explain:

- **`[workspace.dependencies]` with `serde = { workspace = true }` in members** gives
  one version for the whole workspace. Two crates cannot end up on different minor
  versions of serde with incompatible trait impls — a genuinely confusing class of
  error that this eliminates by construction.
- **`resolver = "2"`** is the feature-unification algorithm from edition 2021. In
  resolver 1, features were unified across all targets including dev-dependencies and
  build scripts, so a test-only feature could silently enable code in a release build.
  Resolver 2 scopes that correctly. It must be set explicitly in a virtual manifest.
- **`rust-version = "1.82"`** is the MSRV, and it was raised from `1.75` for a
  concrete reason: axum 0.8 requires ≥1.78. It is declared so that an old toolchain
  gives a clear error instead of a wall of syntax errors.

### Q56. Why is a local model server included by default but an API client behind a feature?

This is the single most practical decision in the build, and it starts from a wrong
assumption that is easy to hold.

**The wrong assumption:** "add `reqwest`, get HTTP, done." `reqwest` with rustls does
not avoid a C toolchain — rustls's default crypto provider compiles C and assembly. So
the obvious path to "call a model server" quietly requires the same build tools as the
thing it was supposed to avoid.

**The observation that fixes it:** a local model server on `http://127.0.0.1` needs no
TLS at all. TLS exists to protect a connection across an untrusted network. There is
no untrusted network on loopback. So a small HTTP/1.1 client over `std::net::TcpStream`
— send a request line, headers, a JSON body, read the response — covers the whole
local-model case with **zero added dependencies** and no C toolchain.

That path is unconditional. It ships in the default build:

| Backend | Built by default | Needs |
| --- | --- | --- |
| `rules` | yes | nothing |
| `extractive` | yes | nothing |
| `ollama` / plain HTTP | yes | a local model server |
| `llama:` (in-process GGUF) | no, `--features llama` | CMake + a C++ toolchain |
| `api:` (HTTPS) | no, `--features api` | a C toolchain (rustls) |

**The generalisable lesson**, and the reason this belongs in an interview answer:
"which features do I turn on" is often really "which build tools can this machine be
expected to have." The honest default is the one that works on a machine that has
Rust and nothing else. Everything above that is opt-in and documented.

### Q57. What does `[profile.release]` change, and why does it matter here?

```toml
[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 4
```

- `opt-level = 3` — maximum optimisation. Debug builds are roughly 20× slower here,
  which matters because the metabolic sweep and the brute-force vector index are hot
  loops.
- `lto = "thin"` — cross-crate inlining. The engine's hottest path crosses crate
  boundaries: `scg-core`'s node calls through `dyn Scorer` into `scg-inference`. Thin
  LTO is much cheaper to compile than full LTO and captures most of the benefit.
- `codegen-units = 4` — down from the default 16, trading parallel codegen for
  better optimisation.

**The honest framing:** none of these are tuned, because nothing has been benchmarked.
They are the standard "release build, please actually optimise" settings, and the
number that would justify changing them does not exist yet. Saying that is better than
inventing a rationale.

**And a real consequence:** every measurement command in `BUILD.md` uses `--release`.
A precision and recall figure taken from a debug build would report the detector's
quality as a function of how unoptimised the arithmetic was.

---

# Part IV — Level 2: async, threads, and the concurrency argument

This is the part where the project is most likely to be probed, because concurrency
is where designs that sound reasonable fall apart.

### Q58. What is `async`/`await` actually doing in Rust?

An `async fn` does not run when you call it. It returns a **future**: a value
representing work not yet done. Nothing happens until something polls it.

Under the hood, the compiler rewrites the function body into a state machine. Every
`.await` is a suspension point, and the future remembers where it stopped. Polling it
resumes from there.

The key difference from threads: **a future is not a thread.** A future does not have
its own stack, does not get scheduled by the OS, and does not run concurrently by
itself. Something has to poll it. That something is the runtime — here, tokio.

The critical property for this project: **a future only yields at an `.await`.** Between
two `.await`s, the code runs to completion on whatever thread is polling it. So if you
put a two-second blocking computation between two `.await`s, you occupy a runtime
worker thread for two seconds — and the runtime has a fixed, small number of those
threads.

### Q59. What happens if you block the async executor?

This is the bug that `scg-inference` exists to prevent, and the module doc states it
better than I can paraphrase:

```rust
//! `tokio::spawn` schedules a future onto the runtime's worker threads. A future
//! that blocks for two seconds inside `poll` does not yield — it *occupies* one of
//! those threads for two seconds. With four runtime workers and five nodes
//! reasoning at once, the executor stops making progress on everything else,
//! including the message passing every node depends on to make progress at all.
//! The graph appears to deadlock, and the cause is invisible in a flamegraph
//! because nothing is spinning.
```

That last sentence is the part to emphasise. A blocked executor does not look like a
deadlock — it looks like everything being slow at once, randomly, with no CPU
saturation to explain it. The nodes are waiting to be polled by threads that are busy
inside a model inference.

`llama.cpp` prediction is CPU-bound and blocking, and a small model on a modest CPU
takes on the order of seconds. So this is not a theoretical concern here; it is the
default outcome of the naive implementation.

### Q60. What are the three ways to do blocking work, and which is right?

There are exactly three, and the choice is the whole argument:

**1. `tokio::spawn`** — schedules *async* work onto the runtime. **Wrong here.** As
above: a future that blocks occupies a worker.

**2. `tokio::task::spawn_blocking`** — hands work to tokio's blocking pool. Would
work, and the module doc says so plainly. But:

```rust
//! `tokio::task::spawn_blocking` is the usual answer, and it would work, but its
//! pool grows to 512 threads by default. Handing a CPU-bound model an unbounded
//! thread count is how you get a machine that thrashes rather than one that queues.
```

512 threads each loading a model context is not a concurrency strategy, it is an OOM
with extra steps. The pool also is not sized by you and offers no backpressure signal
you can read.

**3. `std::thread::spawn`** — a dedicated OS thread pool you size yourself.
**Correct here.** The count is deliberately small:

```rust
/// Upper bound on workers.
///
/// Each worker holds its own model context; at a few gigabytes of weights and
/// several hundred megabytes of KV cache per context, the memory cost, not the
/// thread count, is the binding constraint.
pub const MAX_WORKERS: usize = 8;
```

with `DEFAULT_WORKERS = 2` and `QUEUE_PER_WORKER = 4`. So the default is two workers,
each holding one model context, and a bounded queue of four jobs per worker.

**The rule to state:** async for I/O-bound waiting; a bounded `std::thread` pool for
CPU-bound work with an expensive per-worker resource. `spawn_blocking` is for
*incidental* blocking — a short `File::read` — not for work whose concurrency has to
be bounded by something other than a guess.

### Q61. Why is the queue bounded, and what happens when it fills?

Bounded because unbounded queues convert a throughput problem into a memory problem,
and memory problems are discovered later and harder.

The queue is `DEFAULT_WORKERS * QUEUE_PER_WORKER` — four waiting jobs per worker — and
submission is non-blocking with an explicit shed:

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

Three distinct outcomes, three distinct meanings. `Full` means the system is at its
declared ceiling; `Closed` means it is shutting down. Both are visible in stats
separately, because they call for different responses: one means scale or shed, the
other means stop.

And the shed count is not an error counter:

```rust
/// Jobs refused because the queue was full. A non-zero value here is not an
/// error, it is the load ceiling doing its job.
```

That reframing matters. A queue that never fills under any load is a queue with no
ceiling, which is a different way of saying the system will accept work it cannot do
and get slower for everyone. Shedding is the correct behaviour and the counter exists
so nobody reads a non-zero value as a fault.

### Q62. What does the node do when the pool sheds?

It routes to review, with a reason that explains the situation:

```rust
Err(RuntimeError::Overloaded { queued }) => InferenceOutcome::review(format!(
    "inference queue full ({queued} waiting); refusing to score rather than \
     queueing without bound"
)),
```

This is the graceful-failure demonstration the Track 02 deliverable asks for. Under
saturation the system does not silently mark entities clean and it does not queue
forever — it says "I could not score this, a human should look" and records why.

### Q63. What is `abandoned` in the pool stats, and why track it?

```rust
/// Jobs whose caller gave up before the result was ready. A non-zero value is
/// the clearest signal that `inference_timeout` is set below what the backend can
/// actually deliver.
```

The mechanism: the node wraps its scoring call in `tokio::time::timeout`. On expiry
it stops waiting and returns a review outcome. But the worker thread is still running
the generation — `llama.cpp` offers no cancellation point.

```rust
if job.reply.is_closed() {
    // The caller gave up (node timeout) while this job was queued. Running
    // it would burn a worker slot for a result nobody will read, so skip it
    // and account for the waste instead of hiding it.
    self.counters.abandoned.fetch_add(1, Ordering::Relaxed);
    continue;
}
```

`is_closed()` on a `oneshot::Sender` is true when the receiver has been dropped. So
the *queued* jobs of a timed-out request are cheap to skip. The *running* one cannot
be stopped, and `shutdown()` says so honestly:

```rust
/// llama.cpp offers no cancellation point, so the honest bound on shutdown
/// latency is one generation.
```

Two things to take from this. First, a metric (`abandoned`) that tells you your
timeout is misconfigured relative to your hardware — which is a real operational
signal. Second, a refusal to pretend: the code does not claim cancellation it cannot
deliver, and it does not hide the work it wasted.

### Q64. Why is the pool's channel a tokio channel if the threads are plain OS threads?

The field's doc comment answers this exactly, and it is the best example in the
codebase of a trait bound propagating into an implementation choice:

```rust
/// A tokio channel rather than `std::sync::mpsc::sync_channel`, for one
/// specific reason: `Scorer` requires `Send + Sync`, so every field reachable
/// from a shared `&ModelScorer` has to be `Sync`. `tokio::sync::mpsc::Sender`
/// is unambiguously both, and its `try_send` gives exactly the shed-on-full
/// behaviour a bounded queue needs. The receiving end is bridged back to
/// blocking threads with `blocking_recv`.
jobs: mpsc::Sender<Job>,
```

The `Scorer` trait is behind `Arc` and shared by every node concurrently, so
`&ModelScorer` must be usable from many threads, so every field must be `Sync`.

`std::sync::mpsc::Sender` is `Send`. Its `Sync` status is the interesting part:

- `SyncSender` (the bounded one) is `Sync`.
- The unbounded `Sender` is `Send` but historically **not** `Sync`.

So the standard-library bounded channel would technically have worked, but the tokio
sender is unambiguous, and `try_send` gives the shed-on-full semantics directly
instead of an `Err(TrySendError::Full(..))` from `std::sync::mpsc` with slightly
different ergonomics. **Choosing the channel that is definitely `Sync` over the one
whose `Sync` status you would have to check** is the right instinct: the cost of being
wrong is a compile error at best and a subtle unsoundness argument at worst.

The bridge back to the blocking side is explicit and correct:

```rust
let job = {
    let mut guard = match rx.lock() { Ok(g) => g, Err(poisoned) => poisoned.into_inner() };
    guard.blocking_recv()
};
```

`blocking_recv` is the blocking-thread counterpart to `recv().await`. And its own
comment contains a genuine trap that makes for an excellent answer:

```rust
// `blocking_recv` panics if a tokio runtime context is present on the
// calling thread. There is none here: these are `std::thread` workers, and
// tokio's context is thread-local, so a freshly spawned OS thread never
// inherits one. Moving this loop onto `tokio::spawn` would both reintroduce
// the executor-starvation problem this crate exists to avoid *and* turn that
// note into a panic.
```

So the two mistakes are coupled: if you "improve" this by moving it onto `tokio::spawn`,
you get the starvation bug *and* a runtime panic, and the panic is the friendlier of
the two outcomes. Tokio's runtime context is thread-local, which is exactly why a
fresh OS thread has none.

### Q65. What is the guard scoping for in `worker_loop`?

```rust
// Scoped so the guard is released *before* the prediction runs. Holding it
// across `complete` would serialise the pool into a single worker while
// looking, in the code, exactly like a pool.
```

The lock in question is the mutex around the runtime. If the guard were held while
inference ran, the pool would have N threads all waiting for one lock and only one
ever generating — a pool with the appearance of parallelism and none of the substance.

This is a class of bug that is invisible in review, because the code has all the right
pieces: a thread spawn loop, a work queue, N workers. The serialisation is in a scope
that is three lines wider than it should be.

**The general rule:** a mutex guard's scope is the concurrency policy. Tighten it to
the smallest region that needs the protected value, and if you find yourself holding a
guard across an `.await` or a long call, that is the bug.

### Q66. Why `mpsc::unbounded_channel` for mailboxes rather than bounded?

`mpsc` is **m**ulti-**p**roducer, **s**ingle-**c**onsumer. Many senders, one receiver.
That is exactly an actor's mailbox.

**Unbounded** is the load-bearing choice, and the reasons are two structural
guarantees, not a memory preference:

```rust
/// Mailboxes are unbounded on purpose. With bounded channels, `send` blocks
/// when a mailbox is full, and two nodes each blocked sending to the other's
/// full mailbox deadlock permanently. Unbounded trades memory for a
/// structural guarantee that no node-to-node send can ever block, which
/// also keeps this function synchronous — so the lock guard provably never
/// spans an await.
```

**Guarantee 1: no node-to-node deadlock.** With a bounded mailbox, node A filling
node B's mailbox while B fills A's is a permanent deadlock. Ring topologies and
cascades are exactly the shape where this happens. Unbounded removes it — `send`
always succeeds.

**Guarantee 2: `send` stays synchronous, so no lock guard spans an await.** This is
the subtler and more valuable one. `GraphRegistry::send` takes a read guard on the
mailboxes map, clones the sender, drops the guard, then sends:

```rust
pub fn send(&self, to: &str, msg: Message) -> bool {
    let tx = {
        let g = read_guard!(self.mailboxes);
        g.get(to).map(|e| e.tx.clone())
    };
    match tx {
        // ...
    }
}
```

If sending could block, this function would have to be `async`, and then the guard
question becomes live: holding a `std::sync::RwLock` read guard across an `.await` is
at best a compile error (the guard is not `Send`) and at worst a deadlock. Keeping
`send` synchronous means the guard is provably confined to two statements.

**The trade being made:** unbounded memory growth if one node's mailbox is flooded.
That is a real risk and the honest answer is that it is mitigated by the propagation
controls — the epsilon, the depth cap, and the per-node diagnosis budget — rather than
by the channel. A bounded channel would trade a memory risk for a liveness risk, and a
deadlocked graph is worse than a large one.

### Q67. `oneshot`, `broadcast`, and `mpsc` — which is which?

Three channels, three shapes, three purposes:

| Type | Producers | Consumers | Used for |
| --- | --- | --- | --- |
| `mpsc::unbounded_channel` | many | one | Mailboxes. Every node has exactly one. |
| `oneshot::channel` | one | one | The ask pattern: `Inspect`, `StoreChunk`, `Retrieve`, and the pool's job replies. One send, one receive. |
| `broadcast::channel` | many (`&self`) | many | Observability: `NodeSpawned`, `AuditAppended`, `ConfidenceChanged`. |

`oneshot` is what makes the ask pattern expressible without any shared state: create a
channel, put the sender in the message, await the receiver.

`broadcast` is for observability, and its capacity and semantics are a deliberate
choice:

```rust
/// Capacity of the observability broadcast. A consumer that falls this far behind
/// is dropped rather than applying backpressure to the engine.
pub const OBSERVER_CAPACITY: usize = 16_384;
```

**Why drop rather than backpressure?** Because the engine's job is detection, not
dashboard rendering. If the WebSocket client stalls, the correct behaviour is to lose
that client's stream — not to slow down fraud reasoning so a browser can keep up. A
`broadcast` receiver that lags by more than the capacity gets `RecvError::Lagged(n)`,
which the consumer handles by reporting the gap and continuing.

That is a priority statement encoded in a channel choice: **reasoning must never be
blocked by observation.**

### Q68. What is the ask pattern, mechanically?

Four steps:

1. Create a `oneshot` channel: `let (tx, rx) = oneshot::channel();`
2. Put `tx` inside a message and send it: `Message::Inspect { include_audit, reply: tx }`
3. Await `rx` with a timeout.
4. Handle all four failure combinations.

```rust
match tokio::time::timeout(Duration::from_secs(10), rx).await {
    Ok(Ok(snap)) => Some(*snap),
    // Node exited before replying, or took implausibly long. Either way
    // there is no snapshot; the caller decides what that means.
    Ok(Err(_)) | Err(_) => None,
}
```

The four combinations, spelled out because an interviewer may ask:

| Outer (`timeout`) | Inner (`oneshot`) | Meaning |
| --- | --- | --- |
| `Ok` | `Ok` | Normal — a snapshot |
| `Ok` | `Err` | The node exited and dropped its sender before replying |
| `Err` | — | The node is alive but took longer than 10 seconds |
| — | — | The send itself failed (`send` returned false) |

The last one is handled before the timeout even starts: `if !self.send(...) { return None; }`.

**Why a timeout at all?** Because an actor that is wedged — a scorer that never
returns, a handler in an infinite loop — would otherwise hang the caller forever. With
the timeout, a wedged node is a `None` and a gap in the report, not a hung harness.

Note also that all failure paths collapse to `None`. That is right here because
`Option<NodeSnapshot>` already models "no snapshot available, for any reason," and the
caller genuinely cannot do anything different with the four cases. Collapsing is only
wrong when the cases need different handling.

### Q69. Why is `inspect_all` chunked?

```rust
/// Snapshot every live node.
///
/// Chunked rather than fanned out all at once: a 50k-node graph would otherwise
/// put 50k `oneshot` channels and 50k in-flight messages into the registry in a
/// single call, which is a memory spike and an unbounded burst at the nodes
/// rather than a measurement.
```

Same pattern as `inspect`, repeated in batches. Each chunk awaits its results before
starting the next, so the number of simultaneously in-flight asks is bounded by the
chunk size — 1024 — regardless of how large the graph is.

**The general principle:** a fan-out over an unbounded collection is an unbounded
resource allocation. Chunking turns it into a bounded one with the same total cost.
The alternative — a semaphore — would work too, but chunking is simpler and the
ordering is deterministic.

### Q70. What is `timeout_at` and why is `retrieve_many` using it?

`timeout` gives each operation its own timeout. `timeout_at` takes an absolute
deadline, so many operations share one budget.

```rust
// One shared deadline for every node, rather than a per-node timeout that
// multiplies with the number of nodes.
let deadline = tokio::time::Instant::now() + self.retrieve_timeout();
```

If retrieval had a per-node timeout, asking 400 memory nodes would allow 400 ×
timeout — a hard bound that scales with the graph. With a shared deadline, the
question "how long can a retrieval take" has an answer that does not depend on graph
size.

**This is the difference between a bound and a bound per call,** and it is a good
answer to "what's the worst case here." For any fan-out operation, the worst case must
be stated in absolute terms, not per-item terms.

### Q71. What is the in-flight counter and why is the ordering so specific?

An `AtomicUsize` tracking how many messages are queued or being handled. It is what
`quiesce` waits on, and `quiesce` is what tells the eval harness that a cascade has
finished and the measurement can begin.

```rust
/// Incremented by the sender before the message enters the channel, and
/// decremented by the receiving actor only *after* its handler returns. A
/// handler that sends three new messages therefore increments to 4 before
/// dropping to 3, so the counter can never bottom out mid-cascade.
in_flight: AtomicUsize,
```

Walk through a cascade to see why the ordering is the entire correctness argument:

- A handler for a message currently counted as 1 sends three messages. Before they
  enter their channels, the counter is incremented three times: **4**.
- The handler returns. Its own message is decremented: **3**.
- Each of the three is received, handled, and decremented. If one of them spawns more,
  the increment happens before its parent's decrement, so the counter never reaches 0
  while work is still pending.

The alternative ordering — increment on *receive* — has a window where the counter can
hit zero with messages already in channels but not yet received. `quiesce` would
observe a false settle and the harness would measure a partially-propagated graph.
That is the worst possible bug for this project: silently wrong measurements.

`SeqCst` on the counter: the strongest ordering. Relaxed would be sufficient for a
plain counter, but the counter's *value* is an ordering token — `quiesce` reads it to
decide that observed effects are complete. The increments and decrements need to be
totally ordered with respect to the message sends for the argument above to hold.
`SeqCst` is what makes that argument true rather than merely plausible, and the
acquire/release levels on a handful of operations per message would in practice be
equivalent — `SeqCst` is chosen for the strength of the argument, not the strength of
the hardware requirement.

### Q72. What is `quiesce` waiting for, and what is the subtlety?

It polls the in-flight count until it sees zero several times in a row:

```rust
pub struct QuiesceResult {
    pub settled: bool,
    pub elapsed: Duration,
    pub peak_in_flight: usize,
    pub residual_in_flight: usize,
}
```

Three fields worth explaining:

- **`stable_polls`** — it does not accept a single zero as proof. A cascade that
  briefly empties between two waves would otherwise read as settled. Requiring
  several consecutive zeros rules that out.
- **`peak_in_flight`** — how large the cascade got. Reported because it is a property
  of the *graph's* behaviour, and a peak of 40,000 on a signal that should ripple to
  a few hundred is a finding in itself.
- **`residual_in_flight`** — what is left when it gives up. This is where
  `abandon_queued` earns its place.

Without the exit-path drain, a node that returns from its loop with messages still
queued abandons their increments permanently. The counter acquires a floor above zero,
`quiesce` never settles, and the harness fails a run that was completely fine. The
node-side comment is blunt about the consequence:

```rust
/// But it means dropping the receiver with messages still queued
/// abandons their increments permanently — `in_flight` acquires a floor above
/// zero, `quiesce` never sees the zero it requires, and the eval harness fails
/// a run that was fine. So the exit paths drain instead of dropping.
fn abandon_queued(&mut self) {
    self.inbox.close();
    while self.inbox.try_recv().is_ok() {
        self.registry.message_handled();
    }
}
```

`inbox.close()` stops new sends, then `try_recv` drains what is already there,
decrementing each. Note `try_recv` not `recv` — this is a synchronous drain on the way
out, not an await.

**This is the best answer in the project to "give me an example of a bug you found by
reasoning rather than testing."** The counter's ordering guarantee creates an
obligation at every exit path; the drain is where that obligation is honoured. Three
exit paths in `live()` — `Shutdown`, `Flow::Stop`, and the channel closing — all call
it.

### Q73. Why is the counter decremented *after* the handler, not before?

Look at the order in `live()`:

```rust
Message::Event(ev) => {
    let flow = self.handle(ev).await;
    self.registry.message_handled();
    if let Flow::Stop(reason) = flow {
        self.depart(&reason);
        self.abandon_queued();
        return;
    }
}
```

`message_handled()` is called after `handle` returns. So the node that is currently
reasoning is counted as in-flight for the whole duration of its work — including the
model call.

**Why:** because "quiesced" must mean "all effects have been applied," not "all
messages have been received." If the decrement came first, a node could be
mid-inference, having already told its neighbours about a belief change, and the
counter would read zero. An eval harness that measured there would sample a graph
whose state is still settling.

Same reasoning for `Inspect`: the reply is sent before `message_handled()`, so the
snapshot the caller receives is taken while the node still counts as busy. A snapshot
cannot be a mixture of pre- and post-decrement state.

### Q74. What is `AtomicUsize` versus `Mutex<usize>`?

An atomic is a value with hardware-supported indivisible read-modify-write operations.
A mutex is a lock. For a single counter, the atomic wins on every axis: no lock, no
blocking, no poisoning, and `fetch_add` returns the previous value so you can observe
without a separate read.

The registry has four:

```rust
messages_sent: AtomicUsize,
undeliverable: AtomicUsize,
in_flight: AtomicUsize,
pruned: AtomicUsize,
```

All plain counters, all updated with `fetch_add`. `Ordering::Relaxed` for the
statistics — they are observations, and a slightly stale read is fine. `Ordering::SeqCst`
for `in_flight`, because it is not an observation, it is a synchronisation token.

**The distinction to draw:** the ordering parameter is not a performance knob to
loosen until something breaks. It encodes what the value is *for*. Statistics can be
relaxed; a synchronisation primitive cannot.

### Q75. Why `RwLock` and not `Mutex` for the mailbox map?

`RwLock` allows many concurrent readers *or* one writer. `Mutex` allows one accessor of
any kind.

The mailbox map's access pattern is overwhelmingly reads: `send` reads it, `contains`
reads it, `inspect_all` reads it. Writes happen only on `register` and `deregister` —
node creation and teardown, which are rare relative to messaging.

**The honest caveat:** read-preferring `RwLock` implementations can starve writers
under continuous read load. Here the reader path is short — clone a sender, drop the
guard — and writes are rare, so the risk is low. A `parking_lot::RwLock` would be
faster, but the standard library's is one fewer dependency and this has never been
benchmarked. Say that.

### Q76. What is the `Arc<RwLock<Arc<Session>>>` in the server? Two `Arc`s looks like a mistake.

It is not, and it is one of the sharper pieces of Rust in the project.

```rust
pub struct AppState {
    session: Arc<RwLock<Arc<Session>>>,
    // ...
    generation: AtomicU64,
}
```

**What it buys:** an HTTP handler needs a consistent view of the session for the
duration of its work. If it took a lock on the `Session` itself, every read would hold
that lock — and a scenario reset would block behind every in-flight request.

With the inner `Arc`, a handler does this:

1. Take the read guard.
2. Clone the inner `Arc<Session>` — one atomic increment.
3. **Drop the read guard.**
4. Use the session, holding no lock at all.

A reset builds an entirely new `Session` and swaps it in with a write lock held for the
duration of one pointer assignment. Any request that already cloned the old `Arc` keeps
using it — and that session stays alive until the last such request finishes, because
it is refcounted. **No request is ever blocked by a reset, and no request ever sees a
half-reset session.**

**Why not `ArcSwap`?** It is the library built for exactly this and it avoids the write
lock. But the write happens only on an explicit reset, so the contention the write lock
could cause is negligible, and it is one fewer dependency.

**Why not just lock the session?** Because then a long-running request holds a lock that
blocks resets, and a reset holds a lock that blocks requests. The double-`Arc` turns a
mutual exclusion problem into a pointer swap.

The `generation: AtomicU64` is the companion: it increments on reset so the WebSocket
layer can tell a client that its stream predates the current session and should be
refreshed, rather than silently mixing two graphs' events.

### Q77. What is `MissedTickBehavior::Skip`?

tokio's interval timers have a policy for what to do when a tick is late. The default
is `Burst`: if the task was busy for three intervals, it fires three times
immediately to catch up.

```rust
let mut ticker = tokio::time::interval(self.cfg.metabolism.tick);
// If the sweep is slower than the tick, do not queue up a backlog of sweeps.
ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
```

`Skip` drops the missed ticks and waits for the next aligned one. **Why this is right:**
a metabolic sweep is idempotent-ish decay — doing it twice in a row applies the decay
twice, which is not the same as applying it once over twice the time. A burst of
catch-up sweeps would over-decay every node, which is a silent distortion of exactly
the quantity being measured.

The general rule: **catch-up is correct for work whose value is per-tick (a counter
flush) and wrong for work whose value is per-unit-time (decay).** Get it backwards and
you get a bug that only appears under load, which is the worst place to find one.

### Q78. What is `tokio::select!` with `biased;` for?

`select!` races futures and runs whichever completes first. By default it picks
**randomly** among the ready branches, to avoid starvation.

`biased;` makes it check branches in source order. That is used where an ordering
matters — a shutdown branch before a work branch, so a shutdown is never starved by a
continuously-ready work branch. Random selection would give a shutdown signal a
roughly fair chance per poll, which under a busy loop can take a long time to win;
`biased` makes it deterministic and immediate.

**When not to use `biased`:** when the branches are peers. Biasing a loop that reads
from two equal-priority sources starves the second one permanently.

### Q79. What is a `JoinHandle`, and why keep them?

`std::thread::spawn` returns a `JoinHandle<T>`. Keeping them lets you wait for the
thread to finish:

```rust
workers: Vec<std::thread::JoinHandle<()>>,
```

Shutdown drops the job sender (so every worker's `blocking_recv` returns `None` and
the loop exits), then joins each handle. **Why join rather than just dropping:** because
"the process is exiting" and "the workers have stopped" are different states, and the
window between them is where a worker holds gigabytes of model weights. Joining is
waiting for the memory to actually be released.

Note the honesty about the bound: a worker mid-generation finishes that generation
first, because there is no cancellation point. So shutdown latency is up to one
generation, and the code says so instead of implying otherwise.

### Q80. What is a two-phase readiness handshake, and why does `start()` need one?

`start()` spawns workers and has to report success or failure. The complication: a
worker may fail *after* being spawned, when it tries to load the model.

The mechanism, from the pool's `start()`:

1. Create a `std::sync::mpsc::channel::<Result<String, RuntimeError>>()` — the
   readiness channel. This is a *blocking* channel, deliberately, because the startup
   path is synchronous (no model loaded yet means no async work).
2. Spawn each worker, giving it a clone of the readiness sender.
3. Each worker attempts its load, then sends one readiness message — `Ok(ready)` or
   `Err(reason)` — and only then enters its job loop.
4. `start()` blocks on receiving that many readiness messages.
5. If any reported an error, `start()` returns `Err`, dropping the job sender and
   joining the survivors before returning.

**The bug this prevents:** without it, `start()` returns `Ok` immediately after
spawning, the caller believes it has a working pool, and the first inference call fails
— or worse, hangs — with the failure surfacing far from its cause.

**The detail that is easy to get wrong:** the cleanup path on failure. The code
accumulates the first error and then deliberately joins the other workers before
returning:

```rust
// Two exits that both have to remember to free gigabytes of model weights
// is one exit too many.
```

And a panicked worker during load is treated as a load failure rather than being
allowed to propagate:

```rust
Err(_) => // the ready channel dropped without a message — that worker panicked
```

**The general shape to state:** when N components each acquire expensive resources and
any one can fail, startup must be all-or-nothing with an explicit rollback, and the
rollback must live in one place.

---

# Part V — Level 3: the engine itself

### Q81. Walk me through what happens when a chargeback lands.

This is the question the whole document exists to answer. Trace one signal end to end.

**1. The hard signal arrives at a node.**

```rust
Event::HardSignal { kind, magnitude } => {
    self.hard_signals
        .push(format!("{}={:.2}", kind.as_str(), magnitude));
    self.set_confidence(self.confidence.max(magnitude));
    self.diagnoses = 0;
    gate_eligible = true;
    structural_change = true;
    note = Some(format!("hard signal {kind}"));
}
```

Three things, and each is a decision:

- The signal is stored as a **string with its magnitude**, not as a boolean flag. The
  audit trail shows the kind and the strength. `"Chargeback=0.90"` is evidence; a
  bool is an assertion.
- `set_confidence(...max(magnitude))` — belief can only go **up** from a hard signal.
  A weak signal arriving on an already-suspicious node must not talk it down.
- `diagnoses = 0` — a fresh scoring budget. Quote the comment:
  ```rust
  // New external evidence buys a fresh scoring budget. `gate_capped` stays set,
  // so the fact that a cap was once hit is still reported.
  ```
  The reset is not amnesty: `gate_capped` is a separate flag and it is never cleared,
  so a node that once hit its ceiling still reports that in every snapshot. **Resetting
  the budget without erasing the record of the cap** is the distinction.

**2. The node scores itself.**

`gate_eligible` is true, so the gate is evaluated. If it opens, `diagnose()` runs, and
`set_confidence` is called a second time — with the peak-sampling guarantee covered in
[Q83](#q83-why-is-there-a-separate-set_confidence-method).

**3. The node tells its neighbours.**

Its belief moved by more than the epsilon, so each neighbour gets an event carrying
both the new belief and the node's own disclosure:

```rust
Event::NeighborConfidenceChanged {
    neighbor: self.id.clone(),
    new_confidence: self.confidence,
    depth,
    disclosed: NeighborDisclosure {
        entity_type: self.node_type,
        fan_in_users: self.fan_in().users,
        hard_signals: self.hard_signals.len(),
        hard_evidence_hops: self.hard_evidence_hops(),
    },
}
```

**4. Each neighbour receives it, applies it as a cached fact, and evaluates its own
gate.** The `depth` is incremented and capped, so the cascade is bounded.

**5. Every node that scored appended an audit entry**, and every one emitted an
`ObservabilityEvent` to the dashboard.

**6. Eventually `in_flight` reaches zero and `quiesce` settles.** The eval harness can
now read the graph.

Note what is absent from that trace: no component enumerated the graph, no scheduler
decided who to score, and no node read another's state. The signal *is* the traversal.

### Q82. What is the gate, and why is it the most important cost control?

The gate is a cheap local heuristic that decides whether an expensive scoring call is
justified:

```rust
let at_cap = self.diagnoses >= self.cfg.max_diagnoses_per_node;
if at_cap {
    self.gate_capped = true;
}
let opened = gate_eligible && pressure >= self.cfg.diagnose_pressure_threshold && !at_cap;
```

Three conditions, all required:

- **`gate_eligible`** — set by event kinds that could plausibly indicate fraud.
- **`pressure >= 0.30`** — derived from local context.
- **`!at_cap`** — the per-node ceiling of 64.

The comment above it explains why an unfiltered cascade is unusable:

```rust
// a few hundred records produce thousands of inference calls, almost all
// on nodes with no signal whatsoever.
```

**This is the answer to "isn't this architecture expensive?"** A cascade to N nodes
does not produce N model calls. It produces N gate evaluations — arithmetic — and
however many of them clear the threshold. In a synthetic dataset of a few hundred
records, the cascade touches thousands of nodes and most of them are evaluated with
integer comparisons and a handful of float adds.

**And the gate is recorded whether it opened or not.** That is the part worth
emphasising:

```rust
let gate = GateRecord {
    local_pressure: pressure,
    threshold: self.cfg.diagnose_pressure_threshold,
    opened,
    reason: if at_cap && gate_eligible {
        format!("{pressure_reason} (suppressed: hit per-node cap of {})", ...)
    } else {
        pressure_reason
    },
};
```

So "why was this node not scored" has an answer, with the pressure value, the
threshold, and whether the cap suppressed it. **A skip is auditable, not just a silence.**
That is what makes the false-negative analysis possible in
[Q100](#q100-how-do-you-analyse-a-miss).

### Q83. Why is there a separate `set_confidence` method?

Because there was a bug, and the method is that bug's tombstone.

```rust
/// Exists so `peak_confidence` cannot miss a spike that is pulled back down
/// later in the same handler — which is exactly what a hard signal does...
/// Sampling the peak once at the end of `handle` recorded the blended value and
/// lost the spike, so metabolism's "was this node ever suspicious" test silently
/// answered on the wrong number.
fn set_confidence(&mut self, v: f32) {
    self.confidence = clamp01(v);
    self.peak_confidence = self.peak_confidence.max(self.confidence);
}
```

`peak_confidence` answers "was this node ever suspicious?" Metabolism's prune
condition depends on it:

```rust
/// ...and have been suspicious at some point.
///
/// Without this last condition, metabolism eventually deletes the entire
/// graph, because a node that was never suspicious sits at 0.0 forever and
/// trivially satisfies the floor. Pruning is meant to *forget stale
/// suspicion* — a decayed false positive — not to garbage-collect ordinary
/// entities that behaved fine.
pub fn open<...>
```

The original implementation set `confidence` during the handler and sampled the peak
at the end. A hard signal raised belief to 0.9 and something later blended it back to
0.4. The end-of-handler sample recorded 0.4, and the node was recorded as never having
been very suspicious — so it qualified for pruning as though it had been clean.

**The fix is structural, not numerical:** route every write through one method that
maintains the invariant. A single write point is the only way to guarantee an
invariant across a function with eight event arms and a dozen early returns. Enumerating
the places that write `confidence` and remembering to update `peak` at each one is a
maintenance obligation; making `set_confidence` the only path is an invariant.

**The generalisation worth stating:** when a derived field must stay consistent with a
source field, do not add a comment saying "remember to update both." Add a method and
make the source field private to the module. Rust makes that cheap — it is just a
missing `pub`.

### Q84. How does `local_pressure` work?

It is the gate's input, computed from the context the node assembled about itself:

```rust
pub fn local_pressure(ctx: &ScoringContext, contagion_threshold: f32) -> (f32, String)
```

The weights:

| Term | Weight | Rationale |
| --- | --- | --- |
| hard signals | +1.0 each | Direct evidence |
| contagion | ×1.2 | Neighbours' belief, top-k |
| fan-in | ×2.0 | Shared infrastructure — the ring signal |
| implicit links | +0.12 each | A hypothesis, weighted accordingly |
| already suspicious | +0.15 | Continuity |
| **cap** | **4.0** | Above this, everything opens the gate anyway |

**Why the terms are ordered this way:** a hard signal alone (1.0) is above the 0.30
threshold, so direct evidence always opens the gate. Contagion from a suspicious
neighbour (0.8 × 1.2 = 0.96) also opens it. Fan-in is weighted at 2.0 because it is
the structural signal, but it only exists when a disclosure arrived — a device with
five users reports that on its own disclosure, so a user's fan-in term is zero and the
device's is large.

**Why the cap at 4.0:** pressure is a *threshold test*, not a probability. Once it is
above 0.30 with room to spare, further magnitude changes nothing. The cap keeps the
number in a range where the audit log is readable and prevents a pathological graph
from producing a pressure of 40000.

**Why a `String` comes back as well:** the reason text goes into the `GateRecord`. The
number and the explanation are produced together so they cannot describe different
things. **A number without its derivation is the kind of metric that gets
cherry-picked.**

### Q85. What is a memory node?

`EntityType::Memory` — a chunk of ingested document text, held by a node that owns it:

```rust
/// One chunk of an ingested document, held by the node that owns it.
///
/// Not a fraud entity, and it never carries belief — which is the point. It is
/// here because the alternative was a second store beside the graph, and then
/// "the compute is where the memory is" would have been true of the fraud half
/// of the system and false of the document half. A memory node is a mailbox with
/// text in it, reachable and inspectable by exactly the same rules as every
/// other node.
```

A memory node is an actor like any other. Same mailbox, same `live()` loop, same audit
log, same snapshot path, same isolation rules. It holds `Vec<MemoryChunk>` and a
centroid instead of edges and confidence.

**The consequence it was built to avoid:** if documents lived in a separate store, then
the claim "the compute is where the memory is" would hold for the fraud system and not
for the document system — and the second half is where all the interesting retrieval
work happens. One store, one set of rules.

**Two things are deliberately excluded for memory nodes:**

- **Fraud scoring.** `EntityType::is_scored()` returns false for `Memory`. There is no
  belief to move, and a chunk with belief would propagate it to every entity that cited
  it.
- **Fan-in counting.** The `fan_in()` match has an arm that counts toward nothing:
  ```rust
  // Counted toward nothing, on purpose. Fan-in is a fraud signal —
  // "how many distinct users share this device" — and a paragraph of
  // ingested text linked to a node is not that. ... so a well-documented
  // merchant would look busier than an undocumented one.
  ```
  Without this, a merchant with more documentation would accumulate more memory-node
  edges and *look* more suspicious. **Documentation volume would become a fraud
  signal** — an absurd and entirely plausible bug.

### Q86. How does chunk storage reject bad input?

`store_chunk` is a validation ladder, and each rung is a separate reason:

1. **Is this a memory node at all?** If not, reject.
2. **Is the chunk id already held?** `DUPLICATE_CHUNK_REASON`.
3. **Is the vector dimension right?** Checked against `chunks.first()`, not against a
   constant — the node's dimension is whatever its embedder produced.
4. **Is the node full?** `max_chunks_per_node`.

The duplicate check has the longest doc comment in the file, because it is the one that
had a bug:

```rust
/// Shared as a constant rather than written twice because `Graph::store_chunk` has
/// to tell this refusal apart from the others, and the distinction is load-bearing:
/// "node is full" means *try somewhere else*, while a duplicate means *this chunk is
/// already in the graph*. Retrying a duplicate against a freshly spawned node is how
/// re-ingesting a document silently doubles the corpus — the new node has no chunks,
/// so it accepts the copy, and now one chunk id names text in two places. Every
/// citation to it becomes ambiguous and every retrieval returns it twice.
```

**The bug:** the placement logic saw a rejection, assumed "node full," and retried
against a fresh node — which accepted the duplicate. Re-ingesting the same document
silently doubled the corpus. Every similarity score then diluted, because centroids
included copies of themselves.

**The fix:** a named reason constant, and the caller matching on it to decide whether
retrying is meaningful. **A rejection reason that the caller must distinguish should be
a named value, not a string literal compared in two places.**

**The dimension check deserves a note** because it is where "a corpus belongs to its
embedder" is enforced. Dimensions and spaces are covered in
[Q90](#q90-two-vector-spaces-in-one-project-why).

### Q87. What is the centroid and why recompute it every time?

```rust
/// Mean of `chunks`' vectors, L2-normalized. Recomputed on every write rather
/// than updated incrementally, because a running mean drifts as chunks are
/// rejected and the drift is invisible.
centroid: Vec<f32>,
```

A running mean would be `centroid += (v - centroid) / n`. It is O(dim) instead of
O(n·dim), and it is subtly wrong: rejection changes the set, so the denominator is no
longer the count you incremented. A rejected chunk that was already folded into the
centroid leaves a permanent phantom contribution and nothing detects it.

Recomputing is bounded by `max_chunks_per_node` = 12 and `DEFAULT_EMBED_DIM` = 256, so
it is ~3,000 float operations on a write path. That is nothing, and it is exactly
correct every time.

**The general principle, and it is a good one to state:** an incremental update that
can drift silently is worse than an O(n) recomputation that cannot. Choose the
recomputation until n is genuinely large enough to matter — and know which n that is
before you optimise.

### Q88. How does retrieval work, and why is there no central index search?

The query goes to memory nodes as a message, and each node scores its **own** chunks:

```rust
pub struct ChunkQuery {
    /// L2-normalized query embedding, same embedder as the chunks.
    pub vector: Vec<f32>,
    pub k: usize,
}
```

```rust
let out: Vec<RetrievedChunk> = scored
    .into_iter()
    .filter(|r| r.similarity > 0.0)
    .collect();
```

The type's doc says why this shape is the point rather than an implementation detail:

```rust
/// The node scores its *own* chunks and returns the best few. That is the point
/// rather than an implementation detail: the comparison runs in the task that owns
/// the text, so no index anywhere holds a copy of the corpus, and there is no
/// central retriever to scan it.
```

**Why the naive approach would be to build a big index.** It is faster — one
HNSW index over all chunks beats asking N nodes and merging. And it is the thing this
architecture is arguing against: a central structure holding a copy of every chunk
vector, scanned by a process that has to be told when to scan.

**The cost, stated honestly:** retrieval is a fan-out to the memory index's candidate
nodes, each of which scores its own chunks, and the results are merged. That is more
coordination than one index scan. The claim is that it buys locality and the absence of
a corpus copy; the `retrieve_many` shared deadline (see [Q70](#q70-what-is-timeout_at-and-why-is-retrieve_many-using-it))
bounds the cost so it does not scale with graph size.

`RetrievedChunk` is deliberately narrow:

```rust
/// Deliberately narrow. It carries stored text and provenance and nothing else — no
/// belief, no audit, no edges. Retrieval is the one read that has to cross from
/// outside into a node's contents, so it is shaped so that crossing it cannot leak a
/// fraud verdict even by accident.
```

That is a defence-in-depth argument: the retrieval path is the one place where
something on the outside touches a node's contents, so the *type* it returns is
constructed so that a leak is impossible rather than merely unintended.

### Q89. What is the disclosure pattern, and why not just read a neighbour's state?

Covered at [Q9](#q9-give-me-the-consequence-that-proves-the-rule-is-doing-work) as the
architectural consequence. Here is the *cost* side, because that is what an interviewer
will push on.

A disclosure is a **cached fact with a known age**, never live truth:

```rust
/// This node's local model of its neighbourhood, built *only* from inbound
/// events. Never a read of a peer, always a cached copy of what a peer chose
/// to disclose, and therefore possibly stale — which is the correct
/// tradeoff, not a defect.
neighbor_beliefs: BTreeMap<NodeId, f32>,
```

**What staleness costs:** a node may act on a belief its neighbour has already revised.
In a fraud graph that is fine, because the vertex is issuing a *risk assessment* that a
human or a downstream system reviews, not a control decision that has to be globally
consistent. Two nodes acting on slightly different pictures of each other is the normal
state of a distributed system, and pretending otherwise is how you get a global lock.

**What staleness would cost in a different domain:** if these nodes were moving money,
the staleness window would need a bound and the design would need a consistency story.
That is a real limitation and worth volunteering — see
[Q106](#q106-what-would-you-do-differently-with-two-more-weeks).

**The communication pattern has a name:** gossip, or rumor-mongering, from the
distributed-systems literature. Each node holds an approximate view and updates it from
messages. It converges without agreement protocols, which is exactly the right trade
for an approximate question like "how suspicious is this neighbourhood."

### Q90. Two vector spaces in one project. Why?

This is a subtle question that separates people who have read the code from people who
have read the README.

| Space | Dimension | What it encodes | Who consumes it |
| --- | --- | --- | --- |
| Structural fingerprint | `EMBED_DIM` = 24 | A node's own topology | The epistemic reorganiser |
| Content embedding | `DEFAULT_EMBED_DIM` = 256 | Document text | Memory nodes, retrieval |

They are **disjoint and must never be compared**, and `cosine_similarity` protects
against the catastrophic version:

```rust
/// Cosine similarity. Returns 0.0 rather than NaN for degenerate input, so a
/// zero vector can never poison a threshold comparison.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    // ...
}
```

**Why 0.0 on a length mismatch is the right call, and also a trap:** a 24-vector and a
256-vector are not "0.0 similar" — they are *incomparable*, and the function reports
that as dissimilarity. If the two spaces were ever accidentally mixed, the result would
be silence, not a crash. Nothing would look wrong; similarity would simply be zero
everywhere.

That is why the dimension mismatch is **counted** rather than merely avoided. The
metric exists because the failure mode is invisible.

**Why the two spaces cannot be unified:** the structural fingerprint is *behavioural*
— it deliberately excludes belief, because including it would make the reorganiser link
nodes *because* they are both suspicious, and then raise their confidence further. A
feedback loop manufacturing evidence from its own output:

```rust
/// Deliberately excludes `confidence` and `peak_confidence`. Including belief
/// would make the reorganizer link nodes *because* they are both suspicious,
/// which then raises their confidence further — a feedback loop that
/// manufactures evidence out of its own output.
```

Content similarity is about text. Topology similarity is about structure. Merging them
would make a well-documented merchant resemble a fraud ring.

**The line to remember:** *a corpus belongs to its embedder.* A vector means nothing
without knowing which model produced it, and comparing vectors from two models is a
category error that produces plausible numbers.

### Q91. What is the `fan_in_suspicion` band, and why does it decay?

Most suspicious thing in the codebase is a curve that goes **down** as the input gets
larger, and it is right.

```rust
let per_head = match via {
    EdgeType::UsedCard => 0.22,
    EdgeType::UsedDevice => 0.18,
    EdgeType::UsedIp => 0.05,
    _ => return 0.0,
};
let excess = (fan - 2) as f32;
let band = if fan <= 8 { excess } else { (6.0 - 0.35 * (fan as f32 - 8.0)).max(0.0) };
(per_head * band).min(0.45)
```

Read the shape: below fan-in 3, zero — two users on a device is a family. From 3 to 8,
suspicion rises linearly. Above 8, it *decays*, reaching zero around fan-in 25.

**Why decay is correct:** 400 users on one IP is not a fraud ring, it is a carrier NAT,
a university, an office. Large fan-in is *infrastructure*. The signal is the middle of
the distribution — a handful of accounts on a phone nobody else uses. A monotonic
function would rank a coffee shop's wifi above a criminal operation.

**Why the per-head weights are ordered card > device > ip:** cards are not lent out
casually, devices are shared within households, IPs are shared by thousands. The doc on
`EdgeType::default_weight` states it:

```rust
/// A shared IP is nearly worthless on its own — every café, office, and carrier
/// NAT produces thousands of them — and weighting it as if it were evidence is
/// the single most common way a graph-based detector manufactures false
/// positives.
```

**The generalisable point — and this is a strong answer:** a fraud signal is usually
not monotonic in its raw feature. The naive version of this detector treats "more
accounts sharing a resource" as "more suspicious," and its top-ranked results are all
public infrastructure. The band is what separates a signal from a proxy for popularity.

The `.min(0.45)` cap is the third layer: even in the band, fan-in alone can never
produce a fraud score above 0.45. Structural evidence is evidence, not proof.

### Q92. What is the corroboration bound?

`UNCORROBORATED_CEILING = 0.45`. A node with no hard evidence within 3 hops
(`CORROBORATION_HORIZON`) has its score squashed by a curve that saturates below 0.45:

```rust
pub fn bound_uncorroborated(ctx: &ScoringContext, raw: f32) -> Bounded {
    let raw = clamp01(raw);
    if is_corroborated(ctx) {
        return Bounded { raw, score: raw, bounded: false };
    }
    let score = UNCORROBORATED_CEILING * (1.0 - (-raw / 0.5).exp());
    Bounded { raw, score, bounded: true }
}
```

**The problem it solves:** circumstantial suspicion compounds across hops. Node A is
0.6 suspicious because B is. B is 0.6 because C is. C is 0.6 because of shared wifi. Six
hops later, a node with no evidence of any kind is confidently accused, and nothing in
the arithmetic ever objected. The doc:

```rust
/// Without provenance, structural coincidence and real evidence are
/// indistinguishable one hop out, and circumstantial suspicion compounds across
/// hops into a confident accusation.
```

**Why the bound is asymptotic and not a flat cap.** A flat `min(raw, 0.45)` would
make 0.9 and 0.5 indistinguishable, destroying information the audit log needs. The
exponential curve is strictly increasing — higher raw input still produces a higher
bounded output — but it saturates. So a node can be ranked against another
uncorroborated node, and cannot outrank a corroborated one.

**Why it is not idempotent, and why that is safe:** applying the squash twice gives a
different answer, so it must be applied exactly once. That is guaranteed by calling it
from a single place — `normalize_outcome` — and by having the *node* call it rather than
the scorer:

```rust
let outcome = normalize_outcome(&ctx, outcome);
```

**This is a strong answer to "how do you prevent a model from lying?"** The bound is
applied by the engine, after the scorer returns, outside the scorer's control. A
backend cannot opt out. The untrusted component's output passes through a function it
does not own.

### Q93. Why does `normalize_outcome` exist, and what would happen without it?

It converts any outcome — from any backend, including a hostile or broken one — into
something the engine can safely use. Its doc contains the most important paragraph in
the codebase about NaN:

```rust
/// Left alone, a `NaN` would not panic — it would do something worse and quieter.
/// `clamp01(NaN)` is `NaN`, the exponential blend propagates it, and
/// `f32::max` then *discards* it in favour of the evidence floor, so a
/// malformed answer would read as "clean" with nothing in the audit log to say
/// otherwise. That is exactly the silent failure the no-unwrap rule exists to
/// prevent, arrived at without a single `unwrap`.
```

Trace the arithmetic, because it is genuinely surprising:

1. A backend returns `NaN` as a fraud score — a model that produced an empty string, a
   parser bug, a division by zero.
2. `clamp01(NaN)` — `NaN.clamp(0.0, 1.0)` is `NaN`. Clamping does not sanitise it.
3. The blend computes `self.confidence + a * (NaN - self.confidence)` = `NaN`.
4. `blended.max(self.evidence_floor())` — and `f32::max` **returns the other operand
   when one is NaN**, because NaN comparisons are all false and `max` is implemented
   to return the second argument in that case.
5. So the node's confidence becomes the evidence floor — 0.0 for a node with no hard
   signals.
6. **A malformed model answer silently marks the entity clean**, and the audit entry
   records a successful scoring call.

No panic. No error. Exactly backwards from the system's stated goal, and reached
without violating the no-unwrap rule. **That is why the rule is stated as "malformed
output resolves to a known, explicit state" rather than as "no unwraps."** The unwrap
ban is a proxy for the real requirement.

**How it is handled:** `normalize_outcome` checks `is_finite()` and routes non-finite
scores to `NeedsHumanReview`, with the raw value recorded in the signals list.

### Q94. How does metabolism work?

A background task broadcasts a tick to every node:

```rust
pub fn spawn_metabolism(registry: Arc<GraphRegistry>, cfg: Arc<EngineConfig>) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !cfg.metabolism.enabled {
            return;
        }
        let mut interval = tokio::time::interval(cfg.metabolism.tick);
        // Skip missed ticks rather than firing a burst to catch up: a burst would
        // apply several decays' worth of sweeps back to back, and while the decay
        // maths is time-scaled and would survive that, the in-flight counter
        // would spike and confuse quiescence detection.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick fires immediately; consume it so a fresh graph is not
        // swept before anything has been ingested.
        interval.tick().await;
        loop {
            interval.tick().await;
            let delivered = registry.broadcast_to_all(|| Message::Event(Event::MetabolicTick));
            tracing::trace!(delivered, "metabolic sweep");
        }
    })
}
```

**Is this the central polling loop the architecture forbids?** No, and the distinction
matters because it is the obvious objection.

The forbidden loop is one that **reads node state to decide what to score**. This loop
does not read anything. It broadcasts a tick, and each node decides *for itself*
whether the tick is relevant. The registry's `broadcast_to_all` clones senders and
sends; it never inspects a node.

**The Rust detail that makes it clean:** `broadcast_to_all` takes `impl FnMut() -> Message`
rather than a `Message` to clone, because `Message` is not `Clone` — `Inspect` and
`Retrieve` hold `oneshot::Sender`s, which are single-use by construction. A factory
sidesteps that entirely.

**Three mechanics worth naming:**

- **The first tick is consumed.** tokio's `interval` fires immediately on creation.
  Without the extra `tick().await`, a freshly-built graph gets swept before anything
  is ingested — harmless here but it inflates counters and makes test output noisy.
- **`MissedTickBehavior::Skip`.** Covered at [Q77](#q77-what-is-missedtickbehaviorskip).
- **The tick does not count as activity.** This is the subtle one:
  ```rust
  // Deliberately does NOT call touch(): a tick is the engine
  // looking at the node, not the world interacting with it. If it
  // counted as activity, nothing would ever be idle and decay
  // would never fire.
  ```
  `touch()` updates `last_touched`, and decay is gated on idle time. If the sweep
  reset the idle timer, every node would be permanently "active" and decay would never
  run. **A self-defeating bug that would look like decay being broken.**

### Q95. What are the four prune conditions?

Pruning removes a node that was once suspicious and has settled. Four conditions, all
required:

| Condition | Default | Why |
| --- | --- | --- |
| decayed below | `prune_floor` = 0.05 | It has actually settled |
| idle at least | `prune_idle` = 180s | Not merely between events |
| peaked at least | `prune_requires_peak` = 0.50 | It was genuinely suspected once |
| enabled | `metabolism.enabled` | Off switch |

**The third condition is the whole design, and its doc comment says why:**

```rust
/// Without this last condition, metabolism eventually deletes the entire
/// graph, because a node that was never suspicious sits at 0.0 forever and
/// trivially satisfies the floor. Pruning is meant to *forget stale
/// suspicion* — a decayed false positive — not to garbage-collect ordinary
/// entities that behaved fine.
```

Without it, every clean node satisfies "confidence below 0.05" and the graph empties
itself. **A garbage collector that deletes everything it has not recently touched is
correct; a metabolism that deletes everything that was never sick is not.** The peak
requirement is what makes this the second thing rather than the first.

**And it is why `peak_confidence` exists at all** — see
[Q83](#q83-why-is-there-a-separate-set_confidence-method), where the sampling bug that
made this condition answer on the wrong number is described.

**The distinction to draw out loud:** "forgetting stale suspicion" and "garbage
collection" sound like the same operation and are not. The first is a judgement about
relevance; the second is a memory optimisation. Requiring a peak makes the operation
the first one.

### Q96. What is the epistemic reorganiser, and why does it only *propose*?

It is a periodic task that looks for structurally similar, unconnected node pairs and
sends each endpoint an `ImplicitEdgeDetected` event. It never creates the edge itself.

**Why propose rather than create:** because the edge has to be the endpoints' decision,
and the consequences have to flow from the nodes. If the reorganiser wrote the edge
directly, it would be a component outside the graph mutating node state — the exact
violation the whole architecture is built to prevent. The proposal arrives as an event,
the node evaluates it, applies it to its own edge list, and propagates the consequence
through the normal path.

**The configuration defaults are all conservative, and each says something:**

| Knob | Default | Rationale |
| --- | --- | --- |
| `interval` | 30s | Not a hot loop |
| `similarity_threshold` | 0.95 | An implicit edge is the system inventing a claim |
| `k` | 5 | Top-5 candidates, not top-500 |
| `max_implicit_edges_per_node` | 4 | Bounded invention |
| `same_type_only` | true | A user and a card at 0.96 is a fingerprint artefact |

```rust
/// Never link across entity types. A user and a card scoring 0.96 similar
/// is an artefact of the fingerprint layout, not a finding.
```

That is a real consequence of the fingerprint's own construction — the entity one-hot
occupies six slots, so two nodes of the same type share those slots' values while two
of different types do not. Cross-type similarity is partly an artefact of the layout.
`same_type_only` is the fix, and knowing *why* it is needed is a good sign of having
actually built the fingerprint.

**And the fingerprint excludes belief**, for the feedback-loop reason in
[Q90](#q90-two-vector-spaces-in-one-project-why). The reorganiser finds behavioural
similarity; it must not find belief similarity, because that would be a self-fulfilling
prophecy.

**The observability hook that shows this matters:**

```rust
/// One of these is an ordinary race with a live graph; a run full of them means
/// the index's chunk counts and the nodes' real ones have drifted apart, and
/// clustering is quietly degrading toward one node per chunk.
PlacementRedone,
```

`PlacementRedone` does not mean "placement is broken" — it means the index's view of a
node's chunk count disagreed with the node's actual count, and the placement was
recomputed. **One is a race; a stream of them means the index has drifted from the
truth.** That is a metric designed to catch a specific failure mode rather than a
generic error counter, and it is worth pointing at as an example of instrumenting the
thing that would actually go wrong.

### Q97. What is an agent, and why is it *not* a node?

The module doc draws the line:

```rust
//! ## An agent is not a node, and that is load-bearing
//!
//! A node holds belief, propagates it, and is scored. An agent holds none of that: it
//! is a task with a question, a deadline, and a spend limit. It reads the graph
//! through the same two message types any outside caller uses —
//! [`crate::event::Message::Inspect`] and [`crate::event::Message::Retrieve`] — and
//! writes nothing back.
//!
//! The reason to be strict about this is the system's central claim: reasoning happens
//! locally, triggered by topology change, rather than being pulled by an external
//! orchestrator on a schedule. An agent *is* a pull. It is allowed to exist because a
//! person asked a question, and it is kept structurally incapable of becoming the
//! orchestrator:
```

**This is the strongest internal-consistency answer in the project, and it is
adversarial.** An agent is a pull-based reasoning loop — exactly the thing the thesis
argues against. If it were a node, or if nodes could spawn them, the system would have
reintroduced the central orchestrator through the back door, and the demo would be
self-contradicting.

Four structural guarantees make that impossible rather than merely discouraged:

1. **No node can create one.** Agent mailboxes are in `AgentRegistry`, not
   `GraphRegistry`. A node holds an `Arc<GraphRegistry>` and nothing else:
   ```rust
   // - **No node can create one.** Agent mailboxes are not in
   //   [`crate::registry::GraphRegistry`]; they are in [`AgentRegistry`], which the
   //   supervisor owns. A node holds an `Arc<GraphRegistry>` and nothing else, so there
   //   is no method reachable from inside a node's handler that spawns or addresses an
   //   agent. This is the difference between a rule and a fact, and the same reasoning
   //   that keeps node state out of the registry keeps agents out of it.
   ```
   **That last sentence is the whole discipline of this codebase.** "A rule" is
   something a reviewer checks; "a fact" is something the compiler enforces. Keeping
   two halves of the system in two registries is what converts one into the other.
2. **An agent never writes to a node.** No belief change, no edge, no diagnosis.
   **Therefore no eval metric can be contaminated by an agent** — and, separately,
   `AgentConfig::enabled` is false in `EngineConfig::for_eval()`, so agents are not even
   competing for inference-pool slots while accuracy is being measured. Two independent
   guarantees against the same contamination.
3. **Bounded four ways** — breadth, total, depth, deadline.
4. **No supervisor task exists.** Also worth quoting, because it is a place where the
   author declined to add a component:
   ```rust
   //! Every other background process here is a task with a loop, because each has
   //! periodic work to do. Agent supervision has none: admission is one atomic
   //! compare-exchange, concurrency is a semaphore, and cancellation is a set of
   //! `JoinHandle`s. A task would add a channel hop, a second place for shutdown to go
   //! wrong, and a queue whose depth is already bounded by `max_total`. `spawn_agents`
   //! therefore returns a handle rather than a `JoinHandle`.
   ```
   Response to "why isn't there a supervisor actor?" — because there is no periodic
   work for it to do, and every added task is another shutdown path. `spawn_agents`
   returning a handle rather than a `JoinHandle` is the type-level expression of that:
   it hands back something a caller *calls*, not something a runtime awaits.

### Q98. There is a 46 floor in the sweep. What is it?

The eval report sweeps a decision threshold from 0 to some maximum. The floor is
**46**, and it is *computed*, not chosen:

```rust
pub const SWEEP_END_PCT: u32 = 95;
```

with the start derived from the corroboration bound:

```rust
(UNCORROBORATED_CEILING * 100.0).floor() as u32 + 1  // 0.45 → 45 + 1 = 46
```

**Why the sweep must not start below 46.** A threshold at or below 45 would count every
uncorroborated node as flagged — the ceiling saturates below 0.45, so any threshold
under it flags everything, and precision collapses for a reason that has nothing to do
with detection quality. The sweep would show a cliff at 45 that means "you asked for
everything," not "the detector got worse."

**So the range is the *meaningful* range**, and the floor is written as an expression
over `UNCORROBORATED_CEILING` rather than as the literal `46`. If the ceiling is ever
retuned to 0.60, the sweep floor moves to 61 automatically. **A hardcoded 46 would
silently start reporting a threshold region that no longer means anything** — the
sweep would still produce numbers, and they would be about the wrong thing.

That is the same pattern as `EMBED_DIM` being derived from `EntityType::ALL.len()` and
`EdgeType::ALL.len()` ([Q51](#q51-why-is-embed_dim-24-and-why-is-it-derived-instead-of-written)):
a constant that another constant's value determines should be computed from it. The
failure of the alternative is always the same shape — the code keeps running and the
numbers quietly stop meaning what they say.

### Q99. Why is `TuningSplit` a separate type?

Because threshold selection on the held-out set is the most common way an evaluation
result is inflated, and a type can prevent it.

The threshold is chosen on a tuning split and then applied, unchanged, to a held-out
split the tuning never saw. The rule is easy to state and easy to violate accidentally
— you have a split, you have a metric function, and nothing stops you from calling it
on the wrong one.

**Making the split a distinct type means the mistake does not compile.** A function
that selects a threshold takes a `TuningSplit`; the report function takes the held-out
split. There is no coercion between them. This is the same technique as the actor
isolation rule: **convert a process discipline into a type-system fact.**

The README states the constraint so a reader can check it:

> **Honest evaluation:** thresholds are selected on the tuning split only. Every
> reported metric comes from the complete held-out split.

And `EngineConfig::for_eval()` is the same instinct applied to configuration: metabolism
ticked to an hour, the reorganiser to 250ms, agents off. **A configuration used for
measurement should be pinned in code rather than assembled from defaults at a call
site**, because a default that changes later silently changes every past measurement's
meaning.

### Q100. How do you analyse a miss?

`RunOutcome` carries a field whose only purpose is to make a specific failure
diagnosable:

```rust
/// Hard signals aimed at a node that did not exist. Should be zero; a
/// non-zero count means ingest dropped a link the signal depended on, and the
/// recall figure below it is understated for a reason that has nothing to do
/// with detection.
pub signals_undeliverable: usize,
```

`links_applied` / `links_rejected` / `signals_applied` / `signals_undeliverable` are
counters that separate **"the detector missed it"** from **"the signal never arrived."**
Without them, a recall figure of 0.6 is one number; with them, you can tell whether it
is a modelling problem or an ingest bug.

**The two-phase timing structure is the other half:**

```rust
/// Settling after the structural graph is built and before any evidence
/// exists. Should show few diagnoses: shared infrastructure alone is not
/// supposed to be interesting.
pub structure: PhaseTiming,
/// Settling after the hard signals land. This is the cascade.
pub evidence: PhaseTiming,
```

**Why two phases rather than one timing:** the claim under test is that reasoning is
triggered by topology change, not scheduled. Building the graph and letting it settle
*before* any evidence exists makes that testable — if the structure phase shows a large
number of diagnoses, the gate is firing on shared infrastructure alone, which is
precisely what `fan_in_suspicion`'s band was written to prevent. The claim
> "shared infrastructure alone is not supposed to be interesting"

is an assertion in a doc comment that a number can falsify. That is what makes it worth
writing down.

**And the missed-ring analysis is in the report**, per the README's "Evidence expected
from a run": a list of missed rings and the reason each was missed. The reason is
available because the gate records why it did not open
([Q82](#q82-what-is-the-gate-and-why-is-it-the-most-important-cost-control)).

**The honest framing for the interview:** a recall number without a per-kind breakdown
is a marketing number. The dataset plants two ring kinds that are near-undetectable by
construction (see [Q103](#q103-what-are-the-five-ring-kinds)) specifically so the report
has to say which shapes the detector finds and which it does not.

### Q101. No persistence. Really?

Really. Single process, in memory, and process death loses the graph.

**The reasoning is scope discipline, and it is defensible on its own terms:**

- The thing being demonstrated is a *detection and reasoning* claim, not a durability
  claim. Persistence does not make the detection claim truer.
- The README lists it as an explicit exclusion:
  > SCG is intentionally single-process and in-memory. Process restart loses graph state.
  > It does not attempt distributed consensus, durable WAL persistence, cryptographic
  > audit-chain sealing, an ATP/resource economy, or 3D visualization. Those are excluded
  > to keep the build focused on the Track 02 outcome.
- **The competitive argument is stronger than the engineering one:** a user's entity
  graph is snapshotted repeatedly across their history, and their intent drifts — a
  device shared by four people in January is one person's in June. A durable store
  implies a canonical graph that must then be reconciled with a changing world.
  In-memory rebuild-from-stream is not a limitation being excused; for this data it is
  arguably the correct model.
- **And a WAL done properly is a large project.** Half a WAL — writes logged, recovery
  untested — is worse than none, because it creates an expectation of durability that
  fails on the first crash. **Declining to build a component you cannot test is a
  decision, not an omission.**

**What I would say if pushed:** persistence is the first thing I would add with more
time (see [Q106](#q106-what-would-you-do-differently-with-two-more-weeks)), and it is a
bounded piece of work because `Graph` is already the only thing that touches graph
state — an append-only record log plus replay-on-start would fit behind the same ingest
API the harness already uses. **The reason it is not here is sequencing, not
difficulty.**

### Q102. What does `missed rings` do to the honesty of the report?

It makes the report falsifiable rather than merely favourable.

Per-[`RingKind`] recall is the mechanism. An aggregate recall figure lets a reader
assume every ring shape performs about the same. Reporting per kind means the report has
to disclose that two of the five planted kinds are designed to be missed. The dataset
module states this as a commitment:

```rust
//! 3. **Two ring kinds are near-undetectable by construction and are still
//!    planted.** `NoSharedInfra` leaves no trace in a graph of shared
//!    infrastructure, and `SharedIpOnly` sits behind a scorer term that
//!    deliberately discounts IP overlap. Both drag recall down, both are reported
//!    by kind, and neither is quietly dropped from the dataset.
```

**"Neither is quietly dropped" is the operative sentence.** The easiest way to improve
a recall number is to remove the hard cases from the dataset — and it is not even
dishonest in an obvious way; it looks like curating a clean evaluation set. Planting
known-hard cases and refusing to remove them is what makes the number mean something.

The README commits to the same thing in the limitations section:

> The current structural signal cannot reliably detect rings that share no device, IP,
> card, or other observable topology. Those misses must be stated in the evaluation
> report rather than hidden.

**The interview framing:** I would rather report recall of 0.55 with an honest per-kind
breakdown than 0.85 on a dataset I curated until the hard cases disappeared. The first
number tells you what the system does; the second tells you what I chose to measure.

---

# Part VI — Level 4: measurement

### Q103. What are the five ring kinds?

The dataset enumerates them as a type, and the doc says why enumerating rather than
bucketing:

```rust
/// How a planted ring shares infrastructure. The whole point of enumerating
/// these is that recall is reported *per kind* — an aggregate recall number hides
/// which shapes the detector actually finds.
```

| Kind | Signature | Expected performance |
| --- | --- | --- |
| `SharedDevice` | Several accounts, one phone | The canonical case; should work |
| `SharedCard` | Several accounts, one card | **Strongest signal available** |
| `SharedIpOnly` | One IP, nothing else | Expects to score poorly — deliberate |
| `DeviceAndCard` | One device *and* one card | Strongest signature, *and* a family's shape |
| `NoSharedInfra` | Timing and amount only | **Invisible by construction** |

**Two of the five are hard on purpose, and the reasons are different kinds of honesty:**

- **`SharedIpOnly`** is hard because of a *deliberate design choice* — `fan_in_suspicion`
  weights IP overlap at 0.05 because cafés and carrier NAT produce it in volume
  ([Q91](#q91-what-is-the-fan_in_suspicion-band-and-why-does-it-decay)). The doc calls
  it "a tradeoff with a number attached rather than an oversight." **The system chose to
  be bad at this case for a reason, and the number that results is the price, reported.**
- **`NoSharedInfra`** is hard because the system *cannot* see it. It is correlated by
  timing and amount, and this graph encodes shared infrastructure. It is planted anyway
  and "reported as a blind spot."

**`DeviceAndCard` is the interesting one** because it is simultaneously the strongest
structural signature and exactly the shape a family has:

```rust
/// One device *and* one card. Strongest structural signature, and the exact
/// shape a family also has.
```

A three-user family on one device and one card is topologically identical to a
three-user ring on one device and one card. **No structural detector can separate them
without evidence**, which is why the corroboration bound and the innocent-chargeback
rate both exist. This is the honest statement of the system's central difficulty, and
naming it in the data generator is the right place for it.

### Q104. You have never run this. Why should I believe any of it?

This is the question, and the answer is the one that matters most in the interview.

**Nothing in this repository has been compiled or run.** No `cargo build`, no
`cargo test`, no `npm install`. There is no precision, no recall, no latency, no cost
figure anywhere in it, and the README says so in the second section:

> **Nothing in this repository has been compiled or run yet.** All six crates and the
> dashboard are written; no `cargo build`, no `cargo test`, and no `npm install` has
> happened. Consequently there is no precision, recall, latency, or cost figure anywhere
> in this repo, and there should not be one until `scg-eval` has produced it.

**Why that is the right answer rather than a weakness to paper over:**

1. **A fabricated number is worse than no number.** If I quote "recall of 0.82" and it
   came from a run that never happened, then everything else in this document becomes
   suspect — including the parts that are true. A reader who catches one invented figure
   is right to distrust all of them. **The credibility of the design argument depends on
   not having poisoned it.**
2. **The claim is specific enough to be falsified by one command.** The README states
   exactly what a run should produce: precision, recall, F1, FPR on the held-out split;
   latency for a fixed workload with the exact configuration; the missed-ring list with
   reasons; how many nodes hit their budget; an audit record; and a malformed-inference
   demonstration ending in `NeedsHumanReview`. **A predication that names its own
   falsification is a different kind of claim from one that asserts a value.**
3. **The knobs that would inflate a result are command-line flags.** `--threshold`,
   `--innocent-chargeback-rate`, `--dark-ring-rate`. Making them flags rather than
   constants-in-a-file means **a figure can be checked by looking at the command line
   that produced it.** If I had chosen them in code, a reviewer would have to trust that
   I did not move them between runs.
4. **What I can defend without a run is the reasoning.** Every threshold in this system
   has a stated derivation — the sweep floor from the ceiling, the band from the NAT
   argument, the ceiling from the compounding argument. Those are arguments about the
   arithmetic, and they hold whether or not the binary has been built. What I cannot
   defend is a number, and I will not produce one.

**The sentence I would actually say:** the code is written and none of it has run, so
everything I have told you about *why* is a design argument and everything about *how
well* is unmeasured. Give me one machine with a Rust toolchain and I will replace the
second half with a number — and if the number is bad, the report will say so, because
the harness reports per-kind recall and the dataset contains two kinds it is expected to
miss.

**The follow-up to expect — "so what makes you confident it works at all?"** The answer
is not "it should work." It is: the parts that are load-bearing are the parts with tests
asserting their invariants — the in-flight counter, the quota release on drop, the
duplicate-chunk refusal, the NaN ordering, the char-boundary clipping, the actor
isolation. **~308 tests exist and none of them has run either.** They are an argument
about intent, not evidence of behaviour, and I would say exactly that.

### Q105. What does the eval harness guarantee?

One function, `run_split`, and its doc is the argument for why the comparison is fair:

```rust
//! One function, [`run_split`], which builds a fresh engine, replays a record
//! stream through the public ingest API, waits for the graph to stop reacting,
//! and asks every node for its own snapshot. Both splits go through this exact
//! path, and so does every backend — the rule scorer and any model scorer differ
//! only in the `Arc<dyn Scorer>` passed in. That is what makes the comparison in
//! the report an apples-to-apples one rather than two bespoke pipelines.
```

**"Differ only in the `Arc<dyn Scorer>` passed in" is the whole design.** This is the
trait-object dispatch from [Q47](#q19-why-a-trait-object-rather-than-a-generic-parameter) doing
the work it was chosen for. If the rule scorer and the model scorer had separate
harnesses, the comparison would be between two pipelines and every difference in the
result would be confounded with the difference in the code. One harness, one swapped
dependency.

Two further properties, both load-bearing:

```rust
//! * **Ingest goes through `Graph`, never around it.** The harness has no way to
//!   set a node's confidence or reach into node memory; it can spawn nodes,
//!   connect them, and deliver hard signals, exactly as an HTTP client could. If
//!   a number here were achievable only by privileged access, it would not be a
//!   number about the system.
```

**That is the anti-backdoor guarantee, and it is worth dwelling on.** An eval that can
poke node state measures a system nobody can use. Restricting the harness to the public
ingest API means the measured system is the deployed system. **If a result required
privileged access, it would not be a result about the product.**

```rust
//! * **Structure lands before evidence, and the two phases are timed
//!   separately.** The claim being tested is that reasoning is *triggered by
//!   topology change* rather than pulled by a scheduler. Settling the graph first
//!   and then dropping in chargebacks makes the cascade a separately measurable
//!   event instead of something smeared through ingest.
```

**This is how you test a causal claim rather than a correlational one.** "Reasoning is
triggered by topology change" is a claim about *when* reasoning happens. Building the
graph, letting it fully settle, and only then introducing evidence separates the two
regimes. The structure phase's diagnosis count is the control: if it is large, the gate
is firing without evidence and the thesis is not being demonstrated.

And the harness reuses the engine's own quiescence machinery rather than sleeping a
fixed duration — which is what makes the timing meaningful at all.

### Q106. What would you do differently with two more weeks?

A concrete list, ordered by what would change the most.

**1. Run it, and fix what breaks.** Highest value by a wide margin. On the first
compile there will be errors; on the first eval run there will be a defect that no
amount of reading found. **Every other item on this list is speculative until this one
is done** — which is the honest ordering and the reason it is first.

**2. Persistence, because it is the largest real limitation.** The graph is rebuilt from
a record stream, and `Graph` is already the only thing touching graph state, so an
append-only log plus replay-on-start fits behind the existing ingest API. The reason it
is not here is sequencing, not difficulty — and half a persistence layer, with recovery
untested, is worse than none.

**3. A second model scorer and the honest comparison.** `scg-eval` already takes
`--scorer`, both a local GGUF path and an OpenAI-compatible base URL are specified, and
the harness is identical either side. **The comparison is built; it is not run.** A
local 3B model versus a hosted one on the same held-out split, same harness, is the
result that would say whether the architecture is interesting or merely elaborate. That
is the experiment I would most want to see.

**4. A temporal split rather than a random one.** Cohorts are currently split at random
into tuning and held-out. Real fraud drifts — a ring's signature in March is not its
signature in June. A time-ordered split would test whether the detector survives that,
and it is a much harder test. **The random split is more flattering than the honest
question deserves**, and I would say so.

**5. Tests for `scg-eval` itself.** `dataset.rs`, `harness.rs`, `metrics.rs`,
`report.rs` and `main.rs` have no tests. The specific gap I know of: nothing asserts that
`add_ring` keeps its minimum ring size at 3 — the fact `MIN_COMPONENT` was reasoned
against. **An evaluation harness with untested internals is a place where a silent bug
becomes a reported metric**, which is worse than a silent bug anywhere else.

**6. Adversarial ingestion.** A document crafted to place chunks so retrieval returns
it for everything. Ingestion is the one path taking untrusted external text, and it is
the natural attack surface for a system whose answers cite stored text.

**What I would *not* do:** add an ANN index (nothing is search-bound), add a second
database (the point is one store), or add a component whose result no measured number
depends on. **The list of things I would decline is as much a part of the design as the
list of things I built.**

### Q107. Which design decision are you least sure about?

Two, and both are places where the answer is a trade rather than a derivation.

**1. `fan_in_suspicion`'s band shape.** The rise-and-decay curve is qualitatively right
— the NAT argument is not arguable. But the *specific* numbers are guesses: rise from
fan-in 3, peak at 8, decay to zero by ~25, cap at 0.45. Those came from reasoning about
plausible infrastructure, not from data. **A real deployment would fit them to a
labelled population**, and the honest statement is that the curve's shape is defensible
and its constants are not. The sweep over the threshold is the only knob the eval
actually tunes, and it tunes one parameter on one dataset.

**2. The metric's steady state.** The organising motivation is a data stream that does
not end, where work is proportional to change. This prototype runs over a finite
cohort set, settles, and is measured. **It demonstrates the mechanism but not the
steady-state efficiency argument** — the claim that a quiet stream costs almost nothing
is implied by the design and not measured by the harness. Measuring it needs a long
run with a realistic event-rate profile, which is a different experiment.

**Also worth volunteering: the gate threshold at 0.30 with pressure capped at 4.0.** The
cap is justified (pressure is a threshold test, not a magnitude), but it means the gate
is effectively ternary in behaviour — clearly below, clearly above, and a narrow band.
Whether that loses discrimination the audit log would want is not something I have
measured.

**Why volunteering these is the right move:** an interviewer asking "what are you least
sure about" is testing whether you know where your own model is thin. Naming two real
ones with the reasoning that produced them is a stronger signal than naming none, and
far stronger than naming something cosmetic.

### Q108. Where did Rust actively make this harder?

Four places, and each is a case where the language's strictest rule is also the most
useful one.

**1. `Sync` on the pool handle forced `tokio::sync::mpsc::Sender`.** The natural choice
for a job queue is `std::sync::mpsc` — it is in the standard library, it needs no
runtime, and the workers are OS threads. It is also `!Sync`, and holding it inside a
shared context that has to be `Sync` does not compile. **The fix was not a wrapper; it
was a different channel type**, because `tokio::sync::mpsc`'s `Sender` is `Sync`. A
std-library type that is correct in isolation became wrong the moment it was shared.

**2. `blocking_recv` panics inside a runtime context.** The natural way for an OS thread
to await a `tokio::sync` message is `blocking_recv()`. It panics if it is called from
within a Tokio runtime context, because the runtime would be blocked on a task the same
runtime has to poll. The workers are `std::thread::spawn`, so they are outside — but
"outside" is a property of where the thread was created, not of the type, and nothing in
the signature says so. **That is a runtime panic the type system does not catch**, which
is exactly the class of failure the project's no-panic rule exists to eliminate, arriving
through a stdlib API.

**3. The mutually recursive `run` needed `Box::pin`.** An agent spawns children, which
are agents. Without indirection the compiler must construct an infinitely-sized future
type and fails:

```rust
/// Boxed because this is mutually recursive with [`run`] — an agent spawns children,
/// which are agents. Without the indirection the compiler has to construct an
/// infinitely-sized future type and fails.
```

The fix is one word, and finding it requires understanding that `async fn` desugars to a
state machine whose type is written in the source's structure. **Recursion through an
`async fn` is a size problem, not a logic problem.**

**4. Every `await` across a mutex guard is a compile error, which is why the two-phase
pattern exists.** The natural implementation of "read the state, then do async work on
it" acquires a lock and holds it. That does not compile, so the design has to be
restructured — read, clone, *drop the guard explicitly with a comment explaining why the
drop is load-bearing*, then await. **The syntax error is what turned "don't hold locks
across await" from a documented convention into an enforced one.**

**The shape of all four is the same.** Rust did not make this harder than it needed to
be; it refused to let a class of bug exist, and each refusal surfaced as a compile error
at the point where the mistake was. **The cost was four restructurings. The benefit is
three concurrency bugs that cannot be written.** That is the trade being made, and it is
worth stating as a trade rather than as enthusiasm.

---

# Part VII — Level 5: defending the design

### Q109. Why not just use a GNN?

The honest version of this question is "why an actor graph instead of a learned graph
model," and the answer has three parts.

**1. The GNN answers a different question.** A GNN takes a graph and produces node
embeddings; you then train a classifier on labels. It is excellent at that, and it
requires labelled fraud data at scale to train. **This buildathon provides no such
corpus.** The dataset here is synthetic and small. Training a GNN on it would produce a
model that has learned the generator, which is a well-known way to report a flattering
number.

**2. Interpretability is a requirement, not a nice-to-have.** The deliverable is "a
per-decision audit trail." A GNN's node embedding is not an explanation. Every decision
here is recorded with its trigger, the local context, the gate's pressure value and
reason, the scorer's raw output, and the confidence change — **a reviewer can read why a
specific node was flagged.** Recovering that from a learned embedding is a research
project.

**3. The claim under test is architectural, not statistical.** The proposition is that
*local, event-triggered reasoning* beats an external scheduled scan. That is a claim
about where computation happens and what triggers it. A GNN in a batch pipeline is
exactly the centralised alternative being argued against — evaluating it would not test
the thesis.

**What I would say about GNNs directly:** they are probably the right tool for this
problem at scale with real labels, and the structural features this system computes by
hand — fan-in shape, edge-kind mix, evidence distance — are roughly what a GNN would
learn on its own. **The hand-built features are there because they are auditable; a GNN
would be there because it is more accurate.** Those are both valid choices and this
project made one of them deliberately.

### Q110. Why not Neo4j plus a scheduled scan?

Because that is precisely the architecture the project exists to argue against, and it
would make the demonstration circular.

The README's proposition:

> Detection improves when a chargeback or risk signal causes affected entities to reason
> locally through mailbox events, rather than waiting for an external scheduled service
> to scan the whole graph.

**A Neo4j version is straightforward and would probably work.** Load entities as nodes,
edges as relationships, run a Cypher traversal on a cron. It is a well-trodden design
and it has real advantages — mature tooling, durable storage, query language, ecosystem.

**The three costs it has, and the reason each matters here:**

1. **Work is proportional to graph size, not to change.** A periodic scan re-walks a
   graph that is mostly static. The more successful the system is, the more it costs to
   run. **The design here scales with what changed**, which is the actual engineering
   claim.
2. **A second store is a second source of truth.** Entity state in the graph database,
   reasoning state wherever the scan lives. The system's own claim — "the compute is
   where the memory is" — would be false of its own deployment.
3. **A scan has no way to say why it did not act.** The gate here records a reason
   whether it opened or not, so a false negative has a diagnosable cause. A scheduled
   query that returns nothing produces a log line saying it returned nothing.

**The honest counterpoint, and I would volunteer it:** Neo4j is far more mature, and if
the goal were to ship a fraud product next quarter, that is the choice I would make. This
project's goal is to *test a specific architectural proposition*, and building it on the
alternative would have been a category error. **The right answer to "would you use Neo4j
in production?" is yes, probably — and that is not what this repository is for.**

### Q111. Isn't this over-engineered for a hackathon?

It is large — 24,505 lines. The answer has to distinguish between size that earns its
place and size that does not, because there is some of both.

**What earns its place, and why:**

- **The actor isolation rule forces structure.** Every cross-node interaction is a
  message, so the tests, the quiescence machinery, the in-flight accounting, and the
  audit trail are all consequences of one constraint rather than separate features.
- **The failure contract is uniform.** Every backend returns a domain outcome, never a
  `Result`, never a panic. One rule, applied everywhere, which is why `InferenceOutcome`,
  `ReasoningOutcome`, `AgentOutcome`, and the total parser all have the same shape.
- **The evaluation harness had to be real.** The deliverable is a measured number on a
  held-out split. That is not optional scope.
- **Most of the line count is tests and documentation.** `scg-core/src/tests.rs` alone
  is 1,583 lines. **Line count that is tests is not the same as line count that is
  surface area.**

**What I would defend as earning less than it cost:**

- **The epistemic reorganiser is the most speculative component.** It is bounded,
  conservative, and disabled-in-effect during evaluation, but no measured result depends
  on it. Its value is that it makes "self-organising" concrete rather than a claim. **A
  sceptic is right that it is the piece most likely to be cut.**
- **The agent subsystem is the largest module after the node** (1,855 lines) and is
  explicitly excluded from evaluation. It is defensible — it demonstrates documents are
  *usable*, not merely stored — but it is a substantial addition serving a demonstration
  rather than the measured claim.

**The framing I would use:** the *detection* path is not over-engineered; it is a
straightforward actor graph with a bounded cascade and a rule scorer that runs with no
model at all. What is large is the surrounding apparatus — memory, agents, observability,
evaluation — and each of those pieces exists because the deliverable asked for it
(ingestion, a working application, honest measurement). **If the ask had been "a fraud
detector," it would be a fifth this size.**

### Q112. What can this system *not* detect?

A specific list, and I would lead with it rather than wait to be asked.

1. **Rings with no shared observable infrastructure.** Correlated only by timing,
   amount, or merchant category. `NoSharedInfra` is a planted ring kind precisely to
   measure this blind spot, and the README states it as a limitation. **A graph of shared
   infrastructure cannot see infrastructure that is not shared.**
2. **Rings at IP scale.** `SharedIpOnly` is deliberately discounted, so a ring behind a
   single IP that shares nothing else will score poorly. Testable, known, and priced.
3. **Sophisticated rings that deliberately avoid topology.** Once a ring knows the
   detector looks at shared devices and cards, it uses fresh ones per account. **Every
   topology-based detector has this ceiling**, and the honest answer is that this one
   does too.
4. **Cross-entity-type patterns.** `same_type_only` in the reorganiser means a
   user-suspicious pattern that only appears mixed across types will not be linked.
5. **Anything requiring global consistency.** Beliefs are approximate and gossiped, so
   two nodes can hold slightly different pictures. Fine for a risk assessment; not fine
   for anything needing agreement.
6. **Anything requiring history.** In-memory, no persistence. A ring that operated over
   months and was never contemporaneously visible is invisible.

**The framing:** this is a structural signal detector. It is good at rings that share
things and honest about the ones that do not. **The value of the list is that every item
on it is either a planted ring kind with a reported number or a deliberate configuration
choice** — none of them is an unknown unknown.

### Q113. Why the no-unwrap rule, given Rust's `?` operator exists?

Because the rule is not about unwraps. It is about the failure *mode*.

The README states the constraint:

> **Safe inference failure:** malformed, unavailable, or unparseable inference resolves to
> `NeedsHumanReview`; it never panics or silently marks an entity clean.

**Two failure modes, and both are worse than a panic:**

- **A panic** at least stops. Bad in a long-running process, but visible.
- **A silent success** is the dangerous one. [Q93](#q93-why-does-normalize_outcome-exist-and-what-would-happen-without-it)
  traces the NaN path: a malformed model answer propagates through the blend, `f32::max`
  discards it, and the entity is recorded as **clean** with a successful scoring call in
  the audit log. No panic anywhere, and the outcome is exactly inverted.

**So the rule is stated as an outcome requirement, and the unwrap ban is a proxy for it.**
`?` is fine where the error type says something the caller must handle. It is not fine
in the engine, because the engine's answer to "the model returned garbage" is not an
error — it is `NeedsHumanReview`, **which is a domain outcome that a reviewer sees and
acts on.** `Result` would have made it a control-flow event that a caller could swallow
with `unwrap_or_default()`.

**This is why `Scorer::score` returns `InferenceOutcome` and not `Result`.** The type
says: this is not an error channel, this is one of three things that can happen, and all
three are legitimate answers the system must handle.

**The generalisable principle:** *an error type should only be used for conditions the
caller can act on differently.* "The model was unavailable" and "the model flagged this"
are not the same kind of thing, and collapsing them into `Err` versus `Ok` is where
silent degradation gets built.

### Q114. What is the security posture of a system that runs models?

Four things, in order of importance.

**1. The system is defense-only, structurally.** The README:
> **Defense-only scope:** synthetic scenarios exist for detection evaluation, never to
> execute or operationalize fraud.

The synthetic generator produces labelled data for the eval harness. There is no attack
simulator, no scenario that *performs* fraud, and nothing in the ingestion path that
constructs a fraudulent identity. **This is a constraint on what was built, not a policy
statement about how it is used.**

**2. Inference output is untrusted input.** This is the most important one, and it is
enforced in the engine rather than trusted to the backend:

- `parse` is a **total parser** — it resolves unusable output to `NeedsHumanReview`
  rather than erroring or guessing.
- `normalize_outcome` is applied by the node, after the scorer returns, so a backend
  cannot opt out ([Q92](#q92-what-is-the-corroboration-bound)).
- The corroboration bound caps what an uncorroborated score can reach, regardless of
  what the model said.
- Non-finite scores route to review rather than propagating.

**A model backend — or a prompt-injected document — cannot make the system assert more
than the evidence supports.** That is a design property, not a filtering step.

**3. Ingested text is untrusted and bounded.** `MAX_CHUNK_CHARS = 4_000`,
`MAX_FRAGMENT_CHARS = 900`, `MAX_FRAGMENTS = 6`, `MAX_CHUNKS_PER_NODE = 12`. Clipping is
on **char boundaries** via `clip_chars` — the byte-slicing version panics on an em-dash,
which is a denial-of-service through a document. **Every bound on external input is
enforced at a specific place with a named constant**, not assumed.

**4. The audit log records what actually happened, including failure.** An entry by
construction has one of four outcomes, and only one of them is a score. **A system whose
audit trail cannot represent failure is a system whose failures get recorded as
successes** — which is the same failure mode as the NaN path, one layer up.

**What the system does not claim:** no cryptographic sealing of the audit log, no
tamper-evidence, no sandboxing of the model itself. Those are on the explicit out-of-scope
list, and the reason is that a half-built integrity claim is worse than none.

### Q115. If I gave you a real Razorpay dataset, what changes?

Four things would change, and one would change most.

**1. The `fan_in_suspicion` constants.** This is the single most valuable change
([Q107](#q107-which-design-decision-are-you-least-sure-about)). The band's *shape* is
right; its *numbers* are guesses. With real labelled data, the natural approach is to
histogram fan-in by edge kind across known-good and known-bad populations and read the
band off the data instead of reasoning it out. **That is a fitting exercise, not a
redesign** — the curve stays, the constants move.

**2. The write pressure.** The whole architecture assumes a graph too large and too
busy for periodic full scans. **On a dataset that fits in one machine's memory and
settles quickly, the scheduled scan wins on simplicity.** Honesty requires saying that
this design's advantage is asymptotic — it shows up when the graph is large and mostly
quiet, and it is invisible at small scale. Any benchmark I ran on a small dataset would
be measuring the constant factor, not the claim.

**3. The thresholds that were reasoned rather than fitted.** `contagion_threshold`,
`diagnose_pressure_threshold`, `belief_blend_alpha`, `hard_signal_floor`,
`similarity_threshold`. Each has a stated rationale and none has been fitted. **The
sweep over the decision threshold is the only fitted parameter in the whole system**, and
even that is one parameter on one dataset.

**4. What would *not* change: the invariants.** Actor isolation, the failure contract,
inference off the async executor, the corroboration bound, the honest-split discipline.
**Those are not tuned values, they are the shape of the system** — and the fact that they
would survive a real dataset is the claim worth making. A design that has to be
restructured when real data arrives was not a design.

---

# Part VIII — Reference

### Q116. Every tuning constant, in one table.

| Constant | Value | Where | Why |
| --- | --- | --- | --- |
| `contagion_threshold` | 0.55 | config.rs | Neighbour belief below this is noise |
| `max_propagation_depth` | 4 | config.rs | Bounds the cascade |
| `propagation_epsilon` | 0.02 | config.rs | Don't re-propagate a rounding-level change |
| `diagnose_pressure_threshold` | 0.30 | config.rs | Gate opening pressure |
| `belief_blend_alpha` | 0.65 | config.rs | How much new evidence moves belief |
| `hard_signal_floor` | 0.70 | config.rs | Belief a hard signal establishes |
| `inference_timeout` | 30s | config.rs | Per-call deadline |
| `max_diagnoses_per_node` | 64 | config.rs | Per-node inference budget |
| `metabolism.tick` | 5s | config.rs | Sweep period |
| `metabolism.half_life` | 120s | config.rs | Belief halves per this much idle time |
| `metabolism.grace` | 20s | config.rs | Don't decay a just-scored node |
| `metabolism.prune_floor` | 0.05 | config.rs | Prune below this |
| `metabolism.prune_idle` | 180s | config.rs | ...and idle this long |
| `metabolism.prune_requires_peak` | 0.50 | config.rs | ...and was suspected at least this much |
| `epistemic.interval` | 30s | config.rs | Reorganiser period |
| `epistemic.similarity_threshold` | 0.95 | config.rs | An implicit edge invents a claim |
| `epistemic.k` | 5 | config.rs | Candidates per node |
| `epistemic.max_implicit_edges_per_node` | 4 | config.rs | Bounds invention |
| `memory.placement_threshold` | 0.72 | config.rs | Similarity to join a node |
| `memory.max_chunks_per_node` | 12 | config.rs | Node capacity |
| `memory.related_threshold` | 0.55 | config.rs | Content-similarity edge |
| `memory.max_related_per_node` | 4 | config.rs | Bounds content edges |
| `memory.retrieve_nodes` | 4 | config.rs | Nodes consulted per query |
| `memory.chunks_per_node` | 3 | config.rs | Chunks returned per node |
| `memory.retrieve_timeout` | 500ms | config.rs | One deadline for the fan-out |
| `agent.max_concurrent` | 2 | config.rs | Parallel agents |
| `agent.max_total` | 256 | config.rs | Total spend per question |
| `agent.max_depth` | 2 | config.rs | Recursion limit |
| `agent.max_children` | 3 | config.rs | Fan-out limit |
| `agent.deadline` | 90s | config.rs | One deadline per question |
| `agent.max_inference_calls` | 8 | config.rs | Per-agent call budget |
| `UNCORROBORATED_CEILING` | 0.45 | types.rs | Max score with no evidence in range |
| `CORROBORATION_HORIZON` | 3 | types.rs | Hops within which evidence counts |
| `OPTIMAL_FAN_IN` | 8 | types.rs | Peak of the suspicion band |
| `EMBED_DIM` | 24 | types.rs | Structural fingerprint |
| `DEFAULT_EMBED_DIM` | 256 | embed.rs | Content embedding |
| `AUDIT_RETENTION` | 512 | node.rs | Entries kept per node |
| `CONTEXT_NEIGHBORS` | 8 | node.rs | Neighbours in a scoring context |
| `OBSERVER_CAPACITY` | 16,384 | registry.rs | Broadcast ring buffer |
| `DEFAULT_WORKERS` | 2 | pool.rs | Inference threads |
| `QUEUE_PER_WORKER` | 4 | pool.rs | Job queue depth |
| `MAX_WORKERS` | 8 | pool.rs | Ceiling |
| `MAX_CHUNK_CHARS` | 4,000 | types.rs | Ingested chunk clip |
| `MAX_FRAGMENTS` | 6 | reason.rs | Fragments per reasoning task |
| `MAX_FRAGMENT_CHARS` | 900 | reason.rs | Clip per fragment |
| `MAX_GOAL_CHARS` | 600 | agent.rs | Question length |
| `MATCH_JACCARD` | 0.5 | metrics.rs | Flagged-component match threshold |
| `MIN_COMPONENT` | 2 | metrics.rs | Smallest component that counts as flagged |
| `SWEEP_END_PCT` | 95 | metrics.rs | Sweep upper bound |

**Nothing in this table has been fitted to data except the sweep threshold**, and every
entry has a stated reason. That is the point of the table: it is the complete list of
decisions someone would need to review, and each one can be checked rather than trusted.

### Q117. The glossary.

| Term | Meaning here |
| --- | --- |
| **Node** | An actor: one entity (user/device/IP/card/transaction/memory), an OS task with a mailbox. Not a row. |
| **Registry** | Holds mailbox addresses only. Never node state. |
| **Event** | The message enum. The only way anything crosses a node boundary. |
| **Message** | `Event` or `Inspect`/`Retrieve` — the latter two carry reply channels. |
| **Gate** | The cheap local test deciding whether to spend an inference call. |
| **Pressure** | `local_pressure`'s output — the gate's input. Not a probability. |
| **Diagnosis** | One scoring call. Budgeted per node at 64. |
| **Contagion** | A neighbour's belief influencing yours, above the threshold. |
| **Disclosure** | A neighbour's summary of itself. Push, never pull. |
| **Corroboration** | A hard signal within `CORROBORATION_HORIZON` hops. |
| **Ceiling** | The asymptotic cap on an uncorroborated score, 0.45. |
| **Fan-in** | Distinct neighbours sharing this node via one edge kind. |
| **Band** | The rise-and-decay shape of fan-in suspicion. |
| **Metabolism** | Decay plus pruning of stale suspicion. |
| **Peak** | The highest belief a node ever held. Gates pruning. |
| **Reorganiser** | The periodic proposer of implicit edges. Proposes, never writes. |
| **Fingerprint** | The 24-float structural embedding. Excludes belief. |
| **Centroid** | Mean of a memory node's chunk vectors, recomputed on write. |
| **Chunk** | One piece of ingested text held by a memory node. |
| **Placement** | Choosing which memory node takes a chunk. The node decides. |
| **Scorer** | Answers "how suspicious is this neighbourhood." Returns a domain outcome. |
| **Reasoner** | Answers "what do the stored documents say." A different seam. |
| **Agent** | A bounded question-answering loop. Reads, never writes. |
| **Bound** | Which limit stopped an agent. Named, not stringified. |
| **Quiesce** | Waiting for `in_flight` to reach zero and stay there. |
| **Audit entry** | One node's record of one decision, outcome included. |

### Q118. The repository map, with what to read first.

| Path | Lines | Read it if |
| --- | --- | --- |
| `crates/scg-core/src/node.rs` | — | You want the engine. The `handle` match is the centre. |
| `crates/scg-core/src/types.rs` | 779 | You want the domain types and the fingerprint. |
| `crates/scg-core/src/registry.rs` | — | You want the actor plumbing and the two-phase pattern. |
| `crates/scg-core/src/reason.rs` | 381 | You want the second seam and the failure contract. |
| `crates/scg-core/src/agent.rs` | 1,855 | You want bounded recursion and why agents aren't nodes. |
| `crates/scg-core/src/epistemic.rs` | 246 | You want the self-organisation and why it proposes. |
| `crates/scg-inference/src/pool.rs` | — | You want the threading argument. |
| `crates/scg-eval/src/dataset.rs` | 727 | You want to know whether the evaluation is adversarial. |
| `crates/scg-eval/src/harness.rs` | 201 | You want to know whether the comparison is fair. |
| `crates/scg-eval/src/metrics.rs` | 1,027 | You want the numbers and how they're computed. |
| `docs/interview-prep.md` | 2,585 | Pitch, traps, demo script, flashcards. |
| `BUILD.md` | — | Four tiers by what your machine has. |

**The recommended reading order for someone with ten minutes:** `README.md`, then
`node.rs`'s `handle` match, then `dataset.rs`'s module doc. Those three establish what
the system does, how it decides, and whether its evaluation is honest. **Everything else
is either plumbing or elaboration.**

---

## What to say in the first sixty seconds

> It's an in-memory actor graph where every entity — user, device, IP, card,
> transaction — is a live task with its own mailbox and its own cheap local gate. When a
> chargeback lands on one node, that node re-evaluates itself, and if its belief moved
> enough it tells its neighbours. Each neighbour incorporates that as a cached fact and
> evaluates its own gate. **No component decides who to score** — the signal *is* the
> traversal. There's no central scan, so cost scales with what changed rather than with
> graph size.
>
> Two things keep it honest. It's structurally impossible for a node to read another
> node's state, so the isolation claim is a fact rather than a rule. And every scoring
> failure resolves to `NeedsHumanReview` with a reason — never a panic, never a silent
> clean verdict — with the corroboration bound applied by the engine so a model can't
> opt out.
>
> **Nothing here has been compiled or run**, so I have no precision or recall figure and
> I won't invent one. The harness and the adversarial dataset are built; the measurement
> is one command away on a machine with a Rust toolchain. What I can defend right now is
> every threshold's derivation and every design decision's reason, and that's what the
> rest of this document is.
