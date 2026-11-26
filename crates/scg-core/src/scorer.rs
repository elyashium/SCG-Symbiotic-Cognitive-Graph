//! The scoring seam, plus the rule-based baseline.
//!
//! Both the rule engine and the LLM worker pool implement one trait, and the node
//! calls it without knowing which it has. That is what makes the section-7
//! comparison honest: there is no second pipeline for the baseline to be worse at,
//! only a different `Scorer` behind the same call, receiving the same
//! `ScoringContext`.

use crate::types::{clamp01, EdgeType, EntityType, InferenceOutcome, ScoringContext};
use std::sync::atomic::{AtomicU64, Ordering};

/// Highest score a node can approach with no hard evidence anywhere near it.
///
/// This is the system's central precision guarantee, and it is a structural bound
/// rather than a tuned weight on purpose.
///
/// Circumstantial suspicion compounds. A device scores 0.45 because five users
/// share it; it tells those users, who each read that as a suspicious neighbour
/// *and* as a disclosed fan-in, reaching ~0.70; their raised belief flows back and
/// pushes the device past its own fan-in cap. Nothing in that loop is a bug in any
/// single term — one structural fact simply gets counted again at every hop until
/// a family sharing a tablet looks like a confirmed ring. Weight tuning cannot fix
/// it, because the loop's fixed point moves with the weights.
///
/// So corroboration is required to cross the line: an uncorroborated score is
/// squashed asymptotically toward this value, reachable only in the limit, unless
/// a hard signal is reachable within [`CORROBORATION_HORIZON`] hops. Fan-in and
/// contagion still accumulate below it — the graph does notice a five-user device,
/// ranks it, and says so in the audit log — they just cannot convict on their own.
/// Any flag threshold used for evaluation must sit at or above this value or the
/// guarantee is void; `scg-eval` refuses thresholds that don't.
pub const UNCORROBORATED_CEILING: f32 = 0.45;

/// How far a hard signal reaches. Beyond this, real evidence stops corroborating
/// circumstantial suspicion.
///
/// Three hops covers the shape that actually matters: chargeback lands on a
/// transaction (0), the shared device sees it (1), every user of that device sees
/// it (2), with one hop of slack. Wider, and a single chargeback would license
/// confident accusations across an unbounded neighbourhood — which is the same
/// failure the ceiling exists to prevent, just at greater range.
pub const CORROBORATION_HORIZON: u8 = 3;

/// Is real evidence close enough to license a score above the ceiling?
pub fn is_corroborated(ctx: &ScoringContext) -> bool {
    // Checked independently of the hop count so the two can never disagree. A
    // context assembled by hand, or handed back by a model, might carry a
    // chargeback in `hard_signals` while leaving `hard_evidence_hops` unset; a node
    // holding its own hard signal is corroborated either way.
    if !ctx.hard_signals.is_empty() {
        return true;
    }
    ctx.hard_evidence_hops
        .is_some_and(|h| h <= CORROBORATION_HORIZON)
}

/// Result of applying the corroboration bound to one raw score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounded {
    /// What the backend claimed, clamped into range.
    pub raw: f32,
    /// What the engine will actually act on.
    pub score: f32,
    pub bounded: bool,
}

/// Apply [`UNCORROBORATED_CEILING`] to a raw score.
///
/// Squashed asymptotically rather than truncated. A hard clamp would tie every
/// uncorroborated node in the graph at exactly the ceiling, and the ranking below
/// the flag line is not throwaway: it is what the top-suspects list shows an
/// analyst and what the eval harness sweeps to choose a threshold. This keeps the
/// ordering intact while making the bound unreachable rather than merely unlikely.
///
/// Not idempotent — squashing twice would distort the ranking — which is why it is
/// called from exactly one place. See [`normalize_outcome`].
pub fn bound_uncorroborated(ctx: &ScoringContext, raw: f32) -> Bounded {
    let raw = clamp01(raw);
    if is_corroborated(ctx) {
        return Bounded {
            raw,
            score: raw,
            bounded: false,
        };
    }
    let score = UNCORROBORATED_CEILING * (1.0 - (-raw / 0.5).exp());
    Bounded {
        raw,
        score,
        bounded: true,
    }
}

