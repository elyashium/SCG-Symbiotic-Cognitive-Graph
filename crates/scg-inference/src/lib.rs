//! Model-backed scoring and reasoning for SCG.
//!
//! `scg-core` owns the graph and knows nothing about models: it calls a `Scorer` or a
//! `Reasoner` and gets back a domain outcome. This crate provides both, backed by an
//! actual language model, and everything in it exists to satisfy three constraints that
//! the rule-based scorer got for free.
//!
//! **Inference never touches the async executor.** Token generation is a blocking,
//! CPU-bound call. It runs on a small fixed pool of `std::thread` workers with a
//! bounded queue ([`pool`]); the async side submits and awaits a channel, so the
//! tokio runtime stays free to keep every other node in the graph making progress.
//! See the [`pool`] module docs for why `tokio::spawn` and `spawn_blocking` are both
//! wrong here. This applies to HTTP backends too: a network wait occupies a runtime
//! thread exactly as harmfully as a matrix multiply.
//!
//! **Unusable output resolves to an explicit state.** Models emit prose, truncated
//! JSON, wrong keys, and out-of-range numbers. Every one of those ends at
//! `InferenceOutcome::NeedsHumanReview` ([`parse`]) or `ReasoningOutcome::NeedsHumanReview`
//! ([`reasoner`]) carrying a reason an operator can act on — never a panic, never a
//! silent `0.0`, never a blank answer, and never a quiet fallback to the rule engine,
//! which would make the model column of the eval report secretly part rules.
//!
//! That last claim is meant to be checked rather than trusted, so here is the check
//! and its expected result:
//!
//! ```text
//! grep -rnE '\.unwrap\(|\.expect\(|panic!|unreachable!' crates/scg-inference/src
//! ```
//!
//! Every hit is inside a `#[cfg(test)]` module — assertions in tests are supposed to
//! panic, that is what a failing test is. Outside test modules this crate contains no
//! `unwrap`, no `expect`, no `panic!`, and no range-indexing of a slice or string. The
//! infallible combinators (`unwrap_or`, `unwrap_or_else`, `unwrap_or_default`) do appear
//! in non-test code and cannot panic by construction; a looser grep for `\.unwrap` will
//! show those, which is why the pattern above is anchored on the paren.
//!
//! **The comparison stays honest.** The scoring prompt ([`prompt`]) gives the model the
//! neighbourhood and the domain, and deliberately withholds the rule engine's weights
//! and thresholds. Both scorers receive the identical `ScoringContext` and run through
//! the identical harness; a prompt that restated the rules would report
//! instruction-following as detection. For the same reason the two HTTP backends share
//! one request builder and one response reader ([`openai`]) rather than each having
//! their own: they are the two columns of the local-vs-hosted comparison, and two
//! parsers drift until "which model is better" becomes "which parser was more
//! forgiving".
//!
//! ## Reaching a model
//!
//! There are three transports, and which of them a given machine can build matters more
//! than it looks:
//!
//! - **[`ollama`] — plain HTTP over `std::net`. On in every build, adds no dependency.**
//!   Any OpenAI-compatible server on `http://127.0.0.1` goes through it: Ollama,
//!   `llama-server`, LM Studio, vLLM. There is no TLS on loopback, so there is no
//!   `rustls`, no `ring`, no `cc`, and no C toolchain — see [`http`].
//! - [`llama`] — in-process GGUF, behind `--features llama`. `llama-cpp-2` compiles
//!   llama.cpp from source, which needs CMake and a C++ compiler.
//! - [`api`] — HTTPS via `reqwest`, behind `--features api`. Needed for a hosted
//!   provider, and needs a C toolchain for rustls's crypto provider.
//!
//! The first of those is why the default build can run a small language model at all.
//! Before it existed, a machine without CMake and without a C compiler had no model
//! path, and the system silently degraded to the rule engine on exactly the machines
//! most likely to be running a demo. [`runtime::StubRuntime`] still exercises the whole
//! prompt → pool → parse → outcome path with no server at all, which is where the
//! plumbing bugs live.
//!
//! ## Embeddings
//!
//! [`embedder_from_spec`] is the third runtime flag, next to the scorer and the reasoner,
//! and it points at the same transports. It defaults to
//! [`scg_core::HashingEmbedder`] — in-process, deterministic, no server — so document
//! ingestion, chunk placement, and retrieval all work on a machine with nothing installed,
//! and a real embedding model is one flag away rather than one rebuild away.
//!
//! Embedding gets its own pool ([`embedder`]) rather than sharing the scoring one, because
//! the two carry different payloads (`Prompt` → text versus text → `Vec<f32>`) and want
//! different queue depths. It also carries guards the scoring path does not need: a
//! vector is *stored*, and a stored vector of the wrong width or with a NaN in it degrades
//! every later comparison silently, reporting "nothing is similar" rather than an error.
//!
//! ## Features
//!
//! - `llama` — in-process GGUF inference. Needs CMake + a C++ toolchain.
//! - `api` — HTTPS backend, for the local-vs-hosted comparison. Needs a C toolchain.
//!
//! Neither is on by default, and that is deliberate rather than lazy: `cargo build
//! --workspace` has to succeed on a machine that has neither, or the repo cannot be
//! built at all. Nothing else is gated — the plain-HTTP backend adds no dependency, so
//! there is nothing a flag could switch off except the ability to reach a model.

