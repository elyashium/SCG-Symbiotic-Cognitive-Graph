//! The reasoning seam: a goal plus retrieved context, in; prose plus its sources, out.
//!
//! ## Why this is not [`crate::scorer::Scorer`]
//!
//! `Scorer` answers one fixed question — *how suspicious is this neighbourhood* —
//! and returns a number the engine bounds, blends, and propagates. Its input is a
//! `ScoringContext` the node assembled about itself; its output feeds contagion.
//! None of that describes what an agent does when it is asked a question about
//! stored documents.
//!
//! Reusing `Scorer` for that would mean smuggling a question into `node_id` and
//! reading an answer out of `rationale`, and the first consequence would be
//! `normalize_outcome` applying the corroboration bound to a number that is not a
//! fraud score. Two seams because there are two questions.
//!
//! ## The failure contract, unchanged
//!
//! Same rule as `Scorer`: [`Reasoner::reason`] returns [`ReasoningOutcome`], not
//! `Result`. Failure is a *domain* outcome — [`ReasoningOutcome::NeedsHumanReview`]
//! with a reason — and never a panic, a `None` the caller has to interpret, or an
//! empty string that renders as a confident blank answer.
//!
//! ## Sources are part of the answer, not decoration
//!
//! [`ReasoningOutcome::Answer`] carries `sources`, and everything that renders an
//! answer is expected to show them. An answer synthesised from stored chunks with no
//! way to check which chunks is indistinguishable from an answer the model invented,
//! and the whole point of putting documents in the graph is that the provenance
//! survives.

use crate::types::clip_chars;

/// Fragments handed to a reasoner in one task.
///
/// Six, because a small model's useful context is much shorter than its nominal
/// one: past roughly this much retrieved text a 3B model starts answering from the
/// first fragment and ignoring the rest, which looks like retrieval working and is
/// not.
pub const MAX_FRAGMENTS: usize = 6;

/// Characters of any single fragment passed on.
pub const MAX_FRAGMENT_CHARS: usize = 900;

/// Output style requested by a task. JSON is used only for structured extraction;
/// ordinary agent answers keep the concise prose contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningFormat {
    #[default]
    Prose,
    Json,
}

/// One retrieved piece of stored text, with where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextFragment {
    /// Human-meaningful provenance — a document path and ordinal, or a node id.
    /// Rendered next to the answer, so it has to mean something to a reader.
    pub source: String,
    pub text: String,
    /// How strongly the retriever ranked this, in `[0, 1]`.
    ///
    /// Carried rather than dropped after sorting because an answer built from
    /// fragments that all scored 0.11 is a different thing from one built at 0.85,
    /// and the extractive path says so instead of presenting both identically.
    pub relevance: f32,
}

impl ContextFragment {
    pub fn new(source: impl Into<String>, text: impl Into<String>, relevance: f32) -> Self {
        ContextFragment {
            source: source.into(),
            text: text.into(),
            relevance: crate::types::clamp01(relevance),
        }
    }
}

/// One question, with the context retrieval found for it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningTask {
    pub goal: String,
    pub context: Vec<ContextFragment>,
    pub format: ReasoningFormat,
    /// Response budget. Bounded by the caller because this is on an agent's
    /// critical path and an unbounded answer is an unbounded wait.
    pub max_tokens: usize,
}

impl ReasoningTask {
    pub fn new(goal: impl Into<String>, context: Vec<ContextFragment>, max_tokens: usize) -> Self {
        ReasoningTask {
            goal: goal.into(),
            context,
            format: ReasoningFormat::Prose,
            max_tokens,
        }
    }

    pub fn structured_json(mut self) -> Self {
        self.format = ReasoningFormat::Json;
        self
    }

    /// Best-first, capped, and clipped.
    ///
    /// Applied by every backend rather than trusted to the caller: the context comes
    /// from ingested documents, so "how long is this" is not a question the engine
    /// gets to assume the answer to.
    pub fn prepared(&self) -> Vec<ContextFragment> {
        let mut ranked: Vec<ContextFragment> = self.context.clone();
        // Descending. Total order where NaNs sort last so non-finite scores do not
        // displace valid fragments.
        ranked.sort_by(|a, b| match (a.relevance.is_nan(), b.relevance.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => b.relevance.total_cmp(&a.relevance),
        });
        ranked.truncate(MAX_FRAGMENTS);
        for f in &mut ranked {
            f.text = clip_chars(f.text.trim(), MAX_FRAGMENT_CHARS);
        }
        ranked
    }
}

