//! The message protocol. This is the *only* way anything affects a node.
//!
//! `Event` is fully serializable so it can be stored verbatim as the `trigger`
//! field of an audit entry and shipped to the frontend. Non-serializable
//! control messages (the ask-pattern reply channel, shutdown) live in
//! `Message` instead, which keeps `Event` clean.

use crate::audit::AuditEntry;
use crate::types::{
    ChunkQuery, EntityType, HardSignalKind, InferenceOutcome, MemoryChunk, NeighborDisclosure,
    NodeId, RetrievedChunk, StoreResult,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum Event {
    /// A peer is now connected to this node. Both endpoints receive their own
    /// copy; there is no shared edge object.
    EdgeAdded {
        peer: NodeId,
        peer_type: EntityType,
        kind: crate::types::EdgeType,
        weight: f32,
    },
    EdgeRemoved {
        peer: NodeId,
    },
    /// A neighbour's belief moved.
    ///
    /// `depth` bounds cascade length. Without it, two mutually-suspicious nodes
    /// ping-pong belief updates forever: each one's change is above the
    /// propagation epsilon, so each one re-notifies the other. The epsilon
    /// alone converges only if the blend is strictly contracting, and hard
    /// signals are not, so the depth counter is the actual guarantee.
    NeighborConfidenceChanged {
        neighbor: NodeId,
        new_confidence: f32,
        depth: u8,
        /// Decay updates keep neighbour caches current but are not new evidence
        /// and must not reopen expensive scoring at every node they reach.
        score_eligible: bool,
        disclosed: NeighborDisclosure,
    },
    /// Externally-supplied evidence: a chargeback, an analyst report.
    HardSignal {
        kind: HardSignalKind,
        magnitude: f32,
    },
    /// The epistemic reorganizer found a structurally similar, unconnected node.
    ImplicitEdgeDetected {
        neighbor: NodeId,
        neighbor_type: EntityType,
        similarity: f32,
    },
    /// A chunk was written into this node's memory.
    ///
    /// Carries the chunk's identity and size but deliberately **not** its text.
    /// Every `Event` is cloned into `AuditEntry::trigger` and kept for the whole
    /// retention window, so putting a few kilobytes of document in here would
    /// multiply the corpus by the audit depth and store it in the one place nobody
    /// would think to look for it. The text lives in exactly one place: the node
    /// that owns the chunk.
    ChunkStored {
        chunk_id: String,
        doc: String,
        ordinal: usize,
        chars: usize,
    },
    /// The memory index found a memory node with similar *content*.
    ///
    /// Distinct from `ImplicitEdgeDetected` because the two are proposed by
    /// different mechanisms comparing different things — behaviour versus content —
    /// and an audit entry that named the wrong one would be unfalsifiable rather
    /// than merely imprecise. See [`crate::types::EdgeType::Related`].
    RelatedChunkDetected {
        neighbor: NodeId,
        similarity: f32,
    },
    /// Metabolic sweep: decay stale belief, prune if the node has become inert.
    MetabolicTick,
}

impl Event {
    /// Short label used for the audit `trigger` string and the gate record.
    pub fn label(&self) -> String {
        match self {
            Event::EdgeAdded { peer, kind, .. } => format!("EdgeAdded({kind} <- {peer})"),
            Event::EdgeRemoved { peer } => format!("EdgeRemoved({peer})"),
            Event::NeighborConfidenceChanged {
                neighbor,
                new_confidence,
                depth,
                ..
            } => format!("NeighborConfidenceChanged({neighbor}={new_confidence:.2} d{depth})"),
            Event::HardSignal { kind, magnitude } => {
                format!("HardSignal({}={magnitude:.2})", kind.as_str())
            }
            Event::ImplicitEdgeDetected {
                neighbor,
                similarity,
                ..
            } => format!("ImplicitEdgeDetected({neighbor} sim={similarity:.3})"),
            Event::ChunkStored {
                chunk_id, chars, ..
            } => format!("ChunkStored({chunk_id}, {chars} chars)"),
            Event::RelatedChunkDetected {
                neighbor,
                similarity,
            } => format!("RelatedChunkDetected({neighbor} sim={similarity:.3})"),
            Event::MetabolicTick => "MetabolicTick".to_string(),
        }
    }
}

/// What actually travels down a mailbox.
pub enum Message {
    Event(Event),
    /// Ask pattern. The node builds the snapshot itself and replies; the caller
    /// never touches node memory.
    ///
    /// Only callers *outside* the graph (eval harness, HTTP handlers, the agent
    /// supervisor) may use this. A node asking another node would deadlock the
    /// moment two nodes ask each other, because each actor processes one message at
    /// a time and would be blocked awaiting the other's reply. Node-to-node traffic
    /// is fire-and-forget, always.
    ///
    /// Agents can use it because an agent is not a node — it holds no graph state,
    /// nothing propagates from it, and no node can create one. See
    /// [`crate::agent`]: agent mailboxes live in the supervisor rather than in
    /// [`crate::registry::GraphRegistry`], specifically so that a node holding an
    /// `Arc<GraphRegistry>` has no way to reach an agent and therefore no way to
    /// launder a cross-node read through one.
    Inspect {
        include_audit: bool,
        reply: oneshot::Sender<NodeSnapshotBox>,
    },
    /// Hand a chunk to the node that will own it.
    ///
    /// A `Message` rather than an `Event` because of the payload: chunk text would
    /// otherwise be cloned into an audit entry on arrival and kept for the retention
    /// window. The node emits a lightweight [`Event::ChunkStored`] for the trail and
    /// keeps the text to itself.
    ///
    /// `reply` is optional so a caller that only wants the write can skip the
    /// round-trip. A caller that wants to know *where* the chunk landed — which is
    /// the interesting part of placement — asks for the [`StoreResult`].
    StoreChunk {
        chunk: Box<MemoryChunk>,
        reply: Option<oneshot::Sender<StoreResult>>,
    },
    /// Ask a memory node which of its own chunks match a query.
    ///
    /// The node does the comparison. Nothing outside it holds a copy of the text, so
    /// there is no central retriever and no second store to keep in sync — which is
    /// the whole of "the compute is where the memory is" for the document half of
    /// the system.
    ///
    /// Same caller restriction as `Inspect`, and the reply is narrower still: stored
    /// text and provenance, never belief or audit. See
    /// [`crate::types::RetrievedChunk`].
    Retrieve {
        query: Box<ChunkQuery>,
        reply: oneshot::Sender<Vec<RetrievedChunk>>,
    },
    Shutdown,
}

pub type NodeSnapshotBox = Box<crate::types::NodeSnapshot>;

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Message::Event(e) => write!(f, "Message::Event({})", e.label()),
            Message::Inspect { include_audit, .. } => {
                write!(f, "Message::Inspect(audit={include_audit})")
            }
            Message::StoreChunk { chunk, reply } => write!(
                f,
                "Message::StoreChunk({}, {} chars, reply={})",
                chunk.id,
                chunk.chars(),
                reply.is_some()
            ),
            Message::Retrieve { query, .. } => {
                write!(
                    f,
                    "Message::Retrieve(k={}, dim={})",
                    query.k,
                    query.vector.len()
                )
            }
            Message::Shutdown => write!(f, "Message::Shutdown"),
        }
    }
}

