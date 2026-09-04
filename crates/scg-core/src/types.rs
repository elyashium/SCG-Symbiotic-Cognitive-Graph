//! Domain types shared by every crate in the workspace.
//!
//! Nothing in this module has behaviour that touches another node's state.
//! `Edge` and `NeighborDisclosure` carry *copies* of facts that arrived in an
//! event — they are never live views into a peer.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type NodeId = String;

/// The entity schema. The fintech variants are the only domain-specific types in
/// `scg-core`; swapping them for `Patient/Claim/Provider/Diagnosis` is the whole of
/// what a domain change costs (see README "beyond fintech").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EntityType {
    User,
    Device,
    Ip,
    Card,
    Transaction,
    /// One chunk of an ingested document, held by the node that owns it.
    ///
    /// Not a fraud entity, and it never carries belief — which is the point. It is
    /// here because the alternative was a second store beside the graph, and then
    /// "the compute is where the memory is" would have been true of the fraud half
    /// of the system and false of the document half. A memory node is a mailbox with
    /// text in it, reachable and inspectable by exactly the same rules as every
    /// other node.
    ///
    /// Consequences, both deliberate:
    ///
    /// - It is excluded from the structural epistemic reorganizer. See
    ///   [`structural_embedding`] — that fingerprint is behavioural, and every memory
    ///   node with the same edge shape is behaviourally identical, so they would all
    ///   score ~1.0 against each other and fill their implicit-edge slots with links
    ///   that mean nothing. Similarity between *chunks* is content similarity, and it
    ///   lives in the separate index in `memory.rs`.
    /// - It has no `aggregating_edge`, so fan-in never reads as collusion on it.
    Memory,
}

impl EntityType {
    pub fn as_str(self) -> &'static str {
        match self {
            EntityType::User => "User",
            EntityType::Device => "Device",
            EntityType::Ip => "Ip",
            EntityType::Card => "Card",
            EntityType::Transaction => "Transaction",
            EntityType::Memory => "Memory",
        }
    }

    pub const ALL: [EntityType; 6] = [
        EntityType::User,
        EntityType::Device,
        EntityType::Ip,
        EntityType::Card,
        EntityType::Transaction,
        EntityType::Memory,
    ];

    fn index(self) -> usize {
        match self {
            EntityType::User => 0,
            EntityType::Device => 1,
            EntityType::Ip => 2,
            EntityType::Card => 3,
            EntityType::Transaction => 4,
            EntityType::Memory => 5,
        }
    }

    /// True for entity types that participate in fraud scoring.
    ///
    /// The gate, contagion, and metabolism all apply to these. `Memory` does not
    /// participate: a document chunk has no belief to move, and a chunk that
    /// acquired one would propagate it to every entity that cited it.
    pub fn is_scored(self) -> bool {
        !matches!(self, EntityType::Memory)
    }

    /// The edge kind by which this entity aggregates users, if it does.
    ///
    /// A `Device` accumulates users via `UsedDevice`, so its own `fan_in.users`
    /// is a collusion count. A `User` accumulates devices, so *its* `fan_in.users`
    /// is meaningless (always zero) and must not be read as a fan-in signal.
    pub fn aggregating_edge(self) -> Option<EdgeType> {
        match self {
            EntityType::Device => Some(EdgeType::UsedDevice),
            EntityType::Card => Some(EdgeType::UsedCard),
            EntityType::Ip => Some(EdgeType::UsedIp),
            EntityType::User | EntityType::Transaction | EntityType::Memory => None,
        }
    }
}

impl std::fmt::Display for EntityType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EdgeType {
    /// user <-> device
    UsedDevice,
    /// user <-> ip
    UsedIp,
    /// user <-> card
    UsedCard,
    /// user <-> transaction
    Initiated,
    /// transaction <-> device/ip/card
    Involved,
    /// Proposed by the epistemic reorganizer, not present in the source data.
    Implicit,
    /// memory <-> memory, by content similarity. Proposed by the memory index.
    ///
    /// Deliberately *not* `Implicit`, even though both are edges the source data did
    /// not contain, because `Implicit` is load-bearing elsewhere: `ScoringContext`
    /// collects implicit edges into `implicit_links`, `local_pressure` adds 0.12 per
    /// link, and `RuleScorer` rule 6 reads them again. Filing content-similarity
    /// links under that name would make a document chunk's neighbours push fraud
    /// pressure onto it, and would make the audit trail name the wrong mechanism as
    /// the proposer.
    Related,
}

