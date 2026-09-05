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

- **`--all-targets` is not optional.** Every one of this workspace's ~308 tests lives in a
  `#[cfg(test)] mod tests`, and a plain `cargo check` or `cargo build` does not compile
  `#[cfg(test)]` code at all. Without the flag you can get a clean build and still have
  hundreds of never-typechecked lines.
- **`check` before `build`** because `check` does no linking. On Windows without the MSVC
  linker that is the difference between getting the complete list of type errors and getting
  one message about `link.exe`. Every type, trait, and borrow error surfaces under `check`.
- **`scg-server` first** because it is the most recently written crate, so its 22 tests have
  had the least hand-verification. Narrowing to one crate also keeps the first error list
  short enough to read.

The first build resolves the dependency graph from scratch (there is no `Cargo.lock` yet),
so it needs network access and will take a few minutes. Later builds do not.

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
- **Debian/Ubuntu:** `sudo apt install build-essential cmake`.

```bash
bash scripts/fetch-models.sh
cargo build -p scg-inference --features llama
cargo run --release -p scg-eval -- --model-scorer llama:models/qwen2.5-3b-instruct-q4_k_m.gguf
```

If `scripts/fetch-models.sh` is not executable:

```bash
chmod +x scripts/fetch-models.sh
```

`llama-cpp-2` is pinned at `0.1`, which is a range, and that crate has made breaking API
changes inside `0.1.x`. `Cargo.lock` is not ignored (see `.gitignore`) precisely so the
resolved patch version becomes a recorded fact — but **the file does not exist yet**,
because no build has ever run here. It is generated by the first `cargo build`, and
committing it at that point is what turns "whichever version resolved" into provenance.
Until then, a `--features llama` build resolves whatever `0.1.x` exists that day, and
`src/llama.rs` was written against the API as documented rather than against a pinned
patch. If it fails to compile on a version mismatch, that is the most likely reason.

---

## Tier 4 — a remote provider over HTTPS

Needed only for the local-vs-hosted column of the eval comparison. This is the tier that
wants TLS, and TLS is where a C compiler can sneak back in: `reqwest` is configured
`default-features = false` with `rustls-tls`, which is pure Rust at the protocol layer, but
its default crypto provider builds a little C and assembly.

```bash
cargo build -p scg-inference --features api
export SCG_API_KEY=...
export SCG_API_MODEL=...
cargo run --release -p scg-eval -- --model-scorer api:https://api.example.com/v1
```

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
has never had `npm install` run against it either — see `frontend/README.md`.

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

## The honest caveat

**No part of this repository has ever been compiled or run.** Not `cargo build`, not
`cargo test`, not `npm install`. Every crate was written without a compiler available in
the authoring environment, so the first build will almost certainly surface errors — most
likely trait-bound and borrow mismatches, which are the class hand-checking is worst at.

That is a statement about this file too: the commands above are the intended interface, not
a transcript of them succeeding.

If a build fails, the useful thing to send back is the **first** error and its full
`error[E0xxx]` block, not the summary line. `cargo build --workspace 2>&1 | head -60` is
usually the whole story, because one bad type propagates into a dozen downstream
complaints.

Relatedly, and for the same reason: this repository states no precision, recall, latency,
or cost figure anywhere. Those come out of `cargo run --release -p scg-eval` against a
held-out split, and the first place any of them should appear is that command's output.

See [`docs/implementation-status.md`](docs/implementation-status.md) for what has and has
not been verified, file by file.
