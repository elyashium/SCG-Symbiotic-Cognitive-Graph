//! Documents in, chunks filed where the graph decides they belong.
//!
//! Three steps, and the order is the whole design: split the document into pieces worth
//! retrieving separately ([`chunk`]), embed them with the *same* embedder queries will use,
//! then hand each piece to [`scg_core::Graph::store_chunk`] and let placement choose the
//! node. There is no index here and no table of contents — the graph is the storage, and
//! which node a chunk lands in is decided by content similarity at write time rather than
//! by a filing scheme chosen up front.
//!
//! ## What "stored at the right place" means concretely
//!
//! [`scg_core::memory::MemoryIndex`] holds one centroid per memory node and nothing else.
//! A chunk's vector is compared against those centroids; above `placement_threshold` it
//! goes to the best-matching node, and below it a new node is spawned and linked to
//! whatever it was merely *related* to. So a node accumulates chunks that are about the
//! same thing, and it does so without anything having decided in advance what the topics
//! are. The node then owns that text: it scores its own chunks against a retrieval query
//! and replies with the best few. Nothing outside a node ever reads its chunks.
//!
//! That is also why ingestion writes **serially**. Two chunks embedded concurrently is
//! fine; two chunks *placed* concurrently is not — both would see no near-enough node,
//! both would spawn one, and a document that should have produced one topic node produces
//! two half-empty ones. The embedding step is where the concurrency lives (one
//! `embed_batch` call, which a pooled embedder fans out across its workers); the placement
//! step is a loop.
//!
//! ## Nothing is lost quietly
//!
//! Every chunk of every document ends up in exactly one of [`IngestReport::placements`] or
//! [`IngestReport::skipped`], and a skip always carries a reason. A model server that dies
//! halfway through a document produces a report saying which half — not a shorter document
//! and a success. This is the same rule the scoring path follows: an unusable model
//! response resolves to a named state, never to a panic and never to a silent default.
//!
//! ## A corpus belongs to its embedder
//!
//! [`Ingestor`] takes its embedder from the caller, and the intended caller is
//! [`scg_core::Engine::embedder`] — the engine's own. Embedding a corpus with one backend
//! and querying it with another is not a mixed corpus, it is an empty one:
//! [`scg_core::cosine_similarity`] reports a width mismatch as `0.0`, which is
//! indistinguishable from "unrelated". [`IngestReport::embedder`] records the name so the
//! mismatch is at least visible after the fact.

pub mod chunk;

pub use chunk::{
    chunk_document, Boundary, ChunkConfig, TextChunk, DEFAULT_MIN_CHARS, DEFAULT_OVERLAP_CHARS,
    DEFAULT_TARGET_CHARS,
};

// Re-exported so a caller writing an ingestion path imports one crate rather than two.
pub use scg_core::{
    Embedding, Graph, HashingEmbedder, MemoryChunk, RetrievedChunk, StoreResult, TextEmbedder,
};

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// A chunk that reached a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    pub chunk_id: String,
    /// The node that now owns this text. Chosen by content similarity, not by the caller.
    pub node_id: String,
    pub ordinal: usize,
    pub chars: usize,
    pub boundary: Boundary,
    /// Chunks that node holds after this write. Clustering is visible in this column: a
    /// document about one subject produces a rising count against a small set of nodes.
    ///
    /// A value of `1` means the node was empty before this chunk, which for a node this
    /// crate never names explicitly means it was spawned for it. The authoritative signal
    /// is `ObservabilityEvent::ChunkStored { spawned, .. }` on the engine's broadcast
    /// stream; this is a convenience, not a substitute for it.
    pub chunks_in_node: usize,
}

/// A chunk that did not reach a node, and why.
///
/// Always populated rather than logged. A partial ingest that reports itself as a success
/// is the failure mode this type exists to prevent: the corpus is quietly missing a
/// paragraph, every query about it comes back empty, and nothing anywhere says so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub chunk_id: String,
    pub ordinal: usize,
    pub chars: usize,
    pub boundary: Boundary,
    pub reason: String,
}

