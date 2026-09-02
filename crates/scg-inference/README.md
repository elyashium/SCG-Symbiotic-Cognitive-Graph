# scg-inference

Model-backed scoring. `scg-core` owns the graph, calls a `Scorer`, and gets an
`InferenceOutcome`; this crate provides one backed by an actual language model.

Everything here exists to satisfy three constraints the rule-based scorer got for free.

## The one file the default build does not typecheck

`src/llama.rs` is behind `#[cfg(feature = "llama")]`. **`cargo build --workspace` never
compiles it** — not the type checker, not the borrow checker, nothing. It is the single
largest file in the crate and the only one whose first real compile is deferred.

```bash
cargo build -p scg-inference --features llama
```

That is the command to run before believing anything about it. `--all-features` also
covers `src/api.rs`:

```bash
cargo build -p scg-inference --all-features
```

Both need CMake and a C++ toolchain, because `llama-cpp-2` compiles llama.cpp from source.
That is exactly why the feature is off by default: a workspace build that required CMake
would fail on a machine that has no interest in running a model, and the parts of this
crate where the bugs actually live — prompt construction, the pool, the parser — are all
reachable without one.

## Three constraints

**Inference never touches the async executor.** Token generation is a blocking, CPU-bound
call. It runs on a small fixed pool of `std::thread` workers with a bounded queue
(`src/pool.rs`); the async side submits and awaits a `oneshot`, so the awaiting task is
parked on a channel rather than occupying a runtime thread.

`tokio::spawn` is wrong here because a future that blocks for two seconds inside `poll`
occupies a runtime worker for two seconds — with four workers and five nodes reasoning at
once the executor stops making progress on the message passing every node needs, the graph
appears to deadlock, and nothing is spinning so a flamegraph shows nothing.
`spawn_blocking` would work but its pool grows to 512 threads, which turns a queue into a
thrashing machine. `workers` predictions run, `queue_depth` wait, the rest is shed
immediately as `RuntimeError::Overloaded`.

Defaults: `DEFAULT_WORKERS = 2`, `QUEUE_PER_WORKER = 4`, `MAX_WORKERS = 8`. Two, not
core-count: each worker holds its own model context — roughly a gigabyte for a quantised
3B — so the ceiling is memory, and oversubscribing makes every prediction slower while
adding no throughput.

**Unusable output resolves to an explicit state.** `parse_outcome` is total: every input
returns an `InferenceOutcome`, and there is no error path, because at this layer failing to
understand the model *is* a domain outcome. Empty completions, prose, truncated JSON,
wrong keys, non-finite numbers, and out-of-range scores all land at
`InferenceOutcome::NeedsHumanReview` with a reason an operator can act on — never a panic,
never a silent `0.0`, and never a quiet fallback to the rule engine, which would make the
model column of the eval report secretly part rules.

The parser tolerates wrappers and refuses schema drift. It scans for a balanced JSON object
anywhere in the completion, because a fenced block or a paragraph of reasoning before the
answer does not change the answer. But a response using `score` where the prompt asked for
`fraud_score` escalates rather than being repaired: alias-guessing has no bottom (`score`,
`risk`, `probability`, `rating`, …) and converts "the model ignored instructions" into a
number the graph will act on. The reason names the keys that *were* present, so the failure
is diagnosable from the audit log rather than from a debugger. A `fraud_score` of `7.5` is
escalated, not divided by ten — that might be a 0–10 scale, a percentage, or a typo, and
rescaling would invent the answer in the direction of a confident accusation.

`needs_review` is also a legitimate model answer, offered explicitly by the prompt. A model
with no opinion that is forced to emit a number emits confident noise, which costs
precision in the one place precision is the point.

**Non-test code in this crate contains no `unwrap`, no `expect`, no `panic!`, and no
range-indexing of a slice or string.** That is meant to be checked rather than taken on
trust, so here is the check and what it should print:

```bash
grep -rnE '\.unwrap\(|\.expect\(|panic!' crates/scg-inference/src
```

It is *not* silent, and a claim that it were would be the easiest kind to disprove. Every
hit is inside a `#[cfg(test)]` module, where an assertion panicking is the mechanism by
which a test fails. Exactly one hit is not a test — an `unwrap_or_else` in `src/api.rs`
supplying a default model name when `SCG_API_MODEL` is unset, which is the infallible
combinator and has no panicking branch. **A hit outside a test module means the guarantee
has been broken.**