pub mod embedder;
pub mod http;
pub mod ollama;
pub mod openai;
pub mod parse;
pub mod pool;
pub mod prompt;
pub mod reasoner;
pub mod runtime;
pub mod scorer;

#[cfg(feature = "llama")]
pub mod llama;

#[cfg(feature = "api")]
pub mod api;

pub use embedder::{
    BlockingEmbed, EmbedStats, PooledEmbedder, DEFAULT_EMBED_WORKERS, MAX_EMBED_WORKERS,
};
pub use parse::parse_outcome;
pub use pool::{BlockingPool, PoolStats, MAX_WORKERS};
pub use prompt::{Prompt, MAX_RESPONSE_TOKENS};
pub use reasoner::{ModelReasoner, ReasonerStats, INSUFFICIENT_CONTEXT};
pub use runtime::{MalformedRuntime, ModelRuntime, RuntimeError, RuntimeFactory, StubRuntime};
pub use scorer::{ModelScorer, ScorerStats, DEFAULT_BUDGET};

use std::sync::Arc;

/// Default worker count.
///
/// Two, not "number of cores". Each worker holds its own model context — for a
/// quantised 3B model roughly a gigabyte apiece — so the ceiling here is memory,
/// not compute, and oversubscribing makes every individual prediction slower while
/// adding no throughput.
pub const DEFAULT_WORKERS: usize = 2;

/// Queue slots per worker.
///
/// Four is enough to keep workers fed across a burst without letting a job sit
/// long enough that the node which asked for it has already timed out. Deeper
/// queues do not add throughput; they convert shed load into wasted predictions.
pub const QUEUE_PER_WORKER: usize = 4;

/// Every backend a spec can name, in one string.
///
/// Shared by the error paths so an unknown spec lists exactly what the documentation
/// does. The feature-gated backends are listed even in a binary that lacks them, and
/// named as needing a flag: omitting them would leave someone holding a GGUF file with
/// no hint that a rebuild is the thing standing between them and a model.
const BACKENDS: &str = "stub, malformed, ollama[:<model>], \
                        http://<host>:<port>/<base>[#<model>], \
                        llama:<path.gguf> (needs --features llama), \
                        or api:<base-url> (needs --features api)";