/// Bring a backend's answer inside the engine's invariants.
///
/// This is the single enforcement point for the two properties that must hold
/// regardless of which [`Scorer`] is installed, and it is called by the node —
/// not by the scorer — precisely so that a backend cannot opt out of them:
///
/// 1. **A non-finite or out-of-range score becomes `NeedsHumanReview`.** The trait
///    contract already says a backend should return `NeedsHumanReview` rather than
///    a nonsense number, but the engine does not take that on trust. Left alone, a
///    `NaN` would not panic — it would do something worse and quieter.
///    `clamp01(NaN)` is `NaN`, the exponential blend propagates it, and
///    `f32::max` then *discards* it in favour of the evidence floor, so a
///    malformed answer would read as "clean" with nothing in the audit log to say
///    otherwise. That is exactly the silent failure the no-unwrap rule exists to
///    prevent, arrived at without a single `unwrap`.
///
/// 2. **The corroboration bound applies to every backend.** When the bound lived
///    inside `RuleScorer`, it was a property of one implementation; a model that
///    returned 0.9 on fan-in alone would have sailed straight past the system's
///    central precision guarantee. Here it is a property of the engine.
///
/// The bounded value replaces the score *in the stored outcome*, not just in the
/// node's belief, so the audit trail shows the number that was acted on rather
/// than the number the backend wished for. The raw claim is kept in the signals.
pub fn normalize_outcome(ctx: &ScoringContext, outcome: InferenceOutcome) -> InferenceOutcome {
    match outcome {
        InferenceOutcome::Scored {
            fraud_score,
            rationale,
            mut signals,
        } => {
            if !fraud_score.is_finite() {
                return InferenceOutcome::review(format!(
                    "backend returned a non-finite score ({fraud_score}); \
                     rationale was: {rationale}"
                ));
            }
            let b = bound_uncorroborated(ctx, fraud_score);
            if b.bounded {
                signals.push(format!("uncorroborated={:.2}->{:.2}", b.raw, b.score));
            }
            InferenceOutcome::Scored {
                fraud_score: b.score,
                rationale,
                signals,
            }
        }
        review => review,
    }
}

#[async_trait::async_trait]
pub trait Scorer: Send + Sync + 'static {
    /// Backend name, recorded in every audit entry so a stored decision can be
    /// attributed to the thing that made it.
    fn name(&self) -> String;

    /// Score one node's neighbourhood.
    ///
    /// Returns `InferenceOutcome`, not `Result`. Failure is a *domain* outcome
    /// here (`NeedsHumanReview`), not an error a caller might unwrap — the
    /// signature is what makes the no-panic rule enforceable instead of
    /// aspirational.
    async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome;
}

/// How suspicious it is that `fan` distinct users share one entity of this kind.
///
/// Two properties matter here, and both are deliberate.
///
/// **Kind matters enormously.** A shared card is near-conclusive; cards are not
/// lent out casually. A shared device is close behind. A shared IP is nearly
/// worthless on its own, because every café, office, and carrier NAT produces
/// them by the thousand. Treating an IP overlap as evidence is the single most
/// common way a graph detector manufactures false positives.
///
/// **Suspicion is band-limited, not monotonic.** This is the less obvious half. A
/// device with 4 users is suspicious. A device — or far more likely an IP — with
/// 400 users is *infrastructure*, and infrastructure is not a fraud ring. Real
/// collusion rings are small, because they are bounded by how many identities one
/// operator can maintain. So the curve rises across the small-group band and then
/// falls back toward zero as fan-in reaches a scale that no ring operates at.
/// Without the falloff, the café-wifi case is unavoidably a false positive: its
/// fan-in is genuinely the largest in the graph.
pub fn fan_in_suspicion(via: EdgeType, fan: usize) -> f32 {
    if fan < 3 {
        return 0.0;
    }
    let per_head = match via {
        EdgeType::UsedCard => 0.22,
        EdgeType::UsedDevice => 0.18,
        EdgeType::UsedIp => 0.05,
        _ => return 0.0,
    };
    let excess = (fan - 2) as f32;
    // Rises to fan=8, then decays: past that scale it reads as shared
    // infrastructure rather than a ring.
    let band = if fan <= 8 {
        excess
    } else {
        (6.0 - 0.35 * (fan as f32 - 8.0)).max(0.0)
    };
    (per_head * band).min(0.45)
}

