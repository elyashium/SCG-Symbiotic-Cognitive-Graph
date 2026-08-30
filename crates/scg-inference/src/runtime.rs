//! Failure taxonomy and the one trait a model backend has to implement.
//!
//! Everything in this crate is arranged around a single awkward fact: predicting
//! tokens is a *blocking, CPU-bound* call. It cannot go on the async executor.
//! `tokio::spawn`ing it does not make it async — it parks a runtime worker thread
//! for however long generation takes, and with a handful of concurrent nodes
//! reasoning at once the executor stops making progress on anything, including the
//! message passing the whole graph depends on. So inference runs on dedicated OS
//! threads (`std::thread::spawn`) and the async side waits on a channel.
//!
//! [`ModelRuntime`] takes `&mut self` deliberately. A llama.cpp context is not
//! shareable and generation mutates its KV cache, so there is one runtime *per
//! worker thread*, constructed on that thread. That is why [`crate::pool`] takes a
//! factory rather than a runtime.
//!
//! It also takes a structured [`Prompt`] rather than a flat string. Each backend
//! applies its own framing — a GGUF's chat template, or HTTP `system`/`user` roles
//! — and the wrong chat template is a real accuracy loss that presents as a bad
//! model, so the choice belongs to whichever backend actually knows.

use crate::prompt::Prompt;
use std::fmt;

/// Why a completion did not happen.
///
/// An enum rather than a string, because these are not equivalent and the report
/// says so: a queue overflow is a capacity problem, a backend error is an
/// operational one, and a timeout is neither. All of them end at
/// `InferenceOutcome::NeedsHumanReview`, but the reason recorded in the audit log
/// is the one that tells an operator what to fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// The model could not be loaded at all — missing file, unsupported format,
    /// out of memory. Fatal at construction time, so the caller can fall back to
    /// a different scorer before any node has been misled.
    Unavailable(String),
    /// Every worker is busy and the queue is full. Shedding load here is
    /// deliberate: queueing without bound would mean nodes waiting past their own
    /// timeout on work nobody is going to read.
    Overloaded { queued: usize },
    /// The pool was shut down while this job was in flight.
    ShuttingDown,
    /// The backend ran and failed — tokenization error, HTTP status, decode error.
    Backend(String),
    /// The backend ran and returned nothing. Distinguished from `Backend` because
    /// it usually means a sampling or stop-token misconfiguration rather than a
    /// fault.
    Empty,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Unavailable(why) => write!(f, "model unavailable: {why}"),
            RuntimeError::Overloaded { queued } => {
                write!(f, "inference queue full ({queued} jobs waiting)")
            }
            RuntimeError::ShuttingDown => write!(f, "inference pool shutting down"),
            RuntimeError::Backend(why) => write!(f, "backend error: {why}"),
            RuntimeError::Empty => write!(f, "backend returned an empty completion"),
        }
    }
}

impl std::error::Error for RuntimeError {}

/// One blocking text-completion backend, used from exactly one thread.
///
/// Note what is *not* required: `Send`. A llama.cpp context holds a raw pointer and
/// is bound to the thread that created it, so demanding `Send` here would rule out
/// the primary backend for no benefit. It is not needed either — the pool's factory
/// constructs a runtime *on* the worker thread that will use it, and the value never
/// crosses a thread boundary. The `Send` bounds that do matter are on the factory
/// closure, in [`RuntimeFactory`].
pub trait ModelRuntime: 'static {
    /// Recorded in every audit entry, so a stored decision can be attributed to
    /// the exact backend that made it. Include the model identity, not just the
    /// family — `"llama.cpp:qwen2.5-3b-instruct-q4_k_m"` rather than `"llama"`.
    fn name(&self) -> String;

    /// Generate a completion. Blocking, and expected to be slow.
    ///
    /// `&mut self` because generation mutates backend state (the KV cache). One
    /// instance per worker thread; never shared.
    fn complete(&mut self, prompt: &Prompt, max_tokens: usize) -> Result<String, RuntimeError>;
}

