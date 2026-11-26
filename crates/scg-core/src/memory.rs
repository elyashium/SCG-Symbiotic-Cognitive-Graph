//! The memory index: which node a chunk belongs in, and which nodes are worth
//! asking about a question.
//!
//! ## Why this is not the epistemic reorganizer
//!
//! Both are similarity searches over vectors, and reusing one for the other is the
//! obvious economy. It is also wrong in a way that is quiet rather than loud, which
//! is worse.
//!
//! [`crate::types::structural_embedding`] is *behavioural*: entity type, edge-kind
//! mix, fan-in, age. Two memory nodes holding a paragraph each, each linked to one
//! document, are behaviourally identical — same type, same edge histogram, same
//! degree — so they score ~1.0 against each other no matter what they say. Run the
//! structural sweep over memory nodes and every one of them fills its whole
//! implicit-edge budget within a sweep or two with links that carry no information
//! at all, crowding out any real one. Memory nodes are therefore excluded from that
//! sweep, and content similarity lives here instead, over a different vector
//! (embedded text) proposing a different edge ([`crate::types::EdgeType::Related`]).
//!
//! ## Locality
//!
//! This index holds centroids and node ids. It does not hold text, and it never
//! reads a node to get a centroid: memory nodes *disclose* theirs after each write,
//! on a push-only channel, exactly as they disclose structural fingerprints to the
//! reorganizer. That is why [`MemoryIndex`] and the disclosure channel are separate
//! types — a node is handed the sender and nothing else, so there is no method on
//! anything a node holds that can ask this index a question, let alone reach another
//! node through it.
//!
//! The consequence is that retrieval is two steps and cannot be collapsed into one:
//! this index narrows thousands of nodes to a handful, and then each of those nodes
//! scores its own chunks and replies. The corpus exists in exactly one place per
//! chunk.