/// Strongest fan-in signal available to this node, and where it came from.
///
/// Combines what the node can see directly (its own fan-in, if it is the kind of
/// entity that aggregates users) with what neighbours have disclosed. Takes the
/// maximum rather than the sum: one device with six users is a finding, and being
/// on six *different* two-user devices is not six findings.
///
/// This is the only place disclosed fan-in enters a score. [`contagion`] ignores
/// it precisely so it is counted here once rather than at both terms.
fn strongest_fan_in(ctx: &ScoringContext) -> (f32, Option<String>) {
    let mut best = 0.0f32;
    let mut source = None;

    if let Some(via) = ctx.entity_type.aggregating_edge() {
        let s = fan_in_suspicion(via, ctx.fan_in.users);
        if s > best {
            best = s;
            source = Some(format!("own {} fan-in {}", via.as_str(), ctx.fan_in.users));
        }
    }

    for n in &ctx.suspicious_neighbors {
        let Some(fan) = n.fan_in_users else { continue };
        let s = fan_in_suspicion(n.via, fan);
        if s > best {
            best = s;
            source = Some(format!(
                "{} disclosed fan-in {} via {}",
                n.id,
                fan,
                n.via.as_str()
            ));
        }
    }

    (best, source)
}

/// Belief flowing in from neighbours, weighted by how much the connecting edge
/// kind is worth. Saturating, so a hub with many mildly-suspicious neighbours
/// does not out-score a node with one confirmed-bad card.
///
/// Deliberately reads `belief` only, and never the fan-in a neighbour disclosed.
/// A device's belief is largely *derived from* its fan-in, so counting both as
/// separate inputs here would count one fact twice on every hop. The disclosed
/// fan-in is handled once, by [`strongest_fan_in`].
fn contagion(ctx: &ScoringContext) -> f32 {
    let raw: f32 = ctx
        .suspicious_neighbors
        .iter()
        .map(|n| clamp01(n.belief) * n.via.default_weight())
        .sum();
    if raw <= 0.0 {
        0.0
    } else {
        1.0 - (-raw / 0.6).exp()
    }
}

/// The cheap local heuristic that decides whether a scoring call is worth making.
///
/// Runs on every eligible event; the scorer runs only when this clears the
/// configured threshold. This is the cost lever — without it, a few hundred
/// records produce thousands of inference calls, nearly all on nodes with no
/// signal at all.
///
/// It also does real detection work rather than just saving money. A café IP with
/// forty users scores ~0 here, so the graph never spends a reasoning call on that
/// neighbourhood and never has the opportunity to talk itself into a false
/// positive there.
pub fn local_pressure(ctx: &ScoringContext, contagion_threshold: f32) -> (f32, String) {
    let mut pressure = 0.0f32;
    let mut reasons: Vec<String> = Vec::new();

    if !ctx.hard_signals.is_empty() {
        // A chargeback landed on this node. Always worth thinking about.
        pressure += 1.0;
        reasons.push(format!("{} hard signal(s)", ctx.hard_signals.len()));
    }

    let c = contagion(ctx);
    if c > 0.01 {
        pressure += 1.2 * c;
        let hot = ctx
            .suspicious_neighbors
            .iter()
            .filter(|n| n.belief >= contagion_threshold)
            .count();
        reasons.push(format!(
            "contagion {c:.2} ({hot} neighbor(s) over threshold)"
        ));
    }

    let (fan, fan_src) = strongest_fan_in(ctx);
    if fan > 0.0 {
        pressure += 2.0 * fan;
        if let Some(src) = fan_src {
            reasons.push(src);
        }
    }

    if !ctx.implicit_links.is_empty() {
        pressure += 0.12 * ctx.implicit_links.len() as f32;
        reasons.push(format!("{} implicit link(s)", ctx.implicit_links.len()));
    }

    if ctx.current_confidence >= 0.5 {
        // Already suspected: keep re-evaluating as its neighbourhood moves.
        pressure += 0.15;
        reasons.push("already suspected".to_string());
    }

    let reason = if reasons.is_empty() {
        "no local signal".to_string()
    } else {
        reasons.join("; ")
    };
    (pressure.min(4.0), reason)
}