impl EdgeType {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeType::UsedDevice => "UsedDevice",
            EdgeType::UsedIp => "UsedIp",
            EdgeType::UsedCard => "UsedCard",
            EdgeType::Initiated => "Initiated",
            EdgeType::Involved => "Involved",
            EdgeType::Implicit => "Implicit",
            EdgeType::Related => "Related",
        }
    }

    pub const ALL: [EdgeType; 7] = [
        EdgeType::UsedDevice,
        EdgeType::UsedIp,
        EdgeType::UsedCard,
        EdgeType::Initiated,
        EdgeType::Involved,
        EdgeType::Implicit,
        EdgeType::Related,
    ];

    fn index(self) -> usize {
        match self {
            EdgeType::UsedDevice => 0,
            EdgeType::UsedIp => 1,
            EdgeType::UsedCard => 2,
            EdgeType::Initiated => 3,
            EdgeType::Involved => 4,
            EdgeType::Implicit => 5,
            EdgeType::Related => 6,
        }
    }

    /// True for edges that represent shared infrastructure — the edge class
    /// that makes collusion visible at all. Used only for feature extraction.
    pub fn is_shared_infra(self) -> bool {
        matches!(
            self,
            EdgeType::UsedDevice | EdgeType::UsedIp | EdgeType::UsedCard
        )
    }

    /// How much an edge of this kind counts toward local pressure.
    ///
    /// A shared card is near-conclusive: cards are not lent out casually. A
    /// shared device is close behind. A shared IP is nearly worthless on its own
    /// — every café, office, and carrier NAT produces thousands of them — and
    /// weighting it as if it were evidence is the single most common way a
    /// graph-based detector manufactures false positives.
    pub fn default_weight(self) -> f32 {
        match self {
            EdgeType::UsedCard => 1.00,
            EdgeType::UsedDevice => 0.90,
            EdgeType::UsedIp => 0.35,
            EdgeType::Initiated => 0.60,
            EdgeType::Involved => 0.50,
            EdgeType::Implicit => 0.35,
            // Zero, by construction rather than by coincidence. `contagion` computes
            // `belief * weight`, and a memory node's belief is always 0.0 — but
            // relying on that would make this term correct only for as long as that
            // stays true. A content-similarity link between two document chunks is
            // not evidence about anybody, so it contributes nothing even if a chunk
            // somehow acquired belief.
            EdgeType::Related => 0.00,
        }
    }
}

impl std::fmt::Display for EdgeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub target: NodeId,
    pub target_type: EntityType,
    pub kind: EdgeType,
    /// How much this edge should count when the local gate sums pressure.
    /// A shared card weighs more than a shared IP because cafés exist.
    pub weight: f32,
    /// Present only for `EdgeType::Implicit`.
    pub similarity: Option<f32>,
}

impl Edge {
    pub fn explicit(target: NodeId, target_type: EntityType, kind: EdgeType, weight: f32) -> Self {
        Edge {
            target,
            target_type,
            kind,
            weight,
            similarity: None,
        }
    }

    pub fn implicit(target: NodeId, target_type: EntityType, similarity: f32) -> Self {
        Edge {
            target,
            target_type,
            kind: EdgeType::Implicit,
            // An implicit edge is a hypothesis, so it carries less weight than
            // an observed one even at high similarity.
            weight: 0.35 * similarity,
            similarity: Some(similarity),
        }
    }

    /// A content-similarity link between two memory nodes.
    ///
    /// Carries its similarity so retrieval can rank an expansion hop, and weight
    /// 0.0 so it can never carry fraud pressure. See [`EdgeType::Related`].
    pub fn related(target: NodeId, similarity: f32) -> Self {
        Edge {
            target,
            target_type: EntityType::Memory,
            kind: EdgeType::Related,
            weight: 0.0,
            similarity: Some(similarity),
        }
    }

    pub fn is_implicit(&self) -> bool {
        self.kind == EdgeType::Implicit
    }

    pub fn is_related(&self) -> bool {
        self.kind == EdgeType::Related
    }
}

/// A hard, externally-supplied signal. This is the only way belief enters the
/// graph from outside; everything else is derived locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HardSignalKind {
    /// A chargeback landed on a transaction. The canonical topology-change
    /// trigger this whole architecture is built to react to.
    Chargeback,
    /// A human analyst reported the entity.
    ManualReport,
}