/// What a reasoner produced.
#[derive(Debug, Clone, PartialEq)]
pub enum ReasoningOutcome {
    Answer {
        text: String,
        /// Sources actually used, in the order they were presented.
        sources: Vec<String>,
    },
    /// No usable answer, and why.
    ///
    /// Covers all of: nothing was retrieved, the backend failed, the model returned
    /// something unusable, the deadline passed. The reason distinguishes them,
    /// because "you have not ingested anything about this" and "the model server is
    /// down" have different fixes.
    NeedsHumanReview { reason: String },
}

impl ReasoningOutcome {
    pub fn review(reason: impl Into<String>) -> Self {
        ReasoningOutcome::NeedsHumanReview {
            reason: reason.into(),
        }
    }

    pub fn is_answer(&self) -> bool {
        matches!(self, ReasoningOutcome::Answer { .. })
    }

    /// Text of an answer, or `None` for a review. Named so that a caller writing
    /// `.unwrap_or_default()` on it produces an empty string rather than
    /// accidentally rendering a review's *reason* as though it were an answer.
    pub fn answer_text(&self) -> Option<&str> {
        match self {
            ReasoningOutcome::Answer { text, .. } => Some(text),
            ReasoningOutcome::NeedsHumanReview { .. } => None,
        }
    }

    pub fn sources(&self) -> &[String] {
        match self {
            ReasoningOutcome::Answer { sources, .. } => sources,
            ReasoningOutcome::NeedsHumanReview { .. } => &[],
        }
    }
}

#[async_trait::async_trait]
pub trait Reasoner: Send + Sync + 'static {
    /// Backend name, recorded wherever an answer is stored or shown, so an answer
    /// can be attributed to the thing that produced it.
    fn name(&self) -> String;

    /// Whether this backend can synthesize sub-questions (`SUBQ:` lines).
    /// Extractive backends quote text rather than planning, so spending a call on
    /// decomposition only discards the quote.
    fn supports_planning(&self) -> bool {
        true
    }

    /// Whether the backend can synthesize structured suggestions from supplied
    /// context. Extractive and failure-only reasoners override this to avoid spending
    /// a request that cannot produce structured output.
    fn supports_generation(&self) -> bool {
        true
    }

    async fn reason(&self, task: &ReasoningTask) -> ReasoningOutcome;
}

/// The no-model default: return the retrieved text, ranked and attributed.
///
/// This exists so that ingestion, chunking, placement, retrieval, and the agent loop
/// are all *runnable* on a machine with no model server — which is most machines the
/// first time they clone this. Everything except the final synthesis step is real at
/// that tier.
///
/// It is built so it cannot be mistaken for a model, the same way
/// `scg_inference::runtime::StubRuntime` is. It does not paraphrase, it does not
/// summarise, and it does not compose a sentence: it quotes. Its `name()` is
/// `extractive-no-model`, which appears next to every answer it produces. An
/// extractive answer presented as a generated one would be the retrieval equivalent
/// of a fabricated metric.
pub struct ExtractiveReasoner {
    /// Fragments quoted in an answer.
    pub fragments: usize,
}

impl ExtractiveReasoner {
    pub fn new() -> Self {
        ExtractiveReasoner { fragments: 3 }
    }

    pub fn with_fragments(fragments: usize) -> Self {
        ExtractiveReasoner {
            fragments: fragments.clamp(1, MAX_FRAGMENTS),
        }
    }
}

impl Default for ExtractiveReasoner {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Reasoner for ExtractiveReasoner {
    fn name(&self) -> String {
        "extractive-no-model".to_string()
    }

    fn supports_planning(&self) -> bool {
        false
    }

    fn supports_generation(&self) -> bool {
        false
    }

    async fn reason(&self, task: &ReasoningTask) -> ReasoningOutcome {
        let ranked = task.prepared();
        let used: Vec<&ContextFragment> = ranked.iter().take(self.fragments).collect();

        if used.is_empty() {
            // The honest answer, and a real one: it is what the system says when a
            // question lands outside everything that has been ingested. Inventing a
            // response here is exactly what a no-model path must not do.
            return ReasoningOutcome::review(format!(
                "nothing stored matched {:?}; ingest a document covering it, or ask \
                 something the graph has seen",
                clip_chars(task.goal.trim(), 120)
            ));
        }

        let mut text = String::with_capacity(1024);
        text.push_str(
            "No model is configured, so this is the stored text that matched, \
                       quoted verbatim and ranked — not a generated answer.\n",
        );
        for (i, f) in used.iter().enumerate() {
            text.push_str(&format!(
                "\n[{}] {} (match {:.2})\n{}\n",
                i + 1,
                f.source,
                f.relevance,
                f.text
            ));
        }

        ReasoningOutcome::Answer {
            text,
            sources: used.iter().map(|f| f.source.clone()).collect(),
        }
    }
}

/// A reasoner that always routes to review, for exercising the failure path.
pub struct AlwaysReviewReasoner {
    pub reason: String,
}

impl AlwaysReviewReasoner {
    pub fn new(reason: impl Into<String>) -> Self {
        AlwaysReviewReasoner {
            reason: reason.into(),
        }
    }
}

#[async_trait::async_trait]
impl Reasoner for AlwaysReviewReasoner {
    fn name(&self) -> String {
        "always-review-no-model".to_string()
    }

