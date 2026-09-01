//! Model-backed scoring for SCG.
//!
//! `scg-core` owns the graph and knows nothing about models: it calls a `Scorer`
//! and gets an `InferenceOutcome`. This crate provides one, backed by an actual
//! language model, and everything in it exists to satisfy three constraints that
//! the rule-based scorer got for free.
//!
//! **Inference never touches the async executor.** Token generation is a blocking,
//! CPU-bound call. It runs on a small fixed pool of `std::thread` workers with a
//! bounded queue ([`pool`]); the async side submits and awaits a channel, so the
//! tokio runtime stays free to keep every other node in the graph making progress.
//! See the [`pool`] module docs for why `tokio::spawn` and `spawn_blocking` are both
//! wrong here.
//!
//! **Unusable output resolves to an explicit state.** Models emit prose, truncated
//! JSON, wrong keys, and out-of-range numbers. Every one of those ends at
//! `InferenceOutcome::NeedsHumanReview` carrying a reason an operator can act on
//! ([`parse`]) — never a panic, never a silent `0.0`, and never a quiet fallback to
//! the rule engine, which would make the model column of the eval report secretly
//! part rules.
//!
//! That last claim is meant to be checked rather than trusted, so here is the check
//! and its expected result:
//!
//! ```text
//! grep -rnE '\.unwrap\(|\.expect\(|panic!' crates/scg-inference/src
//! ```
//!
//! Every hit is inside a `#[cfg(test)]` module — assertions in tests are supposed to
//! panic, that is what a failing test is. Exactly one hit is not a test: an
//! `unwrap_or_else` in [`api`] supplying a default model name when `SCG_API_MODEL` is
//! unset, which is the infallible combinator and cannot panic. Non-test code in this
//! crate contains no `unwrap`, no `expect`, no `panic!`, and no range-indexing of a
//! slice or string. If that grep ever shows a hit outside a test module, the guarantee
//! above has been broken.
//!
//! **The comparison stays honest.** The prompt ([`prompt`]) gives the model the
//! neighbourhood and the domain, and deliberately withholds the rule engine's
//! weights and thresholds. Both scorers receive the identical `ScoringContext` and
//! run through the identical harness; a prompt that restated the rules would report
//! instruction-following as detection.
//!
//! ## Features
//!
//! Nothing model-related is on by default. `llama-cpp-2` compiles llama.cpp from
//! source and needs CMake plus a C++ toolchain, so `cargo build --workspace` would
//! stop working on a machine that has neither. [`runtime::StubRuntime`] exercises
//! the whole prompt → pool → parse → outcome path without a model, which is where
//! the bugs actually live.
//!
//! - `llama` — in-process GGUF inference.
//! - `api` — HTTP backend, for the local-vs-API comparison.

pub mod parse;
pub mod pool;
pub mod prompt;
pub mod runtime;
pub mod scorer;

#[cfg(feature = "llama")]
pub mod llama;

#[cfg(feature = "api")]
pub mod api;

pub use parse::parse_outcome;
pub use pool::{BlockingPool, PoolStats, MAX_WORKERS};
pub use prompt::{Prompt, MAX_RESPONSE_TOKENS};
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

/// Build a scorer from a spec string.
///
/// The single place feature gating is handled, so callers (`scg-eval`,
/// `scg-server`) do not each grow their own `#[cfg]` ladder.
///
/// - `stub` — no model; fixed, obviously-synthetic answer. Plumbing only.
/// - `malformed` — the graceful-degradation fixture: every response is unusable.
/// - `llama:<path-to-gguf>` — in-process GGUF, needs `--features llama`.
/// - `api:<base-url>` — HTTP backend, needs `--features api`.
///
/// A spec naming a backend the binary was not built with is an error rather than a
/// silent downgrade to the stub. A run that quietly measured a stub and reported it
/// as a model is the worst outcome available here.
pub fn scorer_from_spec(
    spec: &str,
    workers: usize,
) -> Result<Arc<dyn scg_core::Scorer>, RuntimeError> {
    let workers = workers.clamp(1, MAX_WORKERS);
    let depth = workers * QUEUE_PER_WORKER;
    let (kind, arg) = match spec.split_once(':') {
        Some((k, a)) => (k.trim(), a.trim()),
        None => (spec.trim(), ""),
    };
    // Read only by the feature-gated arms below. Without those features it is
    // genuinely unused, and a warning there would be noise rather than a finding.
    let _ = &arg;

    let factory: RuntimeFactory = match kind {
        "stub" => Box::new(|_| Ok(Box::new(StubRuntime::new()))),
        "malformed" => Box::new(|_| Ok(Box::new(MalformedRuntime::new()))),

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
                 (needs CMake and a C++ toolchain)"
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
                "built without the `api` feature; rebuild with `--features api`".to_string(),
            ))
        }

        other => {
            return Err(RuntimeError::Unavailable(format!(
                "unknown backend {other:?}; expected stub, malformed, llama:<path>, or api:<url>"
            )))
        }
    };

    let pool = BlockingPool::start(workers, depth, factory)?;
    Ok(Arc::new(ModelScorer::new(Arc::new(pool))))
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
    use scg_core::Scorer;

    #[test]
    fn an_unknown_backend_is_an_error_not_a_silent_stub() {
        let err = scorer_from_spec("gpt-9", 2).err();
        assert!(matches!(err, Some(RuntimeError::Unavailable(_))), "{err:?}");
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
                    assert!(why.contains("--features llama"), "{why}")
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
    fn clipping_respects_char_boundaries() {
        assert_eq!(clip_chars("abc", 8), "abc");
        assert_eq!(clip_chars("abcdef", 3), "abc…");
        // Multi-byte: the byte-slicing version panics here.
        assert_eq!(clip_chars("日本語テスト", 3), "日本語…");
    }
}
