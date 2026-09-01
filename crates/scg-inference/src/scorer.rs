//! The [`Scorer`] the graph actually installs.
//!
//! This is a thin adapter, and it is worth saying what it deliberately does *not*
//! do.
//!
//! **There is no fallback to the rule engine.** A tempting version of this file
//! catches an unparseable completion, quietly runs `RuleScorer::evaluate`, and
//! returns that instead — the graph keeps working and nothing looks broken. That
//! would break two things at once. It violates the requirement that unusable model
//! output resolve to an *explicit* state, since a rule-derived score is
//! indistinguishable in the audit log from a model-derived one unless every entry
//! is read carefully. And it silently corrupts the local-vs-API comparison: the
//! "model" column would be part rules, in a proportion nobody measured, which is
//! precisely the kind of number that must not go in front of judges. Failure here
//! resolves to `NeedsHumanReview` with the reason recorded, and `scg-eval` reports
//! the review rate as a first-class figure alongside precision and recall.
//!
//! **It does not apply the corroboration bound.** `scg_core::normalize_outcome`
//! does that to whatever any backend returns, so a model claiming 0.9 on fan-in
//! alone is squashed exactly like the rule engine would be. Doing it here as well
//! would apply a non-idempotent squash twice.

use crate::parse::parse_outcome;
use crate::pool::{BlockingPool, PoolStats};
use crate::prompt::{self, MAX_RESPONSE_TOKENS};
use crate::runtime::RuntimeError;
use scg_core::{InferenceOutcome, Scorer, ScoringContext};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Default budget for one scoring call, queue wait included.
///
/// Must sit *below* `EngineConfig::inference_timeout`, which defaults to 30s. The
/// node applies its own timeout around the whole `Scorer::score` call, and if the
/// engine's fires first the audit entry reads "scorer exceeded 30000ms budget" — no
/// queue wait, no backend name, nothing to distinguish a saturated pool from a
/// wedged model. Timing out inside the scorer buys a reason an operator can act on.
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    scored: AtomicU64,
    review: AtomicU64,
    timeouts: AtomicU64,
    shed: AtomicU64,
    backend_errors: AtomicU64,
    unparseable: AtomicU64,
}

/// How the model backend behaved over a run.
///
/// Reported next to precision and recall rather than instead of them. A run where
/// 40% of calls ended in review is not a 0.9-precision detector with a footnote; it
/// is a detector that abstained on 40% of the graph, and the report has to make
/// that impossible to miss.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct ScorerStats {
    pub calls: u64,
    pub scored: u64,
    pub review: u64,
    /// Ran out of budget — queue wait plus generation exceeded [`DEFAULT_BUDGET`].
    pub timeouts: u64,
    /// Refused at the queue because every worker was busy.
    pub shed: u64,
    /// The backend itself failed: tokenizer, HTTP, decode.
    pub backend_errors: u64,
    /// The backend answered and the answer could not be used.
    pub unparseable: u64,
    pub pool: PoolStats,
}

impl ScorerStats {
    /// Share of calls that produced no score, for any reason.
    pub fn review_rate(&self) -> Option<f64> {
        (self.calls > 0).then(|| self.review as f64 / self.calls as f64)
    }
}

pub struct ModelScorer {
    pool: Arc<BlockingPool>,
    budget: Duration,
    max_tokens: usize,
    counters: Arc<Counters>,
}

impl ModelScorer {
    pub fn new(pool: Arc<BlockingPool>) -> Self {
        ModelScorer {
            pool,
            budget: DEFAULT_BUDGET,
            max_tokens: MAX_RESPONSE_TOKENS,
            counters: Arc::new(Counters::default()),
        }
    }

    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens.max(16);
        self
    }

    pub fn stats(&self) -> ScorerStats {
        let c = &self.counters;
        ScorerStats {
            calls: c.calls.load(Ordering::Relaxed),
            scored: c.scored.load(Ordering::Relaxed),
            review: c.review.load(Ordering::Relaxed),
            timeouts: c.timeouts.load(Ordering::Relaxed),
            shed: c.shed.load(Ordering::Relaxed),
            backend_errors: c.backend_errors.load(Ordering::Relaxed),
            unparseable: c.unparseable.load(Ordering::Relaxed),
            pool: self.pool.stats(),
        }
    }

    pub fn pool(&self) -> &Arc<BlockingPool> {
        &self.pool
    }
}

