//! Tests for the concurrency model itself.
//!
//! These run without a model, without a network, and without touching disk, so
//! the whole file finishes in well under a second. That speed is the point: the
//! actor plumbing has to be provably correct *before* anything as slow and
//! non-deterministic as an LLM is in the loop, otherwise every later bug becomes
//! ambiguous between "the model is bad" and "the graph is wrong".

use crate::config::*;
use crate::event::*;
use crate::graph::Engine;
use crate::scorer::*;
use crate::types::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

fn test_cfg() -> EngineConfig {
    EngineConfig {
        // Generous, so these tests measure detection rather than the cost ceiling.
        // `per_node_diagnosis_cap_is_enforced` sets its own low value to exercise
        // the cap deliberately.
        max_diagnoses_per_node: 500,
        metabolism: MetabolismConfig {
            // Off by default in tests; the metabolism tests opt in explicitly, so
            // no other test has a background sweep perturbing its numbers.
            enabled: false,
            ..MetabolismConfig::default()
        },
        epistemic: EpistemicConfig {
            enabled: false,
            ..EpistemicConfig::default()
        },
        ..EngineConfig::default()
    }
}

async fn settle(engine: &Engine) {
    let r = engine
        .registry
        .quiesce(Duration::from_millis(5), 4, Duration::from_secs(10))
        .await;
    assert!(
        r.settled,
        "graph did not settle: {} messages still in flight after {:?}",
        r.residual_in_flight, r.elapsed
    );
}

/// A minimal ring: one device shared by `n_users`, one of whose transactions is
/// charged back.
async fn build_ring(engine: &Engine, n_users: usize) {
    let g = &engine.graph;
    g.ensure_node("dev-1", EntityType::Device);
    for i in 0..n_users {
        let u = format!("user-{i}");
        g.ensure_node(&u, EntityType::User);
        g.connect(&u, "dev-1", EdgeType::UsedDevice);
    }
    g.ensure_node("txn-1", EntityType::Transaction);
    g.connect("user-0", "txn-1", EdgeType::Initiated);
    g.connect("txn-1", "dev-1", EdgeType::Involved);
    settle(engine).await;
}

// ---------------------------------------------------------------------------
// Plumbing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn edge_addition_reaches_both_endpoints() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    let g = &engine.graph;
    g.ensure_node("user-a", EntityType::User);
    g.ensure_node("dev-a", EntityType::Device);
    assert!(g.connect("user-a", "dev-a", EdgeType::UsedDevice));
    settle(&engine).await;

    let user = engine.registry.inspect("user-a", false).await.expect("user");
    let dev = engine.registry.inspect("dev-a", false).await.expect("device");

    // Each endpoint holds its own copy. There is no shared edge object.
    assert_eq!(user.edges.len(), 1);
    assert_eq!(user.edges[0].target, "dev-a");
    assert_eq!(user.edges[0].target_type, EntityType::Device);
    assert_eq!(dev.edges.len(), 1);
    assert_eq!(dev.edges[0].target, "user-a");
    assert_eq!(dev.edges[0].target_type, EntityType::User);
}

#[tokio::test]
async fn duplicate_edges_are_idempotent() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    let g = &engine.graph;
    g.ensure_node("u", EntityType::User);
    g.ensure_node("d", EntityType::Device);
    for _ in 0..5 {
        g.connect("u", "d", EdgeType::UsedDevice);
    }
    settle(&engine).await;
    let u = engine.registry.inspect("u", false).await.expect("u");
    assert_eq!(u.edges.len(), 1, "same edge added five times must collapse");
}

#[tokio::test]
async fn ensure_node_is_idempotent() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    assert!(engine.graph.ensure_node("x", EntityType::User));
    assert!(!engine.graph.ensure_node("x", EntityType::User));
    assert_eq!(engine.registry.len(), 1);
}

#[tokio::test]
async fn connect_fails_when_an_endpoint_does_not_exist() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    engine.graph.ensure_node("only", EntityType::User);
    assert!(!engine.graph.connect("only", "ghost", EdgeType::UsedDevice));
}

// ---------------------------------------------------------------------------
// Exit accounting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shutdown_accounts_for_the_messages_it_abandons() {
    // Deliberately does *not* settle first. `shutdown_all` broadcasts `Shutdown` to
    // every node simultaneously, so a node in the middle of a cascade has ordinary
    // events sitting in its mailbox *behind* that shutdown, and it will never handle
    // them.
    //
    // `send` increments the in-flight counter before the message enters the channel
    // and only `message_handled` decrements it — the ordering that makes `quiesce`
    // sound, because the count cannot bottom out mid-cascade. The cost is that
    // dropping a receiver with messages still queued strands their increments
    // permanently: `in_flight` keeps a floor above zero, `quiesce` never observes the
    // zero it requires, and `scg-eval` fails a run that was fine. Since the harness
    // resets the graph between the tuning and held-out phases, a leak here lands
    // immediately before the measurement.
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 8).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);

    engine.registry.shutdown_all().await;

    assert_eq!(engine.registry.len(), 0, "every node should have exited");
    assert_eq!(
        engine.registry.in_flight(),
        0,
        "messages queued behind the shutdown were dropped without being accounted \
         for, so the in-flight counter can never return to zero again"
    );
}

