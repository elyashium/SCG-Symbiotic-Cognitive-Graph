//! The public engine facade.
//!
//! `Engine::start` wires a registry, a scorer, the metabolic sweep, the epistemic
//! reorganizer, the memory index, and the agent supervisor into one running system.
//! `Graph` is the ingest surface: spawn a node, connect two nodes, deliver a hard
//! signal, file a chunk of text. Every one of those operations is a message send —
//! there is no method anywhere in this crate that writes another node's state, and
//! that is checked by the fact that `CognitiveNode` is not publicly constructible.
//!
//! ## Why the facade may do things a node may not
//!
//! [`Graph::store_chunk`] asks the memory index where a chunk belongs, and
//! [`Graph::retrieve`] asks several nodes for their best matches. Both are *pulls*,
//! which is exactly what the locality rule forbids — for nodes. The rule exists so
//! that detection cannot quietly become a central scan over node state; it is not a
//! rule against having an entry point. `Graph` is the boundary between the outside
//! world and the graph, holds no node state, and is not reachable from inside a
//! node's handler: a node holds `Arc<GraphRegistry>`, which has no way back to here.

use crate::agent::{spawn_agents, AgentHandle};
use crate::config::EngineConfig;
use crate::embed::{HashingEmbedder, TextEmbedder};
use crate::epistemic::spawn_reorganizer;
use crate::event::{Event, Message, ObservabilityEvent};
use crate::memory::{spawn_memory_index, MemoryIndex, MemoryStats, Placement};
use crate::metabolism::spawn_metabolism;
use crate::node::spawn_node;
use crate::reason::{ExtractiveReasoner, Reasoner};
use crate::registry::GraphRegistry;
use crate::scorer::Scorer;
use crate::types::{
    ChunkQuery, EdgeType, EntityType, HardSignalKind, MemoryChunk, MemoryDisclosure, NodeId,
    PendingEmbedding, RetrievedChunk, StoreResult, DUPLICATE_CHUNK_REASON,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

/// Capacity of the observability broadcast channel.
///
/// A slow consumer (a websocket client on a bad connection) lags and drops
/// messages rather than applying backpressure to the engine. That is the right
/// trade: the dashboard falling behind must never slow down detection. Clients
/// that see `RecvError::Lagged` re-fetch a full snapshot from `/api/graph`.
const OBSERVER_CAPACITY: usize = 16_384;

/// How long the facade waits for a node to acknowledge a chunk.
///
/// Storing is local vector arithmetic over at most `max_chunks_per_node` vectors, so
/// this is not a budget — it is the point at which "the node did not answer" becomes
/// more likely than "the node is still working".
const STORE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Graph {
    pub registry: Arc<GraphRegistry>,
    pub cfg: Arc<EngineConfig>,
    scorer: Arc<dyn Scorer>,
    embeddings: mpsc::UnboundedSender<PendingEmbedding>,
    /// Handed to every node it spawns. Push-only; see [`MemoryDisclosure`].
    disclosures: mpsc::UnboundedSender<MemoryDisclosure>,
    /// `None` when `cfg.memory.enabled` is false, in which case no index task was
    /// started and every memory operation refuses by naming that.
    index: Option<MemoryIndex>,
    /// Ids for memory nodes. Never reused, so a pruned node's id cannot be handed to
    /// a new node holding different text while a stale citation still points at it.
    mem_seq: AtomicU64,
}

impl Graph {
    /// Spawn an actor for this entity if one does not already exist.
    /// Returns true if it was newly created.
    pub fn ensure_node(&self, id: &str, entity_type: EntityType) -> bool {
        spawn_node(
            id.to_string(),
            entity_type,
            self.registry.clone(),
            self.scorer.clone(),
            self.embeddings.clone(),
            self.disclosures.clone(),
            self.cfg.clone(),
        )
    }

    /// Connect two entities.
    ///
    /// Both endpoints receive their own `EdgeAdded` event and each maintains its
    /// own copy of the edge. There is no shared edge object to contend over —
    /// which also means the two views can briefly disagree, and that is fine.
    pub fn connect(&self, a: &str, b: &str, kind: EdgeType) -> bool {
        let (Some(a_type), Some(b_type)) =
            (self.registry.entity_type(a), self.registry.entity_type(b))
        else {
            return false;
        };
        let weight = kind.default_weight();
        let ok_a = self.registry.send(
            a,
            Message::Event(Event::EdgeAdded {
                peer: b.to_string(),
                peer_type: b_type,
                kind,
                weight,
            }),
        );
        let ok_b = self.registry.send(
            b,
            Message::Event(Event::EdgeAdded {
                peer: a.to_string(),
                peer_type: a_type,
                kind,
                weight,
            }),
        );
        if ok_a || ok_b {
            self.registry.emit(ObservabilityEvent::EdgeAdded {
                from: a.to_string(),
                to: b.to_string(),
                kind,
                implicit: false,
                similarity: None,
            });
        }
        ok_a && ok_b
    }

    /// Deliver external evidence. The magnitude comes from config, not the call
    /// site, so a chargeback means the same thing everywhere in the system.
    pub fn hard_signal(&self, id: &str, kind: HardSignalKind) -> bool {
        self.hard_signal_with(id, kind, self.cfg.hard_signal_floor)
    }

    pub fn hard_signal_with(&self, id: &str, kind: HardSignalKind, magnitude: f32) -> bool {
        self.registry.send(
            id,
            Message::Event(Event::HardSignal {
                kind,
                magnitude: crate::types::clamp01(magnitude),
            }),
        )
    }

    /// Convenience for ingest: create both endpoints if needed, then connect.
    pub fn link(
        &self,
        a: &str,
        a_type: EntityType,
        b: &str,
        b_type: EntityType,
        kind: EdgeType,
    ) -> bool {
        self.ensure_node(a, a_type);
        self.ensure_node(b, b_type);
        self.connect(a, b, kind)
    }

    pub fn ids(&self) -> Vec<NodeId> {
        self.registry.ids()
    }

    // --- memory ---------------------------------------------------------------

    pub fn memory_enabled(&self) -> bool {
        self.index.is_some()
    }

    /// Create a memory node with a caller-chosen id.
    ///
    /// Ingestion does not use this — it lets placement decide. This exists so a
    /// caller that already has its own filing scheme (one node per document, say)
    /// can impose it, and so the CLI can demonstrate that placement and explicit
    /// filing land in the same graph.
    pub fn ensure_memory_node(&self, id: &str) -> bool {
        self.ensure_node(id, EntityType::Memory)
    }

    /// File one chunk of text: decide where it goes, then hand it to that node.
    ///
    /// This is the whole ingestion write path. The chunk arrives already embedded,
    /// because the embedder is a runtime choice and the vector has to come from the
    /// same one the queries will use — see [`crate::embed`].
    ///
    /// Every failure is a [`StoreResult::Rejected`] naming a reason. Nothing here
    /// panics on the chunk's contents, and nothing silently drops it: a document
    /// that half-ingested has to say which half.
    pub async fn store_chunk(&self, chunk: MemoryChunk) -> StoreResult {
        let chunk_id = chunk.id.clone();
        let reject = |node_id: &str, reason: String| StoreResult::Rejected {
            node_id: node_id.to_string(),
            chunk_id: chunk_id.clone(),
            reason,
        };

        let Some(index) = self.index.as_ref() else {
            return reject("-", "memory subsystem is disabled".into());
        };
        if chunk.vector.is_empty() {
            return reject("-", "chunk arrived without an embedding".into());
        }
        if chunk.text.is_empty() {
            return reject("-", "chunk has no text".into());
        }

        let Some(placement) = index.place(chunk.vector.clone()).await else {
            // The index task is gone. Spawning a node anyway would create one that
            // no future search can ever find, so the chunk is refused instead.
            return reject("-", "memory index is not running".into());
        };

        // Try the elected node first. A placement can be stale in two ways, and they
        // have different recoveries: the node was pruned (drop it from the index), or
        // it filled up since it last disclosed (leave it indexed — it still holds
        // retrievable text, and its refusal carries a fresh disclosure that corrects
        // the count). Either way the chunk falls back to a new node exactly once.
        if let Placement::Existing {
            node_id,
            similarity,
            ..
        } = &placement
        {
            match self.hand_to(node_id, chunk.clone()).await {
                Some(result @ StoreResult::Stored { .. }) => {
                    self.registry.emit(ObservabilityEvent::ChunkStored {
                        node: node_id.clone(),
                        chunk_id: chunk_id.clone(),
                        doc: chunk.doc.clone(),
                        similarity: Some(*similarity),
                        spawned: false,
                    });
                    return result;
                }
                Some(StoreResult::Rejected { reason, .. }) => {
                    // A duplicate is the one refusal that must not be retried. Every
                    // other reason means "not here" and the chunk belongs somewhere
                    // else; this one means "already in the graph", and a fresh node
                    // would happily accept the copy — leaving one chunk id naming
                    // text in two places, which makes every citation to it ambiguous
                    // and returns it twice from every retrieval.
                    if reason == DUPLICATE_CHUNK_REASON {
                        return reject(node_id, reason);
                    }
                    // Deliberately not forgotten. `forget` would make every chunk it
                    // already holds unfindable, which turns a full node into lost
                    // text — a far worse outcome than one wasted round trip.
                    self.fallback_note(&chunk_id, node_id, &reason);
                }
                None => {
                    // Unreachable or silent. Leaving it indexed means placement
                    // re-elects a dead mailbox for every subsequent chunk.
                    index.forget(node_id);
                    self.fallback_note(&chunk_id, node_id, "node did not answer");
                }
            }
        }

        let related = match &placement {
            Placement::New { related } => related.clone(),
            // Reached only via the fallback above, where the elected node refused the
            // chunk. It is still the nearest thing to it that exists — it scored
            // above `placement_threshold`, it just had no room — so it is exactly the
            // right content neighbour for the node about to be spawned.
            Placement::Existing {
                node_id,
                similarity,
                ..
            } => vec![(node_id.clone(), *similarity)],
        };

        let node_id = self.new_memory_node();
        for (neighbor, sim) in &related {
            self.relate(&node_id, neighbor, *sim);
        }

        match self.hand_to(&node_id, chunk.clone()).await {
            Some(result @ StoreResult::Stored { .. }) => {
                self.registry.emit(ObservabilityEvent::ChunkStored {
                    node: node_id.clone(),
                    chunk_id: chunk_id.clone(),
                    doc: chunk.doc.clone(),
                    // A freshly spawned node has nothing to be similar to.
                    similarity: None,
                    spawned: true,
                });
                result
            }
            Some(rejected) => rejected,
            None => reject(&node_id, "newly spawned node did not answer".into()),
        }
    }

    /// Memory nodes worth asking about a query vector, best first.
    ///
    /// The first half of retrieval. Returns node ids and centroid similarities and
    /// no text — the text lives in the nodes, and [`Self::retrieve`] is what asks
    /// them for it.
    pub async fn nearest_memories(&self, vector: Vec<f32>, k: usize) -> Vec<(NodeId, f32)> {
        match self.index.as_ref() {
            Some(index) => index.search(vector, k).await,
            None => Vec::new(),
        }
    }

    /// Retrieve stored text for a query vector.
    ///
    /// Two hops, and they cannot be collapsed into one: the index narrows thousands
    /// of nodes to a handful, then each of those nodes scores its own chunks and
    /// replies. Results are ranked here, because ranking across nodes is the one
    /// thing no single node can do.
    pub async fn retrieve(
        &self,
        vector: Vec<f32>,
        nodes: usize,
        chunks_per_node: usize,
    ) -> Vec<RetrievedChunk> {
        let hits = self.nearest_memories(vector.clone(), nodes).await;
        if hits.is_empty() {
            return Vec::new();
        }
        let ids: Vec<NodeId> = hits.into_iter().map(|(id, _)| id).collect();
        let mut chunks = self
            .registry
            .retrieve_many(
                &ids,
                ChunkQuery {
                    vector,
                    k: chunks_per_node,
                },
                self.cfg.memory.retrieve_timeout,
            )
            .await;
        chunks.sort_by(|a, b| {
            b.similarity
                .partial_cmp(&a.similarity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        chunks
    }

    pub async fn memory_stats(&self) -> MemoryStats {
        match self.index.as_ref() {
            Some(index) => index.stats().await,
            None => MemoryStats::default(),
        }
    }

    // There is deliberately no `forget_memory` on this facade. A pruned memory node
    // removes itself from the index by disclosing an empty centroid on its way out
    // (`CognitiveNode::depart`), which `memory::apply_disclosure` reads as a removal.
    // Offering a second, external way to evict an entry would mean the index could be
    // told a node is gone while that node is still running and still disclosing —
    // and the disclosure would silently put it back. The one caller that genuinely
    // needs to force an eviction is `store_chunk`, when a node did not answer at all,
    // and it holds the `MemoryIndex` directly.

    /// Ask one node to take a chunk and wait for its answer.
    ///
    /// `None` distinguishes "unreachable or silent" from a `Rejected` the node
    /// actually issued, because the two have different recoveries.
    async fn hand_to(&self, node_id: &str, chunk: MemoryChunk) -> Option<StoreResult> {
        let (tx, rx) = oneshot::channel();
        if !self.registry.send(
            node_id,
            Message::StoreChunk {
                chunk: Box::new(chunk),
                reply: Some(tx),
            },
        ) {
            return None;
        }
        match tokio::time::timeout(STORE_TIMEOUT, rx).await {
            Ok(Ok(result)) => Some(result),
            Ok(Err(_)) | Err(_) => None,
        }
    }

    fn new_memory_node(&self) -> NodeId {
        loop {
            let n = self.mem_seq.fetch_add(1, Ordering::Relaxed);
            let id = format!("mem-{n}");
            if self.ensure_memory_node(&id) {
                return id;
            }
            // Taken — by a concurrent ingest, or by a caller that named a node
            // `mem-3` by hand. Either way the next id is fine.
        }
    }

    /// Propose a content edge between two memory nodes, symmetrically.
    ///
    /// Each side decides for itself whether to accept: both enforce their own
    /// `max_related_per_node`, so a popular node cannot be linked past its budget by
    /// the arrival of many similar chunks.
    fn relate(&self, a: &str, b: &str, similarity: f32) {
        let ok_a = self.registry.send(
            a,
            Message::Event(Event::RelatedChunkDetected {
                neighbor: b.to_string(),
                similarity,
            }),
        );
        let ok_b = self.registry.send(
            b,
            Message::Event(Event::RelatedChunkDetected {
                neighbor: a.to_string(),
                similarity,
            }),
        );
        if ok_a || ok_b {
            self.registry.emit(ObservabilityEvent::EdgeAdded {
                from: a.to_string(),
                to: b.to_string(),
                kind: EdgeType::Related,
                // Derived by the system rather than asserted by ingest data. The
                // dashboard draws these differently for that reason.
                implicit: true,
                similarity: Some(similarity),
            });
        }
    }

    /// Record on the stream that a placement had to be redone.
    ///
    /// Emitted rather than swallowed. A run in which this fires constantly means the
    /// index and the graph have drifted apart — usually `max_chunks_per_node` being
    /// hit far more often than the disclosed counts suggest — and that is a tuning
    /// problem that is invisible if the fallback is silent.
    fn fallback_note(&self, chunk_id: &str, node_id: &str, reason: &str) {
        self.registry.emit(ObservabilityEvent::PlacementRedone {
            chunk_id: chunk_id.to_string(),
            elected: node_id.to_string(),
            reason: reason.to_string(),
        });
    }
}

pub struct Engine {
    pub graph: Arc<Graph>,
    pub registry: Arc<GraphRegistry>,
    pub cfg: Arc<EngineConfig>,
    agents: AgentHandle,
    embedder: Arc<dyn TextEmbedder>,
    observer: broadcast::Sender<ObservabilityEvent>,
    tasks: Vec<JoinHandle<()>>,
}

impl Engine {
    /// Start with the no-model defaults for the parts that are not fraud scoring.
    ///
    /// The scorer is always explicit, because it is what the measurement is *of*.
    /// The reasoner and embedder default to their in-process implementations so that
    /// `scg-eval` and the existing tests — neither of which reads a document — do not
    /// have to name a backend they will never call.
    pub fn start(cfg: EngineConfig, scorer: Arc<dyn Scorer>) -> Engine {
        Engine::start_with(
            cfg,
            scorer,
            Arc::new(ExtractiveReasoner::new()),
            Arc::new(HashingEmbedder::new()),
        )
    }

    pub fn start_with(
        cfg: EngineConfig,
        scorer: Arc<dyn Scorer>,
        reasoner: Arc<dyn Reasoner>,
        embedder: Arc<dyn TextEmbedder>,
    ) -> Engine {
        let cfg = Arc::new(cfg);
        let (observer, _) = broadcast::channel(OBSERVER_CAPACITY);
        let registry = Arc::new(GraphRegistry::new(observer.clone()));
        let (embed_tx, embed_rx) = mpsc::unbounded_channel();

        let mut tasks = vec![
            spawn_metabolism(registry.clone(), cfg.clone()),
            spawn_reorganizer(registry.clone(), embed_rx, cfg.clone()),
        ];

        // When memory is off, no index task exists and the disclosure channel's
        // receiver is dropped immediately. Nodes' sends then fail, which
        // `disclose_memory` already treats as "not findable" rather than an error —
        // so "disabled" means the subsystem is absent, not merely bypassed.
        let (index, disclosures) = if cfg.memory.enabled {
            let (index, disclosures, task) = spawn_memory_index(Arc::new(cfg.memory.clone()));
            tasks.push(task);
            (Some(index), disclosures)
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            drop(rx);
            (None, tx)
        };

        let graph = Arc::new(Graph {
            registry: registry.clone(),
            cfg: cfg.clone(),
            scorer,
            embeddings: embed_tx,
            disclosures,
            index: index.clone(),
            mem_seq: AtomicU64::new(0),
        });

        // The supervisor is handed the index, not the graph. An agent can therefore
        // find and read memory nodes and cannot file anything, spawn anything, or
        // deliver a hard signal — the write surface is not in anything it holds.
        let agents = spawn_agents(
            cfg.clone(),
            registry.clone(),
            index,
            reasoner,
            embedder.clone(),
        );

        Engine {
            graph,
            registry,
            cfg,
            agents,
            embedder,
            observer,
            tasks,
        }
    }

    /// The bounded reasoning loop. See [`crate::agent`].
    pub fn agents(&self) -> &AgentHandle {
        &self.agents
    }

    /// The embedder this engine was started with.
    ///
    /// Exposed so an ingestion path takes its embedder *from* the engine rather than
    /// constructing its own. A corpus embedded by one implementation and queried by
    /// another is not a corpus, and the failure is silent: `cosine_similarity`
    /// returns 0.0 on a width mismatch, which reads as an empty index.
    pub fn embedder(&self) -> Arc<dyn TextEmbedder> {
        self.embedder.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ObservabilityEvent> {
        self.observer.subscribe()
    }

    pub fn observer(&self) -> broadcast::Sender<ObservabilityEvent> {
        self.observer.clone()
    }

    /// Stop the background sweeps and ask every node to exit, without consuming
    /// the engine.
    ///
    /// Exists for the server's `reset` scenario, where the engine sits behind an
    /// `Arc` shared with in-flight HTTP handlers and therefore cannot be moved out.
    /// `JoinHandle::abort` needs only `&self`, so nothing here requires ownership —
    /// [`Engine::shutdown`] is the owning convenience wrapper, not a different
    /// operation.
    ///
    /// Idempotent: aborting an already-finished task, closing a closed semaphore, and
    /// broadcasting to an empty registry are all no-ops.
    pub async fn stop(&self) {
        // Agents first, and before the nodes. A running agent holds no node state,
        // but it does hold `Inspect` and `Retrieve` replies outstanding against nodes
        // that are about to exit; stopping admission first means the shutdown does
        // not race a tree of children that is still growing.
        self.agents.shutdown();
        for t in &self.tasks {
            t.abort();
        }
        self.registry.shutdown_all().await;
    }

    /// Stop the background sweeps and ask every node to exit.
    pub async fn shutdown(self) {
        self.stop().await;
    }
}