#[async_trait::async_trait]
impl Scorer for ModelScorer {
    fn name(&self) -> String {
        // The backend's own identity, not "model". Every audit entry carries this,
        // and a stored decision that cannot be attributed to a specific model is a
        // decision that cannot be reproduced.
        format!("model:{}", self.pool.backend())
    }

    async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome {
        self.counters.calls.fetch_add(1, Ordering::Relaxed);
        let prompt = prompt::build(ctx);

        let rx = match self.pool.submit(prompt, self.max_tokens) {
            Ok(rx) => rx,
            Err(e) => {
                if matches!(e, RuntimeError::Overloaded { .. }) {
                    self.counters.shed.fetch_add(1, Ordering::Relaxed);
                }
                return self.review(format!("{e}"));
            }
        };

        // Awaiting a channel, not a computation. The prediction is running on an OS
        // thread; this task is parked, so every other node in the graph keeps making
        // progress while this one waits. Dropping `rx` on timeout is also what tells
        // the worker its job was abandoned.
        let outcome = match tokio::time::timeout(self.budget, rx).await {
            Err(_) => {
                self.counters.timeouts.fetch_add(1, Ordering::Relaxed);
                let queued = match self.pool.stats().mean_queue_wait_ms() {
                    Some(ms) => format!(", mean queue wait {ms:.0}ms"),
                    None => String::new(),
                };
                return self.review(format!(
                    "inference exceeded {}ms{queued}",
                    self.budget.as_millis()
                ));
            }
            // The sender was dropped without a reply: the worker panicked, or the
            // pool shut down mid-flight. Distinguished from a timeout because the
            // fix is different — one is capacity, the other is a fault.
            Ok(Err(_)) => {
                self.counters.backend_errors.fetch_add(1, Ordering::Relaxed);
                return self.review("inference worker exited without replying");
            }
            Ok(Ok(Err(e))) => {
                self.counters.backend_errors.fetch_add(1, Ordering::Relaxed);
                return self.review(format!("{e}"));
            }
            Ok(Ok(Ok(text))) => parse_outcome(&text),
        };

        match &outcome {
            InferenceOutcome::Scored { .. } => {
                self.counters.scored.fetch_add(1, Ordering::Relaxed);
            }
            InferenceOutcome::NeedsHumanReview { .. } => {
                // Counted separately from the transport failures above: this is the
                // backend having answered and the answer being unusable, which is a
                // prompt or model problem rather than an infrastructure one.
                self.counters.unparseable.fetch_add(1, Ordering::Relaxed);
                self.counters.review.fetch_add(1, Ordering::Relaxed);
            }
        }
        outcome
    }
}

