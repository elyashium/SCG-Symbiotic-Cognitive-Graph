//! Server state: one live engine, replaceable.
//!
//! ## What this deliberately does not hold
//!
//! No node data. Not a cache of confidences, not a mirror of the graph, not a
//! last-known-good snapshot. The temptation is real — a dashboard wants a fast
//! `/api/graph`, and keeping a `HashMap<NodeId, f32>` updated from the broadcast
//! stream would make that endpoint nearly free. It would also reintroduce exactly the
//! thing this project argues against: a central structure that other components read
//! instead of asking the nodes. And it would be *wrong* in the ordinary way caches are
//! wrong — silently, whenever an observability event was dropped by a lagging
//! subscriber.
//!
//! So every read goes to the nodes as an `Inspect` message and every node builds its
//! own answer. That is slower per request, and it is the honest implementation.
//!
//! ## Why `RwLock<Arc<Session>>` rather than a fixed `Engine`
//!
//! `/api/scenario` has to tear the graph down and stand a new one up, and the
//! degradation scenario has to do that *with a different scorer*. So the engine is not
//! a fixture of the process; it is a value that gets replaced. Handlers clone the
//! `Arc` out under a short read lock and then work without holding the lock, so a
//! reset never blocks an in-flight request. A request that was mid-flight during a
//! reset finishes against the old graph and finds it empty — which needs no special
//! handling, because an emptied graph answers "no such node", and that is true.

use crate::scenarios::{self, Planted, Scenario};
use scg_core::{
    Engine, EngineConfig, HashingEmbedder, KnowledgeLedger, ObservabilityEvent, Reasoner, Scorer,
};
use scg_ingest::Ingestor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};

/// Bound on how long a scenario request waits for the graph to settle.
///
/// Scenario graphs are tens of nodes, so this is generous by orders of magnitude. It
/// is a bound on a hung request, not a tuning parameter.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);
const SETTLE_POLL: Duration = Duration::from_millis(5);
/// Consecutive zero in-flight readings required before the graph counts as settled.
/// Matches the eval harness, so "settled" means the same thing in the dashboard as
/// in the report.
const SETTLE_STABLE: usize = 6;

/// One running graph and the identity of the backend behind it.
pub struct Session {
    pub engine: Engine,
    /// Uses the running engine's graph and embedder so stored chunks are queryable
    /// by agents in this same generation.
    pub ingestor: Arc<Ingestor>,
    /// Generation-scoped facts and deterministic action proposals. It stores no
    /// unverified document content; fact citations are validated against graph chunks.
    pub knowledge: tokio::sync::Mutex<KnowledgeLedger>,
    /// Same configured reasoner used by bounded agents. It may suggest facts, but
    /// candidates still pass server-side provenance checks and human confirmation.
    pub reasoner: Arc<dyn Reasoner>,
    /// From `Scorer::name()`, so the UI and every audit entry agree on what produced
    /// a score: `"rules"`, `"model:stub-no-model"`,
    /// `"model:llama.cpp:qwen2.5-3b-instruct-q4_k_m:chatml"`.
    pub scorer_name: String,
    /// The spec string that built it.
    pub scorer_spec: String,
    pub scenario: Option<Scenario>,
    /// Set once, immediately after planting.
    ///
    /// `OnceLock` rather than a mutex because a session is planted at most once, and
    /// set-once is the actual invariant. It also keeps the ingest labels immutable
    /// after the fact, which matters: these are the expected-fraudulent ids the UI
    /// compares against, and a field the server could rewrite later is a field that
    /// could be rewritten to match the answer.
    planted: OnceLock<Planted>,
    pub started: Instant,
    /// Increments on every reset. A websocket client that sees this change knows its
    /// deltas belong to a graph that no longer exists.
    pub generation: u64,
}

