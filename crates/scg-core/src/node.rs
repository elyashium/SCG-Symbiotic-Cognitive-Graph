//! `CognitiveNode` — one actor per entity.
//!
//! State and behaviour live in the same task. Nothing outside this task can read
//! or write `self`; the only way to affect a node is to put a `Message` in its
//! mailbox. That constraint is not stylistic — it is what makes the claim "the
//! reasoning happens where the data is" literally true instead of a diagram.
//!
//! It also has a consequence worth stating plainly, because it shapes the whole
//! detection strategy: a `User` node cannot see how many other users share its
//! device. Only the `Device` node knows that. So the ring signal has to be
//! computed at the device, which then *discloses* its fan-in when it tells its
//! users that its belief moved. Locality forces the signal to be derived at the
//! entity that owns the information, and then travel as a message. That is the
//! architecture doing real work rather than being decoration.

use crate::audit::{AuditEntry, GateRecord, InferenceRecord};
use crate::config::EngineConfig;
use crate::event::{Event, Message, ObservabilityEvent};
use crate::registry::GraphRegistry;
use crate::scorer::{local_pressure, normalize_outcome, Scorer};
use crate::types::*;
use chrono::Utc;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

/// Retention window for the per-node audit log.
///
/// The log is append-only, but not unbounded — a long-running demo would
/// otherwise grow it without limit. Oldest entries are dropped first and the
/// drop count is reported in every snapshot, so a truncated log is visibly
/// truncated rather than quietly incomplete.
const AUDIT_RETENTION: usize = 512;

/// How many neighbours are handed to the scorer. Ranked by disclosed belief, so
/// the cut keeps the ones that matter.
const CONTEXT_NEIGHBORS: usize = 8;

enum Flow {
    Continue,
    Stop(String),
}

pub struct CognitiveNode {
    id: NodeId,
    node_type: EntityType,
    /// 0.0 = clean, 1.0 = confirmed fraud. Written only via `set_confidence`.
    confidence: f32,
    /// Highest belief ever held, including values that existed only briefly
    /// mid-handler. Metabolism uses this to distinguish "was suspected and has
    /// been forgiven" from "was never interesting".
    peak_confidence: f32,
    edges: Vec<Edge>,

    /// This node's local model of its neighbourhood, built *only* from inbound
    /// events. Never a read of a peer, always a cached copy of what a peer chose
    /// to disclose, and therefore possibly stale — which is the correct
    /// tradeoff, not a defect.
    neighbor_beliefs: BTreeMap<NodeId, f32>,
    disclosures: BTreeMap<NodeId, NeighborDisclosure>,

    hard_signals: Vec<String>,
    needs_review: Option<String>,

    last_touched: Instant,
    last_decay: Instant,
    created: Instant,

    audit_log: VecDeque<AuditEntry>,
    audit_seq: u64,
    audit_dropped: u64,
    diagnoses: u32,
    gate_capped: bool,

    /// Non-empty only on [`EntityType::Memory`]. Held inline rather than behind an
    /// `Option` because `Vec::new()` does not allocate, so an entity node pays two
    /// null pointers for it and no branch.
    mem: Memory,

    inbox: mpsc::UnboundedReceiver<Message>,
    registry: Arc<GraphRegistry>,
    scorer: Arc<dyn Scorer>,
    embeddings: mpsc::UnboundedSender<PendingEmbedding>,
    /// Push-only. A node discloses its own centroid to the memory index the same
    /// way it discloses a structural fingerprint to the reorganizer, and for the
    /// same reason: this is a `Sender`, not an index handle, so there is no method
    /// reachable from in here that could query where another node's chunks went.
    memory: mpsc::UnboundedSender<MemoryDisclosure>,
    cfg: Arc<EngineConfig>,
}

/// Text held by a memory node. Empty for every other entity type.
///
/// This is the "compute and memory in one place" claim made literal: the chunks and
/// the code that scores them against a query are inside the same task, so retrieval
/// is a method call on owned data and no index anywhere holds a second copy.
struct Memory {
    chunks: Vec<MemoryChunk>,
    /// Mean of `chunks`' vectors, L2-normalized. Recomputed on every write rather
    /// than updated incrementally, because a running mean drifts as chunks are
    /// rejected and the drift is invisible.
    centroid: Vec<f32>,
}

impl Memory {
    fn new() -> Self {
        Memory {
            chunks: Vec::new(),
            centroid: Vec::new(),
        }
    }
}