/// Build a worker pool from a spec string.
///
/// The single place feature gating is handled, so callers (`scg-eval`, `scg-server`,
/// `scg-cli`) do not each grow their own `#[cfg]` ladder.
///
/// - `stub` — no model; fixed, obviously-synthetic answer. Plumbing only.
/// - `malformed` — the graceful-degradation fixture: every response is unusable.
/// - `ollama` / `ollama:<model>` — a local OpenAI-compatible server on
///   `http://127.0.0.1:11434/v1`. Needs no build tools.
/// - `http://<host>:<port>/<base>[#<model>]` — the same backend pointed anywhere else.
/// - `llama:<path-to-gguf>` — in-process GGUF, needs `--features llama`.
/// - `api:<base-url>` — HTTPS backend, needs `--features api`.
///
/// A spec naming a backend the binary was not built with is an error rather than a
/// silent downgrade to the stub. A run that quietly measured a stub and reported it
/// as a model is the worst outcome available here.
///
/// Exposed so a caller that wants both a [`ModelScorer`] and a [`ModelReasoner`] can
/// build one pool and wrap it twice. Two pools each sized "small" are together sized
/// large, and the ceiling on this machine is memory.
pub fn pool_from_spec(spec: &str, workers: usize) -> Result<Arc<BlockingPool>, RuntimeError> {
    let workers = workers.clamp(1, MAX_WORKERS);
    let depth = workers * QUEUE_PER_WORKER;
    let spec = spec.trim();

    // Checked *before* the `split_once(':')` below, and the order is load-bearing:
    // splitting `http://127.0.0.1:11434/v1` on its first colon yields kind `"http"` and
    // arg `"//127.0.0.1:11434/v1"`, which then has to be reassembled by guessing the
    // scheme back on. Matching the prefix first means the URL is never taken apart.
    //
    // `https://` lands here too, deliberately. The plain-HTTP backend refuses it at
    // construction with a message naming `--features api`, which is the actual next
    // step; routing it to the unknown-backend arm instead would report it as a typo.
    let (kind, arg) = if spec.starts_with("http://") || spec.starts_with("https://") {
        ("url", spec)
    } else {
        match spec.split_once(':') {
            // Only the *first* colon, so `ollama:qwen2.5:3b-instruct` keeps its tag. A
            // model name and a spec separator use the same character.
            Some((k, a)) => (k.trim(), a.trim()),
            None => (spec, ""),
        }
    };

    let factory: RuntimeFactory = match kind {
        "stub" => Box::new(|_| Ok(Box::new(StubRuntime::new()))),
        "malformed" => Box::new(|_| Ok(Box::new(MalformedRuntime::new()))),

        "ollama" | "url" => {
            let cfg = if kind == "url" {
                ollama::OllamaConfig::from_url(arg)
            } else {
                ollama::OllamaConfig::local(arg)
            };
            // Parsed once here, on the calling thread, so a malformed URL is one error
            // before any worker thread exists. The runtime holds nothing but a parsed
            // URL, so building and dropping one costs nothing.
            let _ = ollama::OllamaRuntime::new(&cfg)?;
            Box::new(move |_| {
                ollama::OllamaRuntime::new(&cfg).map(|r| -> Box<dyn ModelRuntime> { Box::new(r) })
            })
        }

        #[cfg(feature = "llama")]
        "llama" => {
            let cfg = llama::LlamaConfig::new(arg);
            // The weights load here, once, on the calling thread — so a bad path is
            // one error at startup rather than N identical ones from inside worker
            // threads. Only the per-worker context is built by the factory.
            let model = llama::load_shared(&cfg)?;
            Box::new(move |_| {
                llama::LlamaRuntime::new(model, &cfg)
                    .map(|r| -> Box<dyn ModelRuntime> { Box::new(r) })
            })
        }
        #[cfg(not(feature = "llama"))]
        "llama" => {
            return Err(RuntimeError::Unavailable(
                "built without the `llama` feature; rebuild with `--features llama` \
                 (needs CMake and a C++ toolchain), or use `ollama:<model>` against a \
                 local model server, which needs neither"
                    .to_string(),
            ))
        }

        #[cfg(feature = "api")]
        "api" => {
            let cfg = api::ApiConfig::new(arg);
            Box::new(move |_| {
                api::ApiRuntime::new(&cfg).map(|r| -> Box<dyn ModelRuntime> { Box::new(r) })
            })
        }
        #[cfg(not(feature = "api"))]
        "api" => {
            return Err(RuntimeError::Unavailable(
                "built without the `api` feature; rebuild with `--features api` (needs a \
                 C toolchain for rustls), or use `http://<host>:<port>/<base>` for a \
                 server reachable without TLS"
                    .to_string(),
            ))
        }

        other => {
            return Err(RuntimeError::Unavailable(format!(
                "unknown backend {other:?}; expected {BACKENDS}"
            )))
        }
    };

    BlockingPool::start(workers, depth, factory).map(Arc::new)
}

/// Build a [`Scorer`](scg_core::Scorer) from a spec string. Grammar as
/// [`pool_from_spec`].
pub fn scorer_from_spec(
    spec: &str,
    workers: usize,
) -> Result<Arc<dyn scg_core::Scorer>, RuntimeError> {
    Ok(Arc::new(ModelScorer::new(pool_from_spec(spec, workers)?)))
}

