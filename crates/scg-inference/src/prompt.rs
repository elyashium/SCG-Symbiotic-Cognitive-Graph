//! Rendering a [`ScoringContext`] into a prompt.
//!
//! ## What goes in, and the line this module refuses to cross
//!
//! The prompt gives the model the *neighbourhood* and the *domain*: what the
//! entities are, what a chargeback means, that evidence proximity is measured in
//! hops, and that large shared-infrastructure fan-in is usually not a ring.
//!
//! It deliberately does **not** give the model the rule engine's scoring function —
//! no per-head weights, no thresholds, no ceiling. That restraint is a
//! methodological requirement, not a stylistic one. `scg-eval` runs the rule scorer
//! and the model scorer over the identical held-out split through the identical
//! harness, and the comparison only means anything if the two are actually
//! independent. A prompt containing "add 0.18 per additional device user, cap at
//! 0.45" produces a model column that measures how well a 3B model follows
//! arithmetic instructions, reported as though it measured detection. That would
//! inflate the model side the same way a hobbled baseline deflates the rules side,
//! and both are the thing the honest-metrics rule exists to prevent.
//!
//! The corroboration bound is likewise absent. It is engine policy, applied by
//! `scg_core::normalize_outcome` to whatever any backend returns, so asking the
//! model to pre-apply it would squash the same score twice and flatten the ranking
//! the eval sweep depends on. The model's job is to read the evidence; the engine's
//! job is to decide what evidence licenses.
//!
//! ## Size
//!
//! Prompt length is bounded upstream: `ScoringContext` carries at most
//! `CONTEXT_NEIGHBORS` neighbours because the node assembled it that way. The caps
//! here are a second line of defence, so that a context built by hand — or by a
//! future caller — cannot push a 400-edge café IP past the model's context window
//! and turn a detection into a backend error.

use crate::clip_chars as clip;
use scg_core::ScoringContext;
use std::fmt::Write as _;

/// Neighbour lines rendered, per section.
pub const MAX_NEIGHBOR_LINES: usize = 8;
/// Hard-signal labels rendered.
pub const MAX_SIGNAL_LINES: usize = 6;
/// Characters of any single id echoed into the prompt. Ids come from ingested
/// data, which is external input.
pub const MAX_ID_CHARS: usize = 48;

/// Tokens to allow for the response.
///
/// Sized for one JSON object with a sentence of rationale, and no more. A generous
/// limit here does not buy better answers — it buys a model that keeps talking past
/// the object, which costs latency on the critical path and occasionally emits a
/// second object for the parser to disambiguate.
pub const MAX_RESPONSE_TOKENS: usize = 220;

/// A prompt in the two parts a chat backend needs.
///
/// Split rather than pre-flattened so the HTTP backend can send real roles and the
/// llama backend can splice into whatever chat template the loaded GGUF expects.
/// Flattening early would mean guessing a template, and the wrong template is a
/// measurable accuracy loss that looks exactly like a bad model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub system: String,
    pub user: String,
}

impl Prompt {
    /// Single-string form for backends with no role concept.
    pub fn flat(&self) -> String {
        format!("{}\n\n{}", self.system, self.user)
    }

    pub fn approx_tokens(&self) -> usize {
        // Deliberately crude: ~4 chars per token. Used only to decide whether a
        // prompt is anywhere near a context limit, never reported as a measurement.
        (self.system.len() + self.user.len()) / 4
    }
}

const SYSTEM: &str = "\
You are a fraud analyst reviewing one entity in a payments graph. Coordinated abuse \
rings share infrastructure: a few accounts on one device, one card across several \
accounts, transactions that cluster. Legitimate users share infrastructure too — \
families share a tablet, offices and cafés share an IP — and shared infrastructure \
at scale (dozens or hundreds of accounts) is almost always infrastructure rather \
than a ring, because one operator can only maintain so many identities.

You are given only what this entity can see: its own edges, what its neighbours have \
disclosed about themselves, and how many hops away the nearest confirmed evidence is. \
A `Chargeback` or `ManualReport` is confirmed evidence; everything else is \
circumstantial.