A few places use `match` where a combinator would have read more smoothly, for that reason.
`clip_chars` exists because `&s[..400]` panics when byte 400 lands inside a multi-byte
sequence, and model output — or an ingested entity id — containing an em-dash or a
non-Latin script is entirely ordinary. Every string this crate puts into a prompt or an
audit entry goes through it.

**The comparison stays honest.** The prompt gives the model the neighbourhood and the
domain and deliberately withholds the rule engine's weights and thresholds. Both scorers
receive the identical `ScoringContext` and run through the identical harness. A prompt that
restated the rules would report instruction-following as detection.

## Backends

`scorer_from_spec(spec, workers)` is the only place feature gating is handled, so `scg-eval`
and `scg-server` do not each grow a `#[cfg]` ladder.

| spec | needs | what it is |
| --- | --- | --- |
| `stub` | — | no model; a fixed, obviously-synthetic answer. Plumbing only. |
| `malformed` | — | the graceful-degradation fixture: every response is unusable. |
| `llama:<path.gguf>[#chatml\|#llama3\|#raw]` | `--features llama` | in-process GGUF |
| `api:<base-url>` | `--features api` | HTTP backend, for the local-vs-API comparison |

A spec naming a backend the binary was not built with is an **error**, not a silent
downgrade to the stub. A run that quietly measured a stub and reported it as a model is the
worst outcome available here, and there is a test named after that.

The chat template is chosen explicitly rather than read from GGUF metadata. A silently
wrong template is one of the most expensive mistakes available: the model still answers,
the answers are just worse, and the eval report attributes that to the model rather than to
the framing. The resolved template appears in `ModelRuntime::name()` —
`llama.cpp:<file>:<template>` — so every audit entry records what actually ran. An
unrecognised `#suffix` leaves the default (ChatML) in place rather than erroring, because
the failure mode of a typo there is a worse score, not a wrong one, and the audit trail
shows it.

`n_gpu_layers` is 0 by default. The claim this project makes is that local reasoning is
affordable; a number that only holds on a machine with a discrete GPU is a different claim.

A prompt that does not fit the context window is **refused, not truncated**. Cutting the
tail silently changes the question — the neighbour list, which is the evidence, is at the
end — and then reports the answer to that different question as a score. The caller turns
the refusal into `NeedsHumanReview` with the reason attached, which is a usable signal.

## The two model-free runtimes

`StubRuntime` and `MalformedRuntime` are not test scaffolding that leaked into the library.

`StubRuntime` exercises the whole prompt → pool → parse → outcome path with no weights,
which is where the bugs are. It is what makes `cargo test -p scg-inference` meaningful on a
machine with no model.

`MalformedRuntime` is a deliverable. The plan asks for one demonstrated graceful failure,
and this is it: a backend whose every response is unparseable, so the `malformed_input`
demo scenario shows a graph full of nodes in `NeedsHumanReview` — holding no score rather
than a low one — with reasons in the audit log, instead of a panic or a plausible-looking
0.0. Both are reachable from the server (`POST /api/reset?scorer=malformed`) and the
harness (`--scorer malformed`).

## Getting a model

```bash
./scripts/fetch-models.sh          # or `list`, or `small`
```

No embedding model is needed for the fraud half. The structural fingerprint the epistemic
reorganizer indexes is 24 floats computed from a node's own topology
(`scg_core::structural_embedding`), so there is no sentence-transformer to download for it.

Document retrieval is the other vector space, and it is a separate question. Its default —
`--embedder hash` — is in-process feature hashing, 256 floats, also with nothing to
download. A real embedding model is one runtime flag away (`--embedder ollama`) and needs
no rebuild, because the transport is the same plain-HTTP client as everything else here.
The two spaces are never mixed: `structural_embedding` is behavioural and excludes
confidence; a content embedding is about what a chunk says.

## Layout

| file | what it is | in the default build? |
| --- | --- | --- |
| `src/pool.rs` | the blocking worker pool and the async boundary | yes |
| `src/prompt.rs` | `ScoringContext` → prompt, and the token budget | yes |
| `src/parse.rs` | completion → `InferenceOutcome`, total, no panics | yes |
| `src/scorer.rs` | the `Scorer` impl `scg-core` sees | yes |
| `src/runtime.rs` | the `ModelRuntime` trait, `StubRuntime`, `MalformedRuntime` | yes |
| `src/llama.rs` | in-process GGUF via `llama-cpp-2` | **no — `--features llama`** |
| `src/api.rs` | HTTP backend | **no — `--features api`** |