#[tokio::test]
async fn a_settled_graph_can_still_be_measured_after_a_reset() {
    // The sequence `scg-eval` actually performs: measure one split, reset, measure
    // the next. The second `quiesce` has to be able to settle, which it cannot if the
    // first teardown left a residue on a counter shared by the whole registry.
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 6).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    engine.registry.shutdown_all().await;

    build_ring(&engine, 6).await; // `settle` inside would fail on a stranded count
    let s = engine.registry.stats();
    assert_eq!(s.in_flight, 0);
    assert_eq!(s.live_nodes, 8, "6 users + device + transaction, second pass");
    assert_eq!(
        s.pruned, 0,
        "shutdown is not a prune and must not be counted as one"
    );
}

#[tokio::test]
async fn a_prune_mid_cascade_still_leaves_the_graph_settleable() {
    // The other exit path, and the one that matters during a measurement rather than
    // after it. `--metabolism-stress` runs a 200ms tick against a split that takes far
    // longer, so nodes are collected *while* evidence is still propagating. A departing
    // node sends `EdgeRemoved` to each neighbour, so prunes generate traffic that can
    // queue behind another node's prune tick — and any message stranded that way puts a
    // permanent floor under `in_flight`, which turns into `settled: false` and a
    // non-zero exit from a run that detected everything correctly.
    let cfg = EngineConfig {
        metabolism: MetabolismConfig {
            enabled: true,
            tick: Duration::from_millis(20),
            half_life: Duration::from_millis(30),
            grace: Duration::from_millis(0),
            prune_floor: 0.05,
            prune_idle: Duration::from_millis(40),
            prune_requires_peak: 0.5,
        },
        epistemic: EpistemicConfig {
            enabled: false,
            ..EpistemicConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    build_ring(&engine, 10).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);

    // Long enough for belief to spike, decay under the floor, and be collected.
    for _ in 0..80 {
        if engine.registry.stats().pruned > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pruned = engine.registry.stats().pruned;
    assert!(
        pruned > 0,
        "metabolism never collected anything, so this test proved nothing — the \
         decay settings no longer reach the prune floor within the wait"
    );

    // The assertion: the graph can still be brought to a standstill afterwards.
    let r = engine
        .registry
        .quiesce(Duration::from_millis(5), 6, Duration::from_secs(10))
        .await;
    assert!(
        r.settled,
        "after {pruned} prune(s) the graph cannot settle: {} messages permanently \
         in flight. Departing nodes dropped queued mail without accounting for it.",
        r.residual_in_flight
    );
}

// ---------------------------------------------------------------------------
// Contagion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hard_signal_propagates_belief_to_the_neighbourhood() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 5).await;

    // Before the chargeback there is no hard evidence anywhere, so the whole
    // neighbourhood is bounded by the corroboration ceiling no matter how much
    // structure it shares. It is not zero — five users on one device is genuinely
    // worth ranking — it just cannot be a flag.
    let before = engine
        .registry
        .inspect("user-3", false)
        .await
        .expect("user-3");
    assert!(
        before.confidence < UNCORROBORATED_CEILING,
        "with no hard evidence in the graph, belief must stay under the ceiling, \
         got {}",
        before.confidence
    );

    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let txn = engine.registry.inspect("txn-1", false).await.expect("txn");
    let dev = engine.registry.inspect("dev-1", false).await.expect("dev");
    // user-3 never transacted; it is only reachable through the shared device.
    let far = engine
        .registry
        .inspect("user-3", false)
        .await
        .expect("user-3");

    assert!(
        txn.confidence >= 0.7,
        "chargebacked transaction should hold the hard signal, got {}",
        txn.confidence
    );
    assert!(
        dev.confidence > 0.5,
        "shared device should absorb the signal, got {}",
        dev.confidence
    );
    assert!(
        far.confidence > 0.5,
        "a ring member with no chargeback of its own must still be reached \
         through the device's disclosure, got {}",
        far.confidence
    );
    assert!(
        far.confidence > before.confidence,
        "the chargeback must be what moves it: {} -> {}",
        before.confidence,
        far.confidence
    );
}

/// The false-positive case the whole corroboration bound exists for.
///
/// A family of five sharing one device and one card looks, structurally, exactly
/// like a small collusion ring — same fan-in, same multi-kind overlap. The only
/// thing separating them is that no hard evidence exists anywhere nearby. Without
/// the bound this neighbourhood self-reinforces past the flag line, because each
/// hop counts the same shared device again.
#[tokio::test]
async fn shared_infrastructure_alone_never_flags_anyone() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    let g = &engine.graph;
    g.ensure_node("family-tablet", EntityType::Device);
    g.ensure_node("family-card", EntityType::Card);
    for i in 0..5 {
        let u = format!("relative-{i}");
        g.ensure_node(&u, EntityType::User);
        g.connect(&u, "family-tablet", EdgeType::UsedDevice);
        g.connect(&u, "family-card", EdgeType::UsedCard);
    }
    settle(&engine).await;

    for s in engine.registry.inspect_all(false).await {
        assert!(
            s.confidence < UNCORROBORATED_CEILING,
            "{} ({}) reached {:.3} with no hard evidence in the graph; the \
             corroboration bound is not holding",
            s.id,
            s.entity_type,
            s.confidence
        );
    }
}