impl HardSignalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HardSignalKind::Chargeback => "Chargeback",
            HardSignalKind::ManualReport => "ManualReport",
        }
    }
}

/// What a node volunteers about itself when it tells neighbours its belief
/// changed.
///
/// This exists because of the locality constraint, and it is worth
/// understanding rather than skimming: a `User` node physically cannot see how
/// many *other* users share its device — only the `Device` node knows that.
/// Rather than break the constraint with a cross-node read, the device
/// *discloses* a summary of itself in the message it pushes out. Push, never
/// pull. The receiving node stores it as a cached fact with a known age, not as
/// live truth.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NeighborDisclosure {
    pub entity_type: EntityType,
    /// Distinct `User` edges the discloser holds. For a device/card/IP this is
    /// the collusion fan-in.
    pub fan_in_users: usize,
    pub hard_signals: usize,
    /// Hops to the nearest hard signal the discloser knows about: `Some(0)` if it
    /// holds one itself, otherwise one more than the smallest hop count any of
    /// *its* neighbours disclosed. `None` means no hard evidence is reachable as
    /// far as it knows.
    ///
    /// This exists to answer a question a node cannot otherwise ask. Belief is
    /// just a number, so a node receiving `0.8` from a neighbour has no way to
    /// tell whether that traces back to a chargeback or to nothing more than
    /// shared infrastructure. Without provenance, structural coincidence and real
    /// evidence are indistinguishable one hop out, and circumstantial suspicion
    /// compounds across hops into a confident accusation — see
    /// `scorer::UNCORROBORATED_CEILING`.
    ///
    /// Note the asymmetry that makes it safe: `Some(0)` can only originate at a
    /// node actually holding a hard signal. No amount of propagation between
    /// clean nodes can manufacture one, so a graph with no hard evidence keeps
    /// this `None` everywhere. It settles to true hop distance the same way a
    /// distance-vector table does.
    pub hard_evidence_hops: Option<u8>,
}

/// Top-k neighbour summary handed to the scorer and recorded in the audit log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeighborRef {
    pub id: NodeId,
    pub entity_type: EntityType,
    pub belief: f32,
    pub via: EdgeType,
    /// Fan-in the neighbour disclosed, if it has ever disclosed one.
    pub fan_in_users: Option<usize>,
}

/// Distinct-neighbour counts by entity type, computed from the node's own edge
/// list only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanIn {
    pub users: usize,
    pub devices: usize,
    pub ips: usize,
    pub cards: usize,
    pub transactions: usize,
}

/// The complete input to a scoring decision.
///
/// Both the rule engine and the LLM backend receive exactly this struct, which
/// is what makes the section-7 benchmark an apples-to-apples comparison rather
/// than two bespoke pipelines. It is also small enough to store verbatim in the
/// audit log, so every decision is reproducible from its record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoringContext {
    pub node_id: NodeId,
    pub entity_type: EntityType,
    pub current_confidence: f32,
    /// Human-readable label of the event that opened the gate.
    pub trigger: String,
    pub degree: usize,
    pub edge_histogram: BTreeMap<String, usize>,
    pub fan_in: FanIn,
    pub suspicious_neighbors: Vec<NeighborRef>,
    pub hard_signals: Vec<String>,
    /// Distance to the nearest hard signal reachable from here, as far as this
    /// node knows. `Some(0)` means the node holds one itself. See
    /// [`NeighborDisclosure::hard_evidence_hops`].
    pub hard_evidence_hops: Option<u8>,
    pub implicit_links: Vec<NeighborRef>,
    /// The cheap local heuristic that decided this was worth thinking about.
    pub local_pressure: f32,
    pub age_secs: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum InferenceOutcome {
    Scored {
        fraud_score: f32,
        rationale: String,
        #[serde(default)]
        signals: Vec<String>,
    },
    /// The terminal state for anything unparseable, non-finite, timed out, or
    /// otherwise not trustworthy. Never a panic, never a silent 0.0.
    NeedsHumanReview {
        reason: String,
    },
}

impl InferenceOutcome {
    pub fn review(reason: impl Into<String>) -> Self {
        InferenceOutcome::NeedsHumanReview {
            reason: reason.into(),
        }
    }

