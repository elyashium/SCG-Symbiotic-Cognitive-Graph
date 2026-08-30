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
    all_innocents, all_rings, flatten, Cohort, InnocentGroup, InnocentKind, Ring, RingKind,
    TuningSplit,
};
use crate::harness::RunOutcome;
use scg_core::{EntityType, NodeId, NodeSnapshot, UNCORROBORATED_CEILING};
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
    let (overall, by_type, unlabeled) = node_counts(&outcome.snapshots, &labels, threshold);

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
        if j < MATCH_JACCARD || ring_taken[ri] || comp_taken[ci] {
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
        let snaps: Vec<&NodeSnapshot> = core.iter().filter_map(|id| by_id.get(id).copied()).collect();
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
            members_flagged: snaps
                .iter()
                .filter(|s| s.confidence >= threshold)
                .count(),
            members_hitting_cap: snaps.iter().filter(|s| s.hit_diagnosis_cap).count(),
            members_needing_review: snaps.iter().filter(|s| s.needs_review).count(),
        });
    }

    // Components that matched nothing. Annotated with the innocent pattern behind
    // them where there is one, because "flagged a family" and "flagged an
    // arbitrary group of strangers" are different bugs with different fixes.
    let mut false_alarms = Vec::new();
    for (ci, comp) in cores.iter().enumerate() {
        if comp_taken[ci] || comp.len() < 2 {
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

    let reportable_components = cores.iter().filter(|c| c.len() >= 2).count();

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
/// which is the only adjacency information that exists in this system. Implicit
/// edges proposed by the reorganizer are included: if the reorganizer's
/// hypothesis is what connects two halves of a ring, that is a detection it
/// contributed to, and excluding it would understate the mechanism.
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
        innocent_groups_with_chargeback: innocents
            .iter()
            .filter(|g| g.has_hard_evidence)
            .count(),
        innocent_users: innocents.iter().map(|g| g.users.len()).sum(),
    }
}
