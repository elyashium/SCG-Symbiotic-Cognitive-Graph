//! Text → vector, and the deterministic default.
//!
//! ## Why this seam is in `scg-core` and not in `scg-ingest`
//!
//! Ingestion embeds chunks; the agent loop embeds questions. Both have to produce
//! vectors in the *same* space or retrieval silently returns nothing — a cosine
//! between a chunk embedded one way and a query embedded another is a number in
//! `[-1, 1]` that means nothing at all, and it will not look like a bug, it will look
//! like an empty corpus. Putting the trait in the crate both sides already depend on
//! is what makes "same space" a compile-time fact instead of a convention.
//!
//! `scg-ingest` owns the chunker and the model-backed embedder. It re-exports these
//! so a caller only imports one of them.
//!
//! ## Why the default embedder does not use a model
//!
//! [`HashingEmbedder`] is feature hashing over words and character trigrams: no
//! model, no download, no server, a few microseconds per chunk. It is genuinely worse
//! than a trained encoder at recognising that "chargeback" and "dispute" are related,
//! and it is genuinely fine at recognising that two paragraphs about chargebacks
//! belong together, which is what placement needs. It ships as the default so that
//! ingestion, placement, retrieval, and the agent loop all *run* on a clone with no
//! model server — and `--embedder ollama:nomic-embed-text` swaps in the trained one
//! when there is somewhere to get it from.
//!
//! ## Determinism is a requirement, not a nicety
//!
//! The hash is FNV-1a with a fixed basis, written out here rather than taken from
//! `std::collections::hash_map::DefaultHasher`. `DefaultHasher`'s `RandomState` is
//! seeded per process, so the same document would embed differently on every run: the
//! same chunk would be placed in a different node each time, `scg-eval` would not
//! reproduce, and a bug report would not either. That is not a small inconvenience,
//! it is the difference between a measurement and an anecdote.

use crate::types::l2_normalize;

/// Default width. Large enough that collisions between the few thousand distinct
/// tokens in a realistic corpus stay rare, small enough that a brute-force cosine
/// over thousands of centroids is still trivial.
pub const DEFAULT_EMBED_DIM: usize = 256;

/// Text handed to an embedder in one call. Longer input is clipped rather than
/// refused: a chunk is already bounded by [`crate::types::MAX_CHUNK_CHARS`], and a
/// query longer than this is a paste accident, not a question.
pub const MAX_EMBED_CHARS: usize = 8_000;

/// FNV-1a, 64-bit. Fixed constants, so a given string hashes the same in every
/// process, on every platform, forever.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// The result of an embedding attempt.
///
/// An enum rather than `Result` or `Option`, for the same reason
/// [`crate::scorer::InferenceOutcome`] and [`crate::reason::ReasoningOutcome`] are:
/// a backend that is down is a state the system has to *represent and report*, not an
/// error to bubble up until something unwraps it. `Unavailable` carries why, because
/// "the model server is not running" and "the model returned 384 floats when 768 were
/// configured" have different fixes.
#[derive(Debug, Clone, PartialEq)]
pub enum Embedding {
    Vector(Vec<f32>),
    Unavailable { reason: String },
}

impl Embedding {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Embedding::Unavailable {
            reason: reason.into(),
        }
    }

    pub fn vector(&self) -> Option<&[f32]> {
        match self {
            Embedding::Vector(v) => Some(v),
            Embedding::Unavailable { .. } => None,
        }
    }

    pub fn into_vector(self) -> Option<Vec<f32>> {
        match self {
            Embedding::Vector(v) => Some(v),
            Embedding::Unavailable { .. } => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Embedding::Vector(_) => None,
            Embedding::Unavailable { reason } => Some(reason),
        }
    }
}

/// Anything that turns text into a vector.
///
/// `async` because one implementation is an HTTP call to a model server. The
/// in-process default returns immediately and does not need it, which costs a
/// heap-allocated future per chunk and buys one trait instead of two.
#[async_trait::async_trait]
pub trait TextEmbedder: Send + Sync + 'static {
    /// Recorded next to stored vectors, so a corpus can be attributed to the
    /// embedder that produced it. A corpus embedded by two different backends is not
    /// a corpus, and the name is how that gets noticed.
    fn name(&self) -> String;

    /// Width of every vector this returns. Callers compare it against what is
    /// already stored before writing anything.
    fn dim(&self) -> usize;

    async fn embed(&self, text: &str) -> Embedding;

    /// Default implementation is sequential. Overridden by backends whose transport
    /// can batch, where the round-trip dominates.
    async fn embed_batch(&self, texts: &[String]) -> Vec<Embedding> {
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            out.push(self.embed(t).await);
        }
        out
    }
}