/// How the document's chunks were split, by weakest boundary reached.
///
/// Worth reporting because it is the difference between "retrieval on this document is
/// poor" and "retrieval is poor". A non-zero `hard` count means text was cut at arbitrary
/// character offsets — legitimate for a minified blob or a language without spaces, and a
/// sign of a mis-set `target_chars` otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryCounts {
    pub paragraph: usize,
    pub sentence: usize,
    pub word: usize,
    pub hard: usize,
}

impl BoundaryCounts {
    fn count(&mut self, b: Boundary) {
        match b {
            Boundary::Paragraph => self.paragraph += 1,
            Boundary::Sentence => self.sentence += 1,
            Boundary::Word => self.word += 1,
            Boundary::Hard => self.hard += 1,
        }
    }
}

/// What one call to [`Ingestor::ingest`] did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestReport {
    pub doc: String,
    /// Characters of input, before chunking. Not the sum of the chunks: overlap means the
    /// chunks total more, and trimming means they can total less.
    pub chars: usize,
    /// Chunks the document produced. Always `placements.len() + skipped.len()`.
    pub chunks: usize,
    pub placements: Vec<Placed>,
    pub skipped: Vec<Skipped>,
    pub boundaries: BoundaryCounts,
    /// The embedder that produced these vectors. Recorded because the corpus is only
    /// queryable by the same one.
    pub embedder: String,
    pub dim: usize,
    pub elapsed_ms: u64,
}

impl IngestReport {
    pub fn stored(&self) -> usize {
        self.placements.len()
    }

    /// Distinct nodes this document's chunks landed in. A well-chunked document about one
    /// subject touches few; one about many touches many.
    pub fn nodes(&self) -> usize {
        let mut seen: Vec<&str> = self.placements.iter().map(|p| p.node_id.as_str()).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }

    /// The weakest boundary anywhere in the document.
    pub fn weakest_boundary(&self) -> Boundary {
        let mut worst = Boundary::Paragraph;
        for p in &self.placements {
            worst = worst.max(p.boundary);
        }
        for s in &self.skipped {
            worst = worst.max(s.boundary);
        }
        worst
    }

    /// True when every chunk reached a node.
    pub fn complete(&self) -> bool {
        self.skipped.is_empty() && self.chunks > 0
    }

    /// One line, for a CLI.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{}: {} chunks from {} chars -> {} stored across {} nodes",
            self.doc,
            self.chunks,
            self.chars,
            self.stored(),
            self.nodes()
        );
        if !self.skipped.is_empty() {
            s.push_str(&format!(", {} skipped", self.skipped.len()));
        }
        if self.boundaries.hard > 0 {
            s.push_str(&format!(" ({} hard cuts)", self.boundaries.hard));
        }
        s.push_str(&format!(
            " [{} {}d, {}ms]",
            self.embedder, self.dim, self.elapsed_ms
        ));
        s
    }
}

/// A refusal, before any chunk was written.
///
/// Distinct from [`Skipped`], which is a per-chunk outcome inside a report. These are the
/// cases where nothing was attempted at all, so there is no partial state to describe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestError {
    /// A document needs a name, because the name is half of every chunk id and therefore
    /// half of every citation.
    UnnamedDocument,
    /// The input was empty or entirely whitespace.
    EmptyDocument { doc: String },
    /// This `Ingestor` is currently ingesting, or has completely ingested, a document under this name.
    ///
    /// A partial document may be retried with identical content; already stored chunks
    /// are skipped. A completed document or a different payload under the same name is
    /// refused rather than replaced. The scope is *this instance*: there is no
    /// graph-level chunk registry to check against. Ingesting the same text twice would
    /// dilute the owning node's centroid with copies of itself.
    AlreadyIngested { doc: String },
    /// The engine was started with `memory.enabled = false`, so there is nowhere to file
    /// anything. Reported rather than treated as an empty graph.
    MemoryDisabled,
    /// A query could not be embedded, so there is no vector to search with. Only
    /// [`Ingestor::search`] produces this; ingestion reports a failed embedding per chunk.
    Unembeddable { reason: String },
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IngestError::UnnamedDocument => {
                f.write_str("a document needs a name; it becomes the prefix of every chunk id")
            }
            IngestError::EmptyDocument { doc } => {
                write!(f, "{doc} is empty or contains only whitespace")
            }
            IngestError::AlreadyIngested { doc } => write!(
                f,
                "{doc} is already being ingested or is complete under this name; \
                 retry partial ingests with the same content, and use a new name for a revision"
            ),
            IngestError::MemoryDisabled => {
                f.write_str("the memory subsystem is disabled, so there is nowhere to file a chunk")
            }
            IngestError::Unembeddable { reason } => write!(f, "the query has no vector: {reason}"),
        }
    }
}

