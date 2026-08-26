//! The append-only per-node audit log.
//!
//! This is the explainability deliverable. Every confidence transition writes
//! one entry recording: what triggered it, what neighbourhood context was
//! consulted, whether the cheap local gate opened, what the scorer returned,
//! and the confidence either side of the change.
//!
//! Deliberately *not* Merkle-hashed. Tamper-evidence is a real phase-2 upgrade
//! and slots on top of this struct without changing it, but it costs write
//! amplification on every append and buys nothing for the current
//! explainability requirement.

use crate::event::Event;
use crate::types::{InferenceOutcome, NeighborRef, NodeId, ScoringContext};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Record of the cheap local heuristic that decides whether to spend a
/// scoring call at all.
///
/// Logged even when it *doesn't* open, because "why didn't you look at this
/// node" is as much an audit question as "why did you flag it".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateRecord {
    pub local_pressure: f32,
    pub threshold: f32,
    pub opened: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceRecord {
    pub backend: String,
    pub latency_ms: u64,
    pub outcome: InferenceOutcome,
    /// The exact input the scorer saw. Storing this rather than the rendered
    /// prompt keeps the entry small while still making the decision
    /// reproducible — re-run any backend against this context and you should
    /// get the same class of answer.
    pub context: Box<ScoringContext>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub node: NodeId,
    pub timestamp: DateTime<Utc>,
    pub trigger: Event,
    /// Which edges were consulted, with the belief each neighbour had disclosed.
    pub neighbor_context: Vec<NeighborRef>,
    pub gate: GateRecord,
    pub inference: Option<InferenceRecord>,
    pub confidence_before: f32,
    pub confidence_after: f32,
    pub note: Option<String>,
}

impl AuditEntry {
    /// One-line rendering used by the CLI and the frontend list view.
    pub fn summary(&self) -> String {
        let delta = self.confidence_after - self.confidence_before;
        let outcome = match &self.inference {
            Some(rec) => match &rec.outcome {
                InferenceOutcome::Scored { fraud_score, .. } => {
                    format!("scored {fraud_score:.2} in {}ms", rec.latency_ms)
                }
                InferenceOutcome::NeedsHumanReview { reason } => {
                    format!("NEEDS REVIEW: {reason}")
                }
            },
            None => {
                if self.gate.opened {
                    "no scorer response".to_string()
                } else {
                    format!("gate closed ({:.2})", self.gate.local_pressure)
                }
            }
        };
        format!(
            "#{:<4} {} {:.3} -> {:.3} ({:+.3})  [{}]  {}",
            self.seq,
            self.trigger.label(),
            self.confidence_before,
            self.confidence_after,
            delta,
            outcome,
            self.note.as_deref().unwrap_or("")
        )
    }
}