/// Feature hashing over words and character trigrams. Deterministic, dependency-free.
///
/// Two signals, deliberately:
///
/// - **Words**, with sublinear term frequency (`1 + ln tf`). Raw counts let one
///   repeated word dominate a paragraph's direction, which is how a chunk about
///   chargebacks that happens to say "the" nine times ends up near every other chunk
///   that says "the" nine times.
/// - **Character trigrams**, at lower weight. These are what make "chargeback" and
///   "chargebacks" land near each other without a stemmer, and they are the reason
///   this is usable rather than merely present.
///
/// Hashing is *signed*: one bit of the hash chooses whether a feature adds or
/// subtracts. Unsigned feature hashing makes every collision add, so the error is
/// biased upward and every vector drifts toward the same corner; signed hashing makes
/// collisions cancel in expectation.
pub struct HashingEmbedder {
    dim: usize,
    trigram_weight: f32,
}

impl HashingEmbedder {
    pub fn new() -> Self {
        HashingEmbedder {
            dim: DEFAULT_EMBED_DIM,
            trigram_weight: 0.5,
        }
    }

    /// Width is clamped rather than validated: a zero-width embedder would produce
    /// vectors that compare equal to everything, and this is reached from a
    /// command-line flag.
    pub fn with_dim(dim: usize) -> Self {
        HashingEmbedder {
            dim: dim.clamp(16, 8_192),
            trigram_weight: 0.5,
        }
    }
}

impl Default for HashingEmbedder {
    fn default() -> Self {
        Self::new()
    }
}

fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "the"
            | "a"
            | "an"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "in"
            | "on"
            | "at"
            | "to"
            | "for"
            | "of"
            | "with"
            | "by"
            | "from"
            | "as"
            | "and"
            | "or"
            | "but"
            | "if"
            | "that"
            | "this"
            | "these"
            | "those"
            | "it"
            | "its"
            | "what"
            | "which"
            | "who"
            | "whom"
            | "how"
            | "when"
            | "where"
            | "why"
            | "do"
            | "does"
            | "did"
            | "can"
            | "could"
            | "would"
            | "should"
            | "has"
            | "have"
            | "had"
            | "not"
            | "no"
            | "so"
            | "than"
            | "too"
            | "very"
    )
}

/// Lowercased alphanumeric runs. Filters common function words when content
/// tokens are present so short queries do not spend half their norm on "what/is/in".
fn tokens(text: &str) -> Vec<String> {
    let all: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect();
    let content: Vec<String> = all.iter().filter(|t| !is_stopword(t)).cloned().collect();
    if content.is_empty() {
        all
    } else {
        content
    }
}

impl HashingEmbedder {
    fn add(&self, v: &mut [f32], feature: &str, weight: f32) {
        let h = fnv1a(feature.as_bytes());
        let idx = (h % self.dim as u64) as usize;
        // The sign bit comes from a part of the hash the index does not use, so
        // bucket and sign are not correlated.
        let sign = if (h >> 63) & 1 == 1 { -1.0 } else { 1.0 };
        if let Some(slot) = v.get_mut(idx) {
            *slot += sign * weight;
        }
    }
}