impl std::error::Error for IngestError {}

/// Chunks documents and files them into a graph.
///
/// Cheap to clone the pieces of and safe to share: `&self` on both methods, so one
/// `Ingestor` behind an `Arc` serves a CLI, an HTTP handler, and a test at once.
pub struct Ingestor {
    graph: Arc<Graph>,
    embedder: Arc<dyn TextEmbedder>,
    cfg: ChunkConfig,
    /// Embeddings can run in parallel, but choosing and updating placements must
    /// be serial across documents sharing one graph.
    placement: tokio::sync::Mutex<()>,
    /// In-flight reservations prevent concurrent duplicate writes. Partial documents
    /// retain successful placements so a retry embeds and writes only missing chunks.
    state: Mutex<IngestState>,
}

#[derive(Default)]
struct IngestState {
    in_progress: HashSet<String>,
    documents: HashMap<String, DocumentProgress>,
}

struct DocumentProgress {
    fingerprint: u64,
    chunk_count: usize,
    placements: Vec<Placed>,
}

impl Ingestor {
    /// Build one over a graph and the embedder that graph's queries will use.
    ///
    /// Take the embedder from [`scg_core::Engine::embedder`] rather than constructing a
    /// second one. Two instances of the same backend are fine; two *different* backends
    /// silently produce an unqueryable corpus.
    pub fn new(graph: Arc<Graph>, embedder: Arc<dyn TextEmbedder>) -> Self {
        Ingestor {
            graph,
            embedder,
            cfg: ChunkConfig::default(),
            placement: tokio::sync::Mutex::new(()),
            state: Mutex::new(IngestState::default()),
        }
    }

    pub fn with_config(mut self, cfg: ChunkConfig) -> Self {
        self.cfg = cfg.normalized();
        self
    }

    pub fn chunk_config(&self) -> &ChunkConfig {
        &self.cfg
    }

    pub fn embedder_name(&self) -> String {
        self.embedder.name()
    }

    pub fn dim(&self) -> usize {
        self.embedder.dim()
    }

    /// Documents with at least one successfully stored chunk, sorted.
    pub fn documents(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .lock_state()
            .documents
            .iter()
            .filter(|(_, progress)| !progress.placements.is_empty())
            .map(|(doc, _)| doc.clone())
            .collect();
        out.sort();
        out
    }

