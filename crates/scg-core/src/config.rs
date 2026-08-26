//! Every tunable in one place, so the eval harness can print the exact
//! configuration a reported number came from.
//!
//! Defaults here are the *starting* values, not tuned ones. Threshold selection
//! happens in `scg-eval` against the tuning split only; see
//! `EvalConfig::flag_threshold`.

use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// A neighbour above this belief is worth re-thinking about.
    pub contagion_threshold: f32,
    /// Hard cap on cascade length. See `Event::NeighborConfidenceChanged`.
    pub max_propagation_depth: u8,
    /// Belief moves smaller than this are not propagated. Stops the graph
    /// saturating itself with noise updates.
    pub propagation_epsilon: f32,
    /// The cheap local heuristic must exceed this before a scoring call is
    /// spent. This is the cost lever: without a gate, a 500-record ingest
    /// produces thousands of inference calls, nearly all on nodes with no
    /// signal at all.
    pub diagnose_pressure_threshold: f32,
    /// Exponential blend rate toward the scorer's answer. 1.0 would make belief
    /// jump to whatever the last call said, which makes the graph oscillate
    /// when two backends disagree across successive triggers.
    pub belief_blend_alpha: f32,
    /// A hard signal sets belief to at least this, regardless of the blend. A
    /// chargeback is evidence, not an opinion.
    pub hard_signal_floor: f32,
    pub inference_timeout: Duration,
    /// Per-node ceiling on scoring calls, reset whenever a hard signal arrives.
    ///
    /// Bounds worst-case cost and acts as a second backstop against cascade loops.
    /// The reset matters more than the number: a pure lifetime cap means a
    /// long-lived hub eventually exhausts its budget and then stops reasoning
    /// *permanently*, so a chargeback landing next to it a day later is silently
    /// ignored. That is a correctness cliff disguised as a cost control. Tying the
    /// budget to episodes of external evidence keeps the bound on runaway cascades
    /// without ever making a node go blind for good.
    ///
    /// The eval harness reports how many nodes actually hit it, because a high hit
    /// count would mean the ceiling is quietly capping recall and every accuracy
    /// figure below it is a measurement of the ceiling instead of the detector.
    pub max_diagnoses_per_node: u32,
    pub metabolism: MetabolismConfig,
    pub epistemic: EpistemicConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetabolismConfig {
    pub enabled: bool,
    pub tick: Duration,
    /// Belief halves per this much *idle* time. Idle means no inbound event
    /// other than a metabolic tick.
    pub half_life: Duration,
    /// Grace period before decay starts, so a node that was just scored does
    /// not immediately start losing the score.
    pub grace: Duration,
    /// Prune candidates must have decayed below this.
    pub prune_floor: f32,
    /// ...and been idle at least this long.
    pub prune_idle: Duration,
    /// ...and have been suspicious at some point.
    ///
    /// Without this last condition, metabolism eventually deletes the entire
    /// graph, because a node that was never suspicious sits at 0.0 forever and
    /// trivially satisfies the floor. Pruning is meant to *forget stale
    /// suspicion* — a decayed false positive — not to garbage-collect ordinary
    /// entities that behaved fine.
    pub prune_requires_peak: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpistemicConfig {
    pub enabled: bool,
    pub interval: Duration,
    /// Cosine similarity above which two unconnected nodes get a hypothesis
    /// edge. High by default: an implicit edge is the system inventing a claim
    /// the source data did not contain, so the bar should hurt.
    pub similarity_threshold: f32,
    pub k: usize,
    pub max_implicit_edges_per_node: usize,
    /// Never link across entity types. A user and a card scoring 0.96 similar
    /// is an artefact of the fingerprint layout, not a finding.
    pub same_type_only: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            contagion_threshold: 0.55,
            max_propagation_depth: 4,
            propagation_epsilon: 0.02,
            diagnose_pressure_threshold: 0.30,
            belief_blend_alpha: 0.65,
            hard_signal_floor: 0.70,
            inference_timeout: Duration::from_secs(30),
            max_diagnoses_per_node: 64,
            metabolism: MetabolismConfig::default(),
            epistemic: EpistemicConfig::default(),
        }
    }
}

impl Default for MetabolismConfig {
    fn default() -> Self {
        MetabolismConfig {
            enabled: true,
            tick: Duration::from_secs(5),
            half_life: Duration::from_secs(120),
            grace: Duration::from_secs(20),
            prune_floor: 0.05,
            prune_idle: Duration::from_secs(180),
            prune_requires_peak: 0.50,
        }
    }
}

impl Default for EpistemicConfig {
    fn default() -> Self {
        EpistemicConfig {
            enabled: true,
            interval: Duration::from_secs(30),
            similarity_threshold: 0.95,
            k: 5,
            max_implicit_edges_per_node: 4,
            same_type_only: true,
        }
    }
}

impl EngineConfig {
    /// Configuration used for scoring runs.
    ///
    /// Metabolism decay is left *on* — the harness measures the real system, not
    /// a special-cased one — but the tick is slow relative to the few seconds a
    /// run takes to quiesce, so in practice no decay is applied during scoring.
    /// `scg-eval --metabolism-stress` shortens the half-life deliberately to
    /// measure what forgiveness costs in recall, which is a result worth having
    /// rather than a confound to hide.
    pub fn for_eval() -> Self {
        EngineConfig {
            metabolism: MetabolismConfig {
                // Long enough not to fire inside a scoring window, so quiescence
                // detection has stretches of genuinely zero in-flight work.
                tick: Duration::from_secs(3600),
                ..MetabolismConfig::default()
            },
            epistemic: EpistemicConfig {
                // The harness drives ingest much faster than wall-clock, so the
                // 30s production interval would never fire during a run.
                interval: std::time::Duration::from_millis(250),
                ..EpistemicConfig::default()
            },
            ..EngineConfig::default()
        }
    }
}
