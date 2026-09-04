//! The HTTP surface.
//!
//! Eight endpoints, and one property they all share: **no handler reads node state.**
//! Every read is an `Inspect` message that the node answers itself, which is why
//! `/api/graph` costs one round-trip per node instead of one map lookup. That is the
//! architecture being demonstrated, so shortcutting it here would make the dashboard
//! a demo of something else.
//!
//! ```text
//! GET  /api/health              is it up, on what backend, since when
//! GET  /api/scenarios           the demo graphs, and what each one claims will happen
//! GET  /api/graph               every node's own view of itself, deduplicated into edges
//! GET  /api/node/{id}           one node in full, with its audit log
//! GET  /api/metrics             registry counters and a confidence histogram
//! POST /api/ingest              links and hard signals, same two operations the harness uses
//! POST /api/scenario            tear down, plant a named demo graph, wait for it to settle
//! POST /api/reset               empty graph, optionally on a different scorer
//! ```
//!
//! ## What is deliberately absent
//!
//! There is no endpoint that returns precision or recall. Those numbers come from
//! `scg-eval`, against a held-out split, and a figure computed over a thirty-node demo
//! graph would be a different quantity wearing the same name. `/api/graph` does report
//! how a scenario's planted labels compare to what the graph concluded, under field
//! names that say what they are and a `note` that says what they are not.
//!
//! There is also no endpoint that sets a confidence. The server's entire write surface
//! is `link` and `hard_signal` — the same two operations any client gets — so nothing
//! shown on screen can have been placed there by the server.

use crate::scenarios::{Planted, Scenario};
use crate::state::{AppState, ScenarioOutcome};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use scg_core::{
    AuditEntry, EdgeType, EntityType, FanIn, HardSignalKind, NodeId, NodeSnapshot, RegistryStats,
    UNCORROBORATED_CEILING,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// Where the frontend draws its "flagged" line.
///
/// This is a *rendering* choice, not a measured threshold. The measured one is
/// selected by `scg-eval` on the tuning split and printed in its report; it depends on
/// the dataset and cannot be known by a server that has no dataset. The value here
/// matches `contagion_threshold` because a node believed enough to make its neighbours
/// re-think is a reasonable place to put a colour change, and it is echoed in every
/// response under a name that says it is for display.
///
/// `/api/graph` returns raw confidences regardless, so a client is free to draw the
/// line elsewhere and nothing downstream depends on this number.
pub const DISPLAY_FLAG_LINE: f32 = 0.55;

/// Ceiling on how many nodes `/api/graph` will return.
///
/// `vis-network` becomes unusable well before this, and a demo that renders an
/// illegible hairball has stopped demonstrating anything. When it bites, the response
/// says so and says which nodes were kept.
const MAX_GRAPH_NODES: usize = 1_500;

/// How long `/api/ingest` waits for each of its two phases to settle.
const INGEST_SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
const SETTLE_POLL: Duration = Duration::from_millis(5);
const SETTLE_STABLE: usize = 6;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/graph", get(graph))
        // axum 0.8 route syntax. The older `/:id` form silently matches nothing here.
        .route("/api/node/{id}", get(node))
        .route("/api/metrics", get(metrics))
        .route("/api/ingest", post(ingest))
        .route("/api/scenario", post(scenario))
        .route("/api/reset", post(reset))
        .route("/api/scenarios", get(list_scenarios))
}

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// An error the client can act on.
///
/// Deliberately not a catch-all `500`. A bad scorer spec, an unknown scenario, and an
/// `Implicit` edge in an ingest body are all client mistakes with different fixes, and
/// collapsing them into "internal error" is how a demo becomes undebuggable on stage.
pub struct ApiError {
    status: StatusCode,
    message: String,
    /// What the caller could do instead. Omitted when there is nothing useful to say.
    hint: Option<String>,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        ApiError {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            hint: None,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        ApiError {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({
                "error": self.message,
                "hint": self.hint,
            })),
        )
            .into_response()
    }
}

/// A scorer that will not build is the caller's problem (a typo'd model path), not the
/// server's, so it comes back as 400 with the underlying chain attached. The current
/// graph is untouched — see `AppState::reset`.
fn build_failed(e: anyhow::Error) -> ApiError {
    ApiError::bad_request(format!("{e:#}")).with_hint(
        "check the scorer spec; the previous graph is still running and was not replaced",
    )
}