/// Deterministic, LLM-free baseline.
///
/// This establishes the number a model has to beat, so it is written to be as
/// strong as honest threshold work makes it. A deliberately weak baseline would
/// make the comparison in section 7 meaningless, which is exactly the failure the
/// competition rules call out.
///
/// One property worth knowing before reading the numbers: **shared
/// infrastructure alone can never flag a node.** Fan-in and contagion accumulate
/// freely here, and the engine then squashes the result below
/// [`UNCORROBORATED_CEILING`] unless a hard signal is reachable within
/// [`CORROBORATION_HORIZON`] hops — see [`normalize_outcome`], which applies that
/// bound to every backend rather than to this one. A device shared by five family
/// members therefore settles around 0.38 and can never reach 0.45, however much
/// belief circulates in its neighbourhood. Crossing the line takes a chargeback or
/// an analyst report somewhere nearby. That is what keeps "shares a device" from
/// being an accusation, and it holds by construction rather than because the
/// weights happen to land in the right place.
///
/// The scores returned by [`RuleScorer::evaluate`] are therefore *pre-bound*.
/// Reading them directly is useful for testing the rules; it is not what the graph
/// acts on.
pub struct RuleScorer {
    calls: AtomicU64,
}

impl RuleScorer {
    pub fn new() -> Self {
        RuleScorer {
            calls: AtomicU64::new(0),
        }
    }

    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    /// Pure function, so it can be unit-tested directly and reused as the LLM
    /// path's fallback when a model answer is unusable.
    pub fn evaluate(ctx: &ScoringContext) -> (f32, Vec<String>, String) {
        // Guard the inputs before scoring them. A non-finite value arriving here
        // would silently poison every comparison below, and "the detector
        // returned 0.0 because a NaN made every branch false" is precisely the
        // kind of invisible failure this system is supposed to make visible.
        if !ctx.current_confidence.is_finite()
            || ctx
                .suspicious_neighbors
                .iter()
                .any(|n| !n.belief.is_finite())
        {
            return (
                f32::NAN,
                vec!["invalid_context".into()],
                "context contained a non-finite belief".into(),
            );
        }

        let mut score = 0.0f32;
        let mut signals: Vec<String> = Vec::new();

        // 1. Direct hard evidence on this node.
        if ctx.hard_signals.iter().any(|s| s.contains("Chargeback")) {
            score += 0.55;
            signals.push("direct_chargeback".into());
        }
        if ctx.hard_signals.iter().any(|s| s.contains("ManualReport")) {
            score += 0.45;
            signals.push("manual_report".into());
        }

        // 2. Graded contagion from the neighbourhood.
        //
        // Graded rather than a hard "neighbour above 0.6" cutoff on purpose. The
        // ring member whose own transaction is clean only ever sees its shared
        // device at a middling belief — a cutoff would make that member
        // invisible, which is most of the ring.
        let c = contagion(ctx);
        if c > 0.01 {
            score += 0.50 * c;
            signals.push(format!("contagion={c:.2}"));
        }

        // 3. Shared-infrastructure fan-in, band-limited by kind.
        let (fan, fan_src) = strongest_fan_in(ctx);
        if fan > 0.0 {
            score += fan;
            signals.push(format!(
                "fan_in={fan:.2} ({})",
                fan_src.unwrap_or_else(|| "unknown".into())
            ));
        }

        // 4. Breadth across *distinct kinds* of shared infrastructure.
        //
        // Two users on one café IP is a coincidence. Two users on one IP *and* one
        // device *and* one card is not. Requiring breadth is what separates the
        // planted rings from the planted innocent overlaps, so it is the term that
        // most directly protects precision. Gated on there being some
        // corroborating belief nearby, so breadth alone is not an accusation.
        // A User having a card edge is not evidence of a shared card. Count an
        // instrument kind only when one of its adjacent infrastructure nodes has
        // disclosed that at least three users share it. This keeps a household's
        // private cards from turning its shared tablet into a multi-instrument ring.
        let kinds = [EdgeType::UsedDevice, EdgeType::UsedIp, EdgeType::UsedCard]
            .iter()
            .filter(|kind| {
                ctx.suspicious_neighbors.iter().any(|neighbor| {
                    neighbor.via == **kind && neighbor.fan_in_users.is_some_and(|users| users >= 3)
                })
            })
            .count();
        if kinds >= 2 && c > 0.15 {
            score += 0.10 * (kinds - 1) as f32;
            signals.push(format!("multi_kind_overlap={kinds}"));
        }

        // 5. A lone shared IP with nothing else is the classic false positive.
        // Push back on it explicitly rather than hoping the weights handle it.
        let has = |k: EdgeType| ctx.edge_histogram.get(k.as_str()).copied().unwrap_or(0) > 0;
        let ip_only = has(EdgeType::UsedIp)
            && !has(EdgeType::UsedDevice)
            && !has(EdgeType::UsedCard)
            && ctx.hard_signals.is_empty();
        if ip_only {
            score -= 0.18;
            signals.push("ip_only_penalty".into());
        }

        // 6. Implicit links count, but weakly — they are the system's own
        // hypothesis, not observed data, and should never be the deciding term.
        let strong_implicit = ctx
            .implicit_links
            .iter()
            .filter(|l| l.belief >= 0.6)
            .count();
        if strong_implicit > 0 {
            score += (0.06 * strong_implicit as f32).min(0.15);
            signals.push(format!("implicit_to_suspect={strong_implicit}"));
        }

        // A chargeback on one account can raise its shared device even when the
        // other accounts are innocent. Do not let that single source flag a
        // many-user Device; require corroboration from at least two distinct user
        // neighbours. Rings with genuinely shared instruments raise their other
        // members through the multi-kind term above, while a household's private
        // cards do not.
        if ctx.entity_type == EntityType::Device
            && ctx.fan_in.users >= 3
            && ctx.hard_signals.is_empty()
        {
            let supporting_users = ctx
                .suspicious_neighbors
                .iter()
                .filter(|neighbor| {
                    neighbor.entity_type == EntityType::User && neighbor.belief >= 0.46
                })
                .count();
            if supporting_users < 2 {
                score = score.min(UNCORROBORATED_CEILING);
                signals.push("single_account_signal_on_shared_device".into());
            }
        }

        let score = clamp01(score);

        // The corroboration bound is deliberately *not* applied here. Everything
        // above this line is evidence the node can gather from structure alone, and
        // structure alone is not a conviction — but that limit is enforced by
        // `normalize_outcome` on the way out of *any* backend, not by this one. A
        // guarantee that each scorer has to remember to implement is not a
        // guarantee. See `UNCORROBORATED_CEILING`.
        let rationale = if signals.is_empty() {
            "no rule fired".to_string()
        } else {
            let provenance = match ctx.hard_evidence_hops {
                Some(0) => "hard evidence on this node".to_string(),
                Some(h) => format!("hard evidence {h} hop(s) away"),
                None => "no hard evidence in range".to_string(),
            };
            format!("rules fired: {} [{provenance}]", signals.join(", "))
        };
        (score, signals, rationale)
    }
}

