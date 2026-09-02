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
    pub memory: MemoryConfig,
    pub agents: AgentConfig,
}

/// Where ingested chunks go, and how memory nodes find each other.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    pub enabled: bool,
    /// Content similarity above which a chunk joins an existing memory node instead
    /// of spawning a new one. This is the placement decision, and it is the one
    /// number that decides whether "stored at the right place" means anything.
    ///
    /// Lower than [`EpistemicConfig::similarity_threshold`] on purpose, and the gap
    /// is not a fudge: that threshold governs *inventing a claim* about two
    /// entities, so the bar should hurt. This one governs where a paragraph is
    /// filed. Being wrong costs a slightly less coherent cluster, and the cost of
    /// being too strict is worse — every chunk becomes its own node, the index
    /// degenerates into one entry per chunk, and clustering stops doing anything.
    pub placement_threshold: f32,
    /// Chunks one memory node will hold.
    ///
    /// Small, because a node's centroid is the mean of its chunks and a big node's
    /// centroid means nothing in particular: it drifts to the average of everything
    /// it swallowed, matches every query weakly, and matches none of them well.
    /// Twelve keeps a node recognisably about one thing.
    pub max_chunks_per_node: usize,
    /// Content similarity above which the memory index proposes a `Related` edge
    /// between two memory nodes. Retrieval can then expand one hop along it.
    pub related_threshold: f32,
    pub max_related_per_node: usize,
    /// Memory nodes consulted per retrieval query.
    pub retrieve_nodes: usize,
    /// Chunks each consulted node returns.
    pub chunks_per_node: usize,
    /// How long a caller waits for one node's reply before giving up on it.
    ///
    /// A retrieval that hangs because one memory node is wedged behind a long
    /// handler should return the other nodes' chunks late, not return nothing
    /// forever. Short, because a node scoring a dozen vectors is microseconds of
    /// work; anything near this bound means the node is busy, not slow.
    pub retrieve_timeout: Duration,
}

/// Bounds on the agent loop. Every field here is a ceiling, not a target.
///
/// An agent that can spawn agents is a loop that can run forever and spend without
/// limit, so the interesting content of this struct is entirely in what it forbids.
/// Four independent bounds, because each catches a different runaway: breadth
/// (`max_concurrent`, `max_children`), total spend (`max_total`,
/// `max_inference_calls`), recursion (`max_depth`), and wall-clock (`deadline`).
/// Any one of them alone has a hole the others cover.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub enabled: bool,
    /// Agents executing at once, across the whole process.
    ///
    /// Two, matching the inference pool's default worker count. More agents than
    /// workers does not finish work faster — it queues the same predictions behind
    /// each other while multiplying the number of deadlines that can expire while
    /// waiting.
    pub max_concurrent: usize,
    /// Agents this process will start, ever. A backstop against a spawn loop, set
    /// far above any real task.
    pub max_total: usize,
    /// Recursion limit. Depth 0 is the agent a person asked for.
    pub max_depth: u8,
    /// Children one agent may spawn.
    pub max_children: usize,
    /// Wall-clock ceiling for one agent, including everything it waits on.
    pub deadline: Duration,
    /// Model calls one agent may make, across its whole run.
    ///
    /// The bound that matters most, because it is the one denominated in the
    /// resource that is actually scarce.
    pub max_inference_calls: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            enabled: true,
            placement_threshold: 0.72,
            max_chunks_per_node: 12,
            related_threshold: 0.55,
            max_related_per_node: 4,
            retrieve_nodes: 4,
            chunks_per_node: 3,
            retrieve_timeout: Duration::from_millis(500),
        }
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        AgentConfig {
            enabled: true,
            max_concurrent: 2,
            max_total: 256,
            max_depth: 2,
            max_children: 3,
            deadline: Duration::from_secs(90),
            max_inference_calls: 8,
        }
    }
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
            memory: MemoryConfig::default(),
            agents: AgentConfig::default(),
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
            agents: AgentConfig {
                // Off. The fraud numbers must come from the graph reacting to
                // topology change, and an agent is a *pull*: something outside the
                // graph deciding to go and ask. Leaving agents enabled would let
                // them consume inference-pool slots the nodes are queued for, so a
                // latency figure would be measuring contention with a subsystem
                // that is not being evaluated.
                enabled: false,
                ..AgentConfig::default()
            },
            ..EngineConfig::default()
        }
    }
}