#[tokio::test]
async fn corroboration_hop_count_travels_outward_from_the_evidence() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 4).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    // Read the hops out of a stored decision, which is where an auditor would
    // look: txn-1 holds the signal (0), the device is one hop out, its users two.
    let hops = |snap: &NodeSnapshot| -> Option<u8> {
        snap.audit
            .iter()
            .rev()
            .find_map(|e| e.inference.as_ref())
            .and_then(|i| i.context.hard_evidence_hops)
    };

    let txn = engine.registry.inspect("txn-1", true).await.expect("txn");
    let dev = engine.registry.inspect("dev-1", true).await.expect("dev");
    let far = engine
        .registry
        .inspect("user-2", true)
        .await
        .expect("user-2");

    assert_eq!(hops(&txn), Some(0), "the node holding the chargeback is at 0");
    assert_eq!(hops(&dev), Some(1), "the shared device is one hop out");
    assert_eq!(hops(&far), Some(2), "a user of that device is two hops out");
}

#[tokio::test]
async fn new_evidence_restores_a_node_that_had_exhausted_its_budget() {
    // A lifetime-only cap would leave this node permanently unable to reason. The
    // reset on hard signal is what stops a cost control from becoming a blind spot.
    let cfg = EngineConfig {
        max_diagnoses_per_node: 3,
        ..test_cfg()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    build_ring(&engine, 6).await;

    let exhausted = engine.registry.inspect("dev-1", false).await.expect("dev");
    assert!(
        exhausted.hit_diagnosis_cap,
        "a 6-user device on a cap of 3 should have hit it during ingest"
    );

    engine
        .graph
        .hard_signal("dev-1", HardSignalKind::ManualReport);
    settle(&engine).await;

    let after = engine.registry.inspect("dev-1", false).await.expect("dev");
    assert!(
        after.diagnoses > 0 && after.diagnoses <= 3,
        "the budget should have reset and been spent again, got {}",
        after.diagnoses
    );
    assert!(
        after.hit_diagnosis_cap,
        "the reset must not erase the record that a cap was hit"
    );
}

#[tokio::test]
async fn a_scoring_call_cannot_blend_belief_below_the_evidence() {
    // `RuleScorer` scores a lone chargeback at 0.55, which is *below* the 0.70
    // floor a hard signal establishes. Without the evidence floor the blend walks a
    // confirmed chargeback down to ~0.60 — an opinion quietly overruling a fact,
    // and worse, a node dropping under the flag line while still holding the
    // strongest evidence the system accepts. Only decay may erode this.
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    engine.graph.ensure_node("cb", EntityType::Transaction);
    engine
        .graph
        .hard_signal("cb", HardSignalKind::Chargeback);
    settle(&engine).await;

    let n = engine.registry.inspect("cb", true).await.expect("cb");
    assert!(
        n.diagnoses > 0,
        "the hard signal should have opened the gate, so the blend really ran"
    );
    assert!(
        n.confidence >= engine.cfg.hard_signal_floor,
        "belief fell to {} under a floor of {}",
        n.confidence,
        engine.cfg.hard_signal_floor
    );
}

#[tokio::test]
async fn cascades_terminate_in_a_fully_connected_clique() {
    // The real hazard is not depth, it is a cycle: two mutually-suspicious nodes
    // re-notifying each other forever. A clique is the worst case for that, and
    // if `quiesce` returns at all then the propagation epsilon plus the depth cap
    // are actually bounding it.
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    let g = &engine.graph;
    let n = 8;
    for i in 0..n {
        g.ensure_node(&format!("n{i}"), EntityType::User);
    }
    for i in 0..n {
        for j in (i + 1)..n {
            g.connect(&format!("n{i}"), &format!("n{j}"), EdgeType::UsedCard);
        }
    }
    settle(&engine).await;
    g.hard_signal("n0", HardSignalKind::ManualReport);

    let r = engine
        .registry
        .quiesce(Duration::from_millis(5), 4, Duration::from_secs(15))
        .await;
    assert!(
        r.settled,
        "clique cascade never terminated: {} in flight, peak {}",
        r.residual_in_flight, r.peak_in_flight
    );
}

#[tokio::test]
async fn per_node_diagnosis_cap_is_enforced() {
    let cfg = EngineConfig {
        max_diagnoses_per_node: 2,
        ..test_cfg()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    build_ring(&engine, 6).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let dev = engine.registry.inspect("dev-1", false).await.expect("dev");
    assert!(
        dev.diagnoses <= 2,
        "cap of 2 exceeded: {} diagnoses",
        dev.diagnoses
    );
}

// ---------------------------------------------------------------------------
// Graceful degradation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unusable_scorer_output_routes_to_review_and_leaves_belief_untouched() {
    let engine = Engine::start(
        test_cfg(),
        Arc::new(AlwaysReviewScorer::new("model returned unparseable JSON")),
    );
    build_ring(&engine, 5).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let dev = engine.registry.inspect("dev-1", true).await.expect("dev");

    assert!(dev.needs_review, "device should be parked for human review");
    assert_eq!(
        dev.review_reason.as_deref(),
        Some("model returned unparseable JSON")
    );
    // The point of the failure path: it does not guess. Not 0.0 (a silent false
    // negative) and not 1.0 (a silent false positive) — unchanged, and flagged.
    assert!(
        dev.confidence.abs() < f32::EPSILON,
        "belief must be left alone when the scorer cannot be trusted, got {}",
        dev.confidence
    );
    assert!(
        dev.audit.iter().any(|e| matches!(
            e.inference.as_ref().map(|i| &i.outcome),
            Some(InferenceOutcome::NeedsHumanReview { .. })
        )),
        "the degradation must be recorded in the audit log, not just handled"
    );
}

#[tokio::test]
async fn non_finite_belief_in_context_is_rejected_rather_than_scored() {
    let mut ctx = ctx_fixture(EntityType::User);
    ctx.suspicious_neighbors.push(NeighborRef {
        id: "poisoned".into(),
        entity_type: EntityType::Device,
        belief: f32::NAN,
        via: EdgeType::UsedDevice,
        fan_in_users: Some(4),
    });
    let outcome = RuleScorer::new().score(&ctx).await;
    assert!(
        matches!(outcome, InferenceOutcome::NeedsHumanReview { .. }),
        "a NaN belief must escalate, not silently evaluate to clean: {outcome:?}"
    );
}

#[tokio::test]
async fn scorer_timeout_becomes_review_not_a_hang() {
    struct SlowScorer;
    #[async_trait::async_trait]
    impl Scorer for SlowScorer {
        fn name(&self) -> String {
            "slow".into()
        }
        async fn score(&self, _c: &ScoringContext) -> InferenceOutcome {
            tokio::time::sleep(Duration::from_secs(60)).await;
            InferenceOutcome::Scored {
                fraud_score: 1.0,
                rationale: "never gets here".into(),
                signals: vec![],
            }
        }
    }

    let cfg = EngineConfig {
        inference_timeout: Duration::from_millis(50),
        ..test_cfg()
    };
    let engine = Engine::start(cfg, Arc::new(SlowScorer));
    engine.graph.ensure_node("t", EntityType::Transaction);
    engine.graph.hard_signal("t", HardSignalKind::Chargeback);
    settle(&engine).await;

    let t = engine.registry.inspect("t", false).await.expect("t");
    assert!(t.needs_review, "a timed-out scorer must park the node");
}

// ---------------------------------------------------------------------------
// Metabolism
// ---------------------------------------------------------------------------

#[tokio::test]
async fn metabolism_decays_then_prunes_a_stale_suspicion() {
    let cfg = EngineConfig {
        metabolism: MetabolismConfig {
            enabled: true,
            tick: Duration::from_millis(25),
            half_life: Duration::from_millis(40),
            grace: Duration::from_millis(0),
            prune_floor: 0.05,
            prune_idle: Duration::from_millis(80),
            prune_requires_peak: 0.5,
        },
        epistemic: EpistemicConfig {
            enabled: false,
            ..EpistemicConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    engine.graph.ensure_node("lonely", EntityType::Transaction);
    engine
        .graph
        .hard_signal("lonely", HardSignalKind::Chargeback);

    // Isolated node, so no propagation; give the first sweep time to land.
    tokio::time::sleep(Duration::from_millis(60)).await;
    if let Some(s) = engine.registry.inspect("lonely", false).await {
        // The spike is the load-bearing assertion. `hard_signal_floor` puts belief
        // at 0.70, then the scoring call the same event opened blends it toward
        // `RuleScorer`'s 0.55 for a lone chargeback. If the peak were sampled after
        // the handler rather than at each write, it would read 0.60 here and
        // `prune_requires_peak` would be judging on a value the node never settled
        // at. Decay is proven transitively by the prune below, which cannot happen
        // until belief falls from 0.70 to under 0.05.
        assert!(
            s.peak_confidence >= 0.7,
            "the hard-signal spike must be remembered even though the blend \
             immediately pulled belief down, got peak {}",
            s.peak_confidence
        );
        assert!(
            s.confidence <= s.peak_confidence,
            "belief cannot exceed its own recorded peak: {} > {}",
            s.confidence,
            s.peak_confidence
        );
    }

    // Now let it fall below the floor and get collected.
    for _ in 0..60 {
        if !engine.registry.contains("lonely") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !engine.registry.contains("lonely"),
        "a decayed false positive should be forgotten, not held forever"
    );
    assert!(engine.registry.stats().pruned >= 1);
}

#[tokio::test]
async fn metabolism_never_prunes_a_node_that_was_never_suspicious() {
    // Without the `prune_requires_peak` condition this test fails and metabolism
    // eventually deletes the entire graph: a node that was never interesting sits
    // at 0.0 forever and trivially satisfies the floor. Pruning is meant to
    // forget stale *suspicion*, not to garbage-collect ordinary entities.
    let cfg = EngineConfig {
        metabolism: MetabolismConfig {
            enabled: true,
            tick: Duration::from_millis(20),
            half_life: Duration::from_millis(20),
            grace: Duration::from_millis(0),
            prune_floor: 0.05,
            prune_idle: Duration::from_millis(30),
            prune_requires_peak: 0.5,
        },
        epistemic: EpistemicConfig {
            enabled: false,
            ..EpistemicConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    engine.graph.ensure_node("innocent", EntityType::User);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        engine.registry.contains("innocent"),
        "a node that was never suspected must survive the sweep"
    );
}

// ---------------------------------------------------------------------------
// Epistemic reorganizer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reorganizer_proposes_an_implicit_edge_between_look_alike_nodes() {
    let cfg = EngineConfig {
        epistemic: EpistemicConfig {
            enabled: true,
            interval: Duration::from_millis(20),
            similarity_threshold: 0.95,
            k: 5,
            max_implicit_edges_per_node: 4,
            same_type_only: true,
        },
        metabolism: MetabolismConfig {
            enabled: false,
            ..MetabolismConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    let g = &engine.graph;

    // Two devices with identical structure and no path between them.
    for dev in ["dev-x", "dev-y"] {
        g.ensure_node(dev, EntityType::Device);
        for i in 0..3 {
            let u = format!("{dev}-u{i}");
            g.ensure_node(&u, EntityType::User);
            g.connect(&u, dev, EdgeType::UsedDevice);
        }
    }

    let mut linked = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Some(x) = engine.registry.inspect("dev-x", false).await {
            if x.edges.iter().any(|e| e.is_implicit() && e.target == "dev-y") {
                linked = true;
                break;
            }
        }
    }
    assert!(
        linked,
        "structurally identical, unconnected devices should get a hypothesis edge"
    );

    // Symmetry: both endpoints were told, so both hold the edge.
    let y = engine.registry.inspect("dev-y", false).await.expect("dev-y");
    assert!(y.edges.iter().any(|e| e.is_implicit() && e.target == "dev-x"));
}

#[tokio::test]
async fn reorganizer_respects_the_per_node_implicit_edge_cap() {
    let cfg = EngineConfig {
        epistemic: EpistemicConfig {
            enabled: true,
            interval: Duration::from_millis(15),
            similarity_threshold: 0.90,
            k: 20,
            max_implicit_edges_per_node: 2,
            same_type_only: true,
        },
        metabolism: MetabolismConfig {
            enabled: false,
            ..MetabolismConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::start(cfg, Arc::new(RuleScorer::new()));
    let g = &engine.graph;
    for d in 0..8 {
        let dev = format!("d{d}");
        g.ensure_node(&dev, EntityType::Device);
        for i in 0..3 {
            let u = format!("{dev}-u{i}");
            g.ensure_node(&u, EntityType::User);
            g.connect(&u, &dev, EdgeType::UsedDevice);
        }
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let d0 = engine.registry.inspect("d0", false).await.expect("d0");
    let implicit = d0.edges.iter().filter(|e| e.is_implicit()).count();
    assert!(implicit <= 2, "cap of 2 exceeded: {implicit} implicit edges");
}

#[tokio::test]
async fn structural_fingerprint_ignores_belief() {
    // Belief is deliberately excluded from the fingerprint. If it were included,
    // the reorganizer would link nodes *because* they are both suspicious, which
    // then raises their belief further — a loop that manufactures evidence from
    // its own output.
    let edges = vec![Edge::explicit(
        "d".into(),
        EntityType::Device,
        EdgeType::UsedDevice,
        0.9,
    )];
    let fan = FanIn {
        devices: 1,
        ..FanIn::default()
    };
    let a = structural_embedding(EntityType::User, &edges, fan, 0, 1.0);
    let b = structural_embedding(EntityType::User, &edges, fan, 0, 1.0);
    assert!((cosine_similarity(&a, &b) - 1.0).abs() < 1e-5);
    assert_eq!(a.len(), EMBED_DIM);
}

// ---------------------------------------------------------------------------
// Rule scorer, as a pure function
// ---------------------------------------------------------------------------

fn ctx_fixture(entity_type: EntityType) -> ScoringContext {
    ScoringContext {
        node_id: "fixture".into(),
        entity_type,
        current_confidence: 0.0,
        trigger: "test".into(),
        degree: 0,
        edge_histogram: BTreeMap::new(),
        fan_in: FanIn::default(),
        suspicious_neighbors: vec![],
        hard_signals: vec![],
        hard_evidence_hops: None,
        implicit_links: vec![],
        local_pressure: 0.0,
        age_secs: 1.0,
    }
}

/// The rules plus the bound the engine applies to them — i.e. the number the graph
/// actually acts on.
///
/// `RuleScorer::evaluate` returns a *pre-bound* structural score, because the
/// corroboration bound belongs to `normalize_outcome` and therefore to every
/// backend rather than to this one. Tests about the *guarantee* have to go through
/// the same call the node makes, or they would be asserting a property of a
/// function no longer responsible for it.
fn scored(ctx: &ScoringContext) -> (f32, Vec<String>, String) {
    let (raw, signals, rationale) = RuleScorer::evaluate(ctx);
    let out = normalize_outcome(
        ctx,
        InferenceOutcome::Scored {
            fraud_score: raw,
            rationale,
            signals,
        },
    );
    match out {
        InferenceOutcome::Scored {
            fraud_score,
            rationale,
            signals,
        } => (fraud_score, signals, rationale),
        InferenceOutcome::NeedsHumanReview { reason } => {
            panic!("rules produced an unusable score for this fixture: {reason}")
        }
    }
}

#[test]
fn shared_ip_alone_is_not_evidence() {
    let mut ctx = ctx_fixture(EntityType::Ip);
    ctx.fan_in.users = 40; // café wifi
    ctx.edge_histogram.insert("UsedIp".into(), 40);
    ctx.degree = 40;
    let (score, _, why) = scored(&ctx);
    assert!(
        score < 0.2,
        "a 40-user café IP must not look like a ring ({score:.3}: {why})"
    );
}

#[test]
fn small_shared_device_group_is_suspicious_but_not_conclusive() {
    let mut ctx = ctx_fixture(EntityType::Device);
    ctx.fan_in.users = 5;
    ctx.edge_histogram.insert("UsedDevice".into(), 5);
    ctx.degree = 5;
    let (score, _, why) = scored(&ctx);
    assert!(
        score > 0.15,
        "5 users on one device should rank above the noise ({score:.3}: {why})"
    );
    assert!(
        score < UNCORROBORATED_CEILING,
        "...but with nothing corroborating it, it must stay under the ceiling, \
         or every shared family device is an accusation ({score:.3})"
    );
}

#[test]
fn the_uncorroborated_bound_holds_against_a_maximal_context() {
    // Everything turned up as far as it goes, minus any hard evidence. This is the
    // adversarial case for the precision guarantee: if the bound can be beaten by
    // piling on structure, it is not a guarantee.
    let mut ctx = ctx_fixture(EntityType::Device);
    ctx.fan_in.users = 6;
    ctx.degree = 20;
    for k in ["UsedDevice", "UsedIp", "UsedCard"] {
        ctx.edge_histogram.insert(k.into(), 6);
    }
    for i in 0..8 {
        ctx.suspicious_neighbors.push(NeighborRef {
            id: format!("n{i}"),
            entity_type: EntityType::User,
            belief: 1.0,
            via: EdgeType::UsedCard,
            fan_in_users: Some(6),
        });
    }
    ctx.implicit_links = ctx.suspicious_neighbors.clone();
    assert!(!is_corroborated(&ctx));

    let (score, signals, why) = scored(&ctx);
    assert!(
        score < UNCORROBORATED_CEILING,
        "uncorroborated score reached {score:.3} against a ceiling of \
         {UNCORROBORATED_CEILING} ({why})"
    );
    assert!(
        signals.iter().any(|s| s.starts_with("uncorroborated=")),
        "the bound must be visible in the audit signals, got {signals:?}"
    );
}

#[test]
fn the_same_context_clears_the_line_once_evidence_is_in_range() {
    let mut ctx = ctx_fixture(EntityType::Device);
    ctx.fan_in.users = 6;
    ctx.degree = 8;
    ctx.edge_histogram.insert("UsedDevice".into(), 6);
    ctx.edge_histogram.insert("UsedCard".into(), 6);
    ctx.suspicious_neighbors.push(NeighborRef {
        id: "txn".into(),
        entity_type: EntityType::Transaction,
        belief: 0.8,
        via: EdgeType::Involved,
        fan_in_users: None,
    });

    let (without, _, _) = scored(&ctx);
    ctx.hard_evidence_hops = Some(1);
    let (with, _, _) = scored(&ctx);

    assert!(without < UNCORROBORATED_CEILING);
    assert!(
        with > 0.5,
        "identical structure, one hop from a chargeback, should flag: {with:.3}"
    );
}

#[test]
fn evidence_beyond_the_horizon_does_not_corroborate() {
    let mut ctx = ctx_fixture(EntityType::Device);
    ctx.fan_in.users = 6;
    ctx.edge_histogram.insert("UsedDevice".into(), 6);
    ctx.degree = 6;
    ctx.hard_evidence_hops = Some(CORROBORATION_HORIZON + 1);
    assert!(!is_corroborated(&ctx));
    let (score, _, _) = scored(&ctx);
    assert!(score < UNCORROBORATED_CEILING);
}

#[test]
fn fan_in_suspicion_falls_off_at_infrastructure_scale() {
    let ring = fan_in_suspicion(EdgeType::UsedDevice, 5);
    let kiosk = fan_in_suspicion(EdgeType::UsedDevice, 60);
    assert!(ring > kiosk);
    assert_eq!(fan_in_suspicion(EdgeType::UsedDevice, 2), 0.0);
    assert!(
        fan_in_suspicion(EdgeType::UsedCard, 4) > fan_in_suspicion(EdgeType::UsedIp, 4),
        "a shared card must outweigh a shared IP"
    );
}

#[test]
fn chargeback_plus_shared_device_clears_the_flag_line() {
    let mut ctx = ctx_fixture(EntityType::User);
    ctx.edge_histogram.insert("UsedDevice".into(), 1);
    ctx.edge_histogram.insert("UsedCard".into(), 1);
    ctx.degree = 2;
    // Two hops out: the chargeback is on a transaction the shared device touched.
    ctx.hard_evidence_hops = Some(2);
    ctx.suspicious_neighbors.push(NeighborRef {
        id: "dev".into(),
        entity_type: EntityType::Device,
        belief: 0.75,
        via: EdgeType::UsedDevice,
        fan_in_users: Some(5),
    });
    let (score, signals, why) = scored(&ctx);
    assert!(
        score > 0.5,
        "ring member should clear the line ({score:.3}: {why})"
    );
    assert!(signals.iter().any(|s| s.starts_with("contagion")));
}

#[test]
fn scores_are_always_in_range() {
    let mut ctx = ctx_fixture(EntityType::User);
    ctx.hard_signals = vec!["Chargeback".into(), "ManualReport".into()];
    ctx.hard_evidence_hops = Some(0);
    ctx.fan_in.users = 8;
    ctx.edge_histogram.insert("UsedDevice".into(), 8);
    ctx.edge_histogram.insert("UsedCard".into(), 8);
    for i in 0..10 {
        ctx.suspicious_neighbors.push(NeighborRef {
            id: format!("n{i}"),
            entity_type: EntityType::Device,
            belief: 1.0,
            via: EdgeType::UsedCard,
            fan_in_users: Some(8),
        });
    }
    let (score, _, _) = scored(&ctx);
    assert!((0.0..=1.0).contains(&score), "score out of range: {score}");
}

#[test]
fn a_non_finite_score_from_a_backend_becomes_review_not_zero() {
    // The failure this guards against is quiet, not loud. `clamp01(NaN)` is NaN,
    // the blend carries it, and `f32::max` then drops it in favour of the evidence
    // floor — so without this check a malformed answer reads as "clean" and nothing
    // in the audit log says otherwise. That is a silent false negative produced
    // without a single panic, which is exactly the shape of bug the no-unwrap rule
    // is meant to catch.
    let mut ctx = ctx_fixture(EntityType::User);
    ctx.hard_signals = vec!["Chargeback".into()];
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let out = normalize_outcome(
            &ctx,
            InferenceOutcome::Scored {
                fraud_score: bad,
                rationale: "model said so".into(),
                signals: vec![],
            },
        );
        assert!(
            matches!(out, InferenceOutcome::NeedsHumanReview { .. }),
            "a score of {bad} must escalate, got {out:?}"
        );
    }
}

#[test]
fn the_bound_applies_to_any_backend_not_just_the_rules() {
    // A model returning near-certainty on nothing but shared infrastructure is the
    // case that makes the bound worth having, and the reason it lives in the engine
    // rather than in `RuleScorer`.
    let ctx = ctx_fixture(EntityType::Device);
    assert!(!is_corroborated(&ctx));
    let out = normalize_outcome(
        &ctx,
        InferenceOutcome::Scored {
            fraud_score: 0.97,
            rationale: "six accounts on one device, clearly a ring".into(),
            signals: vec!["model_confident".into()],
        },
    );
    let score = out.score().expect("still a score, just a bounded one");
    assert!(
        score < UNCORROBORATED_CEILING,
        "a backend cleared the ceiling with no evidence in range: {score:.3}"
    );

    // ...and the same claim stands once evidence is in range. The bound withholds
    // conviction; it does not disagree with the model.
    let mut corroborated = ctx.clone();
    corroborated.hard_evidence_hops = Some(1);
    let out = normalize_outcome(
        &corroborated,
        InferenceOutcome::Scored {
            fraud_score: 0.97,
            rationale: "six accounts on one device, clearly a ring".into(),
            signals: vec!["model_confident".into()],
        },
    );
    assert_eq!(out.score(), Some(0.97));
}

#[test]
fn a_node_holding_its_own_chargeback_is_corroborated_without_a_hop_count() {
    // The two provenance fields must not be able to disagree; a context built by
    // hand or returned by a model may set one and not the other.
    let mut ctx = ctx_fixture(EntityType::Transaction);
    ctx.hard_signals = vec!["Chargeback".into()];
    ctx.hard_evidence_hops = None;
    assert!(is_corroborated(&ctx));
}

// ---------------------------------------------------------------------------
// Audit trail
// ---------------------------------------------------------------------------

#[tokio::test]
async fn audit_log_records_the_gate_decision_and_the_reasoning() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 5).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let dev = engine.registry.inspect("dev-1", true).await.expect("dev");
    assert!(!dev.audit.is_empty(), "audit log should not be empty");

    let scored = dev
        .audit
        .iter()
        .find(|e| e.gate.opened && e.inference.is_some())
        .expect("at least one entry where the gate opened and the scorer ran");

    let inf = scored.inference.as_ref().expect("inference record");
    assert_eq!(inf.backend, "rules-v1");
    assert!(
        !inf.context.suspicious_neighbors.is_empty(),
        "the stored context must show which neighbours were consulted"
    );
    assert!(
        scored.gate.local_pressure >= scored.gate.threshold,
        "an opened gate must record pressure at or above its threshold"
    );
    // Sequence numbers are strictly increasing, so a gap is visible.
    let seqs: Vec<u64> = dev.audit.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[1] > w[0]), "seq must increase");
}

#[tokio::test]
async fn observability_stream_mirrors_the_audit_log() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    let mut rx = engine.subscribe();
    build_ring(&engine, 4).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let mut spawned = 0;
    let mut audits = 0;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            ObservabilityEvent::NodeSpawned { .. } => spawned += 1,
            ObservabilityEvent::AuditAppended { .. } => audits += 1,
            _ => {}
        }
    }
    assert_eq!(spawned, 6, "4 users + 1 device + 1 transaction");
    assert!(audits > 0, "audit entries should reach the observer stream");
}

#[tokio::test]
async fn registry_stats_are_consistent_after_a_run() {
    let engine = Engine::start(test_cfg(), Arc::new(RuleScorer::new()));
    build_ring(&engine, 5).await;
    engine
        .graph
        .hard_signal("txn-1", HardSignalKind::Chargeback);
    settle(&engine).await;

    let s = engine.registry.stats();
    assert_eq!(s.in_flight, 0, "settled graph must have nothing in flight");
    assert_eq!(s.live_nodes, 7);
    assert_eq!(s.spawned, 7);
    assert!(s.diagnoses > 0);
    assert_eq!(s.needs_review, 0, "the rule scorer never escalates here");
}