/// Build a [`Reasoner`](scg_core::Reasoner) from a spec string.
///
/// Everything [`pool_from_spec`] accepts, plus two that need no pool:
///
/// - `extractive` (also `none`, and the empty string) — quote the retrieved text,
///   ranked and attributed, and label it as not generated. The default, so that
///   ingestion, chunking, placement, retrieval, and the agent loop are all runnable on
///   a machine with no model server at all.
/// - `review` — always route to review, for exercising the failure path.
pub fn reasoner_from_spec(
    spec: &str,
    workers: usize,
) -> Result<Arc<dyn scg_core::Reasoner>, RuntimeError> {
    match spec.trim() {
        "extractive" | "none" | "" => {
            return Ok(Arc::new(scg_core::ExtractiveReasoner::new()));
        }
        "review" => {
            return Ok(Arc::new(scg_core::AlwaysReviewReasoner::new(
                "the `review` reasoner was selected; every question routes to review",
            )));
        }
        _ => {}
    }
    Ok(Arc::new(ModelReasoner::new(pool_from_spec(spec, workers)?)))
}

/// Every embedding backend a spec can name.
const EMBEDDERS: &str = "hash[:<dim>], ollama[:<model>], \
                         or http://<host>:<port>/<route>[#<model>]";

/// Build a [`TextEmbedder`](scg_core::TextEmbedder) from a spec string.
///
/// - `hash` (also `none`, and the empty string) — in-process feature hashing, 256 floats
///   wide, no server and no network. The default, so chunking, placement, and retrieval
///   are all runnable and testable on a machine with nothing installed.
/// - `hash:<dim>` — the same, at another width. Clamped, not validated.
/// - `ollama` / `ollama:<model>` — a local model server's embeddings route. `<model>`
///   defaults to `$SCG_EMBED_MODEL`, then to `nomic-embed-text`.
/// - `http://<host>:<port>/<route>[#<model>]` — the same backend pointed anywhere else.
///   The route decides the request shape; see [`ollama::EmbedWire`].
///
/// A remote spec **probes the server before returning**, so an unreachable endpoint or an
/// unpulled model is one error here rather than one refusal per chunk of a document that
/// then looks ingested. It is also where the vector width is learned, and that has to
/// happen before the first write: a corpus half of one width and half of another is not a
/// corpus, and the symptom is silence rather than an error.
///
/// This is a runtime flag rather than a cargo feature, exactly like `--scorer`. There is
/// nothing to gate — the transport is plain HTTP over `std::net` and adds no dependency.
///
/// # A corpus belongs to its embedder
///
/// Vectors from two different embedders are not comparable, and
/// [`scg_core::cosine_similarity`] reports the incomparability as `0.0` — as *dissimilar*,
/// not as an error. So switching this flag against a graph that already holds chunks
/// silently retires them. Nothing here can prevent that, because the process holding the
/// old corpus is gone; [`scg_core::TextEmbedder::name`] exists so the mismatch is at least
/// visible in what gets recorded.
pub fn embedder_from_spec(
    spec: &str,
    workers: usize,
) -> Result<Arc<dyn scg_core::TextEmbedder>, RuntimeError> {
    let spec = spec.trim();

    // Same ordering rule as `pool_from_spec`: match the URL prefix before splitting on a
    // colon, or `http://127.0.0.1:11434/api/embeddings` becomes the backend `http` with
    // the argument `//127.0.0.1:11434/api/embeddings`.
    let (kind, arg) = if spec.starts_with("http://") || spec.starts_with("https://") {
        ("url", spec)
    } else {
        match spec.split_once(':') {
            Some((k, a)) => (k.trim(), a.trim()),
            None => (spec, ""),
        }
    };

    match kind {
        "hash" | "hashing" | "none" | "" => {
            let embedder = match arg.parse::<usize>() {
                Ok(dim) => scg_core::HashingEmbedder::with_dim(dim),
                // A width that does not parse is not silently ignored. `hash:768`
                // mistyped as `hash:76 8` would otherwise produce a 256-wide corpus
                // that looks exactly like the one that was asked for.
                Err(_) if !arg.is_empty() => {
                    return Err(RuntimeError::Unavailable(format!(
                        "`hash:{arg}` — the part after the colon is a vector width, \
                         e.g. `hash:768`"
                    )))
                }
                Err(_) => scg_core::HashingEmbedder::new(),
            };
            Ok(Arc::new(embedder))
        }

        "ollama" | "url" => {
            let cfg = if kind == "url" {
                ollama::EmbedConfig::from_url(arg)
            } else {
                ollama::EmbedConfig::local(arg)
            };
            let backend = Arc::new(ollama::OllamaEmbedder::new(&cfg)?);
            let workers = if workers == 0 {
                DEFAULT_EMBED_WORKERS
            } else {
                workers
            };
            PooledEmbedder::start(backend, workers)
                .map(|e| -> Arc<dyn scg_core::TextEmbedder> { Arc::new(e) })
        }

        other => Err(RuntimeError::Unavailable(format!(
            "unknown embedding backend {other:?}; expected {EMBEDDERS}"
        ))),
    }
}

