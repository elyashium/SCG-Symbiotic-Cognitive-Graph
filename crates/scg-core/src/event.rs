//! The message protocol. This is the *only* way anything affects a node.
//!
//! `Event` is fully serializable so it can be stored verbatim as the `trigger`
//! field of an audit entry and shipped to the frontend. Non-serializable
//! control messages (the ask-pattern reply channel, shutdown) live in
//! `Message` instead, which keeps `Event` clean.

use crate::audit::AuditEntry;
use crate::types::{EntityType, HardSignalKind, InferenceOutcome, NeighborDisclosure, NodeId};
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
    /// Only callers *outside* the graph (eval harness, HTTP handlers) may use
    /// this. A node asking another node would deadlock the moment two nodes ask
    /// each other, because each actor processes one message at a time and would
    /// be blocked awaiting the other's reply. Node-to-node traffic is
    /// fire-and-forget, always.
    Inspect {
        include_audit: bool,
        reply: oneshot::Sender<NodeSnapshotBox>,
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
    Notice {
        message: String,
    },
}
