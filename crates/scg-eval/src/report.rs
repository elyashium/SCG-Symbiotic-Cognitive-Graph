//! Report rendering.
//!
//! The report is a deliverable, not a debug print. Three rules shape it:
//!
//! * **Every headline number is followed by the thing that could invalidate
//!   it.** Recall sits next to the count of rings that had no evidence to be
//!   found by; precision sits next to how many innocent groups carried a genuine
//!   chargeback; both sit under whether the graph actually settled.
//! * **Undefined is printed as `n/a`, never as `0.00`.** "Flagged nothing" and
//!   "was wrong about everything" are different results.
//! * **Known blind spots are named in the output**, not left for a reader to
//!   discover. A limitation stated up front is a design boundary; the same
//!   limitation found by a judge is a credibility problem.

use crate::dataset::GenConfig;
use crate::harness::{MetabolismTiming, PhaseTiming, RunOutcome};
use crate::metrics::{NodeMetrics, RingMetrics, SplitShape, ThresholdChoice};
use scg_core::{EngineConfig, RegistryStats, CORROBORATION_HORIZON, UNCORROBORATED_CEILING};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PhaseSummary {
    pub submit_ms: u128,
    pub quiesce_ms: u128,
    pub settled: bool,
    pub peak_in_flight: usize,
    pub residual_in_flight: usize,
    pub diagnoses: u64,
    pub messages: u64,
}

