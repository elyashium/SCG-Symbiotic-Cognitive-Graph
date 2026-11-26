//! # scg-core
//!
//! An in-memory actor graph where every entity is a live task rather than a row,
//! and reasoning happens locally on each node's own neighbourhood.
//!
//! This crate has no I/O, no network, and no model loading — which is not
//! tidiness for its own sake. It means the whole concurrency model can be tested
//! in milliseconds, so the plumbing is provably correct before a model is
//! anywhere near the loop. `cargo test -p scg-core` is the fast feedback loop
//! everything else is built on top of.
//!
//! ## The one rule
//!
//! No node ever reads or mutates another node's state. All cross-node
//! interaction goes through `Message` and the mailbox directory in
//! [`registry::GraphRegistry`]. `CognitiveNode` is not publicly constructible,
//! and its fields are private to its own module, so there is no API through which
//! that rule can be broken by accident.
//!
//! ## What that buys, and what it costs
//!
//! It buys the thesis: detection triggered by topology change, computed where the
//! data already is, with no orchestrator polling the graph on a schedule.
//!
//! It costs global views. A `User` cannot see how many other users share its
//! device — only the `Device` can. The signal therefore has to be computed at the
//! device and *disclosed* in the message it pushes to its users. That is a real
//! constraint that shapes the detection strategy rather than an inconvenience
//! worked around; see [`types::NeighborDisclosure`].
//!
//! ## Documents, and the agents that read them
//!
//! The same rule covers the parts that are not fraud detection. Ingested text lives
//! in [`EntityType::Memory`] nodes that score their own chunks against a query and
//! return the best few — so the corpus is never copied into a central index, and
//! [`memory::MemoryIndex`] holds only centroids and node ids. [`agent`] is a bounded
//! reasoning loop that reads the graph through `Inspect` and `Retrieve` and writes
//! nothing back; its mailboxes are deliberately kept out of
//! [`registry::GraphRegistry`] so that a node cannot spawn or address one.

pub mod agent;
pub mod audit;
pub mod config;
pub mod embed;
pub mod epistemic;
pub mod event;
pub mod graph;
pub mod knowledge;
pub mod memory;
pub mod metabolism;
pub mod node;
pub mod reason;
pub mod registry;
pub mod scorer;
pub mod types;

pub use agent::{
    AgentHandle, AgentId, AgentOutcome, AgentReport, AgentRequest, AgentStats, Bound, LiveAgent,
};
pub use audit::{AuditEntry, GateRecord, InferenceRecord};
pub use config::{AgentConfig, EngineConfig, EpistemicConfig, MemoryConfig, MetabolismConfig};
pub use embed::{Embedding, HashingEmbedder, TextEmbedder, DEFAULT_EMBED_DIM};
pub use epistemic::{BruteForceIndex, VectorIndex};
pub use event::{Event, Message, ObservabilityEvent};
pub use graph::{Engine, Graph};
pub use knowledge::{
    extract_action_candidates, ActionCandidate, ActionExecutor, ActionProposal, ActionReceipt,
    ActionStatus, FactEvidence, KnowledgeError, KnowledgeFact, KnowledgeFactCandidate,
    KnowledgeFactInput, KnowledgeLedger, SimulationActionExecutor,
};
pub use memory::{MemoryIndex, MemoryStats, Placement};
pub use reason::{
    AlwaysReviewReasoner, ContextFragment, ExtractiveReasoner, Reasoner, ReasoningFormat,
    ReasoningOutcome, ReasoningTask, MAX_FRAGMENTS,
};
pub use registry::{GraphRegistry, QuiesceResult, RegistryStats};
pub use scorer::{
    aggregates_users, bound_uncorroborated, fan_in_suspicion, is_corroborated, local_pressure,
    normalize_outcome, AlwaysReviewScorer, Bounded, RuleScorer, Scorer, CORROBORATION_HORIZON,
    UNCORROBORATED_CEILING,
};
pub use types::{
    clamp01, clip_chars, cosine_similarity, structural_embedding, ChunkQuery, Edge, EdgeType,
    EntityType, FanIn, HardSignalKind, InferenceOutcome, MemoryChunk, MemoryDisclosure,
    NeighborDisclosure, NeighborRef, NodeId, NodeSnapshot, PendingEmbedding, RetrievedChunk,
    ScoringContext, StoreResult, StoredChunk, DUPLICATE_CHUNK_REASON, EMBED_DIM, MAX_CHUNK_CHARS,
};

#[cfg(test)]
mod tests;
