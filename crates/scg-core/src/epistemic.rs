//! The epistemic reorganizer: the graph proposing edges the source data never
//! contained.
//!
//! Nodes report their own structural fingerprint (`PendingEmbedding`) whenever
//! their topology changes. This process indexes those fingerprints, finds
//! similar-but-unconnected pairs, and *sends both endpoints an event*. It never
//! reaches inside a node — same rule as everything else, no exceptions, which is
//! what keeps "no external orchestrator reading the database" true rather than
//! aspirational.
//!
//! ## Index choice
//!
//! `BruteForceIndex` is exact cosine over every indexed vector. At the scale this
//! system runs at — thousands of nodes, 24-dimensional fingerprints — that is a
//! few million floating-point operations per sweep, which is cheaper than the
//! HNSW graph maintenance it would replace, and it has no recall loss to reason
//! about.
//!
//! No approximate index ships, and that is the honest position rather than a gap.
//! An ANN structure buys sublinear search at the cost of recall, and nothing here
//! is search-bound: the sweep is not on the critical path of any decision, and
//! every accuracy number in the report comes from exact similarity. Adding a
//! dependency that no measured result depends on would make the system look bigger
//! without making it better. [`VectorIndex`] is the seam if the node count ever
//! makes that trade worth taking, and the reorganizer above it does not care which
//! implementation answers.
//!
//! ## What is deliberately not in here
//!
//! Memory nodes. [`crate::types::structural_embedding`] describes *behaviour* —
//! entity type, edge-kind mix, fan-in, age — and every memory node holding a
//! paragraph or two looks behaviourally identical to every other one: same type,
//! same edge histogram, same degree. They would score ~1.0 against each other
//! regardless of content, so each would spend its entire implicit-edge budget within
//! a sweep or two on links that carry no information, crowding out any real one.
//! Content similarity between memory nodes lives in [`crate::memory`] instead, over
//! a different vector and proposing a different edge kind.

use crate::config::EngineConfig;
use crate::event::{Event, Message};
use crate::registry::GraphRegistry;
use crate::types::{cosine_similarity, EntityType, NodeId, PendingEmbedding};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub trait VectorIndex: Send + 'static {
    fn upsert(&mut self, id: &str, entity_type: EntityType, vector: &[f32]);
    fn remove(&mut self, id: &str);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Nearest neighbours by cosine similarity, excluding `id` itself.
    fn search(
        &self,
        id: &str,
        entity_type: EntityType,
        vector: &[f32],
        k: usize,
        same_type_only: bool,
    ) -> Vec<(NodeId, f32)>;
}

#[derive(Default)]
pub struct BruteForceIndex {
    vectors: HashMap<NodeId, (EntityType, Vec<f32>)>,
}

impl BruteForceIndex {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VectorIndex for BruteForceIndex {
    fn upsert(&mut self, id: &str, entity_type: EntityType, vector: &[f32]) {
        self.vectors
            .insert(id.to_string(), (entity_type, vector.to_vec()));
    }

    fn remove(&mut self, id: &str) {
        self.vectors.remove(id);
    }

    fn len(&self) -> usize {
        self.vectors.len()
    }

    fn search(
        &self,
        id: &str,
        entity_type: EntityType,
        vector: &[f32],
        k: usize,
        same_type_only: bool,
    ) -> Vec<(NodeId, f32)> {
        let mut scored: Vec<(NodeId, f32)> = self
            .vectors
            .iter()
            .filter(|(other_id, (other_type, _))| {
                other_id.as_str() != id && (!same_type_only || *other_type == entity_type)
            })
            .map(|(other_id, (_, other_vec))| {
                (other_id.clone(), cosine_similarity(vector, other_vec))
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(k);
        scored
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ReorganizerStats {
    pub sweeps: u64,
    pub fingerprints_indexed: u64,
    pub pairs_considered: u64,
    pub edges_proposed: u64,
}

pub fn spawn_reorganizer(
    registry: Arc<GraphRegistry>,
    pending: mpsc::UnboundedReceiver<PendingEmbedding>,
    cfg: Arc<EngineConfig>,
) -> JoinHandle<()> {
    spawn_reorganizer_with(registry, pending, cfg, Box::new(BruteForceIndex::new()))
}

pub fn spawn_reorganizer_with(
    registry: Arc<GraphRegistry>,
    mut pending: mpsc::UnboundedReceiver<PendingEmbedding>,
    cfg: Arc<EngineConfig>,
    mut index: Box<dyn VectorIndex>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !cfg.epistemic.enabled {
            return;
        }
        let mut interval = tokio::time::interval(cfg.epistemic.interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Latest fingerprint per node id within a sweep. A node whose topology
        // changed five times since the last sweep should be compared once, using
        // its current shape.
        let mut batch: HashMap<NodeId, PendingEmbedding> = HashMap::new();

        loop {
            interval.tick().await;

            batch.clear();
            let mut closed = false;
            loop {
                match pending.try_recv() {
                    Ok(p) => {
                        // Memory nodes are dropped here, before the index, not
                        // filtered at search time — an entry that can never be a
                        // legitimate answer should not be in the structure being
                        // searched. `CognitiveNode` already declines to report a
                        // structural fingerprint for a memory node, so in a correct
                        // build this branch never fires; it is here because the cost
                        // of being wrong is silent (budgets consumed by meaningless
                        // edges) rather than loud, and a second check costs one
                        // comparison per fingerprint. See the module docs.
                        if p.entity_type == EntityType::Memory
                            || p.entity_type == EntityType::Transaction
                        {
                            continue;
                        }
                        batch.insert(p.node_id.clone(), p);
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }

            for p in batch.values() {
                index.upsert(&p.node_id, p.entity_type, &p.vector);
            }

            let mut proposed = 0usize;
            for p in batch.values() {
                // A node that was pruned between reporting and this sweep is no
                // longer addressable; drop it from the index rather than
                // proposing edges into a dead mailbox.
                if !registry.contains(&p.node_id) {
                    index.remove(&p.node_id);
                    continue;
                }
                let neighbors = index.search(
                    &p.node_id,
                    p.entity_type,
                    &p.vector,
                    cfg.epistemic.k,
                    cfg.epistemic.same_type_only,
                );
                for (neighbor_id, sim) in neighbors {
                    if sim < cfg.epistemic.similarity_threshold {
                        // Sorted descending, so nothing further can qualify.
                        break;
                    }
                    let Some(neighbor_type) = registry.entity_type(&neighbor_id) else {
                        index.remove(&neighbor_id);
                        continue;
                    };
                    // Both endpoints are told. The receiving node decides whether
                    // to accept (it may already be connected, or at its cap) —
                    // that decision belongs to the node, not to this loop.
                    registry.send(
                        &p.node_id,
                        Message::Event(Event::ImplicitEdgeDetected {
                            neighbor: neighbor_id.clone(),
                            neighbor_type,
                            similarity: sim,
                        }),
                    );
                    registry.send(
                        &neighbor_id,
                        Message::Event(Event::ImplicitEdgeDetected {
                            neighbor: p.node_id.clone(),
                            neighbor_type: p.entity_type,
                            similarity: sim,
                        }),
                    );
                    proposed += 1;
                }
            }

            if proposed > 0 {
                tracing::debug!(
                    proposed,
                    indexed = index.len(),
                    "epistemic sweep proposed implicit edges"
                );
            }

            if closed {
                return;
            }
        }
    })
}