impl From<&PhaseTiming> for PhaseSummary {
    fn from(p: &PhaseTiming) -> Self {
        PhaseSummary {
            submit_ms: p.submit.as_millis(),
            quiesce_ms: p.quiesce.elapsed.as_millis(),
            settled: p.quiesce.settled,
            peak_in_flight: p.quiesce.peak_in_flight,
            residual_in_flight: p.quiesce.residual_in_flight,
            diagnoses: p.diagnoses,
            messages: p.messages,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub settled: bool,
    pub structure: PhaseSummary,
    pub evidence: PhaseSummary,
    pub metabolism: Option<MetabolismSummary>,
    pub stats: RegistryStats,
    pub links_applied: usize,
    pub links_rejected: usize,
    pub signals_applied: usize,
    pub signals_undeliverable: usize,
    pub nodes_hitting_diagnosis_cap: usize,
    pub nodes_needing_review: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MetabolismSummary {
    pub observation_ms: u128,
    pub settled: bool,
    pub quiesce_ms: u128,
    pub peak_in_flight: usize,
    pub residual_in_flight: usize,
    pub diagnoses: u64,
    pub messages: u64,
    pub decayed_nodes: usize,
    pub pruned: u64,
}

impl From<&MetabolismTiming> for MetabolismSummary {
    fn from(m: &MetabolismTiming) -> Self {
        Self {
            observation_ms: m.observation.as_millis(),
            settled: m.quiesce.settled,
            quiesce_ms: m.quiesce.elapsed.as_millis(),
            peak_in_flight: m.quiesce.peak_in_flight,
            residual_in_flight: m.quiesce.residual_in_flight,
            diagnoses: m.diagnoses,
            messages: m.messages,
            decayed_nodes: m.decayed_nodes,
            pruned: m.pruned,
        }
    }
}

impl From<&RunOutcome> for RunSummary {
    fn from(r: &RunOutcome) -> Self {
        RunSummary {
            settled: r.settled(),
            structure: (&r.structure).into(),
            evidence: (&r.evidence).into(),
            metabolism: r.metabolism.as_ref().map(Into::into),
            stats: r.stats,
            links_applied: r.links_applied,
            links_rejected: r.links_rejected,
            signals_applied: r.signals_applied,
            signals_undeliverable: r.signals_undeliverable,
            nodes_hitting_diagnosis_cap: r.nodes_hitting_diagnosis_cap(),
            nodes_needing_review: r.nodes_needing_review(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub scorer: String,
    /// Named `dataset` rather than `gen`, which becomes a reserved word in edition
    /// 2024 and would make this struct a migration blocker for no reason.
    pub dataset: GenConfig,
    pub engine: EngineConfig,
    /// The threshold-selection run intentionally uses this non-stressed config,
    /// even when the held-out run measures compressed decay.
    pub tuning_engine: EngineConfig,
    pub metabolism_stress: bool,
    pub heldout_pre_metabolism_nodes: Option<NodeMetrics>,
    pub heldout_pre_metabolism_rings: Option<RingMetrics>,
    pub tuning_shape: SplitShape,
    pub heldout_shape: SplitShape,
    pub threshold: ThresholdChoice,
    /// Printed for reference only, and clearly labelled as such. The threshold was
    /// chosen against this split, so its numbers are optimistic by construction
    /// and are not the result.
    pub tuning_nodes: NodeMetrics,
    pub heldout_nodes: NodeMetrics,
    pub heldout_rings: RingMetrics,
    pub tuning_run: RunSummary,
    pub heldout_run: RunSummary,
    /// Nodes the engine produced that the dataset has no label for. Should be
    /// zero; a non-zero value means some node was excluded from every metric
    /// above.
    pub unlabeled_nodes: usize,
}

fn frac(x: Option<f64>) -> String {
    match x {
        Some(v) => format!("{:.3}", v),
        None => "n/a".to_string(),
    }
}

fn pct(x: Option<f64>) -> String {
    match x {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "n/a".to_string(),
    }
}

fn rule(w: &mut String, title: &str) {
    let _ = writeln!(w);
    let _ = writeln!(
        w,
        "── {title} {}",
        "─".repeat(64usize.saturating_sub(title.len()))
    );
}

pub fn render(r: &EvalReport) -> String {
    let mut w = String::with_capacity(16 * 1024);

    let _ = writeln!(w, "SCG evaluation report");
    let _ = writeln!(w, "scorer            : {}", r.scorer);
    let _ = writeln!(w, "dataset seed      : {}", r.dataset.seed);
    let _ = writeln!(
        w,
        "split             : {} tuning cohorts / {} held-out cohorts",
        r.tuning_shape.cohorts, r.heldout_shape.cohorts
    );
    let _ = writeln!(
        w,
        "flag threshold    : {:.2}  (chosen on the tuning split only; F1 there {})",
        r.threshold.threshold,
        frac(r.threshold.tuning_f1)
    );

    // The first thing a reader should see, because everything below is
    // conditional on it. A graph still reacting when it was measured has
    // confidences in mid-flight.
    rule(&mut w, "validity");
    let _ = writeln!(
        w,
        "graph settled before measurement : tuning {} / held-out {}",
        yes_no(r.tuning_run.settled),
        yes_no(r.heldout_run.settled)
    );
    if r.metabolism_stress {
        let _ = writeln!(
            w,
            "threshold tuning metabolism     : baseline ({:?} tick)",
            r.tuning_engine.metabolism.tick
        );
        match &r.heldout_run.metabolism {
            Some(m) => {
                let _ = writeln!(
                    w,
                    "held-out metabolism observation : {} ms; settled {}; {} nodes decayed; {} pruned",
                    m.observation_ms,
                    yes_no(m.settled),
                    m.decayed_nodes,
                    m.pruned
                );
            }
            None => {
                let _ = writeln!(w, "held-out metabolism observation : missing");
            }
        }
    }
    if !r.heldout_run.settled {
        let _ = writeln!(
            w,
            "  WARNING: the held-out graph did not reach a standstill \
             ({} messages still in flight). Every number below was measured \
             mid-cascade and should not be used.",
            r.heldout_run.evidence.residual_in_flight
        );
    }
    let _ = writeln!(
        w,
        "unlabeled nodes                  : {}{}",
        r.unlabeled_nodes,
        if r.unlabeled_nodes == 0 {
            ""
        } else {
            "   <-- excluded from every metric below"
        }
    );
    let _ = writeln!(
        w,
        "hard signals undeliverable       : {}{}",
        r.heldout_run.signals_undeliverable,
        if r.heldout_run.signals_undeliverable == 0 {
            ""
        } else {
            "   <-- evidence never entered the graph; recall is understated"
        }
    );
    let _ = writeln!(
        w,
        "links rejected at ingest         : {}",
        r.heldout_run.links_rejected
    );

    rule(&mut w, "held-out population");
    let s = &r.heldout_shape;
    let _ = writeln!(
        w,
        "labeled nodes {}  ({} planted as ring members)",
        s.nodes_labeled, s.fraud_nodes
    );
    let _ = writeln!(
        w,
        "rings {}   of which no evidence anywhere: {}",
        s.rings, s.dark_rings
    );
    for (k, n) in &s.rings_by_kind {
        let _ = writeln!(w, "  {k:<16} {n}");
    }
    let _ = writeln!(
        w,
        "innocent groups {} ({} users), of which {} contain a genuine chargeback",
        s.innocent_groups, s.innocent_users, s.innocent_groups_with_chargeback
    );
    let _ = writeln!(
        w,
        "  ^ that last number is what makes the precision figure below meaningful. \
         A dataset where legitimate shared infrastructure is always clean lets the \
         corroboration bound clear every false positive for free."
    );

    rule(&mut w, "held-out node-level");
    let c = &r.heldout_nodes.overall;
    let _ = writeln!(
        w,
        "precision {}   recall {}   F1 {}",
        frac(c.precision()),
        frac(c.recall()),
        frac(c.f1())
    );
    if let (Some(before_nodes), Some(before_rings)) = (
        &r.heldout_pre_metabolism_nodes,
        &r.heldout_pre_metabolism_rings,
    ) {
        let _ = writeln!(
            w,
            "before decay window: node recall {} / F1 {}; ring recall all {} / addressable {}",
            frac(before_nodes.overall.recall()),
            frac(before_nodes.overall.f1()),
            pct(before_rings.recall_all),
            pct(before_rings.recall_addressable)
        );
        let _ = writeln!(
            w,
            "after decay window : node recall {} / F1 {}; ring recall all {} / addressable {}",
            frac(c.recall()),
            frac(c.f1()),
            pct(r.heldout_rings.recall_all),
            pct(r.heldout_rings.recall_addressable)
        );
    }
    let _ = writeln!(
        w,
        "tp {}  fp {}  fn {}  tn {}   (of {} labeled nodes)",
        c.tp,
        c.fp,
        c.fn_,
        c.tn,
        c.total()
    );
    let _ = writeln!(
        w,
        "labeled nodes absent from final graph: {} (counted as unflagged)",
        r.heldout_nodes.missing_labeled_nodes
    );
    let _ = writeln!(w, "by entity type:");
    let _ = writeln!(
        w,
        "  {:<12} {:>6} {:>6} {:>6} {:>6}  {:>9} {:>9}",
        "type", "tp", "fp", "fn", "tn", "precision", "recall"
    );
    for (t, cc) in &r.heldout_nodes.by_type {
        let _ = writeln!(
            w,
            "  {:<12} {:>6} {:>6} {:>6} {:>6}  {:>9} {:>9}",
            t,
            cc.tp,
            cc.fp,
            cc.fn_,
            cc.tn,
            frac(cc.precision()),
            frac(cc.recall())
        );
    }
    let _ = writeln!(
        w,
        "  ^ split out because a recall figure carried entirely by Device/Card nodes \
         and one that reaches the User accounts are different products."
    );
    let _ = writeln!(w, "false positives by legitimate pattern:");
    if r.heldout_nodes.false_positives_by_innocent_kind.is_empty()
        && r.heldout_nodes.false_positives_unaffiliated == 0
    {
        let _ = writeln!(w, "  none");
    } else {
        for (k, n) in &r.heldout_nodes.false_positives_by_innocent_kind {
            let _ = writeln!(w, "  {k:<16} {n}");
        }
        if r.heldout_nodes.false_positives_unaffiliated > 0 {
            let _ = writeln!(
                w,
                "  {:<16} {}",
                "unaffiliated", r.heldout_nodes.false_positives_unaffiliated
            );
        }
    }
    let _ = writeln!(
        w,
        "escalated to human review        : {}  (queued decisions, counted \
         separately from misses)",
        r.heldout_nodes.needs_review
    );

    rule(&mut w, "held-out ring-level");
    let rm = &r.heldout_rings;
    let _ = writeln!(
        w,
        "planted {}   detected components {}   matched {}  (Jaccard >= {:.2}, one-to-one)",
        rm.planted,
        rm.detected_components,
        rm.matched,
        crate::metrics::MATCH_JACCARD
    );
    let _ = writeln!(
        w,
        "ring recall, all planted rings          : {}",
        pct(rm.recall_all)
    );
    let _ = writeln!(
        w,
        "ring recall, structurally addressable   : {}   (visible in a \
         shared-infrastructure graph AND had evidence in range)",
        pct(rm.recall_addressable)
    );
    let _ = writeln!(
        w,
        "component precision                     : {}   (detected groups that \
         matched a planted ring)",
        pct(rm.component_precision)
    );
    let _ = writeln!(
        w,
        "component topology                      : observed explicit edges only; Implicit and Related edges excluded"
    );
    let _ = writeln!(w, "by ring kind:");
    let _ = writeln!(
        w,
        "  {:<16} {:>8} {:>8} {:>10} {:>14}",
        "kind", "planted", "found", "recall", "recall(addr.)"
    );
    for (k, kr) in &rm.by_kind {
        let _ = writeln!(
            w,
            "  {:<16} {:>8} {:>8} {:>10} {:>14}",
            k,
            kr.planted,
            kr.matched,
            pct(kr.recall()),
            pct(kr.recall_addressable())
        );
    }

    rule(&mut w, "misses, with cause");
    let missed: Vec<_> = rm.rings.iter().filter(|m| !m.matched).collect();
    if missed.is_empty() {
        let _ = writeln!(w, "none");
    } else {
        let _ = writeln!(
            w,
            "{} of {} planted rings were not recovered. Cause for each, read off \
             the audit log rather than guessed:",
            missed.len(),
            rm.planted
        );
        for m in missed.iter().take(40) {
            let cause = if !m.had_hard_evidence {
                "no hard evidence anywhere in the ring — cannot clear the \
                 corroboration bound by construction"
            } else if !m.kind.is_structurally_visible() {
                "correlated only by timing; this graph encodes shared \
                 infrastructure, so the ring leaves no trace to find"
            } else if m.members_needing_review > 0 {
                "member(s) escalated to human review instead of scoring"
            } else if m.members_hitting_cap > 0 {
                "member(s) exhausted their per-node scoring budget"
            } else if m.hard_evidence_hops.is_none() {
                "evidence existed but never became reachable — no member ever \
                 learned a hop count"
            } else if m.best_jaccard > 0.0 {
                "partially recovered, but the flagged component overlapped too \
                 little of the ring to count"
            } else {
                "scored below the flag line"
            };
            let _ = writeln!(
                w,
                "  {:<22} {:<14} core {:>2}  max {:.3}  mean {:.3}  hops {}  \
                 flagged {}/{}  best overlap {:.2}",
                m.ring_id,
                m.kind.as_str(),
                m.core_size,
                m.max_confidence,
                m.mean_confidence,
                match m.hard_evidence_hops {
                    Some(h) => h.to_string(),
                    None => "-".to_string(),
                },
                m.members_flagged,
                m.core_size,
                m.best_jaccard
            );
            let _ = writeln!(w, "      cause: {cause}");
        }
        if missed.len() > 40 {
            let _ = writeln!(
                w,
                "  ... and {} more (see --json for all)",
                missed.len() - 40
            );
        }
    }

    rule(&mut w, "false alarms, with cause");
    if rm.false_alarms.is_empty() {
        let _ = writeln!(w, "none");
    } else {
        for fa in rm.false_alarms.iter().take(20) {
            let kinds = if fa.innocent_kinds.is_empty() {
                "unaffiliated".to_string()
            } else {
                fa.innocent_kinds.join("+")
            };
            let _ = writeln!(
                w,
                "  {:<24} {:>3} members  max {:.3}  overlap with that group {:.2}  \
                 evidence nearby: {}",
                kinds,
                fa.members.len(),
                fa.max_confidence,
                fa.innocent_overlap,
                yes_no(fa.near_hard_evidence)
            );
            if !fa.near_hard_evidence {
                let _ = writeln!(
                    w,
                    "      NOTE: flagged with no hard evidence in range. That is a \
                     failure of the corroboration bound, not a judgement call, and \
                     is more serious than the count suggests."
                );
            }
        }
        if rm.false_alarms.len() > 20 {
            let _ = writeln!(
                w,
                "  ... and {} more (see --json for all)",
                rm.false_alarms.len() - 20
            );
        }
    }

    rule(&mut w, "cost and behaviour");
    let hr = &r.heldout_run;
    let _ = writeln!(
        w,
        "phase 1, structure : {:>6} ms submit + {:>6} ms settle   {:>7} diagnoses  \
         {:>8} messages  peak in-flight {}",
        hr.structure.submit_ms,
        hr.structure.quiesce_ms,
        hr.structure.diagnoses,
        hr.structure.messages,
        hr.structure.peak_in_flight
    );
    let _ = writeln!(
        w,
        "phase 2, evidence  : {:>6} ms submit + {:>6} ms settle   {:>7} diagnoses  \
         {:>8} messages  peak in-flight {}",
        hr.evidence.submit_ms,
        hr.evidence.quiesce_ms,
        hr.evidence.diagnoses,
        hr.evidence.messages,
        hr.evidence.peak_in_flight
    );
    if let Some(m) = &hr.metabolism {
        let _ = writeln!(
            w,
            "phase 3, metabolism: {:>6} ms observe + {:>6} ms settle   {:>7} diagnoses  \
             {:>8} messages  pruned {}",
            m.observation_ms, m.quiesce_ms, m.diagnoses, m.messages, m.pruned
        );
    }
    let _ = writeln!(
        w,
        "  ^ phase 1 builds the whole graph with no evidence in it. Diagnoses there \
         are the cost of shared infrastructure alone; phase 2 is the cascade the \
         chargebacks trigger. The split is the claim that reasoning follows \
         topology change rather than a schedule."
    );
    let _ = writeln!(
        w,
        "live nodes {}   spawned {}   implicit edges {}",
        hr.stats.live_nodes, hr.stats.spawned, hr.stats.implicit_edges
    );
    // `for_eval` sets the metabolic tick to an hour precisely so no sweep fires
    // inside a measurement window, so normally this is 0 and a non-zero value means
    // the graph changed underneath the measurement. `--metabolism-stress` compresses
    // the timescale deliberately, and there prunes are the thing being measured — so
    // the warning is conditioned on the tick that was actually configured rather
    // than on the count alone. Counts metabolic prunes only; a graph reset between
    // phases is not one.
    let stress_pruned = hr.metabolism.as_ref().map_or(0, |m| m.pruned);
    let _ = writeln!(
        w,
        "pruned by metabolism during the run : {}{}",
        hr.stats.pruned,
        if r.metabolism_stress && stress_pruned > 0 {
            "   (observed during the held-out stress window)"
        } else if r.metabolism_stress {
            "   (decay ran; no node crossed the configured prune conditions)"
        } else if hr.stats.pruned > 0 {
            "   <- unexpected; see below"
        } else {
            ""
        }
    );
    if hr.stats.pruned > 0 && !r.metabolism_stress {
        let _ = writeln!(
            w,
            "  WARNING: metabolism collected {} node(s) mid-run on a {:?} tick, which \
             should not have been long enough to fire. The graph changed underneath \
             the measurement, so treat the figures above as suspect and check the \
             metabolism settings before quoting them.",
            hr.stats.pruned, r.engine.metabolism.tick
        );
    }
    let _ = writeln!(
        w,
        "total diagnoses {}   ({:.2} per live node)",
        hr.stats.diagnoses,
        if hr.stats.live_nodes > 0 {
            hr.stats.diagnoses as f64 / hr.stats.live_nodes as f64
        } else {
            0.0
        }
    );
    let cap_pct = if hr.stats.live_nodes > 0 {
        100.0 * hr.nodes_hitting_diagnosis_cap as f64 / hr.stats.live_nodes as f64
    } else {
        0.0
    };
    let _ = writeln!(
        w,
        "nodes that hit the per-node scoring cap : {} ({:.1}%)",
        hr.nodes_hitting_diagnosis_cap, cap_pct
    );
    if cap_pct > 1.0 {
        let _ = writeln!(
            w,
            "  WARNING: the cost ceiling is suppressing scoring calls on {:.1}% of \
             nodes. Above a percent or so, the accuracy figures above measure the \
             ceiling rather than the detector; raise max_diagnoses_per_node and \
             re-run before quoting them.",
            cap_pct
        );
    }
    // Calling this "ordinary" is only true when nodes are actually leaving. With the
    // eval config's hour-long metabolic tick nothing is being collected, so there is
    // no benign explanation available and the count should be 0.
    let _ = writeln!(
        w,
        "undeliverable sends {}{}",
        hr.stats.undeliverable,
        if hr.stats.undeliverable == 0 {
            ""
        } else if r.metabolism_stress {
            "   (nodes leaving between lookup and send; expected while decay is compressed)"
        } else {
            "   <- with metabolism idle no node should have been leaving; a send \
             found no address, so some part of the cascade did not arrive"
        }
    );

    rule(&mut w, "threshold sweep, tuning split only");
    let _ = writeln!(
        w,
        "The sweep starts above UNCORROBORATED_CEILING ({UNCORROBORATED_CEILING:.2}) \
         because below it a node with no evidence within {CORROBORATION_HORIZON} \
         hops can be flagged, which disables the bound the precision figure \
         depends on."
    );
    let mut line = String::new();
    for (t, f1) in &r.threshold.sweep {
        let _ = write!(line, "{t:.2}={} ", frac(*f1));
        if line.len() > 96 {
            let _ = writeln!(w, "  {}", line.trim_end());
            line.clear();
        }
    }
    if !line.is_empty() {
        let _ = writeln!(w, "  {}", line.trim_end());
    }
    let tc = &r.tuning_nodes.overall;
    let _ = writeln!(
        w,
        "For reference only — tuning split at the chosen threshold: precision {} \
         recall {} F1 {}. Optimistic by construction; not a result.",
        frac(tc.precision()),
        frac(tc.recall()),
        frac(tc.f1())
    );

    rule(&mut w, "known blind spots");
    let _ = writeln!(
        w,
        "1. NoSharedInfra rings are undetectable in this representation. They are \
         planted, labeled as fraud, and counted in `recall, all planted rings`. \
         Detecting them needs temporal features the graph does not carry, which is \
         a schema change, not a tuning change."
    );
    let _ = writeln!(
        w,
        "2. SharedIpOnly rings score poorly on purpose. IP overlap is weighted near \
         zero because carrier NAT and café wifi generate it by the thousand; the \
         cost of that choice is this recall number rather than a hidden false \
         positive rate."
    );
    let _ = writeln!(
        w,
        "3. Rings with no chargeback anywhere ({} here) cannot cross the flag line, \
         because an uncorroborated score is squashed under {UNCORROBORATED_CEILING:.2}. \
         This is a deliberate bound: the alternative is flagging people for sharing \
         a device with a stranger.",
        r.heldout_shape.dark_rings
    );
    let _ = writeln!(
        w,
        "4. Single-process and in-memory. Process death loses the graph. Persistence \
         and multi-node were explicitly out of scope, so no availability claim is \
         being made."
    );
    let _ = writeln!(
        w,
        "5. The dataset is synthetic. It encodes the failure modes we know about \
         (family devices, café IPs, offices, disputes on legitimate accounts); it \
         cannot encode the ones we do not."
    );

    w
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "NO"
    }
}