Reply with one JSON object and nothing else:
{\"fraud_score\": <number 0.0-1.0>, \"rationale\": \"<one sentence>\", \"signals\": [\"<short tag>\", ...]}

`fraud_score` is how strongly this entity's own neighbourhood indicates participation \
in a coordinated ring. If the neighbourhood does not give you enough to judge, do not \
invent a number — reply instead with:
{\"needs_review\": true, \"rationale\": \"<what is missing>\"}";

/// Render the context a node assembled about itself.
pub fn build(ctx: &ScoringContext) -> Prompt {
    let mut u = String::with_capacity(768);

    let _ = writeln!(
        u,
        "Entity: {} ({})",
        clip(&ctx.node_id, MAX_ID_CHARS),
        ctx.entity_type.as_str()
    );
    let _ = writeln!(u, "Current belief: {:.2}", ctx.current_confidence);
    let _ = writeln!(u, "Observed for: {:.0}s", ctx.age_secs);
    let _ = writeln!(u, "What changed: {}", clip(&ctx.trigger, 160));

    let _ = write!(u, "Edges: {}", ctx.degree);
    if !ctx.edge_histogram.is_empty() {
        let parts: Vec<String> = ctx
            .edge_histogram
            .iter()
            .map(|(kind, n)| format!("{kind}={n}"))
            .collect();
        let _ = write!(u, " ({})", parts.join(", "));
    }
    let _ = writeln!(u);

    // Only reported for entity types where it means something. A `User`'s
    // `fan_in.users` is structurally always zero, and printing "shared with 0
    // users" for every account in the graph is an invitation to read absence of a
    // signal as evidence of innocence.
    if let Some(edge) = ctx.entity_type.aggregating_edge() {
        let _ = writeln!(
            u,
            "Accounts sharing this {} ({}): {}",
            ctx.entity_type.as_str().to_lowercase(),
            edge.as_str(),
            ctx.fan_in.users
        );
    }

    if ctx.hard_signals.is_empty() {
        let _ = writeln!(u, "Confirmed evidence on this entity: none");
    } else {
        let shown: Vec<&str> = ctx
            .hard_signals
            .iter()
            .map(String::as_str)
            .take(MAX_SIGNAL_LINES)
            .collect();
        let extra = ctx.hard_signals.len().saturating_sub(shown.len());
        let _ = write!(u, "Confirmed evidence on this entity: {}", shown.join(", "));
        if extra > 0 {
            let _ = write!(u, " (+{extra} more)");
        }
        let _ = writeln!(u);
    }

    let _ = writeln!(
        u,
        "Nearest confirmed evidence: {}",
        match ctx.hard_evidence_hops {
            Some(0) => "on this entity".to_string(),
            Some(1) => "1 hop away".to_string(),
            Some(h) => format!("{h} hops away"),
            // Phrased as a limit of knowledge rather than as a fact, because that is
            // what it is: hop counts propagate, so `None` can mean "no evidence
            // exists nearby" or "it has not reached here yet".
            None => "none known within reach".to_string(),
        }
    );

    write_neighbors(&mut u, "Neighbours", &ctx.suspicious_neighbors);
    write_neighbors(
        &mut u,
        "Structurally similar entities (inferred, not observed)",
        &ctx.implicit_links,
    );

    let _ = write!(u, "\nScore this entity.");

    Prompt {
        system: SYSTEM.to_string(),
        user: u,
    }
}

fn write_neighbors(out: &mut String, heading: &str, refs: &[scg_core::NeighborRef]) {
    if refs.is_empty() {
        return;
    }
    let _ = writeln!(out, "{heading}:");
    for n in refs.iter().take(MAX_NEIGHBOR_LINES) {
        let _ = write!(
            out,
            "  - {} ({}) belief {:.2} via {}",
            clip(&n.id, MAX_ID_CHARS),
            n.entity_type.as_str(),
            n.belief,
            n.via.as_str()
        );
        // Present only when the neighbour actually disclosed it. A missing
        // disclosure and a disclosed zero are different facts and are printed
        // differently.
        if let Some(fan) = n.fan_in_users {
            let _ = write!(out, ", shared with {fan} accounts");
        }
        let _ = writeln!(out);
    }
    let extra = refs.len().saturating_sub(MAX_NEIGHBOR_LINES);
    if extra > 0 {
        let _ = writeln!(out, "  - (+{extra} more not shown)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scg_core::{EdgeType, EntityType, FanIn, NeighborRef, ScoringContext};
    use std::collections::BTreeMap;

    fn ctx(entity_type: EntityType) -> ScoringContext {
        let mut edge_histogram = BTreeMap::new();
        edge_histogram.insert("UsedDevice".to_string(), 3);
        ScoringContext {
            node_id: "D-77".to_string(),
            entity_type,
            current_confidence: 0.31,
            trigger: "neighbour U-9 raised belief to 0.52".to_string(),
            degree: 3,
            edge_histogram,
            fan_in: FanIn {
                users: 4,
                ..FanIn::default()
            },
            suspicious_neighbors: vec![NeighborRef {
                id: "U-9".to_string(),
                entity_type: EntityType::User,
                belief: 0.52,
                via: EdgeType::UsedDevice,
                fan_in_users: None,
            }],
            hard_signals: vec![],
            hard_evidence_hops: Some(2),
            implicit_links: vec![],
            local_pressure: 0.4,
            age_secs: 120.0,
        }
    }

    #[test]
    fn the_prompt_contains_the_context_a_decision_needs() {
        let p = build(&ctx(EntityType::Device));
        assert!(p.user.contains("D-77"));
        assert!(p.user.contains("Device"));
        assert!(p.user.contains("2 hops away"));
        assert!(p.user.contains("Accounts sharing this device"));
        assert!(p.user.contains("U-9"));
        assert!(p.system.contains("fraud_score"));
        assert!(p.system.contains("needs_review"));
    }

    #[test]
    fn the_prompt_never_states_the_scoring_function() {
        // Guards the methodology, not the text. If a weight or the ceiling ever
        // shows up in the prompt, the model column in the eval report stops being
        // independent of the rule column and the comparison is worthless.
        let p = build(&ctx(EntityType::Device));
        let full = p.flat();
        for leak in [
            "0.45",
            "0.18",
            "0.22",
            "UNCORROBORATED",
            "ceiling",
            "threshold",
        ] {
            assert!(
                !full.contains(leak),
                "the prompt leaks the rule engine's scoring policy: {leak:?}"
            );
        }
    }

    #[test]
    fn a_users_meaningless_fan_in_is_not_rendered() {
        // `fan_in.users` is structurally zero for a User. Printing it would offer a
        // number that reads as evidence and is not one.
        let p = build(&ctx(EntityType::User));
        assert!(!p.user.contains("Accounts sharing this user"));
    }

    #[test]
    fn missing_evidence_is_phrased_as_a_limit_of_knowledge() {
        let mut c = ctx(EntityType::Device);
        c.hard_evidence_hops = None;
        let p = build(&c);
        assert!(p.user.contains("none known within reach"), "{}", p.user);
    }

    #[test]
    fn oversized_input_cannot_grow_the_prompt_without_bound() {
        let mut c = ctx(EntityType::Device);
        // A multi-byte id, because the byte-slicing version of `clip` panics on one
        // and ids arrive from ingested data.
        c.node_id = "Ünicode-device-".repeat(40);
        c.trigger = "x".repeat(4_000);
        c.suspicious_neighbors = (0..200)
            .map(|i| NeighborRef {
                id: format!("U-{i}"),
                entity_type: EntityType::User,
                belief: 0.5,
                via: EdgeType::UsedDevice,
                fan_in_users: Some(i),
            })
            .collect();
        let p = build(&c);
        assert!(p.user.contains("(+192 more not shown)"), "{}", p.user);
        // Bounded on `user` specifically: that is the half this module's caps
        // control. `system` is a constant, and its size is an authoring decision
        // rather than something ingested data can inflate.
        assert!(p.user.len() < 2_000, "{}", p.user.len());
    }
}