    pub fn score(&self) -> Option<f32> {
        match self {
            InferenceOutcome::Scored { fraud_score, .. } => Some(*fraud_score),
            InferenceOutcome::NeedsHumanReview { .. } => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            InferenceOutcome::Scored { .. } => "Scored",
            InferenceOutcome::NeedsHumanReview { .. } => "NeedsHumanReview",
        }
    }
}

/// A read of a node's state, produced *by the node itself* in response to an
/// `Inspect` message. The eval harness and the HTTP API both go through this
/// path; neither can reach into node memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSnapshot {
    pub id: NodeId,
    pub entity_type: EntityType,
    pub confidence: f32,
    pub peak_confidence: f32,
    pub needs_review: bool,
    pub review_reason: Option<String>,
    pub degree: usize,
    pub edges: Vec<Edge>,
    pub fan_in: FanIn,
    pub neighbor_beliefs: BTreeMap<NodeId, f32>,
    pub hard_signals: Vec<String>,
    pub diagnoses: u32,
    /// True if the per-node scoring ceiling actually suppressed a gate that
    /// would otherwise have opened. The eval harness reports the count: a high
    /// number means the cost ceiling is quietly capping recall, which would make
    /// every accuracy figure below it a measurement of the ceiling rather than
    /// of the detector.
    pub hit_diagnosis_cap: bool,
    pub local_pressure: f32,
    pub idle_secs: f32,
    pub age_secs: f32,
    pub audit: Vec<crate::audit::AuditEntry>,
    /// Audit entries evicted by the retention window, so a truncated log is
    /// visibly truncated.
    pub audit_dropped: u64,
    /// Chunks held by a memory node, in the order they were stored.
    ///
    /// Empty for every other entity type. Included unconditionally rather than
    /// behind the audit flag because for a memory node this *is* the state — the
    /// analogue of `edges` on an entity node — and a snapshot that omitted it would
    /// show a node with nothing in it. Bounded by construction: at most
    /// `MemoryConfig::max_chunks_per_node` entries, each at most
    /// [`MAX_CHUNK_CHARS`] long.
    #[serde(default)]
    pub chunks: Vec<StoredChunk>,
}

/// The refusal a node issues for a chunk id it already holds.
///
/// Shared as a constant rather than written twice because `Graph::store_chunk` has
/// to tell this refusal apart from the others, and the distinction is load-bearing:
/// "node is full" means *try somewhere else*, while a duplicate means *this chunk is
/// already in the graph*. Retrying a duplicate against a freshly spawned node is how
/// re-ingesting a document silently doubles the corpus — the new node has no chunks,
/// so it accepts the copy, and now one chunk id names text in two places. Every
/// citation to it becomes ambiguous and every retrieval returns it twice.
pub const DUPLICATE_CHUNK_REASON: &str = "duplicate chunk id";

/// Hard ceiling on the text of a single chunk.
///
/// The chunker in `scg-ingest` targets something much smaller; this is the limit
/// enforced at the boundary, on the way into a node, regardless of who built the
/// chunk. A node's memory has to be bounded by something that is not the good
/// intentions of its caller.
pub const MAX_CHUNK_CHARS: usize = 4_000;

/// One chunk of an ingested document, on its way into the node that will own it.
///
/// Carries its content embedding, and that vector never leaves the node again — it
/// is absent from [`StoredChunk`] on purpose. The node needs it to recompute its own
/// centroid and to score its chunks against a retrieval query; nobody outside needs
/// it at all, and shipping a float array through every snapshot and HTTP response
/// would be pure weight.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryChunk {
    /// Stable, human-meaningful, and used verbatim as a citation source.
    /// Conventionally `<doc>#<ordinal>`.
    pub id: String,
    pub doc: String,
    pub ordinal: usize,
    pub text: String,
    /// L2-normalized content embedding. Not the structural fingerprint — see
    /// [`structural_embedding`] for why the two must not be confused.
    pub vector: Vec<f32>,
}

impl MemoryChunk {
    pub fn new(
        doc: impl Into<String>,
        ordinal: usize,
        text: impl Into<String>,
        vector: Vec<f32>,
    ) -> Self {
        let doc = doc.into();
        MemoryChunk {
            id: format!("{doc}#{ordinal}"),
            doc,
            ordinal,
            text: clip_chars(text.into().trim(), MAX_CHUNK_CHARS),
            vector,
        }
    }

    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }

    /// The outside-visible form: everything except the embedding.
    pub fn view(&self) -> StoredChunk {
        StoredChunk {
            id: self.id.clone(),
            doc: self.doc.clone(),
            ordinal: self.ordinal,
            chars: self.chars(),
            text: self.text.clone(),
        }
    }
}