    fn supports_generation(&self) -> bool {
        false
    }

    async fn reason(&self, _task: &ReasoningTask) -> ReasoningOutcome {
        ReasoningOutcome::review(self.reason.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(goal: &str, frags: &[(&str, &str, f32)]) -> ReasoningTask {
        ReasoningTask::new(
            goal,
            frags
                .iter()
                .map(|(s, t, r)| ContextFragment::new(*s, *t, *r))
                .collect(),
            256,
        )
    }

    #[test]
    fn fragments_are_ranked_best_first_and_capped() {
        let mut frags: Vec<(String, String, f32)> = (0..20)
            .map(|i| (format!("doc#{i}"), format!("body {i}"), i as f32 / 20.0))
            .collect();
        frags.reverse();
        let t = ReasoningTask::new(
            "q",
            frags
                .iter()
                .map(|(s, x, r)| ContextFragment::new(s.clone(), x.clone(), *r))
                .collect(),
            256,
        );
        let prepared = t.prepared();
        assert_eq!(prepared.len(), MAX_FRAGMENTS);
        assert_eq!(prepared[0].source, "doc#19");
        assert!(prepared[0].relevance >= prepared[1].relevance);
    }

    #[test]
    fn a_nan_relevance_cannot_scramble_the_ordering() {
        // `partial_cmp` with a fallback makes the comparator inconsistent, and
        // `sort_by` with an inconsistent comparator is allowed to produce any
        // permutation. `total_cmp` is a total order, so NaN simply sorts last.
        let t = ReasoningTask::new(
            "q",
            vec![
                ContextFragment {
                    source: "nan".to_string(),
                    text: "x".to_string(),
                    relevance: f32::NAN,
                },
                ContextFragment::new("high", "y", 0.9),
                ContextFragment::new("low", "z", 0.1),
            ],
            256,
        );
        let prepared = t.prepared();
        assert_eq!(prepared[0].source, "high");
        assert_eq!(prepared[1].source, "low");
        assert_eq!(prepared[2].source, "nan");
    }

    #[test]
    fn an_oversized_fragment_is_clipped_on_a_char_boundary() {
        // Ingested text is external input. The byte-slicing version of this panics
        // on a document containing an em-dash.
        let t = task("q", &[("d#0", &"é".repeat(4_000), 0.9)]);
        let prepared = t.prepared();
        assert!(prepared[0].text.chars().count() <= MAX_FRAGMENT_CHARS + 1);
        assert!(prepared[0].text.ends_with('…'));
    }

    #[tokio::test]
    async fn the_extractive_answer_quotes_and_attributes() {
        let r = ExtractiveReasoner::new();
        let out = r
            .reason(&task(
                "what is a mailbox",
                &[(
                    "docs/architecture.md#2",
                    "Nodes talk through mailboxes.",
                    0.8,
                )],
            ))
            .await;
        match &out {
            ReasoningOutcome::Answer { text, sources } => {
                assert!(text.contains("Nodes talk through mailboxes."), "{text}");
                assert_eq!(sources, &vec!["docs/architecture.md#2".to_string()]);
                // It must be impossible to screenshot this and call it a model answer.
                assert!(text.contains("No model is configured"), "{text}");
            }
            other => panic!("expected an answer: {other:?}"),
        }
        assert_eq!(r.name(), "extractive-no-model");
        assert!(r.name().contains("no-model"));
    }

    #[tokio::test]
    async fn nothing_retrieved_is_a_review_rather_than_an_invented_answer() {
        let r = ExtractiveReasoner::new();
        let out = r.reason(&task("unindexed topic", &[])).await;
        match out {
            ReasoningOutcome::NeedsHumanReview { reason } => {
                assert!(reason.contains("nothing stored matched"), "{reason}");
                assert!(reason.contains("unindexed topic"), "{reason}");
            }
            other => panic!("expected a review: {other:?}"),
        }
    }

    #[test]
    fn a_reviews_reason_can_never_be_read_as_answer_text() {
        // `answer_text().unwrap_or_default()` is the shape a caller will write. It
        // must yield an empty string on a review, not the reason, or a failure
        // renders as a confident answer explaining its own failure.
        let out = ReasoningOutcome::review("the model server is down");
        assert_eq!(out.answer_text(), None);
        assert!(out.sources().is_empty());
        assert!(!out.is_answer());
    }
}