impl ModelScorer {
    /// Every path that fails *before* the backend produced text goes through here —
    /// shed, timeout, worker gone, backend error — so those four cannot drift from
    /// the number of reviews actually returned.
    ///
    /// The fifth path does not, and cannot: when `parse_outcome` rejects a completion
    /// it has already built the `NeedsHumanReview` with the parser's own reason,
    /// naming which keys were present. Routing it through here would either discard
    /// that reason or increment `review` twice. So `score` increments the counter
    /// itself on that branch, and the invariant to preserve is
    /// `calls == scored + review`, not "all reviews are built here".
    fn review(&self, reason: impl Into<String>) -> InferenceOutcome {
        self.counters.review.fetch_add(1, Ordering::Relaxed);
        InferenceOutcome::review(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{MalformedRuntime, StubRuntime};
    use scg_core::{EntityType, FanIn, ScoringContext};
    use std::collections::BTreeMap;

    fn ctx() -> ScoringContext {
        ScoringContext {
            node_id: "D-1".to_string(),
            entity_type: EntityType::Device,
            current_confidence: 0.2,
            trigger: "hard signal".to_string(),
            degree: 4,
            edge_histogram: BTreeMap::new(),
            fan_in: FanIn {
                users: 4,
                ..FanIn::default()
            },
            suspicious_neighbors: vec![],
            hard_signals: vec!["Chargeback".to_string()],
            hard_evidence_hops: Some(0),
            implicit_links: vec![],
            local_pressure: 1.0,
            age_secs: 10.0,
        }
    }

    #[tokio::test]
    async fn a_score_comes_back_through_the_pool() {
        let pool = Arc::new(BlockingPool::stub(2).expect("stub pool"));
        let scorer = ModelScorer::new(pool);
        let out = scorer.score(&ctx()).await;
        // The stub's fixed 0.5, unmodified: the corroboration bound lives in
        // `scg_core::normalize_outcome`, not here.
        assert_eq!(out.score(), Some(0.5));
        assert_eq!(scorer.stats().scored, 1);
        assert!(scorer.name().contains("stub-no-model"), "{}", scorer.name());
    }

    #[tokio::test]
    async fn unusable_output_becomes_review_and_never_a_rule_score() {
        let pool = Arc::new(
            BlockingPool::start(1, 4, Box::new(|_| Ok(Box::new(MalformedRuntime::new()))))
                .expect("fixture pool"),
        );
        let scorer = ModelScorer::new(pool);
        for _ in 0..6 {
            let out = scorer.score(&ctx()).await;
            assert!(
                out.score().is_none(),
                "malformed output produced a score: {out:?}"
            );
        }
        let stats = scorer.stats();
        assert_eq!(stats.review, 6);
        assert_eq!(stats.scored, 0);
        assert_eq!(stats.review_rate(), Some(1.0));
    }

    #[tokio::test]
    async fn a_slow_backend_times_out_into_review_rather_than_hanging_the_graph() {
        let pool = Arc::new(
            BlockingPool::start(
                1,
                1,
                Box::new(|_| {
                    Ok(Box::new(StubRuntime::with_latency(Duration::from_millis(
                        400,
                    ))))
                }),
            )
            .expect("slow pool"),
        );
        let scorer = ModelScorer::new(pool).with_budget(Duration::from_millis(60));
        let out = scorer.score(&ctx()).await;
        match out {
            InferenceOutcome::NeedsHumanReview { reason } => {
                assert!(reason.contains("exceeded"), "{reason}")
            }
            other => panic!("expected review on timeout: {other:?}"),
        }
        assert_eq!(scorer.stats().timeouts, 1);
    }

    #[tokio::test]
    async fn a_failed_model_load_is_reported_at_construction() {
        // The point of failing here rather than per-call: a caller can choose a
        // different scorer before any node has been handed an answer.
        let err = BlockingPool::start(
            2,
            4,
            Box::new(|i| {
                Err(RuntimeError::Unavailable(format!(
                    "no model file for worker {i}"
                )))
            }),
        )
        .err();
        assert!(matches!(err, Some(RuntimeError::Unavailable(_))), "{err:?}");
    }

    #[tokio::test]
    async fn a_saturated_pool_sheds_instead_of_queueing_past_the_budget() {
        // One worker, queue of one, four concurrent asks. Two get through, the rest
        // are refused immediately — which is the honest answer, because queueing them
        // would only produce answers arriving after the asker gave up.
        let pool = Arc::new(
            BlockingPool::start(
                1,
                1,
                Box::new(|_| {
                    Ok(Box::new(StubRuntime::with_latency(Duration::from_millis(
                        250,
                    ))))
                }),
            )
            .expect("pool"),
        );
        let scorer = Arc::new(ModelScorer::new(pool).with_budget(Duration::from_secs(5)));

        let mut tasks = Vec::new();
        for _ in 0..6 {
            let s = Arc::clone(&scorer);
            tasks.push(tokio::spawn(async move { s.score(&ctx()).await }));
        }
        let mut reviews = 0;
        for t in tasks {
            match t.await {
                Ok(out) if out.score().is_none() => reviews += 1,
                Ok(_) => {}
                Err(e) => panic!("scoring task panicked: {e}"),
            }
        }
        let stats = scorer.stats();
        assert!(stats.shed > 0, "nothing was shed: {stats:?}");
        assert_eq!(reviews as u64, stats.review);
        // Shedding is visible in the pool's own counters too, so the eval report can
        // attribute a review to capacity rather than to evidence.
        assert!(stats.pool.shed > 0, "{:?}", stats.pool);
    }
}
