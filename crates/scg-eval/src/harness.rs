//! The measurement harness.
//!
//! One function, [`run_split`], which builds a fresh engine, replays a record
//! stream through the public ingest API, waits for the graph to stop reacting,
//! and asks every node for its own snapshot. Both splits go through this exact
//! path, and so does every backend — the rule scorer and any model scorer differ
//! only in the `Arc<dyn Scorer>` passed in. That is what makes the comparison in
//! the report an apples-to-apples one rather than two bespoke pipelines.
//!
//! Two properties are load-bearing:
//!
//! * **Ingest goes through `Graph`, never around it.** The harness has no way to
//!   set a node's confidence or reach into node memory; it can spawn nodes,
//!   connect them, and deliver hard signals, exactly as an HTTP client could. If
//!   a number here were achievable only by privileged access, it would not be a
//!   number about the system.
//!
//! * **Structure lands before evidence, and the two phases are timed
//!   separately.** The claim being tested is that reasoning is *triggered by
//!   topology change* rather than pulled by a scheduler. Settling the graph first
//!   and then dropping in chargebacks makes the cascade a separately measurable
//!   event instead of something smeared through ingest.

use crate::dataset::Record;
use scg_core::{Engine, EngineConfig, NodeSnapshot, QuiesceResult, RegistryStats, Scorer};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Quiescence poll interval. Short, because the gap between a handler
/// decrementing the in-flight counter and its sends landing is measured in
/// microseconds — polling slowly would report "settled" during a cascade.
const POLL: Duration = Duration::from_millis(5);
/// Consecutive zero readings required before the graph counts as settled.
const STABLE_POLLS: usize = 6;

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub snapshots: Vec<NodeSnapshot>,
    /// Snapshot after evidence but before an optional metabolic measurement.
    pub pre_metabolism_snapshots: Option<Vec<NodeSnapshot>>,
    pub stats: RegistryStats,
    /// Settling after the structural graph is built and before any evidence
    /// exists. Should show few diagnoses: shared infrastructure alone is not
    /// supposed to be interesting.
    pub structure: PhaseTiming,
    /// Settling after the hard signals land. This is the cascade.
    pub evidence: PhaseTiming,
    /// Optional post-cascade observation window for experiments that measure
    /// background decay. Keeping it separate from the evidence cascade makes
    /// clear which work was event-triggered and which work was scheduled.
    pub metabolism: Option<MetabolismTiming>,
    pub links_applied: usize,
    pub links_rejected: usize,
    pub signals_applied: usize,
    /// Hard signals aimed at a node that did not exist. Should be zero; a
    /// non-zero count means ingest dropped a link the signal depended on, and the
    /// recall figure below it is understated for a reason that has nothing to do
    /// with detection.
    pub signals_undeliverable: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct MetabolismTiming {
    pub observation: Duration,
    pub quiesce: QuiesceResult,
    pub diagnoses: u64,
    pub messages: u64,
    pub decayed_nodes: usize,
    pub pruned: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct PhaseTiming {
    /// Wall time spent pushing records in.
    pub submit: Duration,
    pub quiesce: QuiesceResult,
    /// Diagnoses and messages attributable to this phase, taken as the delta of
    /// the registry counters across it.
    pub diagnoses: u64,
    pub messages: u64,
}

impl RunOutcome {
    /// True if both phases reached a genuine standstill.
    ///
    /// Every metric derived from this run is conditional on it. A graph still
    /// reacting when it was snapshotted has confidences in mid-flight, and
    /// reporting precision over those would be reporting a race.
    pub fn settled(&self) -> bool {
        self.structure.quiesce.settled
            && self.evidence.quiesce.settled
            && self.metabolism.map_or(true, |m| m.quiesce.settled)
    }

    pub fn nodes_hitting_diagnosis_cap(&self) -> usize {
        self.snapshots
            .iter()
            .filter(|s| s.hit_diagnosis_cap)
            .count()
    }

    pub fn nodes_needing_review(&self) -> usize {
        self.snapshots.iter().filter(|s| s.needs_review).count()
    }
}

/// Replay one split and snapshot the result.
///
/// `include_audit` is false for the tuning sweep — only confidences are needed
/// there, and pulling every node's audit log for a threshold search would
/// dominate the runtime for no benefit. It is true for the held-out run, where
/// the report has to explain each miss from the stored `ScoringContext`.
pub async fn run_split(
    links: &[Record],
    signals: &[Record],
    cfg: EngineConfig,
    scorer: Arc<dyn Scorer>,
    include_audit: bool,
    metabolism_observation: Duration,
) -> RunOutcome {
    // 60s rather than the 10s used in unit tests: a full split is tens of
    // thousands of nodes, and a timeout here does not just slow the run down, it
    // invalidates it. Better to wait than to report a number measured mid-cascade.
    let quiesce_timeout = Duration::from_secs(60);

    let engine = Engine::start(cfg, scorer);

    // --- phase 1: structure ---
    let before = engine.registry.stats();
    let t0 = Instant::now();
    let mut links_applied = 0usize;
    let mut links_rejected = 0usize;
    for (i, rec) in links.iter().enumerate() {
        if let Record::Link {
            a,
            a_type,
            b,
            b_type,
            kind,
        } = rec
        {
            if engine.graph.link(a, *a_type, b, *b_type, *kind) {
                links_applied += 1;
            } else {
                links_rejected += 1;
            }
        }
        // Ingest is synchronous sends into unbounded mailboxes, so without an
        // occasional yield the whole record stream lands before any actor runs —
        // which both spikes memory and, worse, changes the behaviour under test.
        // A device that crosses its fan-in threshold while its neighbours are
        // still unconnected reasons about a different neighbourhood than one that
        // crosses it later. Interleaving keeps arrival order meaningful.
        if i % 256 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let submit_structure = t0.elapsed();
    let q_structure = engine
        .registry
        .quiesce(POLL, STABLE_POLLS, quiesce_timeout)
        .await;
    let after_structure = engine.registry.stats();

    // --- phase 2: evidence ---
    let t1 = Instant::now();
    let mut signals_applied = 0usize;
    let mut signals_undeliverable = 0usize;
    for (i, rec) in signals.iter().enumerate() {
        if let Record::HardSignal { node, kind } = rec {
            if engine.graph.hard_signal(node, *kind) {
                signals_applied += 1;
            } else {
                signals_undeliverable += 1;
            }
        }
        if i % 64 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let submit_evidence = t1.elapsed();
    let q_evidence = engine
        .registry
        .quiesce(POLL, STABLE_POLLS, quiesce_timeout)
        .await;
    let after_evidence = engine.registry.stats();

    let pre_metabolism_snapshots = if metabolism_observation.is_zero() {
        None
    } else {
        Some(engine.registry.inspect_all(include_audit).await)
    };

    let metabolism = if metabolism_observation.is_zero() {
        None
    } else {
        // This is an explicit measurement phase. The graph first settles after
        // evidence, then remains live long enough for the configured decay and
        // pruning policy to act, and finally settles again before snapshotting.
        tokio::time::sleep(metabolism_observation).await;
        let q_metabolism = engine
            .registry
            .quiesce(POLL, STABLE_POLLS, quiesce_timeout)
            .await;
        let after_metabolism = engine.registry.stats();
        Some(MetabolismTiming {
            observation: metabolism_observation,
            quiesce: q_metabolism,
            diagnoses: after_metabolism
                .diagnoses
                .saturating_sub(after_evidence.diagnoses),
            messages: after_metabolism
                .messages_sent
                .saturating_sub(after_evidence.messages_sent),
            decayed_nodes: 0,
            pruned: after_metabolism
                .pruned
                .saturating_sub(after_evidence.pruned),
        })
    };

    // Snapshots come from the nodes themselves, one `Inspect` message each. There
    // is no path in this crate that reads node memory directly, and that is the
    // point rather than an inconvenience.
    let snapshots = engine.registry.inspect_all(include_audit).await;
    let metabolism = match (pre_metabolism_snapshots.as_ref(), metabolism) {
        (Some(before), Some(mut measurement)) => {
            let after_by_id: std::collections::HashMap<&str, &NodeSnapshot> = snapshots
                .iter()
                .map(|snapshot| (snapshot.id.as_str(), snapshot))
                .collect();
            measurement.decayed_nodes = before
                .iter()
                .filter(|snapshot| match after_by_id.get(snapshot.id.as_str()) {
                    Some(after) => after.confidence + f32::EPSILON < snapshot.confidence,
                    None => snapshot.confidence > 0.0,
                })
                .count();
            Some(measurement)
        }
        (_, measurement) => measurement,
    };
    let stats = engine.registry.stats();
    engine.shutdown().await;

    RunOutcome {
        snapshots,
        pre_metabolism_snapshots,
        stats,
        structure: PhaseTiming {
            submit: submit_structure,
            quiesce: q_structure,
            diagnoses: after_structure.diagnoses.saturating_sub(before.diagnoses),
            messages: after_structure
                .messages_sent
                .saturating_sub(before.messages_sent),
        },
        evidence: PhaseTiming {
            submit: submit_evidence,
            quiesce: q_evidence,
            diagnoses: after_evidence
                .diagnoses
                .saturating_sub(after_structure.diagnoses),
            messages: after_evidence
                .messages_sent
                .saturating_sub(after_structure.messages_sent),
        },
        metabolism,
        links_applied,
        links_rejected,
        signals_applied,
        signals_undeliverable,
    }
}