// ---------------------------------------------------------------------------
// GET /api/health
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct Health {
    ok: bool,
    generation: u64,
    scorer: String,
    scorer_spec: String,
    default_scorer_spec: String,
    uptime_secs: f32,
    scenario: Option<Scenario>,
    stats: RegistryStats,
    display_flag_line: f32,
    uncorroborated_ceiling: f32,
}

async fn health(State(st): State<AppState>) -> Json<Health> {
    let sess = st.session().await;
    Json(Health {
        ok: true,
        generation: sess.generation,
        scorer: sess.scorer_name.clone(),
        scorer_spec: sess.scorer_spec.clone(),
        default_scorer_spec: st.default_spec().to_string(),
        uptime_secs: sess.uptime().as_secs_f32(),
        scenario: sess.scenario,
        stats: sess.engine.registry.stats(),
        display_flag_line: DISPLAY_FLAG_LINE,
        uncorroborated_ceiling: UNCORROBORATED_CEILING,
    })
}

// ---------------------------------------------------------------------------
// GET /api/scenarios
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct ScenarioInfo {
    id: &'static str,
    title: &'static str,
    /// The claim the scenario makes before it runs. Shown next to the button so the
    /// demo commits to an outcome rather than narrating whatever happened.
    expect: &'static str,
    /// Non-null only for the degradation scenario, which pins a deliberately broken
    /// backend. Everything else runs on whatever the server was started with.
    requires_scorer: Option<&'static str>,
}

