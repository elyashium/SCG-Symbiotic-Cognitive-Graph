//! Scoring the run.
//!
//! Two levels, because they answer different questions and either alone is
//! misleading:
//!
//! * **Node level** — of the entities the system flagged, how many were planted
//!   as ring members. This is the number that maps onto an analyst's queue.
//! * **Ring level** — of the planted rings, how many were recovered as a
//!   connected group. A detector that flags one member of every ring has
//!   excellent node recall and is nearly useless; a detector that flags whole
//!   rings is the deliverable. Node metrics cannot distinguish those two, so both
//!   are reported.
//!
//! Everything here reads [`NodeSnapshot`]s. Nothing reaches into node state, and
//! the induced-subgraph construction takes its edges from each node's own
//! disclosed edge list rather than from a global adjacency structure the engine
//! does not have.

use crate::dataset::{
    all_innocents, all_rings, flatten, Cohort, InnocentGroup, InnocentKind, Record, Ring, RingKind,
    TuningSplit,
};
use crate::harness::RunOutcome;
use scg_core::{EdgeType, EntityType, NodeId, NodeSnapshot, UNCORROBORATED_CEILING};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

/// First threshold the sweep considers, in percentage points.
///
/// `scorer::UNCORROBORATED_CEILING` is a promise that a node with no hard
/// evidence within `CORROBORATION_HORIZON` hops cannot be flagged. That promise
/// is only worth anything if the flag line sits above the ceiling — set it below
/// and the ceiling silently stops being a bound at all. Rejecting such a
/// threshold outright is cheaper than discovering later that a precision figure
/// was measured with the safety property disabled.
///
/// Derived from the ceiling rather than written down separately, so retuning the
/// ceiling cannot leave a stale bound behind here.
pub fn sweep_start_pct() -> i32 {
    (UNCORROBORATED_CEILING * 100.0).floor() as i32 + 1
}

pub const SWEEP_END_PCT: i32 = 95;