    /// Chunk, embed, and file a document.
    ///
    /// Returns a report naming every chunk's fate. An `Err` means nothing was written at
    /// all; an `Ok` with a non-empty [`IngestReport::skipped`] can be retried with the
    /// same document name and content. Successfully stored chunks are not written twice.
    pub async fn ingest(&self, doc: &str, text: &str) -> Result<IngestReport, IngestError> {
        let started = Instant::now();
        let doc = doc.trim();
        if doc.is_empty() {
            return Err(IngestError::UnnamedDocument);
        }
        // Checked before chunking rather than discovered at the first write, so a run
        // against an engine with memory off fails in one line instead of once per chunk.
        if !self.graph.memory_enabled() {
            return Err(IngestError::MemoryDisabled);
        }

        let chars = text.chars().count();
        let pieces = chunk_document(text, &self.cfg);
        if pieces.is_empty() {
            return Err(IngestError::EmptyDocument {
                doc: doc.to_string(),
            });
        }

        let mut boundaries = BoundaryCounts::default();
        for p in &pieces {
            boundaries.count(p.boundary);
        }

        // A reservation only protects the active write. Successful chunk placements
        // are recorded separately so an embedding or node failure can be retried without
        // duplicating chunks that already reached the graph.
        let fingerprint = content_fingerprint(text);
        let previous_placements = {
            let mut state = self.lock_state();
            if state.in_progress.contains(doc) {
                return Err(IngestError::AlreadyIngested {
                    doc: doc.to_string(),
                });
            }
            let previous = match state.documents.get(doc) {
                Some(progress)
                    if progress.fingerprint != fingerprint
                        || progress.chunk_count != pieces.len() =>
                {
                    return Err(IngestError::AlreadyIngested {
                        doc: doc.to_string(),
                    });
                }
                Some(progress) if progress.placements.len() >= pieces.len() => {
                    return Err(IngestError::AlreadyIngested {
                        doc: doc.to_string(),
                    });
                }
                Some(progress) => progress.placements.clone(),
                None => Vec::new(),
            };
            state.in_progress.insert(doc.to_string());
            previous
        };
        let already_stored: HashSet<usize> = previous_placements
            .iter()
            .map(|placement| placement.ordinal)
            .collect();
        let pieces: Vec<TextChunk> = pieces
            .into_iter()
            .filter(|piece| !already_stored.contains(&piece.ordinal))
            .collect();

        // One call, so a pooled embedder gets pool-width concurrency. The default
        // `embed_batch` is sequential; `scg_inference::PooledEmbedder` overrides it to
        // fill its queue.
        let texts: Vec<String> = pieces.iter().map(|p| p.text.clone()).collect();
        let mut vectors = self.embedder.embed_batch(&texts).await;
        if vectors.len() != texts.len() {
            // No backend in this workspace does this, but `TextEmbedder` is public and a
            // length mismatch would otherwise shift every vector onto the wrong paragraph
            // — chunks stored under text they are not about, with nothing reporting it.
            tracing::warn!(
                embedder = %self.embedder.name(),
                expected = texts.len(),
                got = vectors.len(),
                "embedder returned the wrong number of vectors"
            );
            vectors.truncate(texts.len());
            vectors.resize_with(texts.len(), || {
                Embedding::unavailable("embedder returned fewer vectors than chunks")
            });
        }

        let dim = self.embedder.dim();
        let mut placements = Vec::new();
        let mut skipped = Vec::new();

        // Serial on purpose. Concurrent placement races: two chunks that should share a
        // node each find none and each spawn one.
        let _placement = self.placement.lock().await;
        for (piece, embedding) in pieces.into_iter().zip(vectors) {
            // Taken apart here rather than field by field: `text` is moved into the chunk
            // below, and a closure holding `&piece` would still be borrowing it.
            let TextChunk {
                ordinal,
                text,
                boundary,
                ..
            } = piece;
            let chunk_id = format!("{doc}#{ordinal}");
            let chunk_chars = text.chars().count();
            let note = |reason: String| Skipped {
                chunk_id: chunk_id.clone(),
                ordinal,
                chars: chunk_chars,
                boundary,
                reason,
            };

            let vector = match embedding {
                Embedding::Vector(v) => v,
                Embedding::Unavailable { reason } => {
                    skipped.push(note(reason));
                    continue;
                }
            };
            if vector.len() != dim {
                // Storing it would make it permanently unfindable rather than merely
                // wrong: `cosine_similarity` returns 0.0 on a width mismatch, so the chunk
                // would sit in a node that no query can ever score it above zero for.
                skipped.push(note(format!(
                    "{} returned {} floats where it reports a width of {dim}",
                    self.embedder.name(),
                    vector.len()
                )));
                continue;
            }

            let chunk = MemoryChunk::new(doc, ordinal, text, vector);
            match self.graph.store_chunk(chunk).await {
                StoreResult::Stored {
                    node_id,
                    chunk_id,
                    chunks_in_node,
                } => placements.push(Placed {
                    chunk_id,
                    node_id,
                    ordinal,
                    chars: chunk_chars,
                    boundary,
                    chunks_in_node,
                }),
                StoreResult::Rejected {
                    node_id, reason, ..
                } => skipped.push(note(format!("{node_id} refused it: {reason}"))),
            }
        }

        let all_placements =
            {
                let mut state = self.lock_state();
                state.in_progress.remove(doc);
                if !placements.is_empty() {
                    let progress = state.documents.entry(doc.to_string()).or_insert_with(|| {
                        DocumentProgress {
                            fingerprint,
                            chunk_count: boundaries.paragraph
                                + boundaries.sentence
                                + boundaries.word
                                + boundaries.hard,
                            placements: Vec::new(),
                        }
                    });
                    progress.placements.extend(placements);
                    progress
                        .placements
                        .sort_by_key(|placement| placement.ordinal);
                }
                state
                    .documents
                    .get(doc)
                    .map(|progress| progress.placements.clone())
                    .unwrap_or_default()
            };

        Ok(IngestReport {
            doc: doc.to_string(),
            chars,
            chunks: boundaries.paragraph + boundaries.sentence + boundaries.word + boundaries.hard,
            placements: all_placements,
            skipped,
            boundaries,
            embedder: self.embedder.name(),
            dim,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Retrieve stored text for a question.
    ///
    /// Thin on purpose — embed the question, then [`scg_core::Graph::retrieve`] does the
    /// two hops. It lives here rather than in a retrieval module because query-time and
    /// ingest-time must use the same embedder, and this is the type that holds it.
    ///
    /// For a question that needs *reasoning* over what comes back rather than the text
    /// itself, use [`scg_core::AgentHandle::ask`]: it retrieves, inspects the graph, and
    /// reasons under a bound, which is more than a similarity search.
    pub async fn search(
        &self,
        question: &str,
        nodes: usize,
        chunks_per_node: usize,
    ) -> Result<Vec<RetrievedChunk>, IngestError> {
        let question = question.trim();
        if question.is_empty() {
            return Err(IngestError::Unembeddable {
                reason: "the question is empty".into(),
            });
        }
        let vector = match self.embedder.embed(question).await {
            Embedding::Vector(v) => v,
            Embedding::Unavailable { reason } => return Err(IngestError::Unembeddable { reason }),
        };
        Ok(self.graph.retrieve(vector, nodes, chunks_per_node).await)
    }

    /// The lock, without an `unwrap`.
    ///
    /// A `HashSet` insert cannot panic, so poisoning is unreachable here — but "unreachable
    /// so unwrap is fine" is how the reachable ones get written too. Recovering the guard
    /// costs one call.
    fn lock_state(&self) -> std::sync::MutexGuard<'_, IngestState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A process-local content identity used only to prevent a partial retry from mixing a
/// revised document with chunks already stored under the same citation ids.
fn content_fingerprint(text: &str) -> u64 {
    text.as_bytes()
        .iter()
        .fold(0xcbf29ce484222325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use scg_core::{Engine, EngineConfig, MemoryConfig, RuleScorer};

    fn engine() -> Engine {
        // `for_eval` slows the metabolic sweep to an hour, so nothing prunes a memory node
        // out from under a test, and disables agents, which these tests do not exercise.
        Engine::start(EngineConfig::for_eval(), Arc::new(RuleScorer::new()))
    }

    /// A target small enough that each paragraph of [`DOC`] is its own chunk, which is
    /// what makes "the third chunk failed" a statement a test can make.
    fn small_chunks() -> ChunkConfig {
        ChunkConfig {
            target_chars: 160,
            max_chars: 4_000,
            overlap_chars: 0,
            min_chars: 0,
        }
    }

    fn ingestor(e: &Engine) -> Ingestor {
        Ingestor::new(e.graph.clone(), e.embedder()).with_config(small_chunks())
    }

    /// Three paragraphs about three unrelated things, so retrieval has something to get
    /// wrong. Short enough that each is one chunk under the default config.
    const DOC: &str = "Chargeback fees are deducted from the merchant settlement in the \
                       following cycle, and appear on the statement as a separate line.\n\n\
                       Webhook signatures are computed over the raw request body using \
                       HMAC-SHA256, so a reserialized payload will not verify.\n\n\
                       Refunds issued more than one hundred and eighty days after capture \
                       are rejected by the acquiring bank rather than by us.";

    #[tokio::test]
    async fn a_document_is_chunked_embedded_and_filed() {
        let e = engine();
        let ing = ingestor(&e);

        let report = ing.ingest("faq.md", DOC).await.expect("ingest");
        assert_eq!(report.doc, "faq.md");
        assert_eq!(report.chunks, report.placements.len());
        assert!(report.complete(), "{report:#?}");
        assert!(report.stored() >= 1, "{report:#?}");
        assert!(report.nodes() >= 1);
        assert_eq!(report.dim, e.embedder().dim());
        assert_eq!(report.embedder, e.embedder().name());
        e.shutdown().await;
    }

    #[tokio::test]
    async fn what_was_stored_can_be_retrieved_back_out_of_the_nodes() {
        // The end-to-end claim: text handed to `ingest` is reachable through the graph,
        // via centroids the nodes disclosed themselves.
        let e = engine();
        let ing = ingestor(&e);
        ing.ingest("faq.md", DOC).await.expect("ingest");

        let hits = ing
            .search("webhook signature HMAC raw body", 4, 3)
            .await
            .expect("search");
        assert!(!hits.is_empty(), "nothing came back");
        assert!(
            hits[0].text.contains("HMAC") || hits[0].text.contains("signature"),
            "best hit was {:?}",
            hits[0].text
        );
        assert_eq!(hits[0].doc, "faq.md");
        e.shutdown().await;
    }

    #[tokio::test]
    async fn chunk_ids_are_the_document_name_and_a_dense_ordinal() {
        // These are citations. `faq.md#2` has to be the third chunk of `faq.md`.
        let e = engine();
        let ing = ingestor(&e);
        let report = ing.ingest("faq.md", DOC).await.expect("ingest");

        let mut ordinals: Vec<usize> = report.placements.iter().map(|p| p.ordinal).collect();
        ordinals.sort_unstable();
        assert_eq!(ordinals, (0..ordinals.len()).collect::<Vec<_>>());
        for p in &report.placements {
            assert_eq!(p.chunk_id, format!("faq.md#{}", p.ordinal));
        }
        e.shutdown().await;
    }

    #[tokio::test]
    async fn related_chunks_accumulate_in_the_same_node() {
        // The point of placement. Twelve paragraphs of near-identical text should not
        // produce twelve nodes.
        let e = engine();
        let ing = ingestor(&e);
        let doc = (0..12)
            .map(|i| {
                format!(
                    "Chargeback fee number {i} is deducted from the merchant settlement \
                     in the following cycle."
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let report = ing.ingest("fees.md", &doc).await.expect("ingest");
        assert!(report.stored() > 1, "{report:#?}");
        assert!(
            report.nodes() < report.stored(),
            "every chunk got its own node: {report:#?}"
        );
        e.shutdown().await;
    }

    #[tokio::test]
    async fn re_ingesting_the_same_document_is_refused_rather_than_deduplicated() {
        let e = engine();
        let ing = ingestor(&e);
        ing.ingest("faq.md", DOC).await.expect("first");

        let again = ing.ingest("faq.md", DOC).await;
        assert_eq!(
            again,
            Err(IngestError::AlreadyIngested {
                doc: "faq.md".into()
            })
        );
        // And the name survived exactly once.
        assert_eq!(ing.documents(), vec!["faq.md".to_string()]);
        e.shutdown().await;
    }

    #[tokio::test]
    async fn an_unnamed_or_empty_document_is_refused_before_anything_is_written() {
        let e = engine();
        let ing = ingestor(&e);

        assert_eq!(
            ing.ingest("   ", DOC).await,
            Err(IngestError::UnnamedDocument)
        );
        assert_eq!(
            ing.ingest("blank.md", "  \n\n \t ").await,
            Err(IngestError::EmptyDocument {
                doc: "blank.md".into()
            })
        );
        // Neither reserved the name, so a real ingest under it still works.
        assert!(ing.documents().is_empty());
        assert!(ing.ingest("blank.md", DOC).await.is_ok());
        e.shutdown().await;
    }

    #[tokio::test]
    async fn memory_disabled_is_reported_rather_than_looking_like_an_empty_graph() {
        let cfg = EngineConfig {
            memory: MemoryConfig {
                enabled: false,
                ..MemoryConfig::default()
            },
            ..EngineConfig::for_eval()
        };
        let e = Engine::start(cfg, Arc::new(RuleScorer::new()));
        let ing = ingestor(&e);

        assert_eq!(
            ing.ingest("faq.md", DOC).await,
            Err(IngestError::MemoryDisabled)
        );
        // A search is a legitimate empty rather than an error: there is nothing stored.
        assert!(ing
            .search("anything", 4, 3)
            .await
            .expect("search")
            .is_empty());
        e.shutdown().await;
    }

    #[tokio::test]
    async fn an_unavailable_embedding_becomes_a_reported_skip_not_a_lost_chunk() {
        // The failure that matters. A model server that dies mid-document must produce a
        // report saying which paragraphs are missing, not a shorter corpus and a success.
        let e = engine();
        let ing = Ingestor::new(e.graph.clone(), Arc::new(FlakyEmbedder::new(1)))
            .with_config(small_chunks());

        let report = ing.ingest("faq.md", DOC).await.expect("ingest");
        assert_eq!(
            report.chunks,
            report.placements.len() + report.skipped.len()
        );
        assert_eq!(report.skipped.len(), 1, "{report:#?}");
        assert!(
            report.skipped[0].reason.contains("model server"),
            "{:?}",
            report.skipped[0].reason
        );
        assert!(!report.complete());
        // The skip names the chunk it lost, so the document can be re-ingested knowingly.
        assert_eq!(report.skipped[0].chunk_id, "faq.md#1");
        e.shutdown().await;
    }

    #[tokio::test]
    async fn a_partial_ingest_can_retry_missing_chunks_without_duplicating_stored_ones() {
        let e = engine();
        // The second embedding fails once. Later calls from this embedder succeed.
        let ing = Ingestor::new(e.graph.clone(), Arc::new(FlakyEmbedder::new(1)))
            .with_config(small_chunks());

        let first = ing.ingest("retry.md", DOC).await.expect("first attempt");
        assert_eq!(first.skipped.len(), 1, "{first:#?}");
        assert_eq!(first.stored() + first.skipped.len(), first.chunks);
        assert_eq!(ing.documents(), vec!["retry.md".to_string()]);

        let retry = ing.ingest("retry.md", DOC).await.expect("retry");
        assert!(retry.complete(), "{retry:#?}");
        assert_eq!(retry.stored(), retry.chunks);
        assert!(retry.skipped.is_empty());

        assert_eq!(
            ing.ingest("retry.md", DOC).await,
            Err(IngestError::AlreadyIngested {
                doc: "retry.md".into()
            })
        );
        e.shutdown().await;
    }

    #[tokio::test]
    async fn a_zero_store_ingest_does_not_poison_the_document_name() {
        let e = engine();
        let ing =
            Ingestor::new(e.graph.clone(), Arc::new(LyingEmbedder)).with_config(small_chunks());

        let first = ing.ingest("retry.md", DOC).await.expect("first attempt");
        assert_eq!(first.stored(), 0);
        assert_eq!(ing.documents(), Vec::<String>::new());

        let retry = ing.ingest("retry.md", DOC).await.expect("retry is allowed");
        assert_eq!(retry.stored(), 0);
        assert_eq!(retry.skipped.len(), retry.chunks);
        e.shutdown().await;
    }

    #[tokio::test]
    async fn a_vector_of_the_wrong_width_never_reaches_a_node() {
        // Storing it would be worse than refusing it: `cosine_similarity` scores a width
        // mismatch as 0.0, so the chunk would be present and permanently unfindable.
        let e = engine();
        let ing =
            Ingestor::new(e.graph.clone(), Arc::new(LyingEmbedder)).with_config(small_chunks());

        let report = ing.ingest("faq.md", DOC).await.expect("ingest");
        assert_eq!(report.stored(), 0, "{report:#?}");
        assert_eq!(report.skipped.len(), report.chunks);
        assert!(
            report.skipped[0].reason.contains("floats"),
            "{:?}",
            report.skipped[0].reason
        );
        e.shutdown().await;
    }

    #[tokio::test]
    async fn the_report_counts_boundaries_so_a_bad_split_is_visible() {
        let e = engine();
        let ing = ingestor(&e).with_config(ChunkConfig {
            target_chars: 200,
            max_chars: 200,
            overlap_chars: 0,
            min_chars: 0,
        });
        let blob: String = std::iter::repeat('z').take(600).collect();
        let report = ing.ingest("blob.bin", &blob).await.expect("ingest");

        assert!(report.boundaries.hard > 0, "{report:#?}");
        assert_eq!(report.weakest_boundary(), Boundary::Hard);
        assert!(
            report.summary().contains("hard cuts"),
            "{}",
            report.summary()
        );
        e.shutdown().await;
    }

    #[tokio::test]
    async fn a_query_that_cannot_be_embedded_is_an_error_not_an_empty_result() {
        // An empty result and a dead embedder look identical to a caller, and only one of
        // them means "there is nothing about this in the corpus".
        let e = engine();
        let ing = Ingestor::new(e.graph.clone(), Arc::new(FlakyEmbedder::new(0)));

        match ing.search("anything at all", 4, 3).await {
            Err(IngestError::Unembeddable { reason }) => {
                assert!(reason.contains("model server"), "{reason}")
            }
            other => panic!("expected Unembeddable, got {other:?}"),
        }
        assert!(matches!(
            ing.search("   ", 4, 3).await,
            Err(IngestError::Unembeddable { .. })
        ));
        e.shutdown().await;
    }

    #[tokio::test]
    async fn a_document_larger_than_one_node_holds_spills_into_another() {
        // `max_chunks_per_node` is 12. A document producing more near-identical chunks than
        // that must not lose the overflow: the full node refuses, and placement falls back
        // to a new one.
        let e = engine();
        let ing = ingestor(&e).with_config(ChunkConfig {
            target_chars: 64,
            max_chars: 200,
            overlap_chars: 0,
            min_chars: 0,
        });
        let doc = (0..30)
            .map(|i| format!("Settlement cycle note {i} about chargeback fees applied."))
            .collect::<Vec<_>>()
            .join("\n\n");

        let report = ing.ingest("notes.md", &doc).await.expect("ingest");
        assert!(report.stored() > 12, "{report:#?}");
        assert!(report.nodes() > 1, "{report:#?}");
        for p in &report.placements {
            assert!(p.chunks_in_node <= 12, "{p:#?}");
        }
        e.shutdown().await;
    }

    // --- doubles ---------------------------------------------------------------

    /// Real vectors, except for one chunk index that fails the way a dead backend does.
    struct FlakyEmbedder {
        inner: HashingEmbedder,
        fail_at: usize,
        seen: std::sync::atomic::AtomicUsize,
    }

    impl FlakyEmbedder {
        fn new(fail_at: usize) -> Self {
            FlakyEmbedder {
                inner: HashingEmbedder::new(),
                fail_at,
                seen: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl TextEmbedder for FlakyEmbedder {
        fn name(&self) -> String {
            "flaky".into()
        }
        fn dim(&self) -> usize {
            self.inner.dim()
        }
        async fn embed(&self, text: &str) -> Embedding {
            let n = self.seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == self.fail_at {
                return Embedding::unavailable("the model server closed the connection");
            }
            self.inner.embed(text).await
        }
    }

    /// Reports one width and returns another — the mismatch that reads as an empty index.
    struct LyingEmbedder;

    #[async_trait::async_trait]
    impl TextEmbedder for LyingEmbedder {
        fn name(&self) -> String {
            "lying".into()
        }
        fn dim(&self) -> usize {
            256
        }
        async fn embed(&self, _text: &str) -> Embedding {
            Embedding::Vector(vec![0.5; 8])
        }
    }
}