use crate::config::MemoryConfig;
use crate::epistemic::{BruteForceIndex, VectorIndex};
use crate::types::{l2_normalize, EntityType, MemoryDisclosure, NodeId};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// Where a chunk should go.
#[derive(Debug, Clone, PartialEq)]
pub enum Placement {
    /// Something stored is close enough. Add the chunk there.
    Existing {
        node_id: NodeId,
        similarity: f32,
        /// Chunks that node already held when it last disclosed. Reported so a
        /// caller can see clustering rather than infer it.
        chunks: usize,
    },
    /// Nothing was close enough. Spawn a node.
    ///
    /// `related` carries the near misses — above `related_threshold`, below
    /// `placement_threshold` — so the new node can be linked to its content
    /// neighbourhood at birth. Without this the graph fills with unconnected memory
    /// nodes and retrieval loses the one hop that makes storing them in a graph
    /// worth anything.
    New { related: Vec<(NodeId, f32)> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStats {
    /// Memory nodes with a disclosed centroid.
    pub indexed: usize,
    pub placements: u64,
    pub placed_into_existing: u64,
    pub spawned: u64,
    pub searches: u64,
    pub disclosures: u64,
    /// Vectors rejected because their width did not match the first one indexed.
    ///
    /// Non-zero means the embedder changed under a populated index — switching
    /// `--embedder` mid-session, or pointing at a different embedding model. Counted
    /// and reported rather than absorbed: `cosine_similarity` returns 0.0 on a length
    /// mismatch, so absorbing it would look exactly like a corpus in which nothing
    /// resembles anything, and every chunk would silently spawn its own node.
    pub dim_mismatches: u64,
}

/// Requests only the engine facade and the agent supervisor can make.
///
/// Deliberately not reachable from a node: see the module docs.
enum MemoryRequest {
    Place {
        vector: Vec<f32>,
        reply: oneshot::Sender<Placement>,
    },
    Search {
        vector: Vec<f32>,
        k: usize,
        reply: oneshot::Sender<Vec<(NodeId, f32)>>,
    },
    Forget(NodeId),
    Stats(oneshot::Sender<MemoryStats>),
}

/// Handle to the running index.
#[derive(Clone)]
pub struct MemoryIndex {
    tx: mpsc::UnboundedSender<MemoryRequest>,
}

impl MemoryIndex {
    /// Decide where a chunk goes.
    ///
    /// `None` if the index task is gone — during shutdown, or if memory is disabled.
    /// The caller must treat that as "no placement", not as "spawn a node": silently
    /// spawning on a dead index would create nodes nothing can ever find.
    pub async fn place(&self, vector: Vec<f32>) -> Option<Placement> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(MemoryRequest::Place { vector, reply }).ok()?;
        rx.await.ok()
    }

    /// Memory nodes worth asking about a query, best first.
    pub async fn search(&self, vector: Vec<f32>, k: usize) -> Vec<(NodeId, f32)> {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(MemoryRequest::Search { vector, k, reply })
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    /// Drop a node from the index. Fire-and-forget; a stale entry is corrected on
    /// the next search anyway, since the searcher verifies addressability.
    pub fn forget(&self, node_id: &str) {
        let _ = self.tx.send(MemoryRequest::Forget(node_id.to_string()));
    }

    pub async fn stats(&self) -> MemoryStats {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(MemoryRequest::Stats(reply)).is_err() {
            return MemoryStats::default();
        }
        rx.await.unwrap_or_default()
    }
}

/// Start the index.
///
/// Returns the handle for outside callers, the push-only sender handed to memory
/// nodes, and the task. The split is the enforcement: a node gets the second and
/// never the first.
pub fn spawn_memory_index(
    cfg: Arc<MemoryConfig>,
) -> (
    MemoryIndex,
    mpsc::UnboundedSender<MemoryDisclosure>,
    JoinHandle<()>,
) {
    let (req_tx, req_rx) = mpsc::unbounded_channel();
    let (disc_tx, disc_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run(cfg, req_rx, disc_rx, Box::new(BruteForceIndex::new())));
    (MemoryIndex { tx: req_tx }, disc_tx, task)
}

/// Chunk counts per node, kept beside the vector index.
///
/// [`VectorIndex`] stores a vector and an entity type and nothing else, which is
/// correct — it is a similarity structure, not a metadata store. The count lives
/// here because a placement decision reports it.
struct Meta {
    chunks: usize,
}

async fn run(
    cfg: Arc<MemoryConfig>,
    mut requests: mpsc::UnboundedReceiver<MemoryRequest>,
    mut disclosures: mpsc::UnboundedReceiver<MemoryDisclosure>,
    mut index: Box<dyn VectorIndex>,
) {
    let mut meta: HashMap<NodeId, Meta> = HashMap::new();
    let mut stats = MemoryStats::default();
    // Width of the first vector accepted. Everything after has to match.
    let mut dim: Option<usize> = None;

    loop {
        // Disclosures are drained first when both are ready, so a placement decision
        // sees the write that just happened rather than the state before it. Under
        // `select!` both branches are polled and one is chosen at random, which would
        // make placement nondeterministic in exactly the case that matters: two
        // chunks of the same document arriving back to back, where the second should
        // land next to the first.
        let mut drained = false;
        while let Ok(d) = disclosures.try_recv() {
            apply_disclosure(&mut *index, &mut meta, &mut stats, &mut dim, d);
            drained = true;
        }
        if drained {
            continue;
        }

        tokio::select! {
            biased;

            some = disclosures.recv() => match some {
                Some(d) => apply_disclosure(&mut *index, &mut meta, &mut stats, &mut dim, d),
                // Every node is gone. Requests may still be in flight, so keep
                // serving them from what is already indexed rather than exiting and
                // making them all return "no placement".
                None => break,
            },

            some = requests.recv() => match some {
                Some(r) => handle(&cfg, &mut *index, &mut meta, &mut stats, &mut dim, r),
                None => return,
            },
        }
    }

    // Disclosure side closed. Serve remaining requests, then stop.
    while let Some(r) = requests.recv().await {
        handle(&cfg, &mut *index, &mut meta, &mut stats, &mut dim, r);
    }
}

fn apply_disclosure(
    index: &mut dyn VectorIndex,
    meta: &mut HashMap<NodeId, Meta>,
    stats: &mut MemoryStats,
    dim: &mut Option<usize>,
    d: MemoryDisclosure,
) {
    stats.disclosures += 1;

    // A node that emptied out — every chunk rejected, or a node that never held one
    // — has no centroid worth comparing against, and an all-zero vector would score
    // 0.0 with everything and quietly become the nearest neighbour of nothing.
    if d.chunks == 0 || d.centroid.is_empty() {
        index.remove(&d.node_id);
        meta.remove(&d.node_id);
        return;
    }

    match *dim {
        None => *dim = Some(d.centroid.len()),
        Some(expected) if expected != d.centroid.len() => {
            stats.dim_mismatches += 1;
            return;
        }
        Some(_) => {}
    }

    index.upsert(&d.node_id, EntityType::Memory, &d.centroid);
    meta.insert(d.node_id, Meta { chunks: d.chunks });
    stats.indexed = index.len();
}

fn handle(
    cfg: &MemoryConfig,
    index: &mut dyn VectorIndex,
    meta: &mut HashMap<NodeId, Meta>,
    stats: &mut MemoryStats,
    dim: &mut Option<usize>,
    req: MemoryRequest,
) {
    match req {
        MemoryRequest::Place { vector, reply } => {
            stats.placements += 1;
            let placement = decide(cfg, &*index, &*meta, stats, dim, &vector);
            match &placement {
                Placement::Existing { .. } => stats.placed_into_existing += 1,
                Placement::New { .. } => stats.spawned += 1,
            }
            let _ = reply.send(placement);
        }

        MemoryRequest::Search { vector, k, reply } => {
            stats.searches += 1;
            let hits = if dim.is_some_and(|d| d != vector.len()) {
                // The query was embedded by a different embedder than the corpus.
                // Every cosine would come back 0.0, so returning the top-k of a
                // uniformly-zero ranking would be an arbitrary handful of nodes
                // presented as the best matches. Nothing is the honest answer.
                stats.dim_mismatches += 1;
                Vec::new()
            } else {
                index.search(
                    "",
                    EntityType::Memory,
                    &vector,
                    k.clamp(1, 64),
                    // Every entry in this index is a memory node, so the filter has
                    // nothing to exclude. Passing `false` keeps that a fact about the
                    // index rather than a flag that has to stay in sync.
                    false,
                )
            };
            let _ = reply.send(hits);
        }

        MemoryRequest::Forget(id) => {
            index.remove(&id);
            meta.remove(&id);
            stats.indexed = index.len();
        }

        MemoryRequest::Stats(reply) => {
            let mut s = *stats;
            s.indexed = index.len();
            let _ = reply.send(s);
        }
    }
}

/// The placement decision itself. A pure function of the index and the query,
/// except for the mismatch counter.
fn decide(
    cfg: &MemoryConfig,
    index: &dyn VectorIndex,
    meta: &HashMap<NodeId, Meta>,
    stats: &mut MemoryStats,
    dim: &mut Option<usize>,
    vector: &[f32],
) -> Placement {
    if dim.is_some_and(|d| d != vector.len()) {
        stats.dim_mismatches += 1;
        // Refuse to file it next to anything rather than filing it arbitrarily.
        return Placement::New {
            related: Vec::new(),
        };
    }

    // Search every indexed node. A full high-scoring node must not force a new
    // topic node when a slightly less similar node is still above the placement
    // threshold and has capacity.
    let k = meta.len().max(1);
    let hits = index.search("", EntityType::Memory, vector, k, false);

    for (node_id, sim) in &hits {
        if *sim < cfg.placement_threshold {
            // Search results are best-first, so later candidates cannot qualify.
            break;
        }
        let chunks = meta.get(node_id).map(|m| m.chunks).unwrap_or(0);
        // Pass over full nodes rather than overflowing them. A node's centroid is
        // the mean of its chunks; letting it grow without limit drifts that mean
        // toward the average of everything it swallowed.
        if chunks < cfg.max_chunks_per_node.max(1) {
            return Placement::Existing {
                node_id: node_id.clone(),
                similarity: *sim,
                chunks,
            };
        }
    }

    let related: Vec<(NodeId, f32)> = hits
        .into_iter()
        .filter(|(_, s)| *s >= cfg.related_threshold)
        .take(cfg.max_related_per_node)
        .collect();
    Placement::New { related }
}

/// Mean of a set of vectors, L2-normalized. Empty input gives an empty vector,
/// which [`apply_disclosure`] treats as "nothing to index" rather than as a point at
/// the origin.
pub fn centroid(vectors: &[Vec<f32>]) -> Vec<f32> {
    let Some(first) = vectors.first() else {
        return Vec::new();
    };
    let dim = first.len();
    // A mismatched vector is skipped rather than truncated or zero-padded: both of
    // those produce a centroid that is a valid-looking direction meaning nothing.
    let mut sum = vec![0.0f32; dim];
    let mut n = 0usize;
    for v in vectors {
        if v.len() != dim {
            continue;
        }
        for (slot, x) in sum.iter_mut().zip(v.iter()) {
            *slot += *x;
        }
        n += 1;
    }
    if n == 0 {
        return Vec::new();
    }
    l2_normalize(&mut sum);
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(dim: usize, hot: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        if let Some(slot) = v.get_mut(hot) {
            *slot = 1.0;
        }
        v
    }

    fn mixed(dim: usize, a: usize, b: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        if let Some(slot) = v.get_mut(a) {
            *slot = 1.0;
        }
        if let Some(slot) = v.get_mut(b) {
            *slot = 1.0;
        }
        l2_normalize(&mut v);
        v
    }

    async fn disclose(
        tx: &mpsc::UnboundedSender<MemoryDisclosure>,
        id: &str,
        v: Vec<f32>,
        n: usize,
    ) {
        let _ = tx.send(MemoryDisclosure {
            node_id: id.to_string(),
            centroid: v,
            chunks: n,
            docs: vec!["d".to_string()],
        });
        // The index drains disclosures before serving a request, so a following
        // `place` already observes this. Yielding keeps the test's intent legible.
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn an_empty_index_always_asks_for_a_new_node() {
        let (idx, _disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        match idx.place(unit(8, 0)).await {
            Some(Placement::New { related }) => assert!(related.is_empty()),
            other => panic!("expected a new node: {other:?}"),
        }
        let s = idx.stats().await;
        assert_eq!(s.spawned, 1);
        assert_eq!(s.placed_into_existing, 0);
    }

    #[tokio::test]
    async fn a_near_identical_chunk_joins_the_node_that_already_holds_one() {
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "mem-1", unit(8, 3), 1).await;
        match idx.place(unit(8, 3)).await {
            Some(Placement::Existing {
                node_id,
                similarity,
                chunks,
            }) => {
                assert_eq!(node_id, "mem-1");
                assert!(similarity > 0.99, "{similarity}");
                assert_eq!(chunks, 1);
            }
            other => panic!("expected placement into mem-1: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unrelated_chunk_spawns_rather_than_being_forced_into_a_neighbour() {
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "mem-1", unit(8, 0), 1).await;
        // Orthogonal: cosine 0.0, far below both thresholds.
        match idx.place(unit(8, 7)).await {
            Some(Placement::New { related }) => assert!(related.is_empty(), "{related:?}"),
            other => panic!("expected a new node: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_near_miss_becomes_a_related_edge_instead_of_a_placement() {
        // The band between the two thresholds is the interesting case: too different
        // to file together, similar enough that retrieval should be able to walk
        // from one to the other.
        let cfg = MemoryConfig::default();
        let (idx, disc, _t) = spawn_memory_index(Arc::new(cfg.clone()));
        disclose(&disc, "mem-1", unit(8, 0), 1).await;
        // cos(unit, mixed) = 1/sqrt(2) ≈ 0.707: under 0.72, over 0.55.
        let q = mixed(8, 0, 1);
        match idx.place(q).await {
            Some(Placement::New { related }) => {
                assert_eq!(related.len(), 1, "{related:?}");
                assert_eq!(related[0].0, "mem-1");
                assert!(related[0].1 > cfg.related_threshold);
                assert!(related[0].1 < cfg.placement_threshold);
            }
            other => panic!("expected a new node with one related edge: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_full_node_is_passed_over_rather_than_overflowed() {
        let cfg = MemoryConfig {
            max_chunks_per_node: 2,
            ..MemoryConfig::default()
        };
        let (idx, disc, _t) = spawn_memory_index(Arc::new(cfg));
        disclose(&disc, "mem-1", unit(8, 3), 2).await;
        match idx.place(unit(8, 3)).await {
            Some(Placement::New { related }) => {
                // Identical content, so it is still a related neighbour — just not
                // a home.
                assert_eq!(related.len(), 1);
                assert_eq!(related[0].0, "mem-1");
            }
            other => panic!("expected a new node: {other:?}"),
        }
    }

    #[tokio::test]
    async fn placement_skips_a_full_best_match_for_the_next_eligible_node() {
        let cfg = MemoryConfig {
            max_chunks_per_node: 2,
            ..MemoryConfig::default()
        };
        let (idx, disc, _t) = spawn_memory_index(Arc::new(cfg));
        let mut second = vec![0.0; 8];
        second[0] = 0.9;
        second[1] = 0.435_89;
        l2_normalize(&mut second);
        disclose(&disc, "full-best", unit(8, 0), 2).await;
        disclose(&disc, "available-second", second, 1).await;

        match idx.place(unit(8, 0)).await {
            Some(Placement::Existing { node_id, .. }) => {
                assert_eq!(node_id, "available-second");
            }
            other => panic!("expected the available second-best node: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_node_that_emptied_out_leaves_the_index() {
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "mem-1", unit(8, 0), 1).await;
        assert_eq!(idx.stats().await.indexed, 1);
        disclose(&disc, "mem-1", Vec::new(), 0).await;
        assert_eq!(idx.stats().await.indexed, 0);
    }

    #[tokio::test]
    async fn a_changed_embedder_is_counted_rather_than_read_as_nothing_matching() {
        // `cosine_similarity` returns 0.0 on a width mismatch, so absorbing this
        // would look exactly like a corpus in which nothing resembles anything.
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "mem-1", unit(8, 0), 1).await;
        disclose(&disc, "mem-2", unit(384, 0), 1).await;
        let s = idx.stats().await;
        assert_eq!(s.indexed, 1, "the wrong-width centroid must not be indexed");
        assert_eq!(s.dim_mismatches, 1);

        // A query at the wrong width returns nothing rather than an arbitrary top-k
        // of a uniformly-zero ranking.
        assert!(idx.search(unit(384, 0), 4).await.is_empty());
        assert_eq!(idx.stats().await.dim_mismatches, 2);
    }

    #[tokio::test]
    async fn a_forgotten_node_stops_being_a_placement_candidate() {
        // Pruning a memory node has to reach the index, or placement keeps electing
        // a dead mailbox and every chunk sent there is lost silently.
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "mem-1", unit(8, 0), 1).await;
        idx.forget("mem-1");
        assert_eq!(idx.stats().await.indexed, 0);
        match idx.place(unit(8, 0)).await {
            Some(Placement::New { related }) => assert!(related.is_empty(), "{related:?}"),
            other => panic!("expected a new node: {other:?}"),
        }
    }

    #[tokio::test]
    async fn search_ranks_best_first_and_respects_k() {
        let (idx, disc, _t) = spawn_memory_index(Arc::new(MemoryConfig::default()));
        disclose(&disc, "far", unit(8, 5), 1).await;
        disclose(&disc, "near", unit(8, 0), 1).await;
        disclose(&disc, "mid", mixed(8, 0, 1), 1).await;
        let hits = idx.search(unit(8, 0), 2).await;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "near");
        assert_eq!(hits[1].0, "mid");
    }

    #[test]
    fn a_centroid_of_nothing_is_empty_rather_than_the_origin() {
        assert!(centroid(&[]).is_empty());
        // All-mismatched input is also nothing, not a zero vector that would score
        // 0.0 against everything and sit in the index forever.
        assert!(centroid(&[Vec::new()]).is_empty());
    }

    #[test]
    fn a_centroid_averages_and_normalizes() {
        let c = centroid(&[unit(4, 0), unit(4, 1)]);
        assert_eq!(c.len(), 4);
        let norm: f32 = c.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "{norm}");
        assert!((c[0] - c[1]).abs() < 1e-6);
    }

    #[test]
    fn a_mismatched_vector_is_skipped_rather_than_padded() {
        // Padding or truncating would produce a direction that looks valid and means
        // nothing.
        let c = centroid(&[unit(4, 0), unit(9, 0)]);
        assert_eq!(c.len(), 4);
        assert!((c[0] - 1.0).abs() < 1e-6);
    }
}