/// A stored chunk as reported in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredChunk {
    pub id: String,
    pub doc: String,
    pub ordinal: usize,
    pub chars: usize,
    pub text: String,
}

/// What happened to a chunk handed to a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result")]
pub enum StoreResult {
    Stored {
        node_id: NodeId,
        chunk_id: String,
        /// Chunks the node now holds, so a caller can see clustering happen.
        chunks_in_node: usize,
    },
    /// The node declined. Full, a duplicate id, or not a memory node at all.
    ///
    /// A rejection rather than a silent overwrite: ingesting the same document twice
    /// should report that it was already there, not quietly double the corpus and
    /// halve every similarity score by diluting centroids with copies of themselves.
    /// Enforcing that takes both halves — the node refusing, and the caller not
    /// retrying the refusal elsewhere. See [`DUPLICATE_CHUNK_REASON`].
    Rejected {
        node_id: NodeId,
        chunk_id: String,
        reason: String,
    },
}

impl StoreResult {
    pub fn stored(&self) -> bool {
        matches!(self, StoreResult::Stored { .. })
    }

    pub fn node_id(&self) -> &str {
        match self {
            StoreResult::Stored { node_id, .. } | StoreResult::Rejected { node_id, .. } => node_id,
        }
    }
}

/// What a memory node volunteers about its contents after a write.
///
/// The memory index is fed by these and never reaches into a node to compute a
/// centroid — same rule, same reason, as [`NeighborDisclosure`] and
/// [`PendingEmbedding`]. Push, never pull.
#[derive(Debug, Clone)]
pub struct MemoryDisclosure {
    pub node_id: NodeId,
    /// Mean of the node's chunk vectors, L2-normalized. The thing placement
    /// compares against.
    pub centroid: Vec<f32>,
    pub chunks: usize,
    /// Distinct documents represented here, so a placement decision can be
    /// explained in terms a reader recognises.
    pub docs: Vec<String>,
}

/// A retrieval request delivered to a memory node.
///
/// The node scores its *own* chunks and returns the best few. That is the point
/// rather than an implementation detail: the comparison runs in the task that owns
/// the text, so no index anywhere holds a copy of the corpus, and there is no
/// central retriever to scan it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkQuery {
    /// L2-normalized query embedding, same embedder as the chunks.
    pub vector: Vec<f32>,
    pub k: usize,
}

/// A chunk a memory node returned, with the similarity it computed itself.
///
/// Deliberately narrow. It carries stored text and provenance and nothing else — no
/// belief, no audit, no edges. Retrieval is the one read that has to cross from
/// outside into a node's contents, so it is shaped so that crossing it cannot leak a
/// fraud verdict even by accident.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievedChunk {
    pub node_id: NodeId,
    pub chunk_id: String,
    pub doc: String,
    pub ordinal: usize,
    pub text: String,
    pub similarity: f32,
}

/// Fixed-width structural fingerprint of a node, used by the epistemic
/// reorganizer.
///
/// Deliberately excludes `confidence` and `peak_confidence`. Including belief
/// would make the reorganizer link nodes *because* they are both suspicious,
/// which then raises their confidence further — a feedback loop that
/// manufactures evidence out of its own output. The fingerprint is behavioural
/// only, so an implicit edge means "these two behave alike", which is a claim
/// the graph did not already contain.
///
/// Being behavioural is also why [`EntityType::Memory`] is excluded from the sweep
/// that consumes this. Every memory node with the same edge shape produces very
/// nearly the same vector, so a sweep over them would find ~1.0 similarity
/// everywhere and spend each node's whole implicit-edge budget on links that carry
/// no information. Chunk-to-chunk similarity is a question about *content*, and it
/// is answered by the separate index over content centroids in
/// [`crate::memory`].
///
/// Slot layout, in order: entity-type one-hot (`0..6`), edge-kind histogram
/// normalized by degree (`6..13`), then eleven scalars (`13..=23`) with a constant
/// bias in the last.
///
/// Derived from [`EntityType::ALL`] and [`EdgeType::ALL`] rather than written down,
/// because the hand-written version is an index-out-of-bounds panic waiting for
/// whoever adds the next variant — and it would fire from inside a node's handler,
/// where a panic takes the actor down and every message queued behind it with it.
pub const EMBED_DIM: usize = SCALAR_BASE + SCALAR_SLOTS;