/// Truncate to `max` characters, appending `…` if anything was cut.
///
/// By character, not by byte. `&s[..400]` panics when byte 400 lands inside a
/// multi-byte sequence, and model output — or an ingested entity id — containing an
/// em-dash or a non-Latin script is entirely ordinary. So the obvious version of
/// this function is a panic on valid input, reached without a single `unwrap`, which
/// is why every string this crate puts into a prompt or an audit entry goes through
/// here.
pub(crate) fn clip_chars(s: &str, max: usize) -> String {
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

#[cfg(test)]
mod lib_tests {
    use super::*;
    use scg_core::{Reasoner, Scorer, TextEmbedder};

    #[test]
    fn an_unknown_backend_is_an_error_not_a_silent_stub() {
        let err = scorer_from_spec("gpt-9", 2).err();
        match err {
            Some(RuntimeError::Unavailable(why)) => {
                // The message has to list the way forward, not just refuse.
                assert!(why.contains("ollama"), "{why}");
                assert!(why.contains("gpt-9"), "{why}");
            }
            other => panic!("expected an Unavailable error: {other:?}"),
        }
    }

    #[test]
    fn a_backend_the_binary_lacks_says_so_instead_of_downgrading() {
        // Exactly the failure that would otherwise produce a report labelled "local
        // model" containing stub numbers.
        #[cfg(not(feature = "llama"))]
        {
            let err = scorer_from_spec("llama:models/x.gguf", 2).err();
            match err {
                Some(RuntimeError::Unavailable(why)) => {
                    assert!(why.contains("--features llama"), "{why}");
                    // And names the path that needs no toolchain, because that is the
                    // one most people can actually take.
                    assert!(why.contains("ollama"), "{why}");
                }
                other => panic!("expected an Unavailable error: {other:?}"),
            }
        }
    }

    #[test]
    fn the_stub_spec_builds_and_is_identifiable_in_the_audit_trail() {
        let scorer = scorer_from_spec("stub", 1).expect("stub scorer");
        assert!(scorer.name().contains("no-model"), "{}", scorer.name());
    }

    #[test]
    fn a_url_spec_is_not_split_on_its_scheme_colon() {
        // `split_once(':')` first would give kind `"http"` and arg
        // `"//127.0.0.1:1/v1"`, i.e. an unknown backend for a perfectly good URL.
        // Port 1 on loopback: parsing and pool construction succeed without touching
        // the network, which is the whole point — the URL is validated at startup and
        // the connection is not attempted until a node asks.
        let pool = pool_from_spec("http://127.0.0.1:1/v1#test-model", 1).expect("url pool");
        assert_eq!(pool.backend(), "http:127.0.0.1:1/test-model");
    }

    #[test]
    fn an_https_spec_is_told_which_flag_it_needs() {
        // Routed to the plain-HTTP arm on purpose: its refusal names `--features api`,
        // whereas the unknown-backend arm would report a valid URL as a typo.
        match pool_from_spec("https://api.example.com/v1#gpt-x", 1) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("--features api"), "{why}"),
            Ok(p) => panic!("an https spec built a plain-HTTP pool: {}", p.backend()),
            Err(other) => panic!("expected Unavailable: {other:?}"),
        }
    }

    #[test]
    fn a_model_tag_is_not_mistaken_for_a_spec_separator() {
        // `ollama:qwen2.5:3b-instruct` — splitting on every colon would ask the server
        // for the model `qwen2.5`, which is a different model or none at all.
        let pool = pool_from_spec("ollama:qwen2.5:3b-instruct", 1).expect("ollama pool");
        assert!(
            pool.backend().ends_with("/qwen2.5:3b-instruct"),
            "{}",
            pool.backend()
        );
    }

    #[test]
    fn the_default_reasoner_needs_no_model_and_says_so() {
        // The claim `BUILD.md` makes about a no-model run, pinned: the trailer next to
        // every answer reads `reasoner: extractive-no-model`.
        let r = reasoner_from_spec("", 1).expect("default reasoner");
        assert_eq!(r.name(), "extractive-no-model");
        assert_eq!(
            reasoner_from_spec("extractive", 1).expect("named").name(),
            "extractive-no-model"
        );
    }

    #[test]
    fn a_scorer_and_a_reasoner_can_share_one_pool() {
        // Two pools each sized "small" are together sized large, and each worker holds
        // its own model context.
        let pool = pool_from_spec("stub", 2).expect("pool");
        let scorer = ModelScorer::new(Arc::clone(&pool));
        let reasoner = ModelReasoner::new(Arc::clone(&pool));
        assert_eq!(pool.workers(), 2);
        assert!(scorer.name().contains("stub-no-model"));
        assert!(reasoner.name().contains("stub-no-model"));
    }

    #[test]
    fn clipping_respects_char_boundaries() {
        assert_eq!(clip_chars("abc", 8), "abc");
        assert_eq!(clip_chars("abcdef", 3), "abc…");
        // Multi-byte: the byte-slicing version panics here.
        assert_eq!(clip_chars("日本語テスト", 3), "日本語…");
    }

    #[test]
    fn the_default_embedder_needs_no_server_and_names_its_width() {
        // The claim `BUILD.md` makes about ingesting a document with nothing installed.
        let e = embedder_from_spec("", 2).expect("default embedder");
        assert_eq!(e.dim(), scg_core::DEFAULT_EMBED_DIM);
        assert_eq!(e.name(), "hashing-256d");
        assert_eq!(embedder_from_spec("none", 2).expect("none").dim(), e.dim());
        assert_eq!(embedder_from_spec("hash", 2).expect("hash").dim(), e.dim());
    }

    #[test]
    fn a_hash_width_is_honoured_and_recorded() {
        let e = embedder_from_spec("hash:768", 2).expect("wide hash");
        assert_eq!(e.dim(), 768);
        assert_eq!(e.name(), "hashing-768d");
    }

    #[test]
    fn a_width_that_is_not_a_number_is_an_error_not_a_silent_default() {
        // `hash:76 8` producing a 256-wide corpus that looks like the 768-wide one that
        // was asked for is the failure this rules out. The mismatch would surface later
        // as retrieval returning nothing, with no error anywhere.
        match embedder_from_spec("hash:76 8", 2) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("hash:768"), "{why}"),
            Ok(_) => panic!("expected Unavailable, got Ok"),
            Err(e) => panic!("expected Unavailable: {e:?}"),
        }
    }

    #[test]
    fn an_unknown_embedding_backend_lists_the_ones_that_exist() {
        match embedder_from_spec("word2vec", 2) {
            Err(RuntimeError::Unavailable(why)) => {
                assert!(why.contains("word2vec"), "{why}");
                assert!(why.contains("ollama"), "{why}");
                assert!(why.contains("hash"), "{why}");
            }
            Ok(_) => panic!("expected Unavailable, got Ok"),
            Err(e) => panic!("expected Unavailable: {e:?}"),
        }
    }

    #[test]
    fn an_embedding_url_is_not_split_on_its_scheme_colon() {
        // Routed to the URL arm and refused at parse, before any socket: an `https`
        // endpoint needs `--features api`. Reaching that message rather than "unknown
        // backend `http`" is the assertion — the alternative is a valid URL reported as
        // a typo. Hermetic: nothing is connected to.
        match embedder_from_spec("https://api.example.com/v1/embeddings#text-embed", 2) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("--features api"), "{why}"),
            Ok(_) => panic!("expected Unavailable, got Ok"),
            Err(e) => panic!("expected Unavailable: {e:?}"),
        }
    }

    #[test]
    fn an_embedding_model_tag_survives_the_spec_split() {
        // `ollama:mxbai-embed-large:335m` — splitting on every colon would ask the server
        // for `mxbai-embed-large`, which is a different model or none at all. Asserted
        // through `EmbedConfig` rather than through a pool, because building the pool
        // probes the server and this test does not need one.
        let cfg = ollama::EmbedConfig::local("mxbai-embed-large:335m");
        assert_eq!(cfg.model, "mxbai-embed-large:335m");
        assert_eq!(cfg.endpoint, ollama::OLLAMA_EMBED_ENDPOINT);
    }
}