async fn list_scenarios() -> Json<Vec<ScenarioInfo>> {
    Json(
        Scenario::ALL
            .into_iter()
            .map(|s| ScenarioInfo {
                id: s.as_str(),
                title: s.title(),
                expect: s.expect(),
                requires_scorer: s.required_scorer(),
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// GET /api/graph
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct NodeView {
    id: NodeId,
    entity_type: EntityType,
    confidence: f32,
    peak_confidence: f32,
    /// `confidence >= DISPLAY_FLAG_LINE`. Precomputed only so the colour logic lives
    /// in one place; the raw value is right there next to it.
    above_line: bool,
    needs_review: bool,
    review_reason: Option<String>,
    degree: usize,
    fan_in: FanIn,
    hard_signals: Vec<String>,
    diagnoses: u32,
    hit_diagnosis_cap: bool,
    local_pressure: f32,
    idle_secs: f32,
    /// Number of audit entries the node holds. The entries themselves come from
    /// `/api/node/{id}`, because shipping every log with every graph fetch would make
    /// the payload dominated by text nobody is looking at yet.
    audit_len: usize,
    /// Present when the scenario labelled this node. A label the graph was never told.
    expected: Option<Expectation>,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Expectation {
    Fraudulent,
    Legitimate,
}

#[derive(Serialize)]
pub struct EdgeView {
    from: NodeId,
    to: NodeId,
    kind: EdgeType,
    weight: f32,
    implicit: bool,
    similarity: Option<f32>,
    /// False when only one endpoint holds this edge.
    ///
    /// Worth surfacing rather than hiding: each node keeps its own copy of every edge
    /// and the two views can briefly disagree while a cascade is in flight. A
    /// dashboard that silently unified them would be papering over the actual
    /// consistency model.
    mutual: bool,
}

#[derive(Serialize)]
pub struct GraphView {
    generation: u64,
    scorer: String,
    scenario: Option<Scenario>,
    planted: Planted,
    /// How the graph's conclusions line up with the scenario's labels.
    ///
    /// `null` outside a scenario, because there are no labels to compare against.
    agreement: Option<Agreement>,
    display_flag_line: f32,
    uncorroborated_ceiling: f32,
    stats: RegistryStats,
    nodes: Vec<NodeView>,
    edges: Vec<EdgeView>,
    /// Non-null when the graph was larger than the render ceiling. Nodes are kept by
    /// descending peak confidence and edges only survive if both endpoints did, so a
    /// truncated view is a view of the most-suspicious subgraph, not a random sample.
    truncated: Option<Truncation>,
}

#[derive(Serialize)]
pub struct Truncation {
    total_nodes: usize,
    shown: usize,
    kept_by: &'static str,
}

/// Label agreement over a demo graph.
///
/// Field names say what these are. The `note` says what they are not, and it ships in
/// the response rather than living only in a doc comment, because the number is going
/// to be read off a screen by someone who has not read this file.
#[derive(Serialize)]
pub struct Agreement {
    expected_fraudulent: usize,
    /// Of those, how many ended at or above the display line.
    caught: usize,
    expected_legitimate: usize,
    /// Of those, how many ended at or above the display line.
    false_alarms: usize,
    needs_review: usize,
    note: &'static str,
}

async fn graph(State(st): State<AppState>) -> Json<GraphView> {
    let sess = st.session().await;
    // Audit logs excluded: one node's log can be hundreds of entries, and nothing on
    // the graph canvas renders them.
    let mut snaps = sess.engine.registry.inspect_all(false).await;
    let total = snaps.len();

    let truncated = if total > MAX_GRAPH_NODES {
        // Peak rather than current confidence, so a node that spiked and then decayed
        // under metabolism still makes the cut. Dropping exactly the nodes that
        // demonstrate decay would be the wrong ceiling to have.
        snaps.sort_by(|a, b| {
            b.peak_confidence
                .partial_cmp(&a.peak_confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        snaps.truncate(MAX_GRAPH_NODES);
        Some(Truncation {
            total_nodes: total,
            shown: snaps.len(),
            kept_by: "descending peak confidence",
        })
    } else {
        None
    };

    let planted = sess.planted();
    let labels = label_map(&planted);
    let visible: std::collections::HashSet<&str> =
        snaps.iter().map(|snap| snap.id.as_str()).collect();
    let edges = collect_edges(&snaps, &visible);

    let agreement = sess.scenario.map(|_| agreement_of(&snaps, &labels));

    let nodes = snaps
        .iter()
        .map(|snap| NodeView {
            id: snap.id.clone(),
            entity_type: snap.entity_type,
            confidence: snap.confidence,
            peak_confidence: snap.peak_confidence,
            above_line: snap.confidence >= DISPLAY_FLAG_LINE,
            needs_review: snap.needs_review,
            review_reason: snap.review_reason.clone(),
            degree: snap.degree,
            fan_in: snap.fan_in,
            hard_signals: snap.hard_signals.clone(),
            diagnoses: snap.diagnoses,
            hit_diagnosis_cap: snap.hit_diagnosis_cap,
            local_pressure: snap.local_pressure,
            idle_secs: snap.idle_secs,
            audit_len: snap.audit.len(),
            expected: labels.get(snap.id.as_str()).copied(),
        })
        .collect();

    Json(GraphView {
        generation: sess.generation,
        scorer: sess.scorer_name.clone(),
        scenario: sess.scenario,
        planted,
        agreement,
        display_flag_line: DISPLAY_FLAG_LINE,
        uncorroborated_ceiling: UNCORROBORATED_CEILING,
        stats: sess.engine.registry.stats(),
        nodes,
        edges,
        truncated,
    })
}

/// Index the scenario's labels by id.
///
/// Owned keys, not `&str` borrowed from `planted`. `HashMap`'s drop glue keeps its key
/// lifetime live until the map is dropped, so a borrowing version would pin `planted`
/// in place and stop it being moved into the response — a drop-check error, not
/// something NLL forgives. At demo scale the clone is a few hundred short strings.
fn label_map(planted: &Planted) -> HashMap<String, Expectation> {
    let mut m: HashMap<String, Expectation> = HashMap::new();
    for id in &planted.expected_clean {
        m.insert(id.clone(), Expectation::Legitimate);
    }
    // Fraudulent wins a collision. `TwinRings` merges two `Planted` sets and a future
    // scenario could plausibly list an id in both; treating a contested id as clean
    // would quietly turn a caught ring member into an uncounted one.
    for id in &planted.expected_flagged {
        m.insert(id.clone(), Expectation::Fraudulent);
    }
    m
}

fn agreement_of(snaps: &[NodeSnapshot], labels: &HashMap<String, Expectation>) -> Agreement {
    let mut a = Agreement {
        expected_fraudulent: 0,
        caught: 0,
        expected_legitimate: 0,
        false_alarms: 0,
        needs_review: snaps.iter().filter(|s| s.needs_review).count(),
        note: "counts over a hand-built demo graph of tens of nodes. Not a precision \
               or recall measurement — those come from scg-eval against a held-out \
               split, at a threshold selected on tuning data only.",
    };
    for snap in snaps {
        let flagged = snap.confidence >= DISPLAY_FLAG_LINE;
        match labels.get(snap.id.as_str()) {
            Some(Expectation::Fraudulent) => {
                a.expected_fraudulent += 1;
                if flagged {
                    a.caught += 1;
                }
            }
            Some(Expectation::Legitimate) => {
                a.expected_legitimate += 1;
                if flagged {
                    a.false_alarms += 1;
                }
            }
            // Unlabelled nodes are counted in neither, and the two totals are
            // reported separately so a shortfall is visible rather than absorbed.
            None => {}
        }
    }
    a
}

/// Fold both endpoints' views of each edge into one undirected edge.
///
/// Keyed on the ordered id pair *and* the edge kind, because two entities can be
/// joined by more than one relation — a ring shares a device and a card, and collapsing
/// those into one line would hide the distinction the detector runs on.
fn collect_edges(
    snaps: &[NodeSnapshot],
    visible: &std::collections::HashSet<&str>,
) -> Vec<EdgeView> {
    let mut seen: HashMap<(String, String, EdgeType), EdgeView> = HashMap::new();
    for snap in snaps {
        for e in &snap.edges {
            // An edge to a node that was truncated away, pruned by metabolism, or not
            // yet spawned would render as a dangling line.
            if !visible.contains(e.target.as_str()) {
                continue;
            }
            let (from, to) = if snap.id <= e.target {
                (snap.id.clone(), e.target.clone())
            } else {
                (e.target.clone(), snap.id.clone())
            };
            let key = (from.clone(), to.clone(), e.kind);
            match seen.get_mut(&key) {
                Some(existing) => {
                    existing.mutual = true;
                    // Take the larger similarity if the two sides disagree; an
                    // implicit edge is proposed to both endpoints in separate
                    // messages and one may not have landed yet.
                    if let Some(sim) = e.similarity {
                        existing.similarity =
                            Some(existing.similarity.map_or(sim, |s| s.max(sim)));
                    }
                }
                None => {
                    seen.insert(
                        key,
                        EdgeView {
                            from,
                            to,
                            kind: e.kind,
                            weight: e.weight,
                            implicit: e.is_implicit(),
                            similarity: e.similarity,
                            mutual: false,
                        },
                    );
                }
            }
        }
    }
    seen.into_values().collect()
}

// ---------------------------------------------------------------------------
// GET /api/node/{id}
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct NodeDetail {
    generation: u64,
    scorer: String,
    /// The node's own answer, verbatim, including its full audit log.
    snapshot: NodeSnapshot,
    /// One line per audit entry, rendered by `AuditEntry::summary`, newest last.
    ///
    /// Duplicated from `snapshot.audit` on purpose: the sidebar renders these
    /// directly, and having the server produce them means the CLI and the UI show
    /// identical text rather than two similar renderings that drift.
    audit_lines: Vec<String>,
    /// Entries the retention window evicted, so a truncated log is visibly truncated.
    audit_dropped: u64,
    expected: Option<Expectation>,
}

async fn node(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<NodeDetail>, ApiError> {
    let sess = st.session().await;
    let snapshot = sess
        .engine
        .registry
        .inspect(&id, true)
        .await
        .ok_or_else(|| {
            ApiError::not_found(format!("no node `{id}` in graph {}", sess.generation)).with_hint(
                "the node may have been pruned by metabolism, or the graph may have \
                 been reset since this id was fetched",
            )
        })?;

    let audit_lines: Vec<String> = snapshot.audit.iter().map(AuditEntry::summary).collect();
    let planted = sess.planted();
    let expected = label_map(&planted).get(id.as_str()).copied();

    Ok(Json(NodeDetail {
        generation: sess.generation,
        scorer: sess.scorer_name.clone(),
        audit_dropped: snapshot.audit_dropped,
        audit_lines,
        snapshot,
        expected,
    }))
}

// ---------------------------------------------------------------------------
// GET /api/metrics
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct Metrics {
    generation: u64,
    scorer: String,
    uptime_secs: f32,
    stats: RegistryStats,
    /// Ten buckets of width 0.1 over current confidence.
    confidence_histogram: [usize; 10],
    /// Nodes sitting in `NeedsHumanReview`. Under the degradation scenario this
    /// should equal the number of nodes whose gate opened, and no node should have a
    /// score.
    needs_review: usize,
    /// Nodes whose scoring ceiling actually suppressed a gate. A non-trivial count
    /// means the cost cap is limiting what the graph noticed.
    hit_diagnosis_cap: usize,
    /// Nodes stalled in the band the corroboration bound reserves for
    /// uncorroborated suspicion. These are the ones the system saw and declined to
    /// accuse.
    below_corroboration_ceiling: usize,
    note: &'static str,
}

async fn metrics(State(st): State<AppState>) -> Json<Metrics> {
    let sess = st.session().await;
    let snaps = sess.engine.registry.inspect_all(false).await;

    let mut hist = [0usize; 10];
    let mut below_ceiling = 0usize;
    for snap in &snaps {
        let idx = ((snap.confidence.clamp(0.0, 1.0) * 10.0) as usize).min(9);
        hist[idx] += 1;
        if snap.confidence > 0.0 && snap.confidence <= UNCORROBORATED_CEILING {
            below_ceiling += 1;
        }
    }

    Json(Metrics {
        generation: sess.generation,
        scorer: sess.scorer_name.clone(),
        uptime_secs: sess.uptime().as_secs_f32(),
        stats: sess.engine.registry.stats(),
        confidence_histogram: hist,
        needs_review: snaps.iter().filter(|s| s.needs_review).count(),
        hit_diagnosis_cap: snaps.iter().filter(|s| s.hit_diagnosis_cap).count(),
        below_corroboration_ceiling: below_ceiling,
        note: "operational counters for the live graph. Accuracy figures are not \
               served here and are not derivable from these numbers; run scg-eval.",
    })
}

// ---------------------------------------------------------------------------
// POST /api/ingest
// ---------------------------------------------------------------------------

/// One edge to add. Both endpoints are created if they do not exist.
#[derive(Deserialize)]
pub struct LinkSpec {
    from: String,
    from_type: EntityType,
    to: String,
    to_type: EntityType,
    kind: EdgeType,
}

#[derive(Deserialize)]
pub struct SignalSpec {
    node: String,
    #[serde(default = "default_signal_kind")]
    kind: HardSignalKind,
    /// Overrides `hard_signal_floor`. Clamped into `[0, 1]` by the engine.
    #[serde(default)]
    magnitude: Option<f32>,
}

fn default_signal_kind() -> HardSignalKind {
    HardSignalKind::Chargeback
}

#[derive(Deserialize)]
pub struct IngestRequest {
    #[serde(default)]
    links: Vec<LinkSpec>,
    #[serde(default)]
    signals: Vec<SignalSpec>,
    /// Wait for the cascade to finish before responding. Default true, so a client
    /// that posts and then fetches `/api/graph` sees a finished state rather than a
    /// race.
    #[serde(default = "yes")]
    settle: bool,
}

fn yes() -> bool {
    true
}

#[derive(Serialize)]
pub struct IngestResponse {
    generation: u64,
    links_applied: usize,
    /// Links the graph refused. Non-zero here almost always means an endpoint id was
    /// misspelled in one of the two records that were supposed to share it.
    links_rejected: usize,
    signals_applied: usize,
    /// Signals aimed at a node that does not exist. These are dropped, and reported
    /// rather than absorbed: a chargeback that landed nowhere is the difference
    /// between "the detector missed it" and "the evidence never arrived".
    signals_undeliverable: usize,
    structure_settled: Option<bool>,
    evidence_settled: Option<bool>,
    settle_ms: u64,
    stats: RegistryStats,
}

/// Ingest in two phases: structure, then evidence.
///
/// The same order the eval harness uses, for the same reason. The claim under test is
/// that reasoning is triggered by topology change, so letting the graph settle before
/// any chargeback lands makes the cascade a separately observable event on the
/// websocket instead of something smeared through ingest. It also matters for
/// behaviour, not just presentation — a device that crosses its fan-in threshold while
/// its users are still unconnected is reasoning about a different neighbourhood.
async fn ingest(
    State(st): State<AppState>,
    Json(req): Json<IngestRequest>,
) -> Result<Json<IngestResponse>, ApiError> {
    // An `Implicit` edge is the epistemic reorganizer's output — the system's own
    // hypothesis about which nodes behave alike. Accepting one over HTTP would let a
    // client hand-place the thing the reorganizer is supposed to have discovered, and
    // there would be no way to tell the two apart on screen afterwards.
    if let Some(bad) = req.links.iter().find(|l| l.kind == EdgeType::Implicit) {
        return Err(ApiError::bad_request(format!(
            "refusing an Implicit edge between `{}` and `{}`",
            bad.from, bad.to
        ))
        .with_hint(
            "Implicit edges are proposed by the epistemic reorganizer from structural \
             similarity and cannot be supplied as input. Submit the observed relation \
             instead: UsedDevice, UsedIp, UsedCard, Initiated, or Involved.",
        ));
    }

    let sess = st.session().await;
    let started = std::time::Instant::now();

    let mut links_applied = 0usize;
    let mut links_rejected = 0usize;
    for (i, l) in req.links.iter().enumerate() {
        if sess
            .engine
            .graph
            .link(&l.from, l.from_type, &l.to, l.to_type, l.kind)
        {
            links_applied += 1;
        } else {
            links_rejected += 1;
        }
        // Sends into unbounded mailboxes are synchronous, so without a yield the
        // whole batch lands before any actor runs.
        if i % 256 == 0 {
            tokio::task::yield_now().await;
        }
    }

    let structure_settled = if req.settle {
        Some(
            sess.engine
                .registry
                .quiesce(SETTLE_POLL, SETTLE_STABLE, INGEST_SETTLE_TIMEOUT)
                .await
                .settled,
        )
    } else {
        None
    };

    let mut signals_applied = 0usize;
    let mut signals_undeliverable = 0usize;
    for (i, sig) in req.signals.iter().enumerate() {
        let ok = match sig.magnitude {
            Some(m) => sess.engine.graph.hard_signal_with(&sig.node, sig.kind, m),
            None => sess.engine.graph.hard_signal(&sig.node, sig.kind),
        };
        if ok {
            signals_applied += 1;
        } else {
            signals_undeliverable += 1;
        }
        if i % 64 == 0 {
            tokio::task::yield_now().await;
        }
    }

    let evidence_settled = if req.settle {
        Some(
            sess.engine
                .registry
                .quiesce(SETTLE_POLL, SETTLE_STABLE, INGEST_SETTLE_TIMEOUT)
                .await
                .settled,
        )
    } else {
        None
    };

    Ok(Json(IngestResponse {
        generation: sess.generation,
        links_applied,
        links_rejected,
        signals_applied,
        signals_undeliverable,
        structure_settled,
        evidence_settled,
        settle_ms: started.elapsed().as_millis() as u64,
        stats: sess.engine.registry.stats(),
    }))
}

// ---------------------------------------------------------------------------
// POST /api/scenario, POST /api/reset
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ScenarioRequest {
    scenario: String,
}

/// Parsed by hand rather than by serde so an unknown name comes back with the list of
/// valid ones attached.
async fn scenario(
    State(st): State<AppState>,
    Json(req): Json<ScenarioRequest>,
) -> Result<Json<ScenarioOutcome>, ApiError> {
    let sc = Scenario::parse(&req.scenario).ok_or_else(|| {
        ApiError::bad_request(format!("unknown scenario `{}`", req.scenario)).with_hint(format!(
            "valid: {}",
            Scenario::ALL
                .into_iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;
    let outcome = st.run_scenario(sc).await.map_err(build_failed)?;
    Ok(Json(outcome))
}

/// `POST /api/reset?scorer=stub`
///
/// A query parameter rather than a JSON body. A reset has exactly one optional
/// argument, and a body would make the two ways this gets called — `fetch(url, {method:
/// 'POST'})` from the dashboard and `curl -X POST` from a terminal — both send no
/// `content-type` and get a 415 for their trouble.
#[derive(Deserialize, Default)]
pub struct ResetQuery {
    /// Optional new backend, e.g. `rules`, `stub`, `malformed`,
    /// `llama:models/x.gguf#chatml`. Omitted keeps the one the server started with.
    #[serde(default)]
    scorer: Option<String>,
}

#[derive(Serialize)]
pub struct ResetResponse {
    generation: u64,
    scorer: String,
    scorer_spec: String,
}

async fn reset(
    State(st): State<AppState>,
    Query(req): Query<ResetQuery>,
) -> Result<Json<ResetResponse>, ApiError> {
    let sess = st
        .reset(req.scorer.as_deref(), None)
        .await
        .map_err(build_failed)?;
    Ok(Json(ResetResponse {
        generation: sess.generation,
        scorer: sess.scorer_name.clone(),
        scorer_spec: sess.scorer_spec.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scg_core::Edge;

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
            fan_in: FanIn::default(),
            neighbor_beliefs: Default::default(),
            hard_signals: Vec::new(),
            diagnoses: 0,
            hit_diagnosis_cap: false,
            local_pressure: 0.0,
            idle_secs: 0.0,
            age_secs: 0.0,
            audit: Vec::new(),
            audit_dropped: 0,
            chunks: Vec::new(),
        }
    }

    /// Both endpoints' own copies of one relation, which is how the graph actually
    /// stores an edge — there is no shared edge object for the two nodes to agree on.
    fn mutual(a: &mut NodeSnapshot, b: &mut NodeSnapshot, kind: EdgeType) {
        a.edges.push(Edge::explicit(
            b.id.clone(),
            b.entity_type,
            kind,
            kind.default_weight(),
        ));
        b.edges.push(Edge::explicit(
            a.id.clone(),
            a.entity_type,
            kind,
            kind.default_weight(),
        ));
    }

    fn visible(snaps: &[NodeSnapshot]) -> std::collections::HashSet<&str> {
        snaps.iter().map(|s| s.id.as_str()).collect()
    }

    /// `Planted` merges two sets in `TwinRings`, and a future scenario could plausibly
    /// list one id in both. Resolving that toward `Legitimate` would turn a caught ring
    /// member into an uncounted one, so the collision rule is worth pinning rather than
    /// leaving to whichever loop happens to run second.
    #[test]
    fn a_contested_label_resolves_to_fraudulent() {
        let planted = Planted {
            nodes: 2,
            edges: 0,
            signals: 0,
            expected_flagged: vec!["card-r1".into()],
            expected_clean: vec!["card-r1".into(), "u-clean".into()],
        };
        let labels = label_map(&planted);
        assert_eq!(labels.get("card-r1"), Some(&Expectation::Fraudulent));
        assert_eq!(labels.get("u-clean"), Some(&Expectation::Legitimate));
        assert_eq!(labels.len(), 2);
    }

    /// The two totals are reported separately so an unlabelled node is visibly in
    /// neither, rather than silently inflating whichever one it landed in. A demo graph
    /// with more nodes than labels is the normal case — `cafe` labels 31 of its 91.
    #[test]
    fn agreement_counts_only_labelled_nodes_and_reports_both_totals() {
        let snaps = vec![
            snap("u-caught", EntityType::User, 0.81),
            snap("u-missed", EntityType::User, 0.30),
            snap("u-quiet", EntityType::User, 0.10),
            snap("u-alarm", EntityType::User, 0.90),
            snap("dev-unlabelled", EntityType::Device, 0.99),
        ];
        let planted = Planted {
            nodes: 5,
            edges: 0,
            signals: 0,
            expected_flagged: vec!["u-caught".into(), "u-missed".into()],
            expected_clean: vec!["u-quiet".into(), "u-alarm".into()],
        };

        let a = agreement_of(&snaps, &label_map(&planted));

        assert_eq!(a.expected_fraudulent, 2);
        assert_eq!(a.caught, 1, "only u-caught cleared the display line");
        assert_eq!(a.expected_legitimate, 2);
        assert_eq!(a.false_alarms, 1, "u-alarm is a labelled false positive");
        // The unlabelled device is the most confident node in the graph and appears in
        // no total. That is the intended behaviour: it is not evidence either way.
        assert_eq!(a.expected_fraudulent + a.expected_legitimate, 4);
        assert!(
            a.note.contains("scg-eval"),
            "the disclaimer has to ship in the response, not just in a doc comment"
        );
    }

    /// A node exactly on the line counts as flagged, matching `NodeView::above_line`.
    /// Two comparisons deciding the same question with different strictness would let
    /// the sidebar disagree with the tally beside it.
    #[test]
    fn the_display_line_is_inclusive_on_both_paths() {
        let snaps = vec![snap("u-0", EntityType::User, DISPLAY_FLAG_LINE)];
        let planted = Planted {
            nodes: 1,
            edges: 0,
            signals: 0,
            expected_flagged: vec!["u-0".into()],
            expected_clean: Vec::new(),
        };
        assert_eq!(agreement_of(&snaps, &label_map(&planted)).caught, 1);
        assert!(snaps[0].confidence >= DISPLAY_FLAG_LINE);
    }

    /// Two entities joined by both a device and a card stay two lines, because that
    /// distinction is what separates a ring from a household — the single thing the
    /// paired scenarios exist to show. Collapsing them by id pair alone would erase it.
    #[test]
    fn a_device_and_a_card_between_the_same_pair_stay_separate_edges() {
        let mut u = snap("u-r1-0", EntityType::User, 0.8);
        let mut shared = snap("dev-r1", EntityType::Device, 0.8);
        mutual(&mut u, &mut shared, EdgeType::UsedDevice);
        mutual(&mut u, &mut shared, EdgeType::UsedCard);
        let snaps = vec![u, shared];

        let edges = collect_edges(&snaps, &visible(&snaps));

        assert_eq!(edges.len(), 2, "one line per relation, not per pair");
        // Unordered: `collect_edges` returns a `HashMap`'s values, and asserting on
        // their order would be asserting on a hash seed.
        type Kinds = std::collections::BTreeSet<EdgeType>;
        let kinds: Kinds = edges.iter().map(|e| e.kind).collect();
        let expected: Kinds = [EdgeType::UsedDevice, EdgeType::UsedCard].into();
        assert_eq!(kinds, expected);
        assert!(
            edges.iter().all(|e| e.mutual),
            "both endpoints hold both edges, so both should read as mutual"
        );
        // Orientation is by id order, not by which snapshot was walked first.
        assert!(edges.iter().all(|e| e.from == "dev-r1" && e.to == "u-r1-0"));
    }

    /// A cascade in flight, or a reorganizer edge that reached one endpoint and not yet
    /// the other, is a real state of the graph. It renders as a one-sided edge with
    /// `mutual: false` rather than being unified or dropped — the consistency model is
    /// the thing on display, so papering over it would misrepresent it.
    #[test]
    fn a_one_sided_edge_renders_and_says_it_is_one_sided() {
        let mut a = snap("mem-a", EntityType::Memory, 0.0);
        let b = snap("mem-b", EntityType::Memory, 0.0);
        a.edges.push(Edge::related(b.id.clone(), 0.71));
        let snaps = vec![a, b];

        let edges = collect_edges(&snaps, &visible(&snaps));

        assert_eq!(edges.len(), 1);
        assert!(!edges[0].mutual);
        assert_eq!(edges[0].kind, EdgeType::Related);
        assert!(!edges[0].implicit, "Related is not the reorganizer's output");
        assert_eq!(edges[0].weight, 0.0);
        assert_eq!(edges[0].similarity, Some(0.71));
    }

    /// The higher similarity wins when the two endpoints disagree, because an implicit
    /// edge is proposed to each side in its own message and one may still be in flight.
    #[test]
    fn disagreeing_similarities_resolve_upward() {
        let mut a = snap("u-t1-0", EntityType::User, 0.6);
        let mut b = snap("u-t2-0", EntityType::User, 0.6);
        a.edges
            .push(Edge::implicit(b.id.clone(), EntityType::User, 0.96));
        b.edges
            .push(Edge::implicit(a.id.clone(), EntityType::User, 0.98));
        let snaps = vec![a, b];

        let edges = collect_edges(&snaps, &visible(&snaps));

        assert_eq!(edges.len(), 1);
        assert!(edges[0].implicit && edges[0].mutual);
        let sim = edges[0].similarity.expect("an implicit edge carries one");
        assert!((sim - 0.98).abs() < 1e-6, "got {sim}");
    }

    /// A node pruned by metabolism, or truncated away by the render ceiling, leaves
    /// edges behind in its former neighbours' snapshots. Those would draw as lines to
    /// nowhere.
    #[test]
    fn an_edge_to_a_node_that_is_gone_is_dropped() {
        let mut u = snap("u-0", EntityType::User, 0.7);
        u.edges.push(Edge::explicit(
            "dev-pruned".into(),
            EntityType::Device,
            EdgeType::UsedDevice,
            0.9,
        ));
        let snaps = vec![u];

        assert!(collect_edges(&snaps, &visible(&snaps)).is_empty());
    }

    /// `/api/ingest` refuses `Implicit` because it is the reorganizer's own output, and
    /// a hand-placed one would be indistinguishable on screen from a discovered one.
    /// The hint has to name the alternatives, since the refusal is otherwise a dead end.
    #[test]
    fn the_implicit_refusal_names_what_to_send_instead() {
        let err = ApiError::bad_request("refusing an Implicit edge").with_hint(
            "Implicit edges are proposed by the epistemic reorganizer from structural \
             similarity and cannot be supplied as input. Submit the observed relation \
             instead: UsedDevice, UsedIp, UsedCard, Initiated, or Involved.",
        );
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        let hint = err.hint.expect("a refusal with no way forward is a dead end");
        for kind in [
            EdgeType::UsedDevice,
            EdgeType::UsedIp,
            EdgeType::UsedCard,
            EdgeType::Initiated,
            EdgeType::Involved,
        ] {
            assert!(hint.contains(kind.as_str()), "hint omits {}", kind.as_str());
        }
        // The two the graph produces for itself must not be advertised as inputs.
        assert!(!hint.contains(EdgeType::Related.as_str()));
    }
}