impl Default for RuleScorer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Scorer for RuleScorer {
    fn name(&self) -> String {
        "rules-v1".to_string()
    }

    async fn score(&self, ctx: &ScoringContext) -> InferenceOutcome {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let (fraud_score, signals, rationale) = Self::evaluate(ctx);
        if !fraud_score.is_finite() {
            return InferenceOutcome::review(rationale);
        }
        InferenceOutcome::Scored {
            fraud_score,
            rationale,
            signals,
        }
    }
}

/// Scorer that always routes to review. Used by the deliberate-degradation
/// scenario and by the test that asserts the failure path.
pub struct AlwaysReviewScorer {
    pub reason: String,
}

impl AlwaysReviewScorer {
    pub fn new(reason: impl Into<String>) -> Self {
        AlwaysReviewScorer {
            reason: reason.into(),
        }
    }
}

#[async_trait::async_trait]
impl Scorer for AlwaysReviewScorer {
    fn name(&self) -> String {
        "always-review".to_string()
    }

    async fn score(&self, _ctx: &ScoringContext) -> InferenceOutcome {
        InferenceOutcome::review(self.reason.clone())
    }
}

/// Helper for tests and for `scg-inference`'s fallback path: is this entity type
/// one whose own `fan_in.users` is meaningful?
pub fn aggregates_users(t: EntityType) -> bool {
    t.aggregating_edge().is_some()
}