pub fn validate_threshold(t: f32) -> anyhow::Result<f32> {
    if !t.is_finite() {
        anyhow::bail!("threshold must be a finite number, got {t}");
    }
    if t <= UNCORROBORATED_CEILING {
        anyhow::bail!(
            "threshold {t} is at or below UNCORROBORATED_CEILING ({UNCORROBORATED_CEILING}); \
             below the ceiling, a node with no hard evidence in range can be flagged, which \
             is the exact failure mode the ceiling exists to prevent"
        );
    }
    if t >= 1.0 {
        anyhow::bail!("threshold {t} would flag nothing");
    }
    Ok(t)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Counts {
    pub tp: usize,
    pub fp: usize,
    pub fn_: usize,
    pub tn: usize,
}

impl Counts {
    pub fn observe(&mut self, predicted: bool, actual: bool) {
        match (predicted, actual) {
            (true, true) => self.tp += 1,
            (true, false) => self.fp += 1,
            (false, true) => self.fn_ += 1,
            (false, false) => self.tn += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.tp + self.fp + self.fn_ + self.tn
    }

    /// `None` when nothing was flagged — undefined, not zero. Printing 0.0 for
    /// "flagged nothing" invites reading it as "was wrong about everything",
    /// which is a different and much worse claim.
    pub fn precision(&self) -> Option<f64> {
        let d = self.tp + self.fp;
        (d > 0).then(|| self.tp as f64 / d as f64)
    }

    /// `None` when there was nothing to find.
    pub fn recall(&self) -> Option<f64> {
        let d = self.tp + self.fn_;
        (d > 0).then(|| self.tp as f64 / d as f64)
    }

    pub fn f1(&self) -> Option<f64> {
        match (self.precision(), self.recall()) {
            (Some(p), Some(r)) if p + r > 0.0 => Some(2.0 * p * r / (p + r)),
            (Some(_), Some(_)) => Some(0.0),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeMetrics {
    pub threshold: f32,
    pub overall: Counts,
    /// Per entity type, so a reader can see whether recall comes from users or
    /// from the shared device they all touch. Those are very different products.
    pub by_type: BTreeMap<String, Counts>,
    /// Nodes the engine could not score and escalated instead. Counted
    /// separately: an escalated node is not a silent miss, it is a queued
    /// decision, and conflating the two hides the difference between "wrong" and
    /// "declined to guess".
    pub needs_review: usize,
    /// Labeled nodes pruned or otherwise absent from the final graph. They are
    /// counted as unflagged in the confusion matrix rather than dropped.
    pub missing_labeled_nodes: usize,
    /// How many flagged nodes were in a group the generator planted as innocent,
    /// broken down by kind. This is the false-positive story in the form an
    /// operator would ask for it.
    pub false_positives_by_innocent_kind: BTreeMap<String, usize>,
    /// False positives that were not in any planted innocent group — background
    /// traffic that got caught up in a cascade.
    pub false_positives_unaffiliated: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RingMatch {
    pub ring_id: String,
    pub kind: RingKind,
    pub had_hard_evidence: bool,
    pub core_size: usize,
    /// Best Jaccard overlap with any detected component, matched or not. Reported
    /// even for misses, because "found 40% of it" and "found nothing" are
    /// different failures.
    pub best_jaccard: f64,
    pub matched: bool,
    /// Highest belief any core member reached.
    pub max_confidence: f32,
    pub mean_confidence: f32,
    /// Hops to the nearest hard evidence, as the node with the highest belief last
    /// understood it. `None` means no evidence was reachable — under the
    /// corroboration bound that alone explains the miss.
    pub hard_evidence_hops: Option<u8>,
    pub members_flagged: usize,
    pub members_hitting_cap: usize,
    pub members_needing_review: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FalseAlarm {
    /// Members of a detected component that matched no planted ring.
    pub members: Vec<NodeId>,
    /// Which planted innocent groups it overlaps, if any.
    pub innocent_kinds: Vec<String>,
    /// Best overlap with a single innocent group's own core. Near 1.0 means the
    /// system reproduced a legitimate group almost exactly — a clean, explainable
    /// false positive. Near 0 with kinds listed means it stitched fragments of
    /// several groups together, which is a different and worse failure.
    pub innocent_overlap: f64,
    /// Was there a chargeback inside the group? A false alarm around genuine
    /// evidence is a judgement call the system got wrong; one with no evidence
    /// anywhere near it would be a bound failure, which is far more serious.
    pub near_hard_evidence: bool,
    pub max_confidence: f32,
}

/// Per-ring-kind recall.
///
/// Deliberately not a `Counts`: there is no such thing as a false-positive
/// *kind*, so precision at this level would be undefined and a struct that
/// offers a `precision()` would invite someone to print it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct KindRecall {
    pub planted: usize,
    pub matched: usize,
    /// Rings of this kind that are structurally visible in the graph *and* had
    /// hard evidence somewhere in the ring — the ones the detector had any
    /// mechanism to find.
    pub addressable: usize,
    pub matched_addressable: usize,
}

impl KindRecall {
    pub fn recall(&self) -> Option<f64> {
        (self.planted > 0).then(|| self.matched as f64 / self.planted as f64)
    }

    pub fn recall_addressable(&self) -> Option<f64> {
        (self.addressable > 0).then(|| self.matched_addressable as f64 / self.addressable as f64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RingMetrics {
    pub threshold: f32,
    pub planted: usize,
    pub detected_components: usize,
    pub matched: usize,
    /// Over every planted ring, including the ones this graph representation
    /// cannot express.
    pub recall_all: Option<f64>,
    /// Over rings that are structurally visible *and* had hard evidence in range
    /// — the population the detector is actually equipped to find. Reported next
    /// to `recall_all`, never instead of it.
    pub recall_addressable: Option<f64>,
    pub component_precision: Option<f64>,
    pub by_kind: BTreeMap<String, KindRecall>,
    pub rings: Vec<RingMatch>,
    pub false_alarms: Vec<FalseAlarm>,
}

/// The threshold chosen on the tuning split.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThresholdChoice {
    pub threshold: f32,
    pub tuning_f1: Option<f64>,
    /// The whole sweep, so the choice is visibly a choice and not a coincidence —
    /// a flat curve means the number is robust, a spike means it is not.
    pub sweep: Vec<(f32, Option<f64>)>,
}

/// Pick a flag threshold by node-level F1 on the tuning split.
///
/// The `TuningSplit` parameter is not decoration. It is the only split type this
/// function accepts, so handing it held-out data does not compile. The hard
/// constraint — no reported number was tuned on the data it was measured on — is
/// therefore enforced by the type system rather than by remembering.
pub fn select_threshold(split: &TuningSplit, outcome: &RunOutcome) -> ThresholdChoice {
    let (_, _, labels) = flatten(split.cohorts());
    let mut sweep = Vec::new();
    let mut best: Option<(f32, Option<f64>)> = None;
    // Integer percentage points rather than `t += 0.01`, which accumulates f32
    // drift and would make the sweep's endpoints depend on its length.
    for pct in sweep_start_pct()..=SWEEP_END_PCT {
        let t = pct as f32 / 100.0;
        let f1 = node_counts(&outcome.snapshots, &labels, t).0.f1();
        sweep.push((t, f1));
        // Strict `>` keeps the *lowest* threshold achieving the best F1, which is
        // the conservative choice: a higher threshold with equal F1 is a narrower
        // net for no measured gain.
        let better = match (f1, best.and_then(|b| b.1)) {
            (Some(a), Some(b)) => a > b,
            (Some(_), None) => true,
            _ => false,
        };
        if best.is_none() || better {
            best = Some((t, f1));
        }
    }
    let (threshold, tuning_f1) = best.unwrap_or((sweep_start_pct() as f32 / 100.0, None));
    ThresholdChoice {
        threshold,
        tuning_f1,
        sweep,
    }
}

/// Node-level confusion counts, overall and per entity type.
///
/// Nodes with no label are skipped and counted. The generator labels everything
/// it creates, so a non-zero skip count means the engine produced a node the
/// dataset does not know about — worth surfacing rather than averaging away.
pub fn node_counts(
    snapshots: &[NodeSnapshot],
    labels: &BTreeMap<NodeId, bool>,
    threshold: f32,
) -> (Counts, BTreeMap<String, Counts>, usize) {
    let mut overall = Counts::default();
    let mut by_type: BTreeMap<String, Counts> = BTreeMap::new();
    let mut unlabeled = 0usize;
    for s in snapshots {
        let Some(&actual) = labels.get(&s.id) else {
            unlabeled += 1;
            continue;
        };
        let predicted = s.confidence >= threshold;
        overall.observe(predicted, actual);
        by_type
            .entry(s.entity_type.as_str().to_string())
            .or_default()
            .observe(predicted, actual);
    }
    (overall, by_type, unlabeled)
}

pub fn node_metrics(
    cohorts: &[Cohort],
    outcome: &RunOutcome,
    threshold: f32,
) -> (NodeMetrics, usize) {
    let (_, _, labels) = flatten(cohorts);
    let (mut overall, mut by_type, unlabeled) = node_counts(&outcome.snapshots, &labels, threshold);
    let present: HashSet<&str> = outcome
        .snapshots
        .iter()
        .map(|snapshot| snapshot.id.as_str())
        .collect();
    let mut entity_types: HashMap<&str, EntityType> = HashMap::new();
    for record in cohorts.iter().flat_map(|cohort| &cohort.records) {
        if let Record::Link {
            a,
            a_type,
            b,
            b_type,
            ..
        } = record
        {
            entity_types.insert(a.as_str(), *a_type);
            entity_types.insert(b.as_str(), *b_type);
        }
    }
    let mut missing_labeled_nodes = 0usize;
    for (id, actual) in &labels {
        if present.contains(id.as_str()) {
            continue;
        }
        // A missing node cannot be a positive prediction. Metabolic pruning must
        // count as a miss for a planted member and as a true negative for a clean
        // entity, rather than removing the label from the denominator.
        missing_labeled_nodes += 1;
        overall.observe(false, *actual);
        let entity_type = entity_types
            .get(id.as_str())
            .map(|t| t.as_str())
            .unwrap_or("Unknown");
        by_type
            .entry(entity_type.to_string())
            .or_default()
            .observe(false, *actual);
    }

    // Map every innocent-group member to its kind, so a false positive can be
    // attributed to the legitimate pattern that produced it.
    let innocents = all_innocents(cohorts);
    let mut member_kind: HashMap<&NodeId, InnocentKind> = HashMap::new();
    for g in &innocents {
        for m in &g.members {
            member_kind.insert(m, g.kind);
        }
    }

    let mut fp_by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut fp_unaffiliated = 0usize;
    for s in &outcome.snapshots {
        if s.confidence < threshold {
            continue;
        }
        if labels.get(&s.id).copied().unwrap_or(false) {
            continue;
        }
        match member_kind.get(&s.id) {
            Some(k) => *fp_by_kind.entry(k.as_str().to_string()).or_insert(0) += 1,
            None => fp_unaffiliated += 1,
        }
    }

    (
        NodeMetrics {
            threshold,
            overall,
            by_type,
            needs_review: outcome.nodes_needing_review(),
            missing_labeled_nodes,
            false_positives_by_innocent_kind: fp_by_kind,
            false_positives_unaffiliated: fp_unaffiliated,
        },
        unlabeled,
    )
}

/// Minimum overlap for a detected component to count as "this ring".
///
/// 0.5 means a match has to contain most of the ring and little else. A lower bar
/// would let a component that swept up one ring member plus a café's worth of
/// unrelated users count as a detection, which is the kind of scoring that makes
/// a graph detector look good and an analyst's queue look terrible.
pub const MATCH_JACCARD: f64 = 0.5;

/// Non-transaction nodes a detected component needs before it is reported *or*
/// matched.
///
/// One flagged node is not a detected ring. The whole reason ring-level metrics
/// exist is that node-level recall cannot tell "flagged one member of every ring"
/// from "recovered whole rings", so crediting a single node as a recovered ring
/// would reintroduce exactly the blindness this section was added to remove.
///
/// Applied at all three sites — matching, the component count, and the false-alarm
/// list — because `component_precision` divides matches by reported components, and
/// drawing those from different populations lets it exceed 1.0. Today that is
/// unreachable for an arithmetic reason rather than a structural one: the smallest
/// core the generator plants is 3 nodes (a size-3 `NoSharedInfra` ring), so one
/// flagged node scores `1/3` and cannot clear [`MATCH_JACCARD`]. That is a
/// coincidence between three constants that are free to move independently — add a
/// two-user ring kind, which is a real fraud pattern, and a single flagged node
/// becomes a detected ring while the denominator still ignores it.
const MIN_COMPONENT: usize = 2;

pub fn ring_metrics(cohorts: &[Cohort], outcome: &RunOutcome, threshold: f32) -> RingMetrics {
    let rings = all_rings(cohorts);
    let innocents = all_innocents(cohorts);
    let by_id: HashMap<&NodeId, &NodeSnapshot> =
        outcome.snapshots.iter().map(|s| (&s.id, s)).collect();

    let components = flagged_components(&outcome.snapshots, threshold);
    // Transactions are dropped from the comparison on both sides. A transaction is
    // an event, not an actor; the actionable output is the set of accounts and
    // instruments to freeze. Leaving dozens of payment nodes in the truth set
    // would depress overlap for reasons unrelated to whether the ring was found.
    let cores: Vec<BTreeSet<NodeId>> = components
        .iter()
        .map(|c| {
            c.iter()
                .filter(|id| {
                    by_id
                        .get(*id)
                        .map(|s| s.entity_type != EntityType::Transaction)
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        })
        .collect();

    // Every (ring, component) pair scored, then assigned greedily best-first.
    // Greedy one-to-one rather than "does any component overlap this ring":
    // without exclusivity, one large sprawling component could be credited with
    // finding every ring it happened to touch.
    let ring_cores: Vec<BTreeSet<NodeId>> = rings.iter().map(|r| r.core()).collect();
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (ri, rc) in ring_cores.iter().enumerate() {
        for (ci, cc) in cores.iter().enumerate() {
            let j = jaccard(rc, cc);
            if j > 0.0 {
                pairs.push((j, ri, ci));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut best_for_ring = vec![0.0f64; rings.len()];
    for &(j, ri, _) in &pairs {
        if j > best_for_ring[ri] {
            best_for_ring[ri] = j;
        }
    }

    let mut ring_taken = vec![false; rings.len()];
    let mut comp_taken = vec![false; cores.len()];
    let mut matched_comp_for_ring: Vec<Option<usize>> = vec![None; rings.len()];
    for &(j, ri, ci) in &pairs {
        if j < MATCH_JACCARD || cores[ci].len() < MIN_COMPONENT || ring_taken[ri] || comp_taken[ci]
        {
            continue;
        }
        ring_taken[ri] = true;
        comp_taken[ci] = true;
        matched_comp_for_ring[ri] = Some(ci);
    }

    let mut by_kind: BTreeMap<String, KindRecall> = BTreeMap::new();
    let mut ring_reports = Vec::with_capacity(rings.len());
    let mut matched = 0usize;
    let mut addressable = Counts::default();

    for (ri, ring) in rings.iter().enumerate() {
        let found = matched_comp_for_ring[ri].is_some();
        if found {
            matched += 1;
        }
        let core = &ring_cores[ri];
        let snaps: Vec<&NodeSnapshot> = core
            .iter()
            .filter_map(|id| by_id.get(id).copied())
            .collect();
        let max_conf = snaps.iter().map(|s| s.confidence).fold(0.0f32, f32::max);
        let mean_conf = if snaps.is_empty() {
            0.0
        } else {
            snaps.iter().map(|s| s.confidence).sum::<f32>() / snaps.len() as f32
        };
        // Provenance as the most-suspicious member last understood it. This is the
        // single most useful field for explaining a miss: `None` means no evidence
        // was reachable, and the corroboration bound then fully accounts for it.
        let hops = snaps
            .iter()
            .max_by(|a, b| {
                a.confidence
                    .partial_cmp(&b.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .and_then(|s| last_hops(s));

        let k = by_kind.entry(ring.kind.as_str().to_string()).or_default();
        k.planted += 1;
        if found {
            k.matched += 1;
        }

        let is_addressable = ring.kind.is_structurally_visible() && ring.has_hard_evidence;
        if is_addressable {
            k.addressable += 1;
            if found {
                k.matched_addressable += 1;
            }
            addressable.observe(found, true);
        }

        ring_reports.push(RingMatch {
            ring_id: ring.id.clone(),
            kind: ring.kind,
            had_hard_evidence: ring.has_hard_evidence,
            core_size: core.len(),
            best_jaccard: best_for_ring[ri],
            matched: found,
            max_confidence: max_conf,
            mean_confidence: mean_conf,
            hard_evidence_hops: hops,
            members_flagged: snaps.iter().filter(|s| s.confidence >= threshold).count(),
            members_hitting_cap: snaps.iter().filter(|s| s.hit_diagnosis_cap).count(),
            members_needing_review: snaps.iter().filter(|s| s.needs_review).count(),
        });
    }

    // Components that matched nothing. Annotated with the innocent pattern behind
    // them where there is one, because "flagged a family" and "flagged an
    // arbitrary group of strangers" are different bugs with different fixes.
    let mut false_alarms = Vec::new();
    for (ci, comp) in cores.iter().enumerate() {
        if comp_taken[ci] || comp.len() < MIN_COMPONENT {
            continue;
        }
        let mut kinds: BTreeSet<String> = BTreeSet::new();
        let mut near_evidence = false;
        let mut overlap = 0.0f64;
        for g in &innocents {
            if comp.iter().any(|m| g.members.contains(m)) {
                kinds.insert(g.kind.as_str().to_string());
                near_evidence |= g.has_hard_evidence;
                overlap = overlap.max(jaccard(comp, &g.core()));
            }
        }
        // A component can also sit next to a background dispute, which the
        // innocent-group scan above would miss.
        if !near_evidence {
            near_evidence = components[ci].iter().any(|m| {
                by_id
                    .get(m)
                    .map(|s| !s.hard_signals.is_empty())
                    .unwrap_or(false)
            });
        }
        let max_conf = comp
            .iter()
            .filter_map(|m| by_id.get(m).map(|s| s.confidence))
            .fold(0.0f32, f32::max);
        false_alarms.push(FalseAlarm {
            members: comp.iter().cloned().collect(),
            innocent_kinds: kinds.into_iter().collect(),
            innocent_overlap: overlap,
            near_hard_evidence: near_evidence,
            max_confidence: max_conf,
        });
    }
    false_alarms.sort_by(|a, b| {
        b.max_confidence
            .partial_cmp(&a.max_confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let reportable_components = cores.iter().filter(|c| c.len() >= MIN_COMPONENT).count();

    RingMetrics {
        threshold,
        planted: rings.len(),
        detected_components: reportable_components,
        matched,
        recall_all: (!rings.is_empty()).then(|| matched as f64 / rings.len() as f64),
        recall_addressable: addressable.recall(),
        component_precision: (reportable_components > 0)
            .then(|| matched as f64 / reportable_components as f64),
        by_kind,
        rings: ring_reports,
        false_alarms,
    }
}

/// Hop count to the nearest hard evidence, as recorded in the node's most recent
/// stored inference context.
///
/// Reads the audit log, so it is only populated on runs where
/// `include_audit` was true. Returns `None` both when no evidence was reachable
/// and when the node never scored — the report distinguishes those by also
/// printing whether the gate ever opened.
fn last_hops(s: &NodeSnapshot) -> Option<u8> {
    s.audit
        .iter()
        .rev()
        .find_map(|e| e.inference.as_ref().map(|i| i.context.hard_evidence_hops))
        .flatten()
}

/// Connected components of the subgraph induced by flagged nodes.
///
/// Edges come from each snapshot's own edge list — the node's view of itself —
/// which is the only adjacency information that exists in this system. Only observed
/// entity relations join components here (`Implicit` behavioral hypotheses and
/// `Related` memory edges are excluded so cross-cohort similarity hypotheses do not
/// glue independent rings and innocent groups into one giant component).
///
/// The graph is treated as undirected. Both endpoints of an edge hold their own
/// copy and the two copies can briefly disagree, so a one-sided edge still joins
/// the component rather than being dropped as inconsistent.
pub fn flagged_components(snapshots: &[NodeSnapshot], threshold: f32) -> Vec<BTreeSet<NodeId>> {
    let flagged: HashSet<&NodeId> = snapshots
        .iter()
        .filter(|s| s.confidence >= threshold)
        .map(|s| &s.id)
        .collect();

    let mut adj: HashMap<&NodeId, Vec<&NodeId>> = HashMap::new();
    for s in snapshots {
        if !flagged.contains(&s.id) {
            continue;
        }
        adj.entry(&s.id).or_default();
        for e in &s.edges {
            if matches!(e.kind, EdgeType::Implicit | EdgeType::Related) {
                continue;
            }
            if let Some(&peer) = flagged.get(&e.target) {
                adj.entry(&s.id).or_default().push(peer);
                adj.entry(peer).or_default().push(&s.id);
            }
        }
    }

    let mut seen: HashSet<&NodeId> = HashSet::new();
    let mut out = Vec::new();
    for start in flagged.iter().copied() {
        if seen.contains(start) {
            continue;
        }
        let mut comp = BTreeSet::new();
        let mut q = VecDeque::new();
        q.push_back(start);
        seen.insert(start);
        while let Some(cur) = q.pop_front() {
            comp.insert(cur.clone());
            if let Some(ns) = adj.get(cur) {
                for &n in ns {
                    if seen.insert(n) {
                        q.push_back(n);
                    }
                }
            }
        }
        out.push(comp);
    }
    // Deterministic order, so two runs of the same seed produce byte-identical
    // reports and a diff between runs means something changed.
    out.sort();
    out
}

pub fn jaccard(a: &BTreeSet<NodeId>, b: &BTreeSet<NodeId>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// Summary of the planted population, printed alongside the metrics so the
/// denominators are visible rather than implied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitShape {
    pub cohorts: usize,
    pub nodes_labeled: usize,
    pub fraud_nodes: usize,
    pub rings: usize,
    pub rings_by_kind: BTreeMap<String, usize>,
    pub dark_rings: usize,
    pub innocent_groups: usize,
    pub innocent_groups_with_chargeback: usize,
    pub innocent_users: usize,
}

pub fn split_shape(cohorts: &[Cohort]) -> SplitShape {
    let (_, _, labels) = flatten(cohorts);
    let rings: Vec<Ring> = all_rings(cohorts);
    let innocents: Vec<InnocentGroup> = all_innocents(cohorts);
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for r in &rings {
        *by_kind.entry(r.kind.as_str().to_string()).or_insert(0) += 1;
    }
    SplitShape {
        cohorts: cohorts.len(),
        nodes_labeled: labels.len(),
        fraud_nodes: labels.values().filter(|v| **v).count(),
        rings: rings.len(),
        rings_by_kind: by_kind,
        dark_rings: rings.iter().filter(|r| !r.has_hard_evidence).count(),
        innocent_groups: innocents.len(),
        innocent_groups_with_chargeback: innocents.iter().filter(|g| g.has_hard_evidence).count(),
        innocent_users: innocents.iter().map(|g| g.users.len()).sum(),
    }
}

#[cfg(test)]
mod tests {
    //! These tests exist because this module is where the honest-metrics
    //! constraint is mechanically enforced, and a metric that overstates
    //! detection is the one bug here that a reader cannot catch by inspection.
    //! So they are weighted toward the directions that *flatter* the detector:
    //! a lone flagged node counting as a recovered ring, one sprawling component
    //! being credited with every ring it touches, a rate printing `0.0` where it
    //! is undefined, a threshold chosen below the corroboration ceiling.
    //!
    //! Nothing here runs the engine. These are assertions about the scoring
    //! arithmetic given snapshots, which is the part that can be wrong silently;
    //! `harness.rs` is what produces real snapshots and it needs a runtime.

    use super::*;
    use crate::harness::PhaseTiming;
    use scg_core::{Edge, EdgeType, FanIn, QuiesceResult, RegistryStats};
    use std::time::Duration;

    fn snap(id: &str, entity_type: EntityType, confidence: f32) -> NodeSnapshot {
        NodeSnapshot {
            id: id.to_string(),
            entity_type,
            confidence,
            peak_confidence: confidence,
            needs_review: false,
            review_reason: None,
            degree: 0,
            edges: Vec::new(),
            fan_in: FanIn {
                users: 0,
                devices: 0,
                ips: 0,
                cards: 0,
                transactions: 0,
            },
            neighbor_beliefs: BTreeMap::new(),
            hard_signals: Vec::new(),
            diagnoses: 0,
            hit_diagnosis_cap: false,
            local_pressure: 0.0,
            idle_secs: 0.0,
            age_secs: 0.0,
            audit: Vec::new(),
            audit_dropped: 0,
            // Fraud snapshots never carry stored text. Every node the eval harness
            // scores is an entity, and `Memory` is excluded from scoring entirely.
            chunks: Vec::new(),
        }
    }

    fn user(id: &str, confidence: f32) -> NodeSnapshot {
        snap(id, EntityType::User, confidence)
    }

    #[test]
    fn a_pruned_labeled_node_stays_in_the_confusion_denominator() {
        let mut cohorts = cohort(Vec::new(), &[]);
        cohorts[0].labels.insert("pruned-member".into(), true);
        cohorts[0].labels.insert("pruned-clean".into(), false);
        cohorts[0].records = vec![
            Record::Link {
                a: "pruned-member".into(),
                a_type: EntityType::User,
                b: "device-a".into(),
                b_type: EntityType::Device,
                kind: EdgeType::UsedDevice,
            },
            Record::Link {
                a: "pruned-clean".into(),
                a_type: EntityType::User,
                b: "device-b".into(),
                b_type: EntityType::Device,
                kind: EdgeType::UsedDevice,
            },
        ];

        let (metrics, unlabeled) = node_metrics(&cohorts, &outcome(Vec::new()), 0.46);
        assert_eq!(metrics.missing_labeled_nodes, 2);
        assert_eq!(metrics.overall.total(), 2);
        assert_eq!(metrics.overall.fn_, 1);
        assert_eq!(metrics.overall.tn, 1);
        assert_eq!(metrics.by_type["User"].total(), 2);
        assert_eq!(unlabeled, 0);
    }

    /// Adds the edge to `from` only. One-sided on purpose: both endpoints
    /// normally hold their own copy, and `flagged_components` is documented to
    /// join the component from either side alone.
    fn link(from: &mut NodeSnapshot, to: &str) {
        from.edges.push(Edge::explicit(
            to.to_string(),
            EntityType::User,
            EdgeType::UsedDevice,
            0.5,
        ));
        from.degree = from.edges.len();
    }

    /// Links the nodes into a single connected component, in order.
    fn chain(mut nodes: Vec<NodeSnapshot>) -> Vec<NodeSnapshot> {
        for i in 1..nodes.len() {
            let prev = nodes[i - 1].id.clone();
            link(&mut nodes[i], &prev);
        }
        nodes
    }

    fn outcome(snapshots: Vec<NodeSnapshot>) -> RunOutcome {
        let timing = PhaseTiming {
            submit: Duration::from_millis(1),
            quiesce: QuiesceResult {
                settled: true,
                elapsed: Duration::from_millis(1),
                peak_in_flight: 0,
                residual_in_flight: 0,
            },
            diagnoses: 0,
            messages: 0,
        };
        RunOutcome {
            snapshots,
            pre_metabolism_snapshots: None,
            stats: RegistryStats {
                live_nodes: 0,
                spawned: 0,
                pruned: 0,
                messages_sent: 0,
                undeliverable: 0,
                diagnoses: 0,
                needs_review: 0,
                implicit_edges: 0,
                in_flight: 0,
            },
            structure: timing,
            evidence: timing,
            metabolism: None,
            links_applied: 0,
            links_rejected: 0,
            signals_applied: 0,
            signals_undeliverable: 0,
        }
    }

    /// A ring with no shared infrastructure, so `core()` is exactly `users` and
    /// the core size in each test is visible in the call.
    fn ring(id: &str, kind: RingKind, users: &[&str]) -> Ring {
        Ring {
            id: id.to_string(),
            kind,
            users: users.iter().map(|u| u.to_string()).collect(),
            shared_infra: Vec::new(),
            members: users.iter().map(|u| u.to_string()).collect(),
            has_hard_evidence: true,
        }
    }

    fn cohort(rings: Vec<Ring>, clean: &[&str]) -> Vec<Cohort> {
        let mut labels: BTreeMap<NodeId, bool> = BTreeMap::new();
        for r in &rings {
            for m in &r.members {
                labels.insert(m.clone(), true);
            }
        }
        for c in clean {
            labels.insert(c.to_string(), false);
        }
        vec![Cohort {
            index: 0,
            records: Vec::new(),
            rings,
            innocents: Vec::new(),
            labels,
        }]
    }

    #[test]
    fn a_lone_flagged_node_is_not_a_recovered_ring() {
        // A two-user ring, so one flagged member scores 1/2 — exactly at
        // MATCH_JACCARD. The generator's smallest core is 3 nodes, which is what
        // makes this unreachable in a real run rather than impossible; the
        // MIN_COMPONENT guard is what keeps it unreachable if a two-user ring
        // kind is ever added.
        let cohorts = cohort(vec![ring("r1", RingKind::SharedDevice, &["u1", "u2"])], &[]);
        let m = ring_metrics(
            &cohorts,
            &outcome(vec![user("u1", 0.9), user("u2", 0.1)]),
            0.55,
        );

        assert_eq!(m.matched, 0, "one node out of two is not the ring");
        assert_eq!(m.detected_components, 0);
        assert_eq!(m.component_precision, None);
        // The partial overlap is still reported. "Found half of it" and "found
        // nothing" are different failures, which is why the guard is on the
        // match rather than on the component list.
        assert_eq!(m.rings[0].best_jaccard, 0.5);
        assert_eq!(m.rings[0].members_flagged, 1);
    }

    #[test]
    fn component_precision_cannot_exceed_one() {
        // The three-user ring is recovered whole. The two-user ring has a single
        // member flagged, which without MIN_COMPONENT matches at 0.5 while being
        // absent from the denominator: 2 matches over 1 reportable component, so
        // a precision of 2.0 printed in the report.
        let cohorts = cohort(
            vec![
                ring("r1", RingKind::SharedDevice, &["u1", "u2"]),
                ring("r2", RingKind::SharedDevice, &["v1", "v2", "v3"]),
            ],
            &[],
        );
        let mut snaps = chain(vec![user("v1", 0.9), user("v2", 0.9), user("v3", 0.9)]);
        snaps.push(user("u1", 0.9));
        snaps.push(user("u2", 0.1));
        let m = ring_metrics(&cohorts, &outcome(snaps), 0.55);

        assert_eq!(m.detected_components, 1);
        assert_eq!(m.matched, 1);
        assert_eq!(m.component_precision, Some(1.0));
    }

    #[test]
    fn a_sprawling_component_cannot_be_credited_with_every_ring_it_touches() {
        // One cascade that swallowed both rings. Greedy one-to-one assignment
        // credits it with one of them: without exclusivity, a detector that
        // flags everything scores perfect ring recall.
        let cohorts = cohort(
            vec![
                ring("r1", RingKind::SharedDevice, &["a1", "a2", "a3"]),
                ring("r2", RingKind::SharedDevice, &["b1", "b2", "b3"]),
            ],
            &[],
        );
        let snaps = chain(vec![
            user("a1", 0.9),
            user("a2", 0.9),
            user("a3", 0.9),
            user("b1", 0.9),
            user("b2", 0.9),
            user("b3", 0.9),
        ]);
        let m = ring_metrics(&cohorts, &outcome(snaps), 0.55);

        assert_eq!(m.detected_components, 1, "the chain is one component");
        assert_eq!(m.matched, 1, "one component cannot recover two rings");
        assert_eq!(m.recall_all, Some(0.5));
    }

    #[test]
    fn transactions_are_dropped_from_ring_matching_on_both_sides() {
        // A transaction is an event, not an actor. Leaving payment nodes in the
        // component would depress overlap for reasons unrelated to whether the
        // ring was found — here 2/3 instead of 1.0, turning a clean hit into a
        // miss.
        let cohorts = cohort(
            vec![ring("r1", RingKind::SharedDevice, &["u1", "u2"])],
            &["t1"],
        );
        let mut tx = snap("t1", EntityType::Transaction, 0.9);
        link(&mut tx, "u1");
        let mut u2 = user("u2", 0.9);
        link(&mut u2, "u1");
        let m = ring_metrics(&cohorts, &outcome(vec![user("u1", 0.9), u2, tx]), 0.55);

        assert_eq!(m.rings[0].best_jaccard, 1.0);
        assert_eq!(m.matched, 1);
        assert_eq!(m.detected_components, 1);
        assert_eq!(m.component_precision, Some(1.0));
    }

    #[test]
    fn an_undefined_rate_is_none_rather_than_zero() {
        // Printing 0.0 for "flagged nothing" reads as "was wrong about
        // everything", which is a different and much worse claim than "declined
        // to guess".
        let empty = Counts::default();
        assert_eq!(empty.precision(), None);
        assert_eq!(empty.recall(), None);
        assert_eq!(empty.f1(), None);

        let flagged_nothing = Counts {
            tp: 0,
            fp: 0,
            fn_: 5,
            tn: 0,
        };
        assert_eq!(flagged_nothing.precision(), None, "nothing was flagged");
        assert_eq!(flagged_nothing.recall(), Some(0.0));

        let nothing_to_find = Counts {
            tp: 0,
            fp: 3,
            fn_: 0,
            tn: 0,
        };
        assert_eq!(nothing_to_find.precision(), Some(0.0));
        assert_eq!(nothing_to_find.recall(), None, "there was nothing to find");
    }

    #[test]
    fn a_threshold_at_or_below_the_corroboration_ceiling_is_refused() {
        // Below the ceiling the bound stops being a bound: a node with no hard
        // evidence in range becomes flaggable, so any precision figure measured
        // there was measured with the safety property switched off.
        assert!(validate_threshold(UNCORROBORATED_CEILING).is_err());
        assert!(validate_threshold(UNCORROBORATED_CEILING - 0.01).is_err());
        assert!(validate_threshold(0.0).is_err());
        assert!(validate_threshold(f32::NAN).is_err());
        assert!(validate_threshold(f32::INFINITY).is_err());
        assert!(validate_threshold(1.0).is_err(), "would flag nothing");
        assert!(validate_threshold(UNCORROBORATED_CEILING + 0.01).is_ok());
    }

    #[test]
    fn every_threshold_the_sweep_can_choose_clears_the_ceiling() {
        // Ties UNCORROBORATED_CEILING, sweep_start_pct, and validate_threshold
        // together. Retuning the ceiling moves the sweep's floor with it, and
        // this asserts the two cannot disagree — plus that the range is
        // non-empty, since an empty sweep would make `select_threshold` fall
        // through to its default rather than fail.
        assert!(
            sweep_start_pct() <= SWEEP_END_PCT,
            "the sweep range is empty"
        );
        for pct in sweep_start_pct()..=SWEEP_END_PCT {
            let t = pct as f32 / 100.0;
            assert!(
                validate_threshold(t).is_ok(),
                "the sweep can choose {t}, which validate_threshold rejects"
            );
        }
    }

    #[test]
    fn select_threshold_keeps_the_lowest_threshold_that_achieves_the_best_f1() {
        // Both ring members at 0.9 and one clean user at 0.1, so F1 is 1.0
        // across the whole sweep. A higher threshold with equal F1 is a narrower
        // net for no measured gain, so the lowest is the honest pick.
        let cohorts = cohort(
            vec![ring("r1", RingKind::SharedDevice, &["u1", "u2"])],
            &["c1"],
        );
        let out = outcome(vec![user("u1", 0.9), user("u2", 0.9), user("c1", 0.1)]);
        let choice = select_threshold(&TuningSplit(cohorts), &out);

        assert_eq!(choice.tuning_f1, Some(1.0));
        assert_eq!(choice.threshold, sweep_start_pct() as f32 / 100.0);
        assert_eq!(
            choice.sweep.len(),
            (SWEEP_END_PCT - sweep_start_pct() + 1) as usize
        );
    }

    #[test]
    fn a_one_sided_edge_still_joins_a_component() {
        // Both endpoints normally hold their own copy and the copies can briefly
        // disagree. Dropping a one-sided edge as inconsistent would split a ring
        // in half and report the halves as two false alarms.
        let mut u2 = user("u2", 0.9);
        link(&mut u2, "u1");
        let comps = flagged_components(&[user("u1", 0.9), u2], 0.55);
        assert_eq!(comps.len(), 1, "{comps:?}");
        assert_eq!(comps[0].len(), 2);
    }

    #[test]
    fn the_flag_line_is_inclusive_on_both_sides_of_the_module() {
        // `>=`, matching `node_counts`. If the two disagreed, a node could be
        // counted as a true positive while being absent from every component,
        // which would show up as precision and ring recall telling different
        // stories about the same run.
        assert_eq!(flagged_components(&[user("u1", 0.55)], 0.55).len(), 1);
        assert_eq!(flagged_components(&[user("u1", 0.54)], 0.55).len(), 0);

        let labels: BTreeMap<NodeId, bool> = [("u1".to_string(), true)].into_iter().collect();
        assert_eq!(
            node_counts(&[user("u1", 0.55)], &labels, 0.55).0.tp,
            1,
            "node_counts and flagged_components must agree on the boundary"
        );
    }

    #[test]
    fn jaccard_is_bounded_and_never_underflows() {
        let set =
            |ids: &[&str]| -> BTreeSet<NodeId> { ids.iter().map(|s| s.to_string()).collect() };
        assert_eq!(jaccard(&set(&["a", "b"]), &set(&["a", "b"])), 1.0);
        assert_eq!(jaccard(&set(&["a"]), &set(&["b"])), 0.0);
        assert_eq!(jaccard(&set(&[]), &set(&[])), 0.0);
        assert_eq!(jaccard(&set(&[]), &set(&["a"])), 0.0);
        assert_eq!(jaccard(&set(&["a", "b"]), &set(&["b", "c"])), 1.0 / 3.0);
        // The union is `len + len - inter`, so a subset relation is where an
        // unsigned underflow would surface if the intersection were miscounted.
        assert_eq!(jaccard(&set(&["a", "b", "c"]), &set(&["b"])), 1.0 / 3.0);
    }
}