impl Session {
    pub fn planted(&self) -> Planted {
        self.planted.get().cloned().unwrap_or_default()
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Builds a scorer from a spec string.
///
/// A boxed closure rather than a captured `Arc<dyn Scorer>`, because the degradation
/// scenario needs a *different* backend, so a session swap has to be able to
/// construct one. Boxing also keeps `AppState` free of generics and keeps the
/// `#[cfg]` ladder for optional backends in one place, in `main`.
pub type ScorerBuilder =
    Arc<dyn Fn(&str) -> anyhow::Result<Arc<dyn Scorer>> + Send + Sync + 'static>;

#[derive(Clone)]
pub struct AppState {
    session: Arc<RwLock<Arc<Session>>>,
    build_scorer: ScorerBuilder,
    reasoner: Arc<dyn Reasoner>,
    default_spec: String,
    cfg: Arc<EngineConfig>,
    generation: Arc<AtomicU64>,
}

impl AppState {
    pub fn new(
        cfg: EngineConfig,
        default_spec: String,
        build_scorer: ScorerBuilder,
        reasoner: Arc<dyn Reasoner>,
    ) -> anyhow::Result<Self> {
        let cfg = Arc::new(cfg);
        let generation = Arc::new(AtomicU64::new(0));
        let session = Arc::new(new_session(
            &cfg,
            &default_spec,
            &build_scorer,
            &reasoner,
            generation.fetch_add(1, Ordering::SeqCst),
            None,
        )?);
        Ok(AppState {
            session: Arc::new(RwLock::new(session)),
            build_scorer,
            reasoner,
            default_spec,
            cfg,
            generation,
        })
    }

    /// Clone the current session out. The lock is released before the caller does
    /// anything with it, which is what keeps a reset from blocking readers.
    pub async fn session(&self) -> Arc<Session> {
        Arc::clone(&*self.session.read().await)
    }

    pub fn default_spec(&self) -> &str {
        &self.default_spec
    }

    /// Subscribe to the current session's observability stream, with the generation
    /// it belongs to.
    ///
    /// A websocket holds a receiver for one session. After a reset that stream ends,
    /// and the handler re-subscribes and tells the client to refetch — because a
    /// client that kept applying deltas across a graph replacement would render a
    /// merge of two different graphs.
    pub async fn subscribe(&self) -> (broadcast::Receiver<ObservabilityEvent>, u64) {
        let s = self.session().await;
        (s.engine.subscribe(), s.generation)
    }

    /// Replace the graph, optionally with a different backend.
    ///
    /// The old engine is stopped *after* the swap, not before: a reader that grabs
    /// the `Arc` a microsecond early gets a graph that is still answering, and one
    /// that grabs it a microsecond late gets the new one. Stopping first would open a
    /// window in which the only reachable graph is a dead one.
    ///
    /// A scorer that fails to build leaves the current session untouched. That
    /// ordering is deliberate — `new_session` runs to completion before the write
    /// lock is taken — so a typo'd model path returns 400 rather than destroying a
    /// working graph.
    pub async fn reset(
        &self,
        spec: Option<&str>,
        scenario: Option<Scenario>,
    ) -> anyhow::Result<Arc<Session>> {
        let spec = spec.unwrap_or(&self.default_spec).to_string();
        let fresh = Arc::new(new_session(
            &self.cfg,
            &spec,
            &self.build_scorer,
            &self.reasoner,
            self.generation.fetch_add(1, Ordering::SeqCst),
            scenario,
        )?);

        let old = {
            let mut guard = self.session.write().await;
            std::mem::replace(&mut *guard, Arc::clone(&fresh))
        };
        // Background tasks aborted, every node asked to exit. `Engine::stop` takes
        // `&self`, which is why this works with the engine still behind an `Arc` that
        // in-flight handlers may be holding.
        old.engine.stop().await;
        Ok(fresh)
    }

    /// Reset, plant a scenario, and wait for the cascade to finish.
    ///
    /// Returning only after the graph has settled is what makes the endpoint usable:
    /// the client can fetch `/api/graph` immediately and see a finished state rather
    /// than a race. The websocket has been streaming the intermediate steps the whole
    /// time, which is where the interesting part actually is.
    pub async fn run_scenario(&self, scenario: Scenario) -> anyhow::Result<ScenarioOutcome> {
        let session = self
            .reset(scenario.required_scorer(), Some(scenario))
            .await?;

        let planted = scenarios::plant(&session.engine.graph, scenario);
        // Set-once; the only writer is this line, on a session created three
        // statements ago and not yet reachable by any other scenario call.
        let _ = session.planted.set(planted.clone());

        session.engine.registry.emit(ObservabilityEvent::Notice {
            message: format!(
                "scenario {} planted: {} nodes, {} edges, {} hard signals — {}",
                scenario.as_str(),
                planted.nodes,
                planted.edges,
                planted.signals,
                scenario.expect()
            ),
        });

        let quiesce = session
            .engine
            .registry
            .quiesce(SETTLE_POLL, SETTLE_STABLE, SETTLE_TIMEOUT)
            .await;

        Ok(ScenarioOutcome {
            scenario,
            planted,
            settled: quiesce.settled,
            settle_ms: quiesce.elapsed.as_millis() as u64,
            peak_in_flight: quiesce.peak_in_flight,
            residual_in_flight: quiesce.residual_in_flight,
            scorer: session.scorer_name.clone(),
            generation: session.generation,
            expectation: scenario.expect().to_string(),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ScenarioOutcome {
    pub scenario: Scenario,
    pub planted: Planted,
    /// False means the graph was still reacting when the request returned, so
    /// whatever a client fetches next is mid-cascade. Surfaced rather than swallowed:
    /// the same condition makes `scg-eval` exit non-zero.
    pub settled: bool,
    pub settle_ms: u64,
    pub peak_in_flight: usize,
    pub residual_in_flight: usize,
    pub scorer: String,
    pub generation: u64,
    pub expectation: String,
}

fn new_session(
    cfg: &Arc<EngineConfig>,
    spec: &str,
    build: &ScorerBuilder,
    reasoner: &Arc<dyn Reasoner>,
    generation: u64,
    scenario: Option<Scenario>,
) -> anyhow::Result<Session> {
    let scorer = build(spec)?;
    let scorer_name = scorer.name();
    let engine = Engine::start_with(
        (**cfg).clone(),
        scorer,
        Arc::clone(reasoner),
        Arc::new(HashingEmbedder::new()),
    );
    let ingestor = Arc::new(Ingestor::new(engine.graph.clone(), engine.embedder()));
    engine.registry.emit(ObservabilityEvent::Notice {
        message: format!("graph {generation} started on scorer {scorer_name}"),
    });
    Ok(Session {
        engine,
        ingestor,
        knowledge: tokio::sync::Mutex::new(KnowledgeLedger::default()),
        reasoner: Arc::clone(reasoner),
        scorer_name,
        scorer_spec: spec.to_string(),
        scenario,
        planted: OnceLock::new(),
        started: Instant::now(),
        generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use scg_core::{AlwaysReviewScorer, RuleScorer};

    /// Sweeps off. These tests are about session lifecycle, and a background task
    /// pruning or relinking mid-test would make a generation counter assertion depend
    /// on timing.
    fn quiet_cfg() -> EngineConfig {
        let mut cfg = EngineConfig::default();
        cfg.metabolism.enabled = false;
        cfg.epistemic.enabled = false;
        cfg
    }

    /// The `#[cfg]`-free subset of `main`'s ladder: `rules` and `always-review` need no
    /// inference pool, so this suite runs with no model, no network, and no feature
    /// flag. Every other spec fails, which is what the ordering test needs — a stand-in
    /// for the real failure, a `--scorer llama:` pointed at a path that does not exist.
    ///
    /// `malformed` is deliberately *not* here. It is the backend `MalformedInput` pins,
    /// and leaving it unbuildable is how the degradation scenario gets checked for
    /// failing loudly instead of quietly running on the rule engine and reporting that
    /// nothing degraded.
    fn builder() -> ScorerBuilder {
        Arc::new(|spec: &str| -> anyhow::Result<Arc<dyn Scorer>> {
            match spec {
                "rules" => Ok(Arc::new(RuleScorer::new())),
                "always-review" => Ok(Arc::new(AlwaysReviewScorer::new("test backend"))),
                other => anyhow::bail!("no such scorer `{other}`"),
            }
        })
    }

    fn extractive_reasoner() -> Arc<dyn Reasoner> {
        Arc::new(scg_core::ExtractiveReasoner::new())
    }

    fn state() -> AppState {
        AppState::new(
            quiet_cfg(),
            "rules".into(),
            builder(),
            extractive_reasoner(),
        )
        .expect("rules always builds")
    }

    #[tokio::test]
    async fn reset_keeps_the_configured_agent_reasoner() {
        let reasoner: Arc<dyn Reasoner> =
            Arc::new(scg_core::AlwaysReviewReasoner::new("test reasoner"));
        let st = AppState::new(quiet_cfg(), "rules".into(), builder(), reasoner.clone())
            .expect("rules and reasoner build");
        assert_eq!(
            st.session().await.engine.agents().reasoner_name(),
            reasoner.name()
        );

        let fresh = st
            .reset(None, None)
            .await
            .expect("reset keeps configuration");
        assert_eq!(fresh.engine.agents().reasoner_name(), reasoner.name());
        fresh.engine.stop().await;
    }

    /// A typo'd model path is a 400, not a destroyed graph. `new_session` runs to
    /// completion before the write lock is taken, so the failure happens while the
    /// current session is still the only one anybody can reach.
    #[tokio::test]
    async fn a_scorer_that_will_not_build_leaves_the_running_graph_alone() {
        let st = state();
        let before = st.session().await;
        before.engine.graph.link(
            "u-0",
            scg_core::EntityType::User,
            "dev-0",
            scg_core::EntityType::Device,
            scg_core::EdgeType::UsedDevice,
        );
        before
            .engine
            .registry
            .quiesce(Duration::from_millis(5), 6, Duration::from_secs(5))
            .await;
        let nodes_before = before.engine.registry.len();
        assert_eq!(nodes_before, 2);

        let err = st.reset(Some("nonexistent-backend"), None).await;
        assert!(err.is_err(), "an unbuildable spec has to fail");

        let after = st.session().await;
        assert_eq!(
            after.generation, before.generation,
            "a failed build must not advance the generation"
        );
        assert!(
            Arc::ptr_eq(&before, &after),
            "the session object itself must be untouched"
        );
        // The graph is not merely present, it is still answering — `inspect` is a
        // message to a live node, so this fails if the node tasks were stopped.
        assert_eq!(after.engine.registry.len(), nodes_before);
        assert!(after.engine.registry.inspect("u-0", false).await.is_some());

        after.engine.stop().await;
    }

    /// The old engine is stopped *after* the swap. A reader that grabs the `Arc` a
    /// microsecond early gets a graph that still answers; stopping first would open a
    /// window in which the only reachable graph is dead.
    #[tokio::test]
    async fn a_reset_advances_the_generation_and_hands_back_an_empty_live_graph() {
        let st = state();
        let first = st.session().await;
        first.engine.graph.link(
            "u-0",
            scg_core::EntityType::User,
            "card-0",
            scg_core::EntityType::Card,
            scg_core::EdgeType::UsedCard,
        );
        // After the link, not before: `hard_signal` is a message to an existing node
        // and returns false for an id the graph has never seen.
        assert!(first
            .engine
            .graph
            .hard_signal("u-0", scg_core::HardSignalKind::Chargeback));
        first
            .engine
            .registry
            .quiesce(Duration::from_millis(5), 6, Duration::from_secs(5))
            .await;
        assert!(first.engine.registry.len() > 0);

        let second = st.reset(Some("always-review"), None).await.expect("builds");

        assert_eq!(second.generation, first.generation + 1);
        assert!(second.engine.registry.is_empty(), "a reset starts empty");
        assert_eq!(second.scorer_spec, "always-review");
        // `scorer_name` comes from `Scorer::name()`, not from the spec, which is what
        // makes it the thing an audit entry can be attributed to. Here the two happen
        // to match; under `llama:models/x.gguf` they emphatically do not.
        assert_eq!(second.scorer_name, "always-review");
        assert_eq!(first.scorer_name, "rules-v1");
        // The new graph is live: a node spawns and answers on it.
        second.engine.graph.link(
            "u-1",
            scg_core::EntityType::User,
            "dev-1",
            scg_core::EntityType::Device,
            scg_core::EdgeType::UsedDevice,
        );
        second
            .engine
            .registry
            .quiesce(Duration::from_millis(5), 6, Duration::from_secs(5))
            .await;
        assert!(second.engine.registry.inspect("u-1", false).await.is_some());

        second.engine.stop().await;
    }

    /// `reset(None, _)` keeps the spec the server started with. That is what makes
    /// "the same scenario under `rules` and under `llama:`" a comparison rather than a
    /// coincidence — the scenario buttons do not each carry their own backend.
    #[tokio::test]
    async fn omitting_a_spec_reuses_the_one_the_server_started_with() {
        let st = state();
        let sess = st.reset(None, None).await.expect("builds");
        assert_eq!(sess.scorer_spec, st.default_spec());
        assert_eq!(sess.scorer_spec, "rules");
        sess.engine.stop().await;
    }

    /// `planted` is set-once. It holds the expected-fraudulent ids the dashboard
    /// compares the graph's conclusions against, and a field the server could rewrite
    /// afterwards is a field that could be rewritten to match the answer.
    #[tokio::test]
    async fn planted_labels_cannot_be_rewritten_after_the_fact() {
        let st = state();
        let outcome = st
            .run_scenario(Scenario::ShardedRing)
            .await
            .expect("the ring plants on any backend");
        let sess = st.session().await;

        let labels = sess.planted();
        assert!(!labels.expected_flagged.is_empty());
        assert!(outcome.settled, "a six-node ring settles well inside 20s");
        assert_eq!(outcome.residual_in_flight, 0);

        // The second write is refused, and the original survives it.
        assert!(sess.planted.set(Planted::default()).is_err());
        assert_eq!(
            sess.planted().expected_flagged,
            labels.expected_flagged,
            "a refused write must not have clobbered anything"
        );

        sess.engine.stop().await;
    }

    /// The degradation scenario pins its own backend, and that is the only one that
    /// does. Worth asserting through `run_scenario` rather than on `required_scorer`
    /// alone, because the pin is only meaningful if the reset actually honours it.
    #[tokio::test]
    async fn the_degradation_scenario_arrives_on_the_backend_it_pins() {
        let st = AppState::new(
            quiet_cfg(),
            "rules".into(),
            builder(),
            extractive_reasoner(),
        )
        .expect("builds");

        // `malformed` is not in this test's ladder, so the swap must fail loudly
        // rather than silently running the degradation demo on the rule engine and
        // reporting that nothing degraded.
        let err = st.run_scenario(Scenario::MalformedInput).await;
        assert!(
            err.is_err(),
            "a pinned backend that cannot be built must not fall back"
        );
        let sess = st.session().await;
        assert_eq!(
            sess.scorer_spec, "rules",
            "the original survives the failure"
        );
        sess.engine.stop().await;
    }
}