impl CognitiveNode {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: NodeId,
        node_type: EntityType,
        inbox: mpsc::UnboundedReceiver<Message>,
        registry: Arc<GraphRegistry>,
        scorer: Arc<dyn Scorer>,
        embeddings: mpsc::UnboundedSender<PendingEmbedding>,
        memory: mpsc::UnboundedSender<MemoryDisclosure>,
        cfg: Arc<EngineConfig>,
    ) -> Self {
        let now = Instant::now();
        CognitiveNode {
            id,
            node_type,
            confidence: 0.0,
            peak_confidence: 0.0,
            edges: Vec::new(),
            neighbor_beliefs: BTreeMap::new(),
            disclosures: BTreeMap::new(),
            hard_signals: Vec::new(),
            needs_review: None,
            last_touched: now,
            last_decay: now,
            created: now,
            audit_log: VecDeque::new(),
            audit_seq: 0,
            audit_dropped: 0,
            diagnoses: 0,
            gate_capped: false,
            mem: Memory::new(),
            inbox,
            registry,
            scorer,
            embeddings,
            memory,
            cfg,
        }
    }

    /// The node's entire lifecycle.
    ///
    /// No external orchestrator ever calls a method on this struct. It reacts to
    /// its own inbox and nothing else, which is the difference between this and a
    /// scheduled job that scans rows.
    async fn live(mut self) {
        loop {
            let Some(msg) = self.inbox.recv().await else {
                // Every sender dropped: the registry entry is gone and no one can
                // reach us. `None` also means the queue is empty, so there is
                // nothing left to account for.
                break;
            };
            match msg {
                Message::Shutdown => {
                    self.registry.message_handled();
                    // Shutdown is broadcast to every node at once, so messages
                    // from an in-flight cascade are very likely sitting behind it.
                    self.registry.deregister(&self.id);
                    self.abandon_queued();
                    return;
                }
                Message::Inspect {
                    include_audit,
                    reply,
                } => {
                    // Receiver may have timed out and gone away; that is fine.
                    let _ = reply.send(Box::new(self.snapshot(include_audit)));
                    self.registry.message_handled();
                }
                Message::Event(ev) => {
                    let flow = self.handle(ev).await;
                    self.registry.message_handled();
                    if let Flow::Stop(reason) = flow {
                        // `depart` deregisters, so no further send can be counted
                        // against us before the drain below.
                        self.depart(&reason);
                        self.abandon_queued();
                        return;
                    }
                }
                Message::StoreChunk { chunk, reply } => {
                    let result = self.store_chunk(*chunk);
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                    }
                    self.registry.message_handled();
                }
                Message::Retrieve { query, reply } => {
                    let _ = reply.send(self.retrieve(&query));
                    self.registry.message_handled();
                }
            }
        }
        self.registry.deregister(&self.id);
    }

    /// Account for messages that arrived but will never be handled, because this
    /// node is leaving.
    ///
    /// `GraphRegistry::send` increments the in-flight counter *before* the message
    /// enters the channel, and only `message_handled` decrements it. That ordering
    /// is what makes `quiesce` sound: the count can never bottom out in the middle
    /// of a cascade. But it means dropping the receiver with messages still queued
    /// abandons their increments permanently — `in_flight` acquires a floor above
    /// zero, `quiesce` never sees the zero it requires, and the eval harness fails
    /// a run that was fine. So the exit paths drain instead of dropping.
    ///
    /// Callers must deregister first. Once the mailbox entry is gone, `send` finds
    /// no address and counts the message undeliverable without incrementing, which
    /// bounds what this has to drain to messages queued before that point.
    /// `close` then stops any sender that already cloned the channel, so the loop
    /// terminates rather than racing an active cascade.
    fn abandon_queued(&mut self) {
        self.inbox.close();
        // A queued `Inspect` is dropped with its `oneshot::Sender`, which makes the
        // asker's await resolve `Err` immediately. `GraphRegistry::inspect` already
        // maps that to `None`, and that is the honest answer: the node is gone, so
        // there is no snapshot to give.
        while self.inbox.try_recv().is_ok() {
            self.registry.message_handled();
        }
    }

    async fn handle(&mut self, ev: Event) -> Flow {
        let before = self.confidence;
        let before_hops = self.hard_evidence_hops();
        let mut note: Option<String> = None;
        let mut structural_change = false;
        // Whether this event is the kind that could justify spending a scoring
        // call. Metabolic decay is not — forgetting is cheap and local.
        let mut gate_eligible = false;
        let mut prune = false;
        // Cascades inherit depth from the event that caused them.
        let mut next_depth: u8 = 1;

        match &ev {
            Event::EdgeAdded {
                peer,
                peer_type,
                kind,
                weight,
            } => {
                let dup = self
                    .edges
                    .iter()
                    .any(|e| &e.target == peer && e.kind == *kind);
                if dup {
                    note = Some("duplicate edge, ignored".into());
                } else {
                    self.edges
                        .push(Edge::explicit(peer.clone(), *peer_type, *kind, *weight));
                    self.neighbor_beliefs.entry(peer.clone()).or_insert(0.0);
                    structural_change = true;
                    gate_eligible = true;
                }
                self.touch();
            }

            Event::EdgeRemoved { peer } => {
                let n = self.edges.len();
                self.edges.retain(|e| &e.target != peer);
                self.neighbor_beliefs.remove(peer);
                self.disclosures.remove(peer);
                if self.edges.len() != n {
                    structural_change = true;
                    // Re-evaluate if a scored node lost a neighbour: if that neighbour
                    // carried the only hard-evidence path, the node must drop below
                    // `UNCORROBORATED_CEILING` rather than holding stale suspicion.
                    if self.node_type.is_scored() && self.confidence > 0.0 {
                        gate_eligible = true;
                    }
                    note = Some(format!(
                        "dropped {} edge(s) to {peer}",
                        n - self.edges.len()
                    ));
                }
                self.touch();
            }

            Event::NeighborConfidenceChanged {
                neighbor,
                new_confidence,
                depth,
                score_eligible,
                disclosed,
            } => {
                self.neighbor_beliefs
                    .insert(neighbor.clone(), clamp01(*new_confidence));
                self.disclosures.insert(neighbor.clone(), *disclosed);
                self.touch();
                next_depth = depth.saturating_add(1);
                if !score_eligible {
                    note = Some("cached propagated decay; scoring suppressed".into());
                } else if *depth >= self.cfg.max_propagation_depth {
                    note = Some(format!(
                        "cascade depth cap {depth} reached; not re-thinking"
                    ));
                } else {
                    gate_eligible = true;
                }
            }

            Event::HardSignal { kind, magnitude } => {
                self.hard_signals.push(kind.as_str().to_string());
                // Evidence, not opinion: it raises belief directly.
                self.set_confidence(self.confidence.max(clamp01(*magnitude)));
                // New external evidence buys a fresh scoring budget. `gate_capped`
                // stays set, so the fact that a cap was once hit is still reported.
                // See `EngineConfig::max_diagnoses_per_node`.
                self.diagnoses = 0;
                self.touch();
                gate_eligible = true;
                next_depth = 1;
                note = Some(format!("hard signal {} applied", kind.as_str()));
            }

            Event::ImplicitEdgeDetected {
                neighbor,
                neighbor_type,
                similarity,
            } => {
                let already = self.edges.iter().any(|e| &e.target == neighbor);
                let implicit_count = self.edges.iter().filter(|e| e.is_implicit()).count();
                if already {
                    note = Some("implicit edge suppressed: already connected".into());
                } else if implicit_count >= self.cfg.epistemic.max_implicit_edges_per_node {
                    note = Some(format!(
                        "implicit edge suppressed: at cap ({implicit_count})"
                    ));
                } else {
                    self.edges.push(Edge::implicit(
                        neighbor.clone(),
                        *neighbor_type,
                        *similarity,
                    ));
                    self.neighbor_beliefs.entry(neighbor.clone()).or_insert(0.0);
                    structural_change = true;
                    gate_eligible = true;
                    self.registry.note_implicit_edge();
                    // Emit from one side only, so the frontend draws one edge.
                    if self.id.as_str() < neighbor.as_str() {
                        self.registry.emit(ObservabilityEvent::EdgeAdded {
                            from: self.id.clone(),
                            to: neighbor.clone(),
                            kind: EdgeType::Implicit,
                            implicit: true,
                            similarity: Some(*similarity),
                        });
                    }
                }
                self.touch();
            }

            Event::RelatedChunkDetected {
                neighbor,
                similarity,
            } => {
                // The content-similarity counterpart of `ImplicitEdgeDetected`, and
                // deliberately *not* `gate_eligible`. Two paragraphs resembling each
                // other says nothing about fraud, so learning that must not spend a
                // scoring call — otherwise ingesting a document would drive the
                // fraud scorer once per chunk, which is both wrong and expensive.
                let already = self.edges.iter().any(|e| &e.target == neighbor);
                let related_count = self.edges.iter().filter(|e| e.is_related()).count();
                if self.node_type != EntityType::Memory {
                    note = Some("related edge refused: not a memory node".into());
                } else if already {
                    note = Some("related edge suppressed: already connected".into());
                } else if related_count >= self.cfg.memory.max_related_per_node {
                    note = Some(format!("related edge suppressed: at cap ({related_count})"));
                } else {
                    self.edges
                        .push(Edge::related(neighbor.clone(), *similarity));
                    structural_change = true;
                    // No `neighbor_beliefs` entry. That map is the node's cached
                    // model of who around it looks suspicious, and a memory node's
                    // content neighbour is not a party to anything — seeding it at
                    // 0.0 would put a document paragraph into the fraud context of
                    // every node that later inspects this one.
                    note = Some(format!("related to {neighbor} at {similarity:.3}"));
                }
                self.touch();
            }

            Event::ChunkStored { chunk_id, doc, .. } => {
                // Normally constructed by `store_chunk` as its own audit trigger
                // rather than delivered. Arriving as a message means something
                // outside claimed a chunk was written; that is a notification about
                // storage, and storage does not move belief.
                note = Some(format!("noted chunk {chunk_id} of {doc}"));
                self.touch();
            }

            Event::MetabolicTick => {
                // Deliberately does NOT call touch(): a tick is the engine
                // looking at the node, not the world interacting with it. If it
                // counted as activity, nothing would ever be idle and decay
                // would never fire.
                let m = self.cfg.metabolism.clone();
                let idle = self.last_touched.elapsed();
                let dt = self.last_decay.elapsed();
                self.last_decay = Instant::now();

                if m.enabled && idle > m.grace && self.confidence > 0.0 {
                    let hl = m.half_life.as_secs_f32().max(0.001);
                    // Scaled by time since the last decay, not by tick count, so
                    // the half-life holds regardless of tick jitter or a missed
                    // sweep.
                    let factor = 0.5f32.powf(dt.as_secs_f32() / hl);
                    self.set_confidence(self.confidence * factor);
                    note = Some(format!(
                        "decay x{factor:.4} ({:.0}s idle, {:.0}s since last)",
                        idle.as_secs_f32(),
                        dt.as_secs_f32()
                    ));
                }

                if m.enabled
                    && self.confidence < m.prune_floor
                    && idle > m.prune_idle
                    && self.peak_confidence >= m.prune_requires_peak
                {
                    prune = true;
                }
            }
        }

        // --- the gate ---------------------------------------------------------
        //
        // A cheap deterministic heuristic runs on every eligible event; the
        // expensive scorer runs only when it clears the threshold. Without this,
        // a few hundred records produce thousands of inference calls, almost all
        // on nodes with no signal whatsoever.
        let mut ctx = self.build_context(&ev);
        let (pressure, pressure_reason) = local_pressure(&ctx, self.cfg.contagion_threshold);
        ctx.local_pressure = pressure;

        let at_cap = self.diagnoses >= self.cfg.max_diagnoses_per_node;
        if at_cap {
            self.gate_capped = true;
        }
        let opened = gate_eligible && pressure >= self.cfg.diagnose_pressure_threshold && !at_cap;

        let gate = GateRecord {
            local_pressure: pressure,
            threshold: self.cfg.diagnose_pressure_threshold,
            opened,
            reason: if at_cap && gate_eligible {
                format!(
                    "{pressure_reason} (suppressed: hit per-node cap of {})",
                    self.cfg.max_diagnoses_per_node
                )
            } else {
                pressure_reason
            },
        };

        let inference = if opened {
            Some(self.diagnose(ctx.clone()).await)
        } else {
            None
        };

        // --- consequences -----------------------------------------------------
        let delta = self.confidence - before;
        let hops_changed = self.hard_evidence_hops() != before_hops;
        let score_eligible = !matches!(&ev, Event::MetabolicTick);

        if structural_change {
            self.push_embedding();
        }

        if delta.abs() > self.cfg.propagation_epsilon {
            self.registry.emit(ObservabilityEvent::ConfidenceChanged {
                id: self.id.clone(),
                before,
                after: self.confidence,
                cause: ev.label(),
            });
            self.propagate(next_depth, score_eligible);
        } else if hops_changed {
            // Even when confidence didn't move past epsilon, a changed provenance hop
            // count (e.g. a hard-signal node departed) must propagate so peers drop
            // stale corroboration instead of counting to infinity.
            self.propagate(next_depth, score_eligible);
        }

        let worth_recording = opened
            || prune
            || structural_change
            || delta.abs() > f32::EPSILON
            || (gate_eligible && !opened)
            || note.is_some();

        if worth_recording {
            self.append_audit(AuditEntry {
                seq: self.audit_seq,
                node: self.id.clone(),
                timestamp: Utc::now(),
                trigger: ev,
                neighbor_context: ctx.suspicious_neighbors,
                gate,
                inference,
                confidence_before: before,
                confidence_after: self.confidence,
                note,
            });
        }

        if prune {
            Flow::Stop(format!(
                "metabolised: belief {:.3} below floor {:.2} after {:.0}s idle (peak was {:.2})",
                self.confidence,
                self.cfg.metabolism.prune_floor,
                self.last_touched.elapsed().as_secs_f32(),
                self.peak_confidence
            ))
        } else {
            Flow::Continue
        }
    }

    /// Local reasoning step.
    ///
    /// Builds a prompt/context from the node's own state and its cached
    /// neighbourhood, hands it to whichever scorer is installed, and folds the
    /// answer into its own belief. Never touches a peer.
    async fn diagnose(&mut self, ctx: ScoringContext) -> InferenceRecord {
        self.diagnoses += 1;
        self.registry.note_diagnosis();
        self.registry.emit(ObservabilityEvent::DiagnosisStarted {
            id: self.id.clone(),
            local_pressure: ctx.local_pressure,
        });

        let started = Instant::now();
        let outcome =
            match tokio::time::timeout(self.cfg.inference_timeout, self.scorer.score(&ctx)).await {
                Ok(o) => o,
                Err(_) => InferenceOutcome::review(format!(
                    "scorer exceeded {}ms budget",
                    self.cfg.inference_timeout.as_millis()
                )),
            };
        let latency = started.elapsed();

        // Every backend's answer passes through here before it can move belief. The
        // corroboration bound and the non-finite check are engine properties, not
        // scorer courtesies — a model that returns 0.9 on fan-in alone gets squashed
        // exactly like the rule engine would be. See `normalize_outcome`.
        let outcome = normalize_outcome(&ctx, outcome);

        match &outcome {
            InferenceOutcome::Scored { fraud_score, .. } => {
                // Already finite and in range: `normalize_outcome` guarantees it or
                // returns the review variant instead.
                let target = clamp01(*fraud_score);
                let a = self.cfg.belief_blend_alpha.clamp(0.0, 1.0);
                // Exponential blend rather than assignment. Assigning would make
                // belief track whichever call happened most recently, so a node
                // triggered twice by unrelated events would oscillate instead of
                // converging.
                let blended = self.confidence + a * (target - self.confidence);
                // ...but a scoring call can never blend belief below the evidence
                // the node is actually holding. `RuleScorer` gives a lone
                // chargebacked transaction 0.55, and without this floor the blend
                // would quietly walk a *confirmed* chargeback down to 0.60 — a
                // model's opinion overriding a fact. Decay is the only thing
                // allowed to erode this, because forgetting is explicit, audited,
                // and reversible; see `MetabolismConfig`.
                self.set_confidence(blended.max(self.evidence_floor()));
                self.needs_review = None;
            }
            InferenceOutcome::NeedsHumanReview { reason } => {
                // Belief is left exactly as it was. The node declines to guess
                // rather than defaulting to clean (a silent false negative) or to
                // suspicious (a silent false positive). This is the graceful
                // degradation path, and it is load-bearing: the demo drives it on
                // purpose.
                self.needs_review = Some(reason.clone());
                self.registry.note_review();
                self.registry.emit(ObservabilityEvent::NeedsHumanReview {
                    id: self.id.clone(),
                    reason: reason.clone(),
                });
            }
        }

        let record = InferenceRecord {
            backend: self.scorer.name(),
            latency_ms: latency.as_millis().min(u64::MAX as u128) as u64,
            outcome: outcome.clone(),
            context: Box::new(ctx),
        };

        self.registry.emit(ObservabilityEvent::DiagnosisCompleted {
            id: self.id.clone(),
            outcome,
            latency_ms: record.latency_ms,
        });

        record
    }

    fn propagate(&self, depth: u8, score_eligible: bool) {
        if depth > self.cfg.max_propagation_depth {
            return;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for edge in &self.edges {
            if !seen.insert(edge.target.as_str()) {
                continue;
            }
            let disclosed = self.disclosure_for(&edge.target);
            self.registry.send(
                &edge.target,
                Message::Event(Event::NeighborConfidenceChanged {
                    neighbor: self.id.clone(),
                    new_confidence: self.confidence,
                    depth,
                    score_eligible,
                    disclosed,
                }),
            );
        }
    }

    fn has_observed_edge_to(&self, peer: &str) -> bool {
        self.edges
            .iter()
            .any(|e| e.target == peer && !matches!(e.kind, EdgeType::Implicit | EdgeType::Related))
    }

    /// What this node volunteers about a neighbour, using split-horizon hop provenance.
    ///
    /// Excludes `target` when computing `hard_evidence_hops` so a node never echoes a
    /// neighbour's own corroboration back to it (preventing count-to-infinity when the
    /// originating hard-signal node leaves).
    fn disclosure_for(&self, target: &str) -> NeighborDisclosure {
        NeighborDisclosure {
            entity_type: self.node_type,
            fan_in_users: self.fan_in().users,
            hard_signals: self.hard_signals.len(),
            hard_evidence_hops: self.hard_evidence_hops_excluding(Some(target)),
        }
    }

    /// Hops from here to the nearest hard signal this node knows of.
    ///
    /// Zero if it holds one itself, otherwise one more than the closest any
    /// observed neighbour has disclosed (bounded strictly below
    /// `CORROBORATION_HORIZON`). `Implicit` hypothesis edges never transmit hard
    /// evidence corroboration — otherwise an unverified reorganizer link would bypass
    /// `UNCORROBORATED_CEILING` across unrelated groups.
    fn hard_evidence_hops(&self) -> Option<u8> {
        self.hard_evidence_hops_excluding(None)
    }

    fn hard_evidence_hops_excluding(&self, exclude: Option<&str>) -> Option<u8> {
        if !self.hard_signals.is_empty() {
            return Some(0);
        }
        self.disclosures
            .iter()
            .filter(|(peer, _)| exclude.is_none_or(|ex| peer.as_str() != ex))
            .filter(|(peer, _)| self.has_observed_edge_to(peer))
            .filter_map(|(_, d)| d.hard_evidence_hops)
            .filter(|&h| h < crate::scorer::CORROBORATION_HORIZON)
            .min()
            .map(|h| h.saturating_add(1))
    }

    fn fan_in(&self) -> FanIn {
        let mut f = FanIn::default();
        let mut seen: HashSet<(&str, EntityType)> = HashSet::new();
        for e in &self.edges {
            if !seen.insert((e.target.as_str(), e.target_type)) {
                continue;
            }
            match e.target_type {
                EntityType::User => f.users += 1,
                EntityType::Device => f.devices += 1,
                EntityType::Ip => f.ips += 1,
                EntityType::Card => f.cards += 1,
                EntityType::Transaction => f.transactions += 1,
                // Counted toward nothing, on purpose. Fan-in is a fraud signal —
                // "how many distinct users share this device" — and a paragraph of
                // ingested text linked to a node is not that. Giving `FanIn` a
                // sixth counter would feed it into `structural_embedding` and
                // `local_pressure`, so a well-documented merchant would look
                // busier than an undocumented one.
                EntityType::Memory => {}
            }
        }
        f
    }

    fn build_context(&self, trigger: &Event) -> ScoringContext {
        let mut edge_histogram: BTreeMap<String, usize> = BTreeMap::new();
        for e in &self.edges {
            *edge_histogram
                .entry(e.kind.as_str().to_string())
                .or_insert(0) += 1;
        }

        let mut neighbors: Vec<NeighborRef> = Vec::with_capacity(self.edges.len());
        let mut seen: HashSet<&str> = HashSet::new();
        for e in &self.edges {
            if !seen.insert(e.target.as_str()) {
                continue;
            }
            neighbors.push(NeighborRef {
                id: e.target.clone(),
                entity_type: e.target_type,
                belief: self.neighbor_beliefs.get(&e.target).copied().unwrap_or(0.0),
                via: e.kind,
                fan_in_users: self.disclosures.get(&e.target).map(|d| d.fan_in_users),
            });
        }

        let implicit_links: Vec<NeighborRef> = neighbors
            .iter()
            .filter(|n| n.via == EdgeType::Implicit)
            .cloned()
            .collect();

        neighbors.sort_by(|a, b| {
            b.belief
                .partial_cmp(&a.belief)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        neighbors.truncate(CONTEXT_NEIGHBORS);

        ScoringContext {
            node_id: self.id.clone(),
            entity_type: self.node_type,
            current_confidence: self.confidence,
            trigger: trigger.label(),
            degree: self.edges.len(),
            edge_histogram,
            fan_in: self.fan_in(),
            suspicious_neighbors: neighbors,
            hard_signals: self.hard_signals.clone(),
            hard_evidence_hops: self.hard_evidence_hops(),
            implicit_links,
            // Filled in by the caller once computed.
            local_pressure: 0.0,
            age_secs: self.created.elapsed().as_secs_f32(),
        }
    }

    fn push_embedding(&self) {
        if !self.cfg.epistemic.enabled {
            return;
        }
        // Belt and braces with the filter in `epistemic::run`. A memory node's
        // structural fingerprint is nearly identical to every other memory node's —
        // same type, same edge shape, same degree — so a sweep over them scores ~1.0
        // everywhere and burns each node's whole implicit-edge budget on links that
        // carry no information. Not reporting one at all is the stronger guarantee:
        // it cannot be undone by someone relaxing a filter downstream. Content
        // similarity is answered by `memory::MemoryIndex` over a different vector.
        if self.node_type == EntityType::Memory || self.node_type == EntityType::Transaction {
            return;
        }
        // Only index hubs and evidenced actors in the structural reorganizer.
        // Indexing every single-account private device/card/user floods the sweep with
        // near-identical degree-1/degree-4 vectors and manufactures cross-cohort noise.
        let fan = self.fan_in();
        let notable = match self.node_type {
            EntityType::Device | EntityType::Card | EntityType::Ip => fan.users >= 2,
            EntityType::User => !self.hard_signals.is_empty(),
            EntityType::Transaction | EntityType::Memory => false,
        };
        if !notable {
            return;
        }
        let vector = structural_embedding(
            self.node_type,
            &self.edges,
            fan,
            self.hard_signals.len(),
            self.created.elapsed().as_secs_f32(),
        );
        // The node reports its own fingerprint. The reorganizer never reaches in
        // to compute one.
        let _ = self.embeddings.send(PendingEmbedding {
            node_id: self.id.clone(),
            entity_type: self.node_type,
            vector,
        });
    }

    fn touch(&mut self) {
        self.last_touched = Instant::now();
    }

    /// Take custody of a chunk of text.
    ///
    /// Every refusal is a `Rejected` carrying a reason, and both outcomes are
    /// audited. Nothing here can panic on the contents: a chunk is external input by
    /// the time it arrives, and a panic in this handler would take the actor down and
    /// abandon every message queued behind it — including the in-flight accounting
    /// that `quiesce` depends on.
    fn store_chunk(&mut self, chunk: MemoryChunk) -> StoreResult {
        let chunk_id = chunk.id.clone();
        let doc = chunk.doc.clone();
        let ordinal = chunk.ordinal;
        let chars = chunk.chars();
        let held = self.mem.chunks.len();
        let cap = self.cfg.memory.max_chunks_per_node.max(1);

        // Validation is separated from the write so no closure has to borrow `self`
        // across the mutation. Every branch produces a sentence a reader can act on.
        let refusal: Option<String> = if self.node_type != EntityType::Memory {
            // Storing text on a `User` would put its chunks into retrieval results
            // and its fraud belief into a document answer. The two subsystems share
            // a graph, not a node.
            Some(format!("{} is not a memory node", self.node_type.as_str()))
        } else if chunk.text.is_empty() {
            Some("chunk has no text".into())
        } else if chunk.vector.is_empty() {
            Some("chunk arrived without an embedding".into())
        } else if self.mem.chunks.iter().any(|c| c.id == chunk.id) {
            // Re-ingesting a document reports that it was already here rather than
            // doubling the corpus. A duplicate dilutes the centroid with a copy of
            // itself, which lowers every similarity score measured against it.
            //
            // Worded from the constant because `Graph::store_chunk` matches on it to
            // decide whether a refusal is worth retrying elsewhere. Changing the
            // sentence here without changing it there would silently re-enable
            // duplicate storage.
            Some(crate::types::DUPLICATE_CHUNK_REASON.to_string())
        } else if let Some(first) = self.mem.chunks.first() {
            if first.vector.len() == chunk.vector.len() {
                None
            } else {
                Some(format!(
                    "embedding is {} wide, this node holds {} wide",
                    chunk.vector.len(),
                    first.vector.len()
                ))
            }
        } else {
            None
        };

        let refusal =
            refusal.or_else(|| (held >= cap).then(|| format!("node is full at {held} chunks")));

        let outcome = match refusal {
            Some(reason) => StoreResult::Rejected {
                node_id: self.id.clone(),
                chunk_id: chunk_id.clone(),
                reason,
            },
            None => {
                self.mem.chunks.push(chunk);
                self.recompute_centroid();
                self.touch();
                StoreResult::Stored {
                    node_id: self.id.clone(),
                    chunk_id: chunk_id.clone(),
                    chunks_in_node: self.mem.chunks.len(),
                }
            }
        };

        // Disclosed on refusal as well as on success. The index elected this node
        // because of the count it last heard; if that was stale, the refusal is the
        // only opportunity to correct it — and without the correction, placement
        // re-elects this node for every subsequent chunk and every one is refused.
        if self.node_type == EntityType::Memory {
            self.disclose_memory();
        }

        let note = match &outcome {
            StoreResult::Stored { chunks_in_node, .. } => {
                format!("stored {chunk_id}; now holding {chunks_in_node}")
            }
            StoreResult::Rejected { reason, .. } => format!("rejected {chunk_id}: {reason}"),
        };

        self.append_audit(AuditEntry {
            seq: self.audit_seq,
            node: self.id.clone(),
            timestamp: Utc::now(),
            trigger: Event::ChunkStored {
                chunk_id: chunk_id.clone(),
                doc,
                ordinal,
                chars,
            },
            // A write has no neighbourhood bearing on it, and inventing one would put
            // fraud context into a document's audit trail.
            neighbor_context: Vec::new(),
            gate: GateRecord {
                local_pressure: 0.0,
                threshold: self.cfg.diagnose_pressure_threshold,
                opened: false,
                reason: "chunk stored; memory writes do not open the scoring gate".into(),
            },
            inference: None,
            confidence_before: self.confidence,
            confidence_after: self.confidence,
            note: Some(note),
        });

        outcome
    }

    /// Score this node's own chunks against a query and return the best few.
    ///
    /// This is the "compute where the data is" claim at its most literal: the cosine
    /// runs in the task that owns the text, so the only thing that ever leaves is the
    /// handful of chunks that matched. No index holds a second copy of the corpus,
    /// and there is no central retriever to scan it.
    fn retrieve(&self, query: &ChunkQuery) -> Vec<RetrievedChunk> {
        if self.node_type != EntityType::Memory || self.mem.chunks.is_empty() {
            return Vec::new();
        }
        let dim = self.mem.chunks[0].vector.len();
        if query.vector.len() != dim {
            // `cosine_similarity` returns 0.0 on a width mismatch, so answering would
            // be a list of chunks all claiming zero relevance — indistinguishable
            // from a genuinely irrelevant corpus. Counted where it can be counted:
            // `MemoryIndex::search` refuses a mismatched query before it reaches any
            // node and increments `MemoryStats::dim_mismatches`.
            return Vec::new();
        }

        let mut scored: Vec<RetrievedChunk> = self
            .mem
            .chunks
            .iter()
            .map(|c| RetrievedChunk {
                node_id: self.id.clone(),
                chunk_id: c.id.clone(),
                doc: c.doc.clone(),
                ordinal: c.ordinal,
                text: c.text.clone(),
                similarity: cosine_similarity(&query.vector, &c.vector),
            })
            // A chunk orthogonal or opposed to the query contributes nothing and
            // would crowd out one that does, since the caller's fragment budget is
            // fixed.
            .filter(|r| r.similarity > 0.0)
            .collect();

        scored.sort_by(|a, b| {
            b.similarity
                .partial_cmp(&a.similarity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(query.k.clamp(1, 64));
        scored
    }

    /// Mean of the held chunk vectors, recomputed from scratch.
    ///
    /// Not updated incrementally. A running mean drifts as chunks are rejected and
    /// re-added, and the drift is invisible — the vector stays unit-length and
    /// plausible while pointing somewhere nothing is.
    fn recompute_centroid(&mut self) {
        // One clone per chunk per write. Bounded by `max_chunks_per_node` (12), on a
        // path that has already paid for an embedding, and it buys a single
        // definition of "centroid" shared with the index that consumes it.
        let vectors: Vec<Vec<f32>> = self.mem.chunks.iter().map(|c| c.vector.clone()).collect();
        self.mem.centroid = crate::memory::centroid(&vectors);
    }

    /// Volunteer this node's centroid to the memory index. Push, never pull.
    fn disclose_memory(&self) {
        let mut docs: Vec<String> = self.mem.chunks.iter().map(|c| c.doc.clone()).collect();
        docs.sort();
        docs.dedup();
        // A send failure means the index task is gone — during shutdown, or because
        // memory is disabled. The node keeps its text either way; it just stops
        // being findable, which is the honest consequence and not a reason to fail
        // the write.
        let _ = self.memory.send(MemoryDisclosure {
            node_id: self.id.clone(),
            centroid: self.mem.centroid.clone(),
            chunks: self.mem.chunks.len(),
            docs,
        });
    }

    /// The single place `confidence` is written.
    ///
    /// Exists so `peak_confidence` cannot miss a spike that is pulled back down
    /// later in the same handler — which is exactly what a hard signal does: it
    /// sets belief to the floor, then the scoring call that the same event opened
    /// blends it toward a softer number. Sampling the peak once at the end of
    /// `handle` recorded the blended value and lost the spike, so metabolism's
    /// "was this node ever suspicious" test silently answered on the wrong number.
    fn set_confidence(&mut self, v: f32) {
        self.confidence = clamp01(v);
        self.peak_confidence = self.peak_confidence.max(self.confidence);
    }

    /// Belief this node is entitled to purely for holding external evidence.
    ///
    /// Zero unless a hard signal has landed here. See `EngineConfig::hard_signal_floor`.
    fn evidence_floor(&self) -> f32 {
        if self.hard_signals.is_empty() {
            0.0
        } else {
            clamp01(self.cfg.hard_signal_floor)
        }
    }

    fn append_audit(&mut self, entry: AuditEntry) {
        self.audit_seq += 1;
        self.registry.emit(ObservabilityEvent::AuditAppended {
            node: self.id.clone(),
            entry: Box::new(entry.clone()),
        });
        self.audit_log.push_back(entry);
        while self.audit_log.len() > AUDIT_RETENTION {
            self.audit_log.pop_front();
            self.audit_dropped += 1;
        }
    }

    fn snapshot(&self, include_audit: bool) -> NodeSnapshot {
        // The trigger label is not an input to `local_pressure`, so a placeholder
        // is fine here — this is a read of current state, not a decision.
        let ctx = self.build_context(&Event::MetabolicTick);
        let (pressure, _) = local_pressure(&ctx, self.cfg.contagion_threshold);
        NodeSnapshot {
            id: self.id.clone(),
            entity_type: self.node_type,
            confidence: self.confidence,
            peak_confidence: self.peak_confidence,
            needs_review: self.needs_review.is_some(),
            review_reason: self.needs_review.clone(),
            degree: self.edges.len(),
            edges: self.edges.clone(),
            fan_in: self.fan_in(),
            neighbor_beliefs: self.neighbor_beliefs.clone(),
            hard_signals: self.hard_signals.clone(),
            diagnoses: self.diagnoses,
            hit_diagnosis_cap: self.gate_capped,
            local_pressure: pressure,
            idle_secs: self.last_touched.elapsed().as_secs_f32(),
            age_secs: self.created.elapsed().as_secs_f32(),
            audit: if include_audit {
                self.audit_log.iter().cloned().collect()
            } else {
                Vec::new()
            },
            audit_dropped: self.audit_dropped,
            chunks: self.mem.chunks.iter().map(|c| c.view()).collect(),
        }
    }

    /// Leave the graph: tell neighbours, then give up the address. The caller
    /// drains whatever was already queued (`abandon_queued`).
    fn depart(&mut self, reason: &str) {
        let mut seen: HashSet<&str> = HashSet::new();
        for edge in &self.edges {
            if !seen.insert(edge.target.as_str()) {
                continue;
            }
            self.registry.send(
                &edge.target,
                Message::Event(Event::EdgeRemoved {
                    peer: self.id.clone(),
                }),
            );
        }
        // A departing memory node discloses an empty centroid, which the index
        // treats as a removal. This is how the index learns about a prune without
        // anything reaching into a node — and it has to be learned: an index entry
        // pointing at a dead mailbox keeps winning placements, and every chunk
        // routed there is refused, so ingestion appears to lose text at random.
        if self.node_type == EntityType::Memory {
            self.mem.chunks.clear();
            self.mem.centroid.clear();
            self.disclose_memory();
        }
        self.registry.emit(ObservabilityEvent::NodePruned {
            id: self.id.clone(),
            reason: reason.to_string(),
        });
        // This is the one exit that is a prune. Shutdown is not, and neither is
        // running out of senders.
        self.registry.note_pruned();
        self.registry.deregister(&self.id);
    }
}

/// Spawn a node actor and register its mailbox. Returns false if a node with
/// this id already exists.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_node(
    id: NodeId,
    node_type: EntityType,
    registry: Arc<GraphRegistry>,
    scorer: Arc<dyn Scorer>,
    embeddings: mpsc::UnboundedSender<PendingEmbedding>,
    memory: mpsc::UnboundedSender<MemoryDisclosure>,
    cfg: Arc<EngineConfig>,
) -> bool {
    if registry.contains(&id) {
        return false;
    }
    let (tx, rx) = mpsc::unbounded_channel();
    registry.register(id.clone(), node_type, tx);
    registry.emit(ObservabilityEvent::NodeSpawned {
        id: id.clone(),
        entity_type: node_type,
    });
    let node = CognitiveNode::new(id, node_type, rx, registry, scorer, embeddings, memory, cfg);
    tokio::spawn(node.live());
    true
}