/// Builds one runtime per worker thread.
///
/// A boxed closure rather than a generic parameter so that `BlockingPool` is not
/// generic over the backend — the pool is identical for llama, HTTP, and the stub,
/// and making it generic would mean three monomorphised copies of the same
/// scheduling logic for no benefit.
pub type RuntimeFactory =
    Box<dyn Fn(usize) -> Result<Box<dyn ModelRuntime>, RuntimeError> + Send + Sync + 'static>;

/// A runtime with no model behind it, for testing the plumbing.
///
/// It returns one fixed, obviously-synthetic answer. That is the whole design: it
/// exists to prove that a prompt reaches a worker thread and an outcome comes back
/// to the awaiting task, and it must never be mistakable for a measurement.
/// A stub that produced *plausible* per-node scores would be a strawman generator
/// — the exact thing the no-fabricated-metrics rule exists to prevent — so it does
/// not look at the prompt at all, and its `name()` says `no-model` in every audit
/// entry it touches.
pub struct StubRuntime {
    latency: std::time::Duration,
}

impl StubRuntime {
    pub fn new() -> Self {
        StubRuntime {
            latency: std::time::Duration::ZERO,
        }
    }

    /// Simulate generation latency, so pool saturation and node-side timeouts can
    /// be tested without a model.
    pub fn with_latency(latency: std::time::Duration) -> Self {
        StubRuntime { latency }
    }
}

impl Default for StubRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelRuntime for StubRuntime {
    fn name(&self) -> String {
        "stub-no-model".to_string()
    }

    fn complete(&mut self, _prompt: &Prompt, _max_tokens: usize) -> Result<String, RuntimeError> {
        if !self.latency.is_zero() {
            std::thread::sleep(self.latency);
        }
        Ok(r#"{"fraud_score": 0.5, "rationale": "stub runtime: no model is loaded, this is not a judgement", "signals": ["stub"]}"#
            .to_string())
    }
}

/// A runtime that returns text a JSON parser cannot use.
///
/// This is the graceful-degradation path's test fixture and the `malformed_input`
/// demo scenario's backend. The failure it produces is the realistic one — models
/// preface JSON with commentary, emit truncated objects, or answer in prose — and
/// the requirement is that all of it lands on `NeedsHumanReview` with the reason
/// recorded, rather than on a panic or on a silent 0.0.
pub struct MalformedRuntime {
    responses: Vec<String>,
    next: usize,
}

impl MalformedRuntime {
    pub fn new() -> Self {
        MalformedRuntime {
            responses: vec![
                "I'm not able to assess this without more context.".to_string(),
                "{\"fraud_score\": ".to_string(),
                "{\"fraud_score\": \"very high\"}".to_string(),
                "{\"fraud_score\": 7.5}".to_string(),
                "```json\n{\"score\": 0.9}\n```".to_string(),
                String::new(),
            ],
            next: 0,
        }
    }

    pub fn with_responses(responses: Vec<String>) -> Self {
        MalformedRuntime {
            responses,
            next: 0,
        }
    }
}

impl Default for MalformedRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelRuntime for MalformedRuntime {
    fn name(&self) -> String {
        "malformed-fixture".to_string()
    }

    fn complete(&mut self, _prompt: &Prompt, _max_tokens: usize) -> Result<String, RuntimeError> {
        if self.responses.is_empty() {
            return Err(RuntimeError::Empty);
        }
        // Modulo rather than an index that could run off the end. Cycling keeps the
        // fixture usable across a whole dataset, which is how the degradation path
        // gets exercised at scale instead of in one unit test.
        let i = self.next % self.responses.len();
        self.next = self.next.wrapping_add(1);
        match self.responses.get(i) {
            Some(r) => Ok(r.clone()),
            None => Err(RuntimeError::Empty),
        }
    }
}