/// Where the edge-kind histogram starts. Immediately after the entity one-hot.
const EDGE_HIST_BASE: usize = EntityType::ALL.len();
/// Where the scalar block starts.
const SCALAR_BASE: usize = EDGE_HIST_BASE + EdgeType::ALL.len();
/// Scalars after the histogram, bias included.
const SCALAR_SLOTS: usize = 11;

#[derive(Debug, Clone)]
pub struct PendingEmbedding {
    pub node_id: NodeId,
    pub entity_type: EntityType,
    pub vector: Vec<f32>,
}

/// Build the structural fingerprint. Pure function of the node's own state.
pub fn structural_embedding(
    entity_type: EntityType,
    edges: &[Edge],
    fan_in: FanIn,
    hard_signals: usize,
    age_secs: f32,
) -> Vec<f32> {
    let mut v = vec![0.0f32; EMBED_DIM];
    v[entity_type.index()] = 1.0;

    let degree = edges.len() as f32;
    for e in edges {
        v[EDGE_HIST_BASE + e.kind.index()] += 1.0;
    }
    if degree > 0.0 {
        for slot in v
            .iter_mut()
            .skip(EDGE_HIST_BASE)
            .take(EdgeType::ALL.len())
        {
            *slot /= degree;
        }
    }

    let shared = edges.iter().filter(|e| e.kind.is_shared_infra()).count() as f32;
    let implicit = edges.iter().filter(|e| e.is_implicit()).count() as f32;
    let mean_w = if degree > 0.0 {
        edges.iter().map(|e| e.weight).sum::<f32>() / degree
    } else {
        0.0
    };

    let s = SCALAR_BASE;
    v[s] = (degree + 1.0).ln() / 6.0;
    v[s + 1] = if degree > 0.0 { shared / degree } else { 0.0 };
    v[s + 2] = (hard_signals as f32).min(4.0) / 4.0;
    v[s + 3] = (fan_in.users as f32 + 1.0).ln() / 5.0;
    v[s + 4] = (fan_in.devices as f32 + 1.0).ln() / 5.0;
    v[s + 5] = (fan_in.ips as f32 + 1.0).ln() / 5.0;
    v[s + 6] = (fan_in.cards as f32 + 1.0).ln() / 5.0;
    v[s + 7] = (implicit + 1.0).ln() / 3.0;
    v[s + 8] = (age_secs.max(0.0) + 1.0).ln() / 12.0;
    v[s + 9] = mean_w;
    v[s + 10] = 1.0;

    l2_normalize(&mut v);
    v
}

pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm.is_finite() && norm > f32::EPSILON {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Cosine similarity. Returns 0.0 rather than NaN for degenerate input, so a
/// zero vector can never poison a threshold comparison.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = na.sqrt() * nb.sqrt();
    if !denom.is_finite() || denom <= f32::EPSILON {
        return 0.0;
    }
    let sim = dot / denom;
    if sim.is_finite() {
        sim.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Clamp into `[0, 1]`, mapping NaN to 0.0.
///
/// Used on every value that could have come from a model. A NaN that survives
/// into `confidence` makes every downstream comparison false, which reads as
/// "clean" — a silent false negative. Collapsing it to 0.0 is not better data,
/// but it is a *known* value that the audit log records.
pub fn clamp01(x: f32) -> f32 {
    if x.is_nan() {
        0.0
    } else {
        x.clamp(0.0, 1.0)
    }
}

/// Truncate to `max` characters, appending `…` if anything was cut.
///
/// By character, not by byte. `&s[..400]` panics when byte 400 lands inside a
/// multi-byte sequence, and an ingested document containing an em-dash or a
/// non-Latin script is entirely ordinary. So the obvious version of this function
/// is a panic on valid input, reached without a single `unwrap` — which is why
/// every externally-sourced string that goes into a prompt, an audit entry, or a
/// rendered answer passes through here.
pub fn clip_chars(s: &str, max: usize) -> String {
    let mut cut = None;
    for (n, (byte_idx, _)) in s.char_indices().enumerate() {
        if n == max {
            cut = Some(byte_idx);
            break;
        }
    }
    match cut {
        Some(idx) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}
