# Building and running SCG

This file assumes you have as little installed as possible and works upward. Each tier
adds capability and adds a dependency; **stop at the tier you need.** Nothing below tier 1
is required to have a running system.

Read [the honest caveat](#the-honest-caveat) before you file the first error as a surprise.

---

## First build, in order

The tiers below are organised by capability. This section is organised by *what to run
first*, which is a different question and the one that matters on a first build.

```bash
cargo check -p scg-server --all-targets
```

```bash
cargo check --workspace --all-targets
```

```bash
cargo build --workspace && cargo test --workspace
```

Three properties of that ordering are load-bearing:

- **`--all-targets` is not optional.** The default workspace currently has 321 test
  functions, and a plain `cargo check` or `cargo build` does not compile `#[cfg(test)]`
  code at all. The optional API and llama inference features add five tests apiece and are
  checked separately below.
- **`check` before `build`** because `check` does no linking. On Windows without the MSVC
  linker that is the difference between getting the complete list of type errors and getting
  one message about `link.exe`. Every type, trait, and borrow error surfaces under `check`.
- **`scg-server` first** because it is the most recently written crate, so its 26 tests have
  had the least hand-verification. Narrowing to one crate also keeps the first error list
  short enough to read.

The first build resolves the dependency graph from scratch, so it needs network access and
will take a few minutes. `Cargo.lock` is committed and pins the resolved versions, including
`llama-cpp-2 0.1.156`; later builds do not re-resolve.

**Verified 2026-11-26.** `cargo check --workspace --all-targets` passes and
`cargo test --workspace` reports 321 passed, 0 failed. The 10 feature-only tests are covered
separately: `cargo test -p scg-inference --features api` and `--features llama` each report
115 passed.

---

## Tier 0 — the one thing you cannot avoid

This is a Rust workspace, so it needs a Rust toolchain. There is no way around that one.

```bash
rustup toolchain install stable
rustc --version
```

The workspace sets `rust-version = "1.82"`. Anything from 1.82 up is fine; an older
toolchain fails with a resolver message rather than a useful one.

**On Windows specifically.** The default target is `x86_64-pc-windows-msvc`, which uses
Microsoft's linker (`link.exe`). If you do not have Visual Studio Build Tools, you have two
options, and the second one needs no Microsoft install at all:

```bash
rustup default stable-x86_64-pc-windows-gnu
```

That switches to the GNU toolchain, which ships its own linker. Either works for
everything through tier 3. Check which one you are on:

```bash
rustup show
```

**If builds succeed but running anything fails with `os error 4551`.** Windows Smart App
Control refuses freshly compiled, unsigned executables with "An Application Control policy
has blocked this file." That is a machine policy, not a Rust or linker error, and it hits
the build scripts and test binaries too. The workaround used for the verification below is
to run the Rust commands inside WSL:

```bash
wsl -d Ubuntu-24.04 -- bash scripts/wsl-check.sh
wsl -d Ubuntu-24.04 -- bash scripts/wsl-test.sh
wsl -d Ubuntu-24.04 -- bash scripts/wsl-server.sh
```

Those scripts set `CARGO_TARGET_DIR=$HOME/scg-target`, so the Linux target directory is not
shared with the Windows one. The dashboard and the Node-based smoke tests still run on
Windows against the WSL server.

**What you do NOT need for tier 1 or tier 2:** CMake, a C++ compiler, Python, Node, npm,
a GPU, a model file, or a network connection at build time (after the first
`cargo fetch`).

---

## Tier 1 — build and run with no model at all

```bash
cargo build --workspace
```

This compiles all six crates with default features. Nothing model-related and nothing
C-linked is on by default, deliberately: `llama-cpp-2` builds llama.cpp from source and
needs CMake plus a C++ toolchain, so it sits behind a feature flag and
`cargo build --workspace` has to succeed on a machine that has neither.

Run the tests:

```bash
cargo test --workspace
```

Then run the application:

```bash
cargo run -p scg-cli
```

That drops you into a shell. Try this exact sequence:

```text
ingest docs
docs
memories
search node reads another node's state
ask what stops one node from reading another node's state
trace
link user-1:user dev-9:device
link user-2:user dev-9:device
link user-3:user dev-9:device
signal user-1 chargeback
nodes
node dev-9 audit
stats
```

The first half is the document half: chunk, embed, place, retrieve, reason. The second
half is the fraud half: three users on one device, one chargeback, and a cascade nobody
polled for. `node dev-9 audit` is the per-decision trail — what the device concluded,
from which trigger, and by how much its belief moved.

With no model configured, `ask` answers from retrieved chunks and says so in the answer —
`extractive-no-model` in the trailer. It is not pretending to be a model, and it must not
be quoted as one. `ingest`, chunking, placement, self-organisation, agent spawn, and the
audit trail are all real at this tier; only the final natural-language step is absent.

The shell is also scriptable — EOF exits, so it reads a file of commands the same way:

```bash
printf 'ingest docs\nstats\n' | cargo run -p scg-cli
```

And it runs one-shot, which is what `--ingest` and `--ask` are for:

```bash
cargo run -p scg-cli -- --ingest docs --ask "what is the corroboration horizon?"
```

And run the fraud-detection deliverable, which needs no model either:

```bash
cargo run --release -p scg-eval
```

`--release` matters. The metabolic sweep and the vector scan are hot loops and a debug
build is roughly 20× slower, which distorts every latency figure in the report.

---

## Tier 2 — real small language models, still no C++ toolchain

This is the tier most people want, and it is the reason the HTTP client in
`scg-inference/src/http.rs` is written against `std::net::TcpStream` instead of a crate.
Talking to a local model server over `http://127.0.0.1` needs no TLS, and no TLS means no
`ring`, no `aws-lc-rs`, no `cc`, and no CMake. So this path is **not behind a feature flag
at all** — it is compiled into every build, because it costs nothing to compile in. Which
backend runs is decided by `--scorer` / `--reasoner` / `--embedder` at startup.

Install [Ollama](https://ollama.com/download) (a normal installer, not a build), then:

```bash
ollama pull qwen2.5:3b-instruct
ollama pull nomic-embed-text
```

The second one is the embedder. It is a separate model and a separate flag because it
answers a separate question: `--reasoner` turns retrieved text into prose, `--embedder`
decides which text gets retrieved. Tier 1 uses in-process feature hashing for the second,
which works and is mediocre — it matches on shared words, not on meaning.

Check it is up — this should print a JSON object listing both models:

```bash
curl http://127.0.0.1:11434/api/tags
```

Now run either binary against it:

```bash
cargo run -p scg-cli -- --scorer ollama:qwen2.5:3b-instruct --reasoner ollama:qwen2.5:3b-instruct --embedder ollama
```

```bash
cargo run --release -p scg-eval -- --model-scorer ollama:qwen2.5:3b-instruct
```

Other models that fit in a few gigabytes and work here: `llama3.2:3b`, `phi3.5`,
`gemma2:2b`, `qwen2.5:1.5b-instruct`. Smaller is faster and worse; the eval report is how
you find out by how much, which is the whole point of running it on both.

**Any OpenAI-compatible server on plain HTTP works, not just Ollama.** `llama-server`,
LM Studio, vLLM, and text-generation-webui all expose the same route. The `ollama:` spec is
shorthand for `http://127.0.0.1:11434/v1`; use `http:` to point anywhere else:

```bash
cargo run -p scg-cli -- --scorer http://127.0.0.1:8080/v1#qwen2.5-3b-instruct
```

The part after `#` is the model id sent in the request body. Omit it and it defaults to
`SCG_API_MODEL`, then to `local-model`.

Two properties of this backend that are not conveniences:

- It is **blocking**, called from a dedicated `std::thread` worker, never from the tokio
  executor. HTTP latency is exactly as bad as token generation for an async runtime, and
  putting it on the executor would stall the message passing the whole graph depends on.
- Its `name()` — which lands in every audit entry — is reduced to host and model. No path,
  no query, no credential. An audit trail that leaks a key is worse than no audit trail.

If you set `SCG_API_KEY`, it is sent as a bearer token. A key that is exported but blank
counts as absent, because `Authorization: Bearer ` earns a 401 that reads like a wrong key
rather than a missing one.

---

## Tier 3 — in-process GGUF inference

Only take this tier if you specifically want the model inside the process rather than
behind a socket. It is the one place a C++ toolchain becomes unavoidable, because
`llama-cpp-2` compiles llama.cpp from source.

You need CMake and a C++ compiler:

- **Windows:** Visual Studio Build Tools with the "Desktop development with C++" workload,
  plus [CMake](https://cmake.org/download/). The MSVC Rust target, not the GNU one.
- **macOS:** `xcode-select --install` and `brew install cmake`.
- **Debian/Ubuntu:** `sudo apt install build-essential cmake libclang-dev clang`. `bindgen`
  is why the two LLVM packages are needed; without them the build fails while generating
  the `llama-cpp-sys-2` bindings, before any of this repository's code is compiled.

```bash
bash scripts/fetch-models.sh
cargo check -p scg-inference --features llama --all-targets
cargo test -p scg-inference --features llama
cargo build -p scg-inference --features llama
cargo run --release -p scg-eval -- --model-scorer llama:models/qwen2.5-3b-instruct-q4_k_m.gguf
```

If `scripts/fetch-models.sh` is not executable:

```bash
chmod +x scripts/fetch-models.sh
```

`llama-cpp-2` is pinned at `0.1`, which is a range, and that crate has made breaking API
changes inside `0.1.x`. `Cargo.lock` is committed precisely so the resolved patch version is
a recorded fact. As of 2026-11-25 it resolves to **0.1.156**, and that version moved sampling
off `LlamaContext` and onto `LlamaSampler`; `src/llama.rs`'s four-function `ffi` module is
where the change was absorbed. The `llama` feature therefore typechecks and its tests pass
on the pinned version.

What that does **not** prove: there are no `.gguf` weights in this checkout, so the build and
unit tests run, but an actual token-generation call has not been exercised here. Fetching a
model is the step that closes that gap, and `scripts/fetch-models.sh` prints the SHA-256 it
downloaded for you to compare against the model card.

---

## Tier 4 — a remote provider over HTTPS

Needed only for the local-vs-hosted column of the eval comparison. This is the tier that
wants TLS, and TLS is where a C compiler can sneak back in: `reqwest` is configured
`default-features = false` with `rustls-tls`, which is pure Rust at the protocol layer, but
its default crypto provider builds a little C and assembly.

```bash
cargo check -p scg-inference --features api --all-targets
cargo test -p scg-inference --features api
cargo build -p scg-inference --features api
export SCG_API_KEY=...
export SCG_API_MODEL=...
cargo run --release -p scg-eval -- --model-scorer api:https://api.example.com/v1
```

The `api` feature compiles and its 115 tests pass (5 are feature-only). No hosted provider
was called, so the local-vs-hosted column remains unrun. That is a missing measurement, not
a missing implementation.

If that fails to build, you do not need it. Tier 2 gives you a working model; tier 4 only
gives you a second column to compare against, and an unbuildable comparison is better
omitted than faked. Both columns run the identical dataset through the identical harness or
the comparison does not go in the report at all.

---

## Tier 5 — the dashboard

```bash
cargo run --release -p scg-server
```

Then, in a second terminal:

```bash
cd frontend && npm install && npm run dev
```

The server binds `127.0.0.1:8080`; the dev server proxies to it from `:5173`. The frontend
has been installed, typechecked, and built; `node scripts/dashboard-smoke.mjs` drives it
headlessly through all six scenarios, including the household control and malformed path.
The dashboard also exposes memory ingestion and bounded agent questions. The one build
warning is an 808.22 kB JavaScript chunk, which is a bundle-size warning rather than a
failure. See
`frontend/README.md`.

Two smoke tests cover the running system, both from the repository root:

```bash
node scripts/ws-smoke.mjs          # websocket: Hello, GraphReplaced, NodeSpawned, EdgeAdded,
                                   # ConfidenceChanged, DiagnosisCompleted, no lag
node scripts/dashboard-smoke.mjs   # headless Edge: scenarios, action extraction/approval workflow,
                                   # malformed review path, and captures a PNG
```

The dashboard smoke test needs Edge (or set `EDGE_PATH`), and both need the server and the
Vite dev server up. `docs/dashboard.png` and `docs/dashboard-malformed.png` are the captures
from the last run.

---

## Feature flags, in one place

| flag | crate | default | needs |
| --- | --- | --- | --- |
| `llama` | `scg-inference` | off | CMake, C++ toolchain |
| `api` | `scg-inference` | off | `reqwest` + `rustls` (builds some C) |

That is the whole list. In particular there is **no feature flag for the local model
server path** — the plain-HTTP backend in `scg-inference/src/http.rs` is compiled in
unconditionally because it adds no dependency, and which backend you get is a runtime
flag (`--scorer`, `--reasoner`, `--embedder`), not a compile-time one. `scg-ingest` has
no features at all; it does not know or care which backend produced its vectors.

`--all-features` needs tiers 3 and 4 both satisfied. `cargo build --workspace` needs
neither.

---

## Scorer and reasoner specs

Both binaries take the same grammar. There are two seams because they answer different
questions: a **scorer** turns one node's neighbourhood into a fraud score, and a
**reasoner** turns a goal plus retrieved chunks into prose.

| spec | what it is |
| --- | --- |
| `rules` | the deterministic rule engine. Scorer only. The eval baseline. |
| `extractive` | ranked chunk extraction, no model. Reasoner only, and the tier-1 default. |
| `stub` | fixed synthetic answer. Plumbing tests only; says `no-model` in every audit entry. |
| `malformed` | every response is unparseable. The graceful-degradation fixture. |
| `ollama` | `http://127.0.0.1:11434/v1`, model from `SCG_API_MODEL`. |
| `ollama:<model>` | the same, with the model named — e.g. `ollama:qwen2.5:3b-instruct`. |
| `http://host:port/v1[#model]` | any OpenAI-compatible server on plain HTTP. |
| `llama:<path.gguf>[#chatml\|#llama3\|#raw]` | in-process GGUF. Needs `--features llama`. |
| `api:<https-base-url>` | remote provider. Needs `--features api`. |

A spec naming a backend the binary was not built with is an **error**, not a silent
downgrade to the stub. A run that quietly measured a stub and reported it as a model is the
worst outcome available here.

## Embedder specs

`--embedder` is a third seam, and it takes its own small grammar. It decides which chunks
retrieval finds, which is upstream of everything the reasoner then says.

| spec | what it is |
| --- | --- |
| `hash` | in-process feature hashing, 256 floats. No server, no network. The default. |
| `hash:<dim>` | the same at another width. |
| `ollama` | `http://127.0.0.1:11434`, model from `$SCG_EMBED_MODEL`, else `nomic-embed-text`. |
| `ollama:<model>` | the same, with the model named. |
| `http://host:port/route[#model]` | any server exposing an embeddings route on plain HTTP. |

A remote spec **probes the server before returning**, so an unreachable endpoint or an
unpulled model is one error at startup rather than one refusal per chunk of a document
that then looks ingested. It is also where the vector width is learned, and that has to
happen before the first write.

**A corpus belongs to its embedder.** Vectors from two different embedders are not
comparable, and `cosine_similarity` reports the incomparability as `0.0` — as *dissimilar*,
not as an error. So a corpus embedded one way and queried another looks exactly like a
corpus in which nothing resembles anything. `memories` and `stats` print a count of
refused-for-width vectors so that case is visible rather than silent.

---

## What was verified, and what was not

**Verified 2026-11-26** on Ubuntu 24.04 under WSL with Rust 1.100.0, because this Windows
machine's Smart App Control blocks freshly linked executables:

| command | result |
| --- | --- |
| `cargo check --workspace --all-targets` | pass |
| `cargo test --workspace` | 321 passed, 0 failed |
| `cargo test -p scg-inference --features api` | 115 passed, 0 failed |
| `cargo test -p scg-inference --features llama` | 115 passed, 0 failed |
| `cargo run --release -p scg-eval -- --out reports/heldout.txt --json reports/heldout.json` | exited 0; validity section clean |
| `npm run typecheck` / `npm run build` | pass |
| `node scripts/ws-smoke.mjs` | pass |
| `node scripts/dashboard-smoke.mjs` | pass: six scenarios, memory-to-action dashboard flow, no console/network errors |
| `node scripts/domain-scenario-smoke.mjs` | pass: all three domain fixtures |
| `node scripts/presentation-smoke.mjs` | pass: memory, cited fact, deterministic proposal, approval, local simulation, cited agent answer, and generated-edge refusal |

The current [`reports/heldout.txt`](../reports/heldout.txt) is the authoritative result for
that run. The input dataset is seeded, but concurrent actor message ordering makes the
detector's output vary between runs. Generate a fresh report immediately before the demo
and quote its values only; these remain synthetic-data results for the rule scorer.

**Still not verified:**

- **No GGUF weights are present.** The `llama` feature compiles and its unit tests pass, but
  no real generation has run here.
- **No model server is installed.** Ollama is unreachable and no API key is configured, so
  the local-vs-hosted comparison column does not exist. The `api` feature compiles and its
  tests pass; no provider was called.
- **Windows-native Rust binaries do not run on this machine.** Smart App Control rejects
  them with `os error 4551`. Use the WSL commands above; this is a machine policy, not a
  defect in the build.
- **`scg-eval`'s `dataset.rs`, `harness.rs`, `report.rs`, and `main.rs` still have no unit
  tests.** The harness ran and its report is internally consistent, but that is not the same
  as those files being covered.
- **The dashboard bundle is one 808.22 kB chunk.** It loads and runs; the warning is about size,
  not correctness.

If a build fails, the useful thing to send back is the **first** error and its full
`error[E0xxx]` block, not the summary line. `cargo build --workspace 2>&1 | head -60` is
usually the whole story, because one bad type propagates into a dozen downstream
complaints.

See [`docs/implementation-status.md`](docs/implementation-status.md) for what has and has
not been verified, file by file.