/// Everything the frontend and the metrics endpoint see.
///
/// Per the plan: this is fed from the audit log the engine already trusts,
/// rather than a second parallel event system that could drift out of sync with
/// what actually happened.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ObservabilityEvent {
    NodeSpawned {
        id: NodeId,
        entity_type: EntityType,
    },
    EdgeAdded {
        from: NodeId,
        to: NodeId,
        kind: crate::types::EdgeType,
        implicit: bool,
        similarity: Option<f32>,
    },
    EdgeRemoved {
        from: NodeId,
        to: NodeId,
    },
    ConfidenceChanged {
        id: NodeId,
        before: f32,
        after: f32,
        cause: String,
    },
    DiagnosisStarted {
        id: NodeId,
        local_pressure: f32,
    },
    DiagnosisCompleted {
        id: NodeId,
        outcome: InferenceOutcome,
        latency_ms: u64,
    },
    /// Surfaced separately from `DiagnosisCompleted` so the dashboard can put a
    /// visible marker on the graph when the system degrades instead of scoring.
    NeedsHumanReview {
        id: NodeId,
        reason: String,
    },
    NodePruned {
        id: NodeId,
        reason: String,
    },
    AuditAppended {
        node: NodeId,
        entry: Box<AuditEntry>,
    },
    /// A chunk landed. `spawned` distinguishes the two placement outcomes: a new
    /// memory node because nothing stored was near enough, or an existing one
    /// because something was.
    ChunkStored {
        node: NodeId,
        chunk_id: String,
        doc: String,
        similarity: Option<f32>,
        spawned: bool,
    },
    /// The index elected a node that then refused the chunk or did not answer, so
    /// placement was redone against a fresh node.
    ///
    /// Emitted rather than absorbed. One of these is an ordinary race with a live
    /// graph; a run full of them means the index's chunk counts and the nodes' real
    /// ones have drifted apart, and clustering is quietly degrading toward one node
    /// per chunk. That is a tuning problem, and it is invisible if the retry is
    /// silent.
    PlacementRedone {
        chunk_id: String,
        elected: NodeId,
        reason: String,
    },
    AgentSpawned {
        id: String,
        parent: Option<String>,
        depth: u8,
        goal: String,
    },
    /// One agent finished. `outcome` is the discriminant, not the answer — an
    /// answer is a document, and this channel is a firehose the dashboard tails.
    AgentFinished {
        id: String,
        outcome: String,
        elapsed_ms: u64,
        inference_calls: u32,
    },
    Notice {
        message: String,
    },
}