#[async_trait::async_trait]
impl TextEmbedder for HashingEmbedder {
    fn name(&self) -> String {
        format!("hashing-{}d", self.dim)
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed(&self, text: &str) -> Embedding {
        let clipped = crate::types::clip_chars(text.trim(), MAX_EMBED_CHARS);
        let toks = tokens(&clipped);
        if toks.is_empty() {
            // Punctuation, whitespace, or an empty string. An all-zero vector would
            // be indexed and would then score 0.0 against every query, so it would
            // sit in the index forever as a candidate that can never win and can
            // never be evicted for losing.
            return Embedding::unavailable("no alphanumeric content to embed");
        }

        let mut counts: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        for t in &toks {
            *counts.entry(t.as_str()).or_insert(0) += 1;
        }

        let mut v = vec![0.0f32; self.dim];
        for (tok, tf) in &counts {
            let w = 1.0 + (*tf as f32).ln();
            self.add(&mut v, tok, w);

            // Trigrams over a padded token, so prefixes and suffixes are features
            // too: `^ch`, `cha`, ..., `ks$`.
            let padded = format!("^{tok}$");
            let chars: Vec<char> = padded.chars().collect();
            if chars.len() >= 3 {
                for w3 in chars.windows(3) {
                    let g: String = w3.iter().collect();
                    self.add(&mut v, &g, self.trigram_weight);
                }
            }
        }

        l2_normalize(&mut v);
        // Every component could still be zero if signed collisions cancelled
        // exactly. Vanishingly unlikely, and reported rather than indexed, because a
        // zero vector in a cosine index is the failure described above.
        if v.iter().all(|x| *x == 0.0) {
            return Embedding::unavailable("features cancelled to a zero vector");
        }
        Embedding::Vector(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::cosine_similarity;

    fn vec_of(e: Embedding) -> Vec<f32> {
        match e {
            Embedding::Vector(v) => v,
            Embedding::Unavailable { reason } => panic!("expected a vector: {reason}"),
        }
    }

    #[tokio::test]
    async fn the_same_text_embeds_identically_every_time() {
        // The property the whole placement story rests on. `DefaultHasher` would fail
        // this across processes, which is why it is not used — and a within-process
        // test cannot catch that, so the guard is that no `RandomState` exists in this
        // module at all.
        let e = HashingEmbedder::new();
        let a = vec_of(
            e.embed("chargeback disputes filed against merchant 41")
                .await,
        );
        let b = vec_of(
            e.embed("chargeback disputes filed against merchant 41")
                .await,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn the_hash_constants_are_pinned() {
        // If someone swaps the hash, every stored vector silently belongs to a
        // different space than every new one, and nothing anywhere raises a
        // complaint — placement just stops clustering. This test is the tripwire.
        // Both values are the canonical FNV-1a/64 vectors.
        assert_eq!(FNV_OFFSET, 0xcbf2_9ce4_8422_2325);
        assert_eq!(FNV_PRIME, 0x0000_0100_0000_01b3);
        assert_eq!(fnv1a(b""), FNV_OFFSET);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[tokio::test]
    async fn vectors_are_unit_length() {
        let e = HashingEmbedder::new();
        let v = vec_of(e.embed("a short paragraph about device fingerprints").await);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "{norm}");
        assert_eq!(v.len(), DEFAULT_EMBED_DIM);
    }

    #[tokio::test]
    async fn related_text_scores_above_unrelated_text() {
        // The only claim this embedder actually makes. It is not that it understands
        // synonyms; it is that two paragraphs about the same thing beat two about
        // different things.
        let e = HashingEmbedder::new();
        let a = vec_of(
            e.embed("Chargebacks are filed by the cardholder's issuing bank after a disputed transaction.")
                .await,
        );
        let b = vec_of(
            e.embed("A chargeback dispute is raised by the issuing bank when the cardholder rejects a transaction.")
                .await,
        );
        let c = vec_of(
            e.embed("The metabolism sweep halves stale belief and prunes inert nodes on a timer.")
                .await,
        );
        let near = cosine_similarity(&a, &b);
        let far = cosine_similarity(&a, &c);
        assert!(near > far, "near={near} far={far}");
        assert!(near > 0.35, "near={near}");
    }

    #[tokio::test]
    async fn a_plural_lands_near_its_singular() {
        // This is what the trigrams are for; without them these two share no word
        // features at all and score ~0.
        let e = HashingEmbedder::new();
        let a = vec_of(e.embed("chargeback").await);
        let b = vec_of(e.embed("chargebacks").await);
        let sim = cosine_similarity(&a, &b);
        assert!(sim > 0.6, "{sim}");
    }

    #[tokio::test]
    async fn empty_and_punctuation_only_input_is_unavailable_rather_than_a_zero_vector() {
        let e = HashingEmbedder::new();
        for input in ["", "   ", "--- !!! ***", "\n\t"] {
            match e.embed(input).await {
                Embedding::Unavailable { reason } => {
                    assert!(reason.contains("no alphanumeric"), "{reason}");
                }
                Embedding::Vector(v) => panic!("{input:?} produced a vector: {} dims", v.len()),
            }
        }
    }

    #[tokio::test]
    async fn oversized_input_is_clipped_on_a_char_boundary() {
        // Ingested text is external input, and the byte-slicing version of this
        // panics on a multi-byte character straddling the cut.
        let e = HashingEmbedder::new();
        let huge = "é".repeat(MAX_EMBED_CHARS * 2);
        assert!(matches!(e.embed(&huge).await, Embedding::Vector(_)));
    }

    #[tokio::test]
    async fn repetition_does_not_dominate_direction() {
        // Sublinear tf. With raw counts the repeated word would swamp everything and
        // these two would look nearly identical.
        let e = HashingEmbedder::new();
        let a = vec_of(
            e.embed(&format!("{} device fingerprint", "spam ".repeat(200)))
                .await,
        );
        let b = vec_of(
            e.embed(&format!("{} chargeback ring", "spam ".repeat(200)))
                .await,
        );
        let sim = cosine_similarity(&a, &b);
        assert!(sim < 0.95, "{sim}");
    }

    #[tokio::test]
    async fn a_batch_matches_one_at_a_time() {
        let e = HashingEmbedder::new();
        let texts = vec!["first chunk".to_string(), "second chunk".to_string()];
        let batch = e.embed_batch(&texts).await;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0], e.embed(&texts[0]).await);
        assert_eq!(batch[1], e.embed(&texts[1]).await);
    }

    #[tokio::test]
    async fn width_is_clamped_so_a_flag_cannot_produce_a_degenerate_space() {
        assert_eq!(HashingEmbedder::with_dim(0).dim(), 16);
        assert_eq!(HashingEmbedder::with_dim(usize::MAX).dim(), 8_192);
        let e = HashingEmbedder::with_dim(64);
        assert_eq!(vec_of(e.embed("x y z").await).len(), 64);
        assert_eq!(e.name(), "hashing-64d");
    }

    #[tokio::test]
    async fn an_unavailable_embedding_cannot_be_read_as_a_vector() {
        let e = Embedding::unavailable("model server refused the connection");
        assert!(e.vector().is_none());
        assert_eq!(e.reason(), Some("model server refused the connection"));
        assert!(e.clone().into_vector().is_none());
    }
}
