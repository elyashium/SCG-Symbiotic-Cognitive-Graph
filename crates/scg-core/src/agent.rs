//! Agents: bounded reasoning loops that read the graph, retrieve stored text, and
//! may spawn children.
//!
//! ## An agent is not a node, and that is load-bearing
//!
//! A node holds belief, propagates it, and is scored. An agent holds none of that: it
//! is a task with a question, a deadline, and a spend limit. It reads the graph
//! through the same two message types any outside caller uses —
//! [`crate::event::Message::Inspect`] and [`crate::event::Message::Retrieve`] — and
//! writes nothing back.
//!
//! The reason to be strict about this is the system's central claim: reasoning happens
//! locally, triggered by topology change, rather than being pulled by an external
//! orchestrator on a schedule. An agent *is* a pull. It is allowed to exist because a
//! person asked a question, and it is kept structurally incapable of becoming the
//! orchestrator:
//!
//! - **No node can create one.** Agent mailboxes are not in
//!   [`crate::registry::GraphRegistry`]; they are in [`AgentRegistry`], which the
//!   supervisor owns. A node holds an `Arc<GraphRegistry>` and nothing else, so there
//!   is no method reachable from inside a node's handler that spawns or addresses an
//!   agent. This is the difference between a rule and a fact, and the same reasoning
//!   that keeps node state out of the registry keeps agents out of it.
//! - **An agent never writes to a node.** It cannot raise belief, add an edge, or
//!   trigger a diagnosis. Nothing an agent concludes can end up in a fraud score, so
//!   no metric in the eval report can be contaminated by one. `AgentConfig::enabled`
//!   is false in [`crate::config::EngineConfig::for_eval`] as well, so agents are not
//!   even competing for inference-pool slots while accuracy is being measured.
//! - **Agents are bounded four ways.** Breadth, total spend, recursion depth, and
//!   wall-clock. See [`crate::config::AgentConfig`].
//!
//! ## Why there is no supervisor task
//!
//! Every other background process here is a task with a loop, because each has
//! periodic work to do. Agent supervision has none: admission is one atomic
//! compare-exchange, concurrency is a semaphore, and cancellation is a set of
//! `JoinHandle`s. A task would add a channel hop, a second place for shutdown to go
//! wrong, and a queue whose depth is already bounded by `max_total`. `spawn_agents`
//! therefore returns a handle rather than a `JoinHandle`.
//!
//! ## The deadline is shared by a whole question, not per agent
//!
//! The root agent sets one absolute instant and every descendant inherits it. The
//! alternative — each agent getting its own `deadline` from config — guarantees that a
//! parent times out while its children are still inside their own budgets, so the work
//! is done and then thrown away. One deadline per question is also the thing a person
//! asking the question actually cares about.

use crate::config::EngineConfig;
use crate::embed::{Embedding, TextEmbedder};
use crate::event::ObservabilityEvent;
use crate::memory::MemoryIndex;
use crate::reason::{ContextFragment, Reasoner, ReasoningOutcome, ReasoningTask, MAX_FRAGMENTS};
use crate::registry::GraphRegistry;
use crate::types::{clip_chars, ChunkQuery, EntityType, NodeId, NodeSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub type AgentId = String;

/// Characters of a goal carried forward. A question is a sentence; anything past
/// this is a paste accident, and it is external input either way.
pub const MAX_GOAL_CHARS: usize = 600;

/// Entity nodes rendered into one agent's context.
///
/// Small because they compete with retrieved documents for the same six fragment
/// slots, and an agent that fills its whole context with node summaries has stopped
/// using the corpus it was given.
pub const MAX_FOCUS: usize = 3;

/// Tokens allowed for the decomposition step. It emits a short list, and a planner
/// that starts writing prose has already failed the format.
pub const PLAN_TOKENS: usize = 200;

/// Tokens allowed for the final answer.
pub const ANSWER_TOKENS: usize = 480;

/// Line prefix a planner must use for each sub-question.
///
/// A marker rather than JSON, for the same reason the scoring contract is prose with
/// one structured escape: a 3B model asked for JSON produces *nearly* JSON, and the
/// failure is a parse error on an answer that was actually fine. A marker degrades
/// instead — lines without it are ignored, and a planner that emits none simply
/// produces no children, which is a valid plan.
pub const SUBQ_MARKER: &str = "SUBQ:";

/// Which limit stopped an agent.
///
/// Named rather than collapsed into a string, because "the model had nothing useful to
/// say" and "the supervisor would not let it try" have completely different fixes, and
/// a demo that shows a graceful failure has to be able to say which one it is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bound {
    /// `AgentConfig::enabled` is false.
    Disabled,
    MaxDepth,
    MaxTotal,
    MaxChildren,
    MaxInferenceCalls,
    Deadline,
    /// The supervisor is shutting down.
    ShuttingDown,
}

impl Bound {
    pub fn as_str(self) -> &'static str {
        match self {
            Bound::Disabled => "agents_disabled",
            Bound::MaxDepth => "max_depth",
            Bound::MaxTotal => "max_total",
            Bound::MaxChildren => "max_children",
            Bound::MaxInferenceCalls => "max_inference_calls",
            Bound::Deadline => "deadline",
            Bound::ShuttingDown => "shutting_down",
        }
    }
}

impl std::fmt::Display for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What one agent produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome")]
pub enum AgentOutcome {
    Answered {
        text: String,
        /// Where the answer came from — chunk ids, node ids, child agent ids. Shown
        /// wherever the answer is shown. An answer with no checkable provenance is
        /// indistinguishable from one the model invented.
        sources: Vec<String>,
    },
    /// The work ran and produced nothing usable. The reason distinguishes "nothing
    /// stored matches this" from "the model server is down".
    NeedsHumanReview { reason: String },
    /// A bound stopped it. Not a failure of the model — a refusal by the supervisor.
    Declined { bound: Bound, detail: String },
}

impl AgentOutcome {
    pub fn review(reason: impl Into<String>) -> Self {
        AgentOutcome::NeedsHumanReview {
            reason: reason.into(),
        }
    }

    pub fn declined(bound: Bound, detail: impl Into<String>) -> Self {
        AgentOutcome::Declined {
            bound,
            detail: detail.into(),
        }
    }

    /// Discriminant name, for the observability channel and stats. Not the answer:
    /// an answer is a document and that channel is a firehose.
    pub fn kind(&self) -> &'static str {
        match self {
            AgentOutcome::Answered { .. } => "answered",
            AgentOutcome::NeedsHumanReview { .. } => "needs_human_review",
            AgentOutcome::Declined { bound, .. } => bound.as_str(),
        }
    }

    /// `None` for both non-answer cases, so `answer_text().unwrap_or_default()` can
    /// never render a failure's explanation as though it were the answer.
    pub fn answer_text(&self) -> Option<&str> {
        match self {
            AgentOutcome::Answered { text, .. } => Some(text),
            _ => None,
        }
    }

    pub fn is_answer(&self) -> bool {
        matches!(self, AgentOutcome::Answered { .. })
    }
}

/// What a caller asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRequest {
    pub goal: String,
    /// Nodes to summarise into the context regardless of what retrieval finds.
    ///
    /// This is how "why is user-17 flagged?" works: the agent reads that node's audit
    /// trail through `Inspect` and the model explains it. Ids the goal mentions are
    /// picked up automatically as well; this field is for the ones it does not.
    pub focus: Vec<NodeId>,
    pub depth: u8,
    pub parent: Option<AgentId>,
}

impl AgentRequest {
    pub fn new(goal: impl Into<String>) -> Self {
        AgentRequest {
            goal: goal.into(),
            focus: Vec::new(),
            depth: 0,
            parent: None,
        }
    }

    pub fn about(mut self, ids: impl IntoIterator<Item = NodeId>) -> Self {
        self.focus.extend(ids);
        self
    }
}

/// One agent's full record: what it did, what it spent, and what it concluded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReport {
    pub id: AgentId,
    pub goal: String,
    pub depth: u8,
    pub parent: Option<AgentId>,
    pub outcome: AgentOutcome,
    pub elapsed_ms: u64,
    pub inference_calls: u32,
    pub children: Vec<AgentId>,
    pub chunks_retrieved: usize,
    pub nodes_inspected: usize,
    /// Ordered account of every step, including the ones that produced nothing.
    ///
    /// This is the agent-side analogue of a node's audit log, and it exists for the
    /// same reason: a decision nobody can reconstruct is not evidence of anything. It
    /// is also populated on the deadline path, so a timeout reports how far it got
    /// rather than reporting only that it stopped.
    pub trace: Vec<String>,
    /// Reasoner backend that produced the answer, so an answer can be attributed.
    pub reasoner: String,
}

impl AgentReport {
    /// Compact rendering for a terminal.
    pub fn summary(&self) -> String {
        format!(
            "{} d{} [{}] {}ms, {} model calls, {} chunks, {} nodes, {} children  ({})",
            self.id,
            self.depth,
            self.outcome.kind(),
            self.elapsed_ms,
            self.inference_calls,
            self.chunks_retrieved,
            self.nodes_inspected,
            self.children.len(),
            self.reasoner,
        )
    }
}

/// An agent currently running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAgent {
    pub id: AgentId,
    pub goal: String,
    pub depth: u8,
    pub parent: Option<AgentId>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStats {
    /// Agents admitted, ever. Compared against `AgentConfig::max_total`.
    pub started: u64,
    pub finished: u64,
    pub answered: u64,
    pub needs_review: u64,
    pub declined: u64,
    pub running: usize,
    /// Model calls made by agents, across all of them.
    pub inference_calls: u64,
}

/// The agent directory. Deliberately *not* part of [`GraphRegistry`]; see the module
/// docs.
pub struct AgentRegistry {
    /// Live agents by id. A `std::sync::Mutex` rather than an async one because every
    /// critical section here is an insert, a remove, or a clone of a small map — and
    /// the guard is never held across an await, which is checked by the fact that no
    /// method on this type is `async`.
    live: Mutex<BTreeMap<AgentId, LiveEntry>>,
    seq: AtomicU64,
    started: AtomicU64,
    finished: AtomicU64,
    answered: AtomicU64,
    needs_review: AtomicU64,
    declined: AtomicU64,
    inference_calls: AtomicU64,
    /// Set once, never cleared. Reserving past this is refused rather than queued.
    max_total: usize,
    shutting_down: std::sync::atomic::AtomicBool,
}

struct LiveEntry {
    goal: String,
    depth: u8,
    parent: Option<AgentId>,
    started: Instant,
    /// An [`AbortHandle`](tokio::task::AbortHandle) rather than the `JoinHandle`,
    /// because the spawner keeps the `JoinHandle` in order to await the outcome.
    /// Storing the join handle here instead would mean either the directory or the
    /// spawner has it, and the one that does not would be unable to do its job.
    abort: Option<tokio::task::AbortHandle>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Poison recovery rather than a panic. The protected value is a directory of
    // running agents; a thread that panicked while holding it leaves a map that is
    // structurally fine, and taking the whole process down over it would turn one
    // agent's bug into an outage.
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AgentRegistry {
    pub fn new(max_total: usize) -> Self {
        AgentRegistry {
            live: Mutex::new(BTreeMap::new()),
            seq: AtomicU64::new(0),
            started: AtomicU64::new(0),
            finished: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            needs_review: AtomicU64::new(0),
            declined: AtomicU64::new(0),
            inference_calls: AtomicU64::new(0),
            max_total,
            shutting_down: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Claim one of the `max_total` slots, or refuse.
    ///
    /// `try_update` rather than `fetch_add` then compare: with `fetch_add`, two
    /// concurrent callers at the limit both increment and both see a number over it,
    /// and whichever of them "gives back" its increment has already let the other
    /// through. A compare-exchange loop makes the limit a limit.
    fn reserve(&self) -> Option<u64> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        self.started
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                if (n as usize) < self.max_total {
                    Some(n + 1)
                } else {
                    None
                }
            })
            .ok()
            .map(|_| self.seq.fetch_add(1, Ordering::SeqCst))
    }

    fn enter(&self, id: AgentId, entry: LiveEntry) {
        lock(&self.live).insert(id, entry);
    }

    fn attach(&self, id: &str, abort: tokio::task::AbortHandle) {
        if let Some(e) = lock(&self.live).get_mut(id) {
            e.abort = Some(abort);
        }
    }

    fn leave(&self, id: &str, outcome: &AgentOutcome) {
        lock(&self.live).remove(id);
        self.finished.fetch_add(1, Ordering::Relaxed);
        match outcome {
            AgentOutcome::Answered { .. } => self.answered.fetch_add(1, Ordering::Relaxed),
            AgentOutcome::NeedsHumanReview { .. } => {
                self.needs_review.fetch_add(1, Ordering::Relaxed)
            }
            AgentOutcome::Declined { .. } => self.declined.fetch_add(1, Ordering::Relaxed),
        };
    }

    fn note_inference(&self) {
        self.inference_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn list(&self) -> Vec<LiveAgent> {
        lock(&self.live)
            .iter()
            .map(|(id, e)| LiveAgent {
                id: id.clone(),
                goal: e.goal.clone(),
                depth: e.depth,
                parent: e.parent.clone(),
                elapsed_ms: e.started.elapsed().as_millis() as u64,
            })
            .collect()
    }

    pub fn stats(&self) -> AgentStats {
        AgentStats {
            started: self.started.load(Ordering::Relaxed),
            finished: self.finished.load(Ordering::Relaxed),
            answered: self.answered.load(Ordering::Relaxed),
            needs_review: self.needs_review.load(Ordering::Relaxed),
            declined: self.declined.load(Ordering::Relaxed),
            running: lock(&self.live).len(),
            inference_calls: self.inference_calls.load(Ordering::Relaxed),
        }
    }

    /// Stop admitting, and abort whatever is running.
    ///
    /// Abort rather than a cooperative signal: an agent's longest wait is a blocking
    /// prediction on the inference pool's own threads, which a cancellation flag
    /// cannot interrupt anyway. Aborting drops the future at its next await point,
    /// the pool's worker finishes its current prediction and finds nobody listening,
    /// and no node state is involved in either — an agent writes to nothing, so there
    /// is nothing here to leave half-written.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let handles: Vec<tokio::task::AbortHandle> = lock(&self.live)
            .values_mut()
            .filter_map(|e| e.abort.take())
            .collect();
        // Collected first, then aborted outside the guard. Aborting under it would
        // hold the directory's lock while waking arbitrary tasks, and one of those
        // tasks' cleanup paths calls `leave`, which takes the same lock.
        for h in handles {
            h.abort();
        }
    }
}

/// Everything an agent needs, shared by every agent in the process.
struct AgentCtx {
    cfg: Arc<EngineConfig>,
    registry: Arc<GraphRegistry>,
    memory: Option<MemoryIndex>,
    reasoner: Arc<dyn Reasoner>,
    embedder: Arc<dyn TextEmbedder>,
    /// `max_concurrent` permits. Released before an agent awaits its children — see
    /// [`run`], where holding it across that await would deadlock.
    slots: Arc<Semaphore>,
    agents: Arc<AgentRegistry>,
}

/// Per-agent scratch, shared with the deadline wrapper so a timeout still reports the
/// trace and the spend up to the moment it fired.
struct Scratch {
    trace: Mutex<Vec<String>>,
    inference_calls: AtomicU32,
    chunks: AtomicUsize,
    inspected: AtomicUsize,
    children: Mutex<Vec<AgentId>>,
}

impl Scratch {
    fn new() -> Self {
        Scratch {
            trace: Mutex::new(Vec::new()),
            inference_calls: AtomicU32::new(0),
            chunks: AtomicUsize::new(0),
            inspected: AtomicUsize::new(0),
            children: Mutex::new(Vec::new()),
        }
    }

    fn note(&self, line: impl Into<String>) {
        let line = line.into();
        tracing::debug!(%line, "agent step");
        lock(&self.trace).push(line);
    }

    /// Claim one model call, or report that the budget is gone. Same
    /// compare-exchange reasoning as [`AgentRegistry::reserve`].
    fn claim_inference(&self, max: u32) -> bool {
        self.inference_calls
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                if n < max {
                    Some(n + 1)
                } else {
                    None
                }
            })
            .is_ok()
    }

    fn remaining_inference(&self, max: u32) -> u32 {
        max.saturating_sub(self.inference_calls.load(Ordering::SeqCst))
    }
}

/// Handle to the agent subsystem.
#[derive(Clone)]
pub struct AgentHandle {
    ctx: Arc<AgentCtx>,
}

impl AgentHandle {
    /// Ask a question. Returns when the agent (and its subtree) finishes, declines,
    /// or hits the shared deadline.
    pub async fn ask(&self, req: AgentRequest) -> AgentReport {
        // A caller-supplied depth is ignored for a root request: depth is the
        // supervisor's bookkeeping, and letting an outside caller start at depth 0
        // with a parent id would make the tree in the trace a fiction.
        let req = AgentRequest {
            depth: 0,
            parent: None,
            ..req
        };
        start(self.ctx.clone(), req, None).await
    }

    pub fn live(&self) -> Vec<LiveAgent> {
        self.ctx.agents.list()
    }

    pub fn stats(&self) -> AgentStats {
        self.ctx.agents.stats()
    }

    pub fn enabled(&self) -> bool {
        self.ctx.cfg.agents.enabled
    }

    pub fn reasoner_name(&self) -> String {
        self.ctx.reasoner.name()
    }

    pub fn embedder_name(&self) -> String {
        self.ctx.embedder.name()
    }

    /// Stop admitting and abort what is running.
    pub fn shutdown(&self) {
        self.ctx.agents.shutdown();
        // Close the semaphore so anything parked waiting for a slot returns
        // immediately with `Bound::ShuttingDown` instead of waiting out the deadline.
        self.ctx.slots.close();
    }
}

/// Build the agent subsystem.
///
/// `memory` is optional so a graph configured without the memory subsystem still gets
/// agents that can read entity nodes — a question about why a user is flagged does not
/// need a corpus.
pub fn spawn_agents(
    cfg: Arc<EngineConfig>,
    registry: Arc<GraphRegistry>,
    memory: Option<MemoryIndex>,
    reasoner: Arc<dyn Reasoner>,
    embedder: Arc<dyn TextEmbedder>,
) -> AgentHandle {
    let max_concurrent = cfg.agents.max_concurrent.max(1);
    let ctx = Arc::new(AgentCtx {
        agents: Arc::new(AgentRegistry::new(cfg.agents.max_total.max(1))),
        slots: Arc::new(Semaphore::new(max_concurrent)),
        cfg,
        registry,
        memory,
        reasoner,
        embedder,
    });
    AgentHandle { ctx }
}

// ---------------------------------------------------------------------------
// Admission and the deadline wrapper
// ---------------------------------------------------------------------------

/// Admit an agent, run it under the shared deadline, and produce its report.
///
/// Boxed because this is mutually recursive with [`run`] — an agent spawns children,
/// which are agents. Without the indirection the compiler has to construct an
/// infinitely-sized future type and fails.
fn start(
    ctx: Arc<AgentCtx>,
    req: AgentRequest,
    inherited_deadline: Option<Instant>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AgentReport> + Send>> {
    Box::pin(async move {
        let goal = clip_chars(req.goal.trim(), MAX_GOAL_CHARS);
        let started = Instant::now();
        let scratch = Arc::new(Scratch::new());

        let refuse = |bound: Bound, detail: String| AgentReport {
            id: "agent-unadmitted".to_string(),
            goal: goal.clone(),
            depth: req.depth,
            parent: req.parent.clone(),
            outcome: AgentOutcome::declined(bound, detail),
            elapsed_ms: started.elapsed().as_millis() as u64,
            inference_calls: 0,
            children: Vec::new(),
            chunks_retrieved: 0,
            nodes_inspected: 0,
            trace: Vec::new(),
            reasoner: ctx.reasoner.name(),
        };

        if !ctx.cfg.agents.enabled {
            return refuse(
                Bound::Disabled,
                "agents are disabled in this configuration".to_string(),
            );
        }
        if req.depth > ctx.cfg.agents.max_depth {
            return refuse(
                Bound::MaxDepth,
                format!(
                    "depth {} exceeds max_depth {}",
                    req.depth, ctx.cfg.agents.max_depth
                ),
            );
        }

        let deadline = inherited_deadline.unwrap_or_else(|| started + ctx.cfg.agents.deadline);
        if Instant::now() >= deadline {
            return refuse(
                Bound::Deadline,
                "the question's deadline passed before this agent started".to_string(),
            );
        }

        let Some(seq) = ctx.agents.reserve() else {
            let stats = ctx.agents.stats();
            return refuse(
                if stats.started as usize >= ctx.cfg.agents.max_total {
                    Bound::MaxTotal
                } else {
                    Bound::ShuttingDown
                },
                format!(
                    "{} agents started against a max_total of {}",
                    stats.started, ctx.cfg.agents.max_total
                ),
            );
        };
        let id: AgentId = format!("agent-{seq}");

        ctx.agents.enter(
            id.clone(),
            LiveEntry {
                goal: goal.clone(),
                depth: req.depth,
                parent: req.parent.clone(),
                started,
                abort: None,
            },
        );
        ctx.registry.emit(ObservabilityEvent::AgentSpawned {
            id: id.clone(),
            parent: req.parent.clone(),
            depth: req.depth,
            goal: goal.clone(),
        });
        scratch.note(format!(
            "admitted as {id} at depth {} with {}ms of budget",
            req.depth,
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
        ));

        // The body runs in its own task so `AgentRegistry::shutdown` has something to
        // abort. Awaiting the handle here keeps `start` a plain async call from the
        // caller's point of view.
        let body = {
            let ctx = ctx.clone();
            let scratch = scratch.clone();
            let id = id.clone();
            let goal = goal.clone();
            let focus = req.focus.clone();
            let depth = req.depth;
            tokio::spawn(async move {
                match tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    run(ctx, id, goal, focus, depth, deadline, scratch.clone()),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        scratch.note("the question's deadline passed mid-step");
                        AgentOutcome::declined(
                            Bound::Deadline,
                            "the question's deadline passed; the trace shows how far it got"
                                .to_string(),
                        )
                    }
                }
            })
        };
        ctx.agents.attach(&id, body.abort_handle());

        let outcome = match body.await {
            Ok(o) => o,
            // Aborted by shutdown, or the body panicked. Either is a non-answer, and
            // an agent writes to no node, so there is nothing half-applied to undo.
            Err(e) if e.is_cancelled() => AgentOutcome::declined(
                Bound::ShuttingDown,
                "the agent was aborted before it finished".to_string(),
            ),
            Err(e) => {
                scratch.note(format!("the agent task ended abnormally: {e}"));
                AgentOutcome::review(format!("the agent task ended abnormally: {e}"))
            }
        };

        let report = AgentReport {
            id: id.clone(),
            goal,
            depth: req.depth,
            parent: req.parent.clone(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            inference_calls: scratch.inference_calls.load(Ordering::SeqCst),
            children: lock(&scratch.children).clone(),
            chunks_retrieved: scratch.chunks.load(Ordering::SeqCst),
            nodes_inspected: scratch.inspected.load(Ordering::SeqCst),
            trace: lock(&scratch.trace).clone(),
            reasoner: ctx.reasoner.name(),
            outcome,
        };

        ctx.agents.leave(&id, &report.outcome);
        ctx.registry.emit(ObservabilityEvent::AgentFinished {
            id,
            outcome: report.outcome.kind().to_string(),
            elapsed_ms: report.elapsed_ms,
            inference_calls: report.inference_calls,
        });
        report
    })
}

// ---------------------------------------------------------------------------
// The loop itself
// ---------------------------------------------------------------------------

async fn run(
    ctx: Arc<AgentCtx>,
    id: AgentId,
    goal: String,
    focus: Vec<NodeId>,
    depth: u8,
    deadline: Instant,
    scratch: Arc<Scratch>,
) -> AgentOutcome {
    if goal.is_empty() {
        return AgentOutcome::review("the goal was empty after trimming");
    }
    let max_calls = ctx.cfg.agents.max_inference_calls;
    if max_calls == 0 {
        return AgentOutcome::declined(
            Bound::MaxInferenceCalls,
            "max_inference_calls is 0, so no agent can reason".to_string(),
        );
    }

    let mut fragments: Vec<ContextFragment> = Vec::new();

    // ---- 1. Stored text -----------------------------------------------------
    // Not gated on a permit: this is mailbox traffic and vector arithmetic, not a
    // model call, and making it wait for one of two slots would serialise retrieval
    // behind unrelated agents' predictions.
    match (&ctx.memory, ctx.cfg.memory.enabled) {
        (Some(memory), true) => {
            fragments.extend(retrieve(&ctx, memory, &goal, &scratch).await);
        }
        (_, false) => scratch.note("memory is disabled; no stored text consulted"),
        (None, _) => scratch.note("no memory index is attached; no stored text consulted"),
    }

    // ---- 2. Entity nodes ----------------------------------------------------
    fragments.extend(entity_context(&ctx, &goal, &focus, &scratch).await);

    if fragments.is_empty() {
        // Nothing retrieved and no node matched. Spending a model call here would be
        // asking a model to answer from nothing, and a fluent answer built from
        // nothing is the exact failure mode this system is meant not to have.
        return AgentOutcome::review(format!(
            "nothing stored or in the graph matched {:?}; ingest a document covering it, \
             or name a node with `about`",
            clip_chars(&goal, 120)
        ));
    }

    // ---- 3. Decomposition ---------------------------------------------------
    // Only when there is room to recurse *and* budget for both a planning call and
    // the answer that has to follow it. Reserving the answer's call by requiring two
    // is what stops an agent from planning itself out of the ability to reply.
    let can_recurse = depth < ctx.cfg.agents.max_depth;
    let budget_for_planning = scratch.remaining_inference(max_calls) >= 2;
    let subquestions = if can_recurse && budget_for_planning && ctx.reasoner.supports_planning() {
        plan(&ctx, &goal, &fragments, &scratch, max_calls).await
    } else {
        scratch.note(format!(
            "no decomposition: depth {depth}/{}, {} model calls left{}",
            ctx.cfg.agents.max_depth,
            scratch.remaining_inference(max_calls),
            if ctx.reasoner.supports_planning() {
                ""
            } else {
                ", extractive reasoner does not plan"
            }
        ));
        Vec::new()
    };

    // ---- 4. Children --------------------------------------------------------
    if !subquestions.is_empty() {
        let allowed = ctx.cfg.agents.max_children;
        if subquestions.len() > allowed {
            // Named, not silently trimmed. A cap that does not say it applied reads
            // as complete coverage.
            scratch.note(format!(
                "{} sub-questions proposed, {} kept ({})",
                subquestions.len(),
                allowed,
                Bound::MaxChildren
            ));
        }
        let mut handles = Vec::new();
        for (i, q) in subquestions.iter().take(allowed).enumerate() {
            scratch.note(format!("spawning child {} for: {q}", i + 1));
            let child = AgentRequest {
                goal: q.clone(),
                focus: Vec::new(),
                depth: depth + 1,
                parent: Some(id.clone()),
            };
            // Spawned rather than pushed as a bare future. `start` returns a lazy
            // future, so collecting them and awaiting in turn would run the children
            // strictly one after another — a fan-out in shape only, with
            // `max_concurrent` never reached and every child's retrieval serialised
            // behind the previous child's model call.
            handles.push(tokio::spawn(start(ctx.clone(), child, Some(deadline))));
        }

        // The permit is *not* held here. A parent parked on its children while
        // holding one of `max_concurrent` slots is a deadlock as soon as the number
        // of waiting parents reaches the permit count: every slot is held by
        // something waiting for something that needs a slot. The permit models
        // contention for the inference pool, and a parent waiting on children is not
        // using the pool.
        for h in handles {
            let report = match h.await {
                Ok(r) => r,
                Err(e) => {
                    // The child's own task was aborted or panicked. It registered
                    // and deregistered itself, and it wrote to no node, so there is
                    // nothing to undo — only something to record.
                    scratch.note(format!("a child ended without reporting: {e}"));
                    continue;
                }
            };
            lock(&scratch.children).push(report.id.clone());
            // A child's spend counts against the parent's model-call budget as well,
            // or `max_inference_calls` bounds one agent while the tree it starts is
            // unbounded.
            let spent = report.inference_calls;
            for _ in 0..spent {
                let _ = scratch.claim_inference(max_calls);
            }
            match &report.outcome {
                AgentOutcome::Answered { text, .. } => {
                    scratch.note(format!(
                        "child {} answered in {}ms",
                        report.id, report.elapsed_ms
                    ));
                    fragments.push(ContextFragment::new(
                        format!("agent:{}", report.id),
                        format!("Sub-question: {}\nFinding: {text}", report.goal),
                        // Above a typical retrieval score on purpose: this fragment
                        // is a synthesis of several retrieved ones, so discarding it
                        // in favour of its own inputs would be a waste of the call
                        // that produced it.
                        0.92,
                    ));
                }
                AgentOutcome::NeedsHumanReview { reason } => scratch.note(format!(
                    "child {} found nothing usable: {reason}",
                    report.id
                )),
                AgentOutcome::Declined { bound, detail } => scratch.note(format!(
                    "child {} was declined ({bound}): {detail}",
                    report.id
                )),
            }
        }
    }

    // ---- 5. The answer ------------------------------------------------------
    if !scratch.claim_inference(max_calls) {
        return AgentOutcome::declined(
            Bound::MaxInferenceCalls,
            format!(
                "the {max_calls}-call budget was spent before the answer; the trace lists \
                 what it went on"
            ),
        );
    }

    let task = ReasoningTask::new(answer_prompt(&goal), fragments, ANSWER_TOKENS);
    let prepared = task.prepared();
    scratch.note(format!(
        "answering from {} fragments, best match {:.2}",
        prepared.len(),
        prepared.first().map(|f| f.relevance).unwrap_or(0.0)
    ));

    let outcome = {
        let Ok(_permit) = ctx.slots.acquire().await else {
            return AgentOutcome::declined(
                Bound::ShuttingDown,
                "the supervisor closed while this agent waited for a slot".to_string(),
            );
        };
        ctx.agents.note_inference();
        ctx.reasoner.reason(&task).await
    };

    match outcome {
        ReasoningOutcome::Answer { text, mut sources } => {
            if text.trim().is_empty() {
                // An empty string would render as a confident blank answer. This is
                // the shape of malformed model output that is easiest to miss.
                return AgentOutcome::review("the reasoner returned an empty answer".to_string());
            }
            if sources.is_empty() {
                // Backfill from what was actually shown, rather than presenting an
                // answer with no provenance at all.
                sources = prepared.iter().map(|f| f.source.clone()).collect();
                scratch.note("the reasoner named no sources; attributing to everything shown");
            }
            scratch.note(format!(
                "answered from {} sources in {} chars",
                sources.len(),
                text.chars().count()
            ));
            AgentOutcome::Answered { text, sources }
        }
        ReasoningOutcome::NeedsHumanReview { reason } => {
            scratch.note(format!("the reasoner declined to answer: {reason}"));
            AgentOutcome::NeedsHumanReview { reason }
        }
    }
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// Embed the question, ask the memory index which nodes to consult, and let those
/// nodes score their own chunks.
///
/// Two hops, and they cannot be collapsed into one: the index holds centroids and node
/// ids, never text, so the only thing that can rank a chunk is the node holding it.
async fn retrieve(
    ctx: &AgentCtx,
    memory: &MemoryIndex,
    goal: &str,
    scratch: &Scratch,
) -> Vec<ContextFragment> {
    let vector = match ctx.embedder.embed(goal).await {
        Embedding::Vector(v) => v,
        Embedding::Unavailable { reason } => {
            scratch.note(format!(
                "the question could not be embedded ({}), so stored text was not consulted: {reason}",
                ctx.embedder.name()
            ));
            return Vec::new();
        }
    };

    let want = ctx.cfg.memory.retrieve_nodes.max(1);
    let hits = memory.search(vector.clone(), want).await;
    if hits.is_empty() {
        scratch.note("the memory index holds nothing yet");
        return Vec::new();
    }
    scratch.note(format!(
        "memory index proposed {} node(s), best {:.2}",
        hits.len(),
        hits.first().map(|h| h.1).unwrap_or(0.0)
    ));

    let mut ids: Vec<NodeId> = hits.iter().map(|(id, _)| id.clone()).collect();

    // Expand one hop along content-similarity (`Related`) edges from the top hit
    // (capped at +2 extra nodes) so memory graph structure contributes to retrieval
    // even once the corpus has grown beyond `retrieve_nodes`.
    if let Some((best, _)) = hits.first() {
        if let Some(snap) = ctx.registry.inspect(best, false).await {
            scratch.inspected.fetch_add(1, Ordering::Relaxed);
            let mut added = 0usize;
            let cap = want + 2;
            for e in snap.edges.iter().filter(|e| e.is_related()) {
                if ids.len() >= cap {
                    break;
                }
                if !ids.iter().any(|existing| existing == &e.target) {
                    ids.push(e.target.clone());
                    added += 1;
                }
            }
            if added > 0 {
                scratch.note(format!(
                    "expanded one hop from {best} along {added} related edge(s)"
                ));
            }
        }
    }

    let query = ChunkQuery {
        vector,
        k: ctx.cfg.memory.chunks_per_node.max(1),
    };
    let chunks = ctx
        .registry
        .retrieve_many(&ids, query, ctx.cfg.memory.retrieve_timeout)
        .await;
    scratch.chunks.fetch_add(chunks.len(), Ordering::Relaxed);

    if chunks.is_empty() {
        scratch.note(format!(
            "{} node(s) were asked and none returned a chunk",
            ids.len()
        ));
        return Vec::new();
    }
    scratch.note(format!(
        "{} chunk(s) retrieved from {} node(s)",
        chunks.len(),
        ids.len()
    ));

    chunks
        .into_iter()
        .map(|c| ContextFragment::new(format!("{}#{}", c.doc, c.ordinal), c.text, c.similarity))
        .collect()
}

/// Summarise the entity nodes a question is about.
///
/// Explicit `focus` first, then any live node id the goal names. The automatic part is
/// what makes `ask "why is user-17 flagged?"` work with no flags, and it is a
/// substring scan rather than anything cleverer because the ids are the ingest's own
/// and a wrong match costs one wasted fragment.
async fn entity_context(
    ctx: &AgentCtx,
    goal: &str,
    focus: &[NodeId],
    scratch: &Scratch,
) -> Vec<ContextFragment> {
    let mut ordered: Vec<(NodeId, f32)> = Vec::new();
    for id in focus {
        if ordered.len() >= MAX_FOCUS {
            break;
        }
        if !ordered.iter().any(|(existing, _)| existing == id) {
            ordered.push((id.clone(), 1.0));
        }
    }

    if ordered.len() < MAX_FOCUS {
        let lowered = goal.to_lowercase();
        // Memory nodes are excluded: retrieval already covers them, and an entity
        // summary of one would describe its edges rather than its text.
        let mut mentioned: Vec<NodeId> = Vec::new();
        for t in EntityType::ALL.iter().filter(|t| t.is_scored()) {
            for id in ctx.registry.ids_of_type(*t) {
                // Three characters, so a node called `a` does not match every
                // question containing the letter.
                if id.chars().count() >= 3 && lowered.contains(&id.to_lowercase()) {
                    mentioned.push(id);
                }
            }
        }
        // Longest first: `user-171` should win over `user-17` when the goal contains
        // the longer id.
        mentioned.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
        for id in mentioned {
            if ordered.len() >= MAX_FOCUS {
                break;
            }
            if !ordered.iter().any(|(existing, _)| existing == &id) {
                ordered.push((id, 0.9));
            }
        }
    }

    if ordered.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut visited: Vec<NodeId> = Vec::new();
    let mut first_snap: Option<NodeSnapshot> = None;
    for (id, relevance) in ordered {
        match ctx.registry.inspect(&id, true).await {
            Some(snap) => {
                scratch.inspected.fetch_add(1, Ordering::Relaxed);
                visited.push(id.clone());
                out.push(ContextFragment::new(id, render_node(&snap), relevance));
                if first_snap.is_none() {
                    first_snap = Some(snap);
                }
            }
            None => scratch.note(format!("{id} did not answer an inspect; skipped")),
        }
    }
    // Pull in the highest-belief neighbour of the primary entity if there is still
    // focus room, so asking about an actor naturally explains the shared hub/peer.
    if out.len() < MAX_FOCUS {
        if let Some(snap) = first_snap {
            let mut peers: Vec<(&String, &f32)> = snap.neighbor_beliefs.iter().collect();
            peers.sort_by(|a, b| b.1.total_cmp(a.1));
            for (peer_id, belief) in peers {
                if out.len() >= MAX_FOCUS || *belief <= 0.05 {
                    break;
                }
                if visited.iter().any(|v| v == peer_id) {
                    continue;
                }
                if let Some(peer_snap) = ctx.registry.inspect(peer_id, true).await {
                    scratch.inspected.fetch_add(1, Ordering::Relaxed);
                    visited.push(peer_id.clone());
                    out.push(ContextFragment::new(
                        peer_id.clone(),
                        render_node(&peer_snap),
                        0.80,
                    ));
                }
            }
        }
    }
    if !out.is_empty() {
        scratch.note(format!("{} node(s) summarised into context", out.len()));
    }
    out
}

/// A node's own account of itself, as text.
///
/// Built from the snapshot the node produced, including the tail of its audit log —
/// which is what lets an agent answer *why* something is flagged rather than only
/// *that* it is. Nothing here is recomputed: every number is the node's.
pub fn render_node(snap: &NodeSnapshot) -> String {
    let mut s = String::with_capacity(768);
    s.push_str(&format!(
        "Node {} is a {:?}. Suspicion {:.2} (peak {:.2}), local pressure {:.2}, \
         {} edges, {} scoring calls, idle {:.0}s.\n",
        snap.id,
        snap.entity_type,
        snap.confidence,
        snap.peak_confidence,
        snap.local_pressure,
        snap.degree,
        snap.diagnoses,
        snap.idle_secs,
    ));
    if snap.needs_review {
        s.push_str(&format!(
            "Flagged for human review: {}\n",
            snap.review_reason
                .as_deref()
                .unwrap_or("no reason recorded")
        ));
    }
    if snap.hard_signals.is_empty() {
        s.push_str("No external evidence has been attached to it.\n");
    } else {
        s.push_str(&format!(
            "External evidence: {}.\n",
            snap.hard_signals.join("; ")
        ));
    }
    let fan = &snap.fan_in;
    if fan.users + fan.devices + fan.ips + fan.cards > 0 {
        s.push_str(&format!(
            "Disclosed fan-in: {} users, {} devices, {} ips, {} cards.\n",
            fan.users, fan.devices, fan.ips, fan.cards
        ));
    }
    if !snap.neighbor_beliefs.is_empty() {
        let mut peers: Vec<(&String, &f32)> = snap.neighbor_beliefs.iter().collect();
        peers.sort_by(|a, b| b.1.total_cmp(a.1));
        let top: Vec<String> = peers
            .iter()
            .take(4)
            .map(|(id, b)| format!("{id} at {b:.2}"))
            .collect();
        s.push_str(&format!(
            "Most suspicious neighbours: {}.\n",
            top.join(", ")
        ));
    }
    if snap.hit_diagnosis_cap {
        s.push_str(
            "Its per-node scoring budget was exhausted, so some triggers were not scored.\n",
        );
    }
    if !snap.audit.is_empty() {
        s.push_str("Recent decisions, oldest first:\n");
        // The tail, because the last few entries are what explain the current value.
        let tail = snap.audit.iter().rev().take(5).collect::<Vec<_>>();
        for e in tail.iter().rev() {
            s.push_str(&format!("  {}\n", e.summary()));
        }
        if snap.audit_dropped > 0 {
            s.push_str(&format!(
                "  ({} earlier entries were dropped by the retention window)\n",
                snap.audit_dropped
            ));
        }
    }
    if !snap.chunks.is_empty() {
        s.push_str(&format!(
            "It holds {} stored chunk(s) from {}.\n",
            snap.chunks.len(),
            snap.chunks
                .iter()
                .map(|c| c.doc.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    s
}

/// Ask the model whether the question needs splitting, and into what.
async fn plan(
    ctx: &AgentCtx,
    goal: &str,
    fragments: &[ContextFragment],
    scratch: &Scratch,
    max_calls: u32,
) -> Vec<String> {
    if !scratch.claim_inference(max_calls) {
        scratch.note("no model call left for decomposition");
        return Vec::new();
    }
    let task = ReasoningTask::new(plan_prompt(goal), fragments.to_vec(), PLAN_TOKENS);

    let outcome = {
        let Ok(_permit) = ctx.slots.acquire().await else {
            scratch.note("the supervisor closed while waiting for a slot to plan");
            return Vec::new();
        };
        ctx.agents.note_inference();
        ctx.reasoner.reason(&task).await
    };

    match outcome {
        ReasoningOutcome::Answer { text, .. } => {
            let subs = parse_subquestions(&text, goal, ctx.cfg.agents.max_children.max(1) * 2);
            if subs.is_empty() {
                scratch.note("the planner proposed no sub-questions");
            } else {
                scratch.note(format!(
                    "the planner proposed {} sub-question(s)",
                    subs.len()
                ));
            }
            subs
        }
        ReasoningOutcome::NeedsHumanReview { reason } => {
            // Not fatal. A planner that cannot plan means no children, and the agent
            // answers directly from what it already retrieved.
            scratch.note(format!("decomposition unavailable: {reason}"));
            Vec::new()
        }
    }
}

/// Pull `SUBQ:`-marked lines out of whatever the model actually returned.
///
/// Written to reject rather than guess. Everything unmarked is ignored, so the
/// extractive no-model reasoner — which quotes document text — yields nothing here
/// instead of turning quoted sentences into a fan-out of agents.
pub fn parse_subquestions(text: &str, parent_goal: &str, max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        // Models like to number things. Strip list decoration ahead of the marker,
        // but nothing else.
        let candidate = trimmed.trim_start_matches(|c: char| {
            c.is_ascii_digit() || matches!(c, '.' | ')' | '-' | '*' | '#' | '>' | ' ' | '\t')
        });
        // `get` rather than slicing: a line starting with a multi-byte character
        // would panic on a byte range that lands inside it.
        let Some(head) = candidate.get(..SUBQ_MARKER.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(SUBQ_MARKER) {
            continue;
        }
        let q = clip_chars(candidate[SUBQ_MARKER.len()..].trim(), MAX_GOAL_CHARS);

        if q.chars().count() < 8 || q.eq_ignore_ascii_case("none") {
            continue;
        }
        // A sub-question identical to its parent is a loop dressed as a plan. Depth
        // would stop it eventually; refusing it costs nothing and stops it now.
        if q.trim().eq_ignore_ascii_case(parent_goal.trim()) {
            continue;
        }
        if out.iter().any(|existing| existing.eq_ignore_ascii_case(&q)) {
            continue;
        }
        out.push(q);
        if out.len() >= max {
            break;
        }
    }
    out
}

fn plan_prompt(goal: &str) -> String {
    format!(
        "You are planning how to answer a question using the excerpts below from a \
         knowledge graph's stored documents and entity relationships.\n\n\
         Question: {goal}\n\n\
         If answering it needs two or more separate lookups, write one line per lookup, \
         each line starting with exactly `{SUBQ_MARKER}` followed by a self-contained \
         question. Write at most three. If the excerpts already cover the question, or \
         it is a single lookup, reply with the single word NONE and nothing else.\n\n\
         Do not answer the question here. Only plan."
    )
}

fn answer_prompt(goal: &str) -> String {
    format!(
        "Answer the question using only the excerpts below from a knowledge graph's \
         stored documents and entity relationships.\n\n\
         Question: {goal}\n\n\
         Cite the excerpt labels you used. If the excerpts do not contain the answer, \
         say exactly what is missing instead of inferring it — an answer that goes \
         beyond them is worse than no answer here, because a reviewer cannot check it."
    )
}

/// `MAX_FRAGMENTS` re-exported at the point of use, so a reader of this module can see
/// what bounds the context an agent assembles without going to find it.
pub const CONTEXT_FRAGMENT_CAP: usize = MAX_FRAGMENTS;

/// `Duration` helper kept beside the bounds it formats, for the CLI's `agents` view.
pub fn fmt_budget(d: Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.0}s", d.as_secs_f32())
    } else {
        format!("{}ms", d.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, EpistemicConfig, MemoryConfig, MetabolismConfig};
    use crate::embed::HashingEmbedder;
    use crate::event::Message;
    use crate::graph::Engine;
    use crate::reason::{AlwaysReviewReasoner, ExtractiveReasoner};
    use crate::scorer::RuleScorer;
    use crate::types::{EdgeType, HardSignalKind, MemoryChunk, StoreResult};
    use tokio::sync::{broadcast, mpsc};

    /// A reasoner that returns a fixed script, one entry per call, so a decomposition
    /// round-trip can be tested without a model.
    struct ScriptedReasoner {
        replies: Mutex<Vec<ReasoningOutcome>>,
        calls: AtomicU32,
    }

    impl ScriptedReasoner {
        fn new(replies: Vec<ReasoningOutcome>) -> Self {
            ScriptedReasoner {
                replies: Mutex::new(replies),
                calls: AtomicU32::new(0),
            }
        }
        fn answer(text: &str) -> ReasoningOutcome {
            ReasoningOutcome::Answer {
                text: text.to_string(),
                sources: vec!["scripted".to_string()],
            }
        }
    }

    #[async_trait::async_trait]
    impl Reasoner for ScriptedReasoner {
        fn name(&self) -> String {
            "scripted-test".to_string()
        }
        async fn reason(&self, _task: &ReasoningTask) -> ReasoningOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut g = lock(&self.replies);
            if g.is_empty() {
                ReasoningOutcome::review("the script ran out")
            } else {
                g.remove(0)
            }
        }
    }

    fn cfg_with(agents: AgentConfig) -> Arc<EngineConfig> {
        Arc::new(EngineConfig {
            agents,
            memory: MemoryConfig {
                // These tests attach no memory index; saying so keeps the trace
                // honest about why nothing was retrieved.
                enabled: false,
                ..MemoryConfig::default()
            },
            ..EngineConfig::default()
        })
    }

    fn registry() -> Arc<GraphRegistry> {
        let (tx, _rx) = broadcast::channel(64);
        Arc::new(GraphRegistry::new(tx))
    }

    /// A mailbox that answers `Inspect` with a fixed snapshot, and accounts for
    /// every message it receives.
    ///
    /// Not a `CognitiveNode`. The agent loop's entire contract with the graph is two
    /// message types, so testing it against a stub that honours that contract tests
    /// the agent — where testing it through `CognitiveNode` would mean a change to
    /// scoring could turn these red for reasons that have nothing to do with agents.
    /// The `message_handled` call is not decoration: `in_flight` is how the eval
    /// harness knows the graph has settled, and a stub that skipped it would leave
    /// the counter permanently above zero.
    fn stub_node(
        registry: &Arc<GraphRegistry>,
        id: &str,
        confidence: f32,
    ) -> tokio::task::JoinHandle<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        registry.register(id.to_string(), EntityType::User, tx);
        let snap = NodeSnapshot {
            id: id.to_string(),
            entity_type: EntityType::User,
            confidence,
            peak_confidence: confidence,
            needs_review: false,
            review_reason: None,
            degree: 1,
            edges: vec![crate::types::Edge::implicit(
                "user-18".to_string(),
                EntityType::User,
                0.96,
            )],
            fan_in: crate::types::FanIn::default(),
            neighbor_beliefs: std::collections::BTreeMap::new(),
            hard_signals: vec!["Chargeback".to_string()],
            diagnoses: 2,
            hit_diagnosis_cap: false,
            local_pressure: 1.4,
            idle_secs: 0.5,
            age_secs: 12.0,
            audit: Vec::new(),
            audit_dropped: 0,
            chunks: Vec::new(),
        };
        let reg = registry.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Message::Inspect { reply, .. } = msg {
                    let _ = reply.send(Box::new(snap.clone()));
                }
                reg.message_handled();
            }
        })
    }

    fn handle(cfg: Arc<EngineConfig>, reasoner: Arc<dyn Reasoner>) -> AgentHandle {
        spawn_agents(
            cfg,
            registry(),
            None,
            reasoner,
            Arc::new(HashingEmbedder::new()),
        )
    }

    #[tokio::test]
    async fn a_disabled_subsystem_declines_by_naming_the_bound() {
        let h = handle(
            cfg_with(AgentConfig {
                enabled: false,
                ..AgentConfig::default()
            }),
            Arc::new(ExtractiveReasoner::new()),
        );
        let r = h.ask(AgentRequest::new("anything at all")).await;
        match r.outcome {
            AgentOutcome::Declined { bound, .. } => assert_eq!(bound, Bound::Disabled),
            other => panic!("expected a decline: {other:?}"),
        }
        assert!(!h.enabled());
    }

    #[tokio::test]
    async fn nothing_retrieved_and_no_node_named_is_a_review_not_an_invented_answer() {
        // The important negative case. With no memory and no matching node there is
        // no context, and an agent that called a model here would be asking it to
        // answer from nothing.
        let scripted = Arc::new(ScriptedReasoner::new(vec![ScriptedReasoner::answer(
            "a confident fabrication",
        )]));
        let h = handle(cfg_with(AgentConfig::default()), scripted.clone());
        let r = h.ask(AgentRequest::new("what is the refund policy")).await;
        match &r.outcome {
            AgentOutcome::NeedsHumanReview { reason } => {
                assert!(reason.contains("nothing stored"), "{reason}");
            }
            other => panic!("expected a review: {other:?}"),
        }
        assert_eq!(
            scripted.calls.load(Ordering::SeqCst),
            0,
            "no model call may be spent when there is no context"
        );
        assert_eq!(r.inference_calls, 0);
        assert!(!r.trace.is_empty(), "the trace must show what was tried");
    }

    #[tokio::test]
    async fn an_empty_goal_is_a_review() {
        let h = handle(
            cfg_with(AgentConfig::default()),
            Arc::new(ExtractiveReasoner::new()),
        );
        let r = h.ask(AgentRequest::new("   \n\t  ")).await;
        assert!(matches!(r.outcome, AgentOutcome::NeedsHumanReview { .. }));
    }

    #[tokio::test]
    async fn a_zero_call_budget_declines_rather_than_reasoning_for_free() {
        let h = handle(
            cfg_with(AgentConfig {
                max_inference_calls: 0,
                ..AgentConfig::default()
            }),
            Arc::new(ExtractiveReasoner::new()),
        );
        let r = h.ask(AgentRequest::new("a real question")).await;
        match r.outcome {
            AgentOutcome::Declined { bound, .. } => {
                assert_eq!(bound, Bound::MaxInferenceCalls)
            }
            other => panic!("expected a decline: {other:?}"),
        }
    }

    #[tokio::test]
    async fn max_total_is_a_limit_and_not_a_suggestion() {
        let h = handle(
            cfg_with(AgentConfig {
                max_total: 2,
                ..AgentConfig::default()
            }),
            Arc::new(ExtractiveReasoner::new()),
        );
        for _ in 0..2 {
            let _ = h.ask(AgentRequest::new("a question with no context")).await;
        }
        let r = h.ask(AgentRequest::new("one too many")).await;
        match r.outcome {
            AgentOutcome::Declined { bound, .. } => assert_eq!(bound, Bound::MaxTotal),
            other => panic!("expected a decline: {other:?}"),
        }
        assert_eq!(h.stats().started, 2);
    }

    #[tokio::test]
    async fn a_root_request_cannot_forge_its_own_depth_or_parent() {
        let h = handle(
            cfg_with(AgentConfig::default()),
            Arc::new(ExtractiveReasoner::new()),
        );
        let r = h
            .ask(AgentRequest {
                goal: "q".to_string(),
                focus: Vec::new(),
                depth: 7,
                parent: Some("agent-999".to_string()),
            })
            .await;
        assert_eq!(r.depth, 0);
        assert_eq!(r.parent, None);
    }

    #[tokio::test]
    async fn a_shutdown_stops_admitting() {
        let h = handle(
            cfg_with(AgentConfig::default()),
            Arc::new(ExtractiveReasoner::new()),
        );
        h.shutdown();
        let r = h.ask(AgentRequest::new("after the lights went out")).await;
        match r.outcome {
            AgentOutcome::Declined { bound, .. } => assert_eq!(bound, Bound::ShuttingDown),
            other => panic!("expected a decline: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_focus_node_that_does_not_exist_is_reported_rather_than_assumed() {
        let h = handle(
            cfg_with(AgentConfig::default()),
            Arc::new(ExtractiveReasoner::new()),
        );
        let r = h
            .ask(AgentRequest::new("why is user-17 flagged").about(["user-17".to_string()]))
            .await;
        // No node, no memory, so no context — and the agent says so instead of
        // asking a model to describe a node nobody could read.
        assert!(matches!(r.outcome, AgentOutcome::NeedsHumanReview { .. }));
        assert_eq!(r.inference_calls, 0);
        assert_eq!(r.nodes_inspected, 0);
        assert!(
            r.trace
                .iter()
                .any(|l| l.contains("did not answer an inspect")),
            "{:?}",
            r.trace
        );
    }

    #[tokio::test]
    async fn a_reasoner_that_always_reviews_produces_a_review_not_a_panic() {
        // The graceful-failure path end to end: real context is assembled, the model
        // is unusable, and the agent reports that rather than dying or inventing
        // something. `max_depth: 0` keeps it to a single model call.
        let registry = registry();
        let _node = stub_node(&registry, "user-17", 0.81);
        let h = spawn_agents(
            cfg_with(AgentConfig {
                max_depth: 0,
                ..AgentConfig::default()
            }),
            registry,
            None,
            Arc::new(AlwaysReviewReasoner::new("the model server is down")),
            Arc::new(HashingEmbedder::new()),
        );
        let r = h.ask(AgentRequest::new("why is user-17 flagged")).await;
        match &r.outcome {
            AgentOutcome::NeedsHumanReview { reason } => {
                assert_eq!(reason, "the model server is down");
            }
            other => panic!("expected a review: {other:?}"),
        }
        // The id was picked out of the question with no `about` flag, and the node's
        // own snapshot was read through its mailbox.
        assert_eq!(r.nodes_inspected, 1);
        assert_eq!(r.inference_calls, 1);
        assert_eq!(h.stats().needs_review, 1);
    }

    #[tokio::test]
    async fn an_empty_answer_is_a_review_rather_than_a_confident_blank() {
        // The malformed-output case that is easiest to miss: a well-formed response
        // containing nothing renders as an answer with no text.
        let registry = registry();
        let _node = stub_node(&registry, "user-17", 0.4);
        let scripted = Arc::new(ScriptedReasoner::new(vec![ScriptedReasoner::answer(
            "   \n ",
        )]));
        let h = spawn_agents(
            cfg_with(AgentConfig {
                max_depth: 0,
                ..AgentConfig::default()
            }),
            registry,
            None,
            scripted,
            Arc::new(HashingEmbedder::new()),
        );
        let r = h.ask(AgentRequest::new("describe user-17")).await;
        match &r.outcome {
            AgentOutcome::NeedsHumanReview { reason } => {
                assert!(reason.contains("empty answer"), "{reason}")
            }
            other => panic!("expected a review: {other:?}"),
        }
        assert_eq!(r.outcome.answer_text(), None);
    }

    #[tokio::test]
    async fn a_plan_becomes_a_child_whose_finding_comes_back() {
        // The decomposition round trip. One child, so the script is deterministic.
        let registry = registry();
        let _node = stub_node(&registry, "user-17", 0.9);
        let scripted = Arc::new(ScriptedReasoner::new(vec![
            // 1: the root plans.
            ScriptedReasoner::answer("Plan:\n1. SUBQ: what evidence is attached to user-17?"),
            // 2: the child answers (depth 1, so it does not plan again).
            ScriptedReasoner::answer("A chargeback is attached to user-17."),
            // 3: the root synthesises.
            ScriptedReasoner::answer("The ring is anchored on user-17."),
        ]));
        let h = spawn_agents(
            cfg_with(AgentConfig {
                max_depth: 1,
                max_children: 1,
                ..AgentConfig::default()
            }),
            registry,
            None,
            scripted.clone(),
            Arc::new(HashingEmbedder::new()),
        );
        let r = h.ask(AgentRequest::new("why is user-17 flagged")).await;
        match &r.outcome {
            AgentOutcome::Answered { text, sources } => {
                assert!(text.contains("anchored on user-17"), "{text}");
                assert!(!sources.is_empty(), "an answer must carry provenance");
            }
            other => panic!("expected an answer: {other:?}\ntrace: {:?}", r.trace),
        }
        assert_eq!(r.children.len(), 1, "trace: {:?}", r.trace);
        assert_eq!(scripted.calls.load(Ordering::SeqCst), 3);
        // Plan, child, synthesis. The child's spend is charged to the parent's
        // budget too, or `max_inference_calls` would bound one agent while the tree
        // it starts stayed unbounded.
        assert_eq!(r.inference_calls, 3);
        let stats = h.stats();
        assert_eq!(stats.started, 2);
        assert_eq!(stats.answered, 2);
        assert_eq!(stats.running, 0);
    }

    #[tokio::test]
    async fn coordinated_agents_read_cross_domain_graphs_and_memory_without_writing_belief() {
        // These are explicit ontology mappings onto the current SCG vocabulary, not
        // claims that the scorer has clinical, cyber, or supply-chain policy. This
        // checks that retrieval, bounded delegation, and provenance work over each
        // mapped graph.
        let cases = [
            (
                "healthcare",
                "patient-17",
                EntityType::User,
                "clinic-4",
                EntityType::Device,
                EdgeType::UsedDevice,
                "patient-18",
            ),
            (
                "cybersecurity",
                "host-17",
                EntityType::Device,
                "jumpbox-4",
                EntityType::Ip,
                EdgeType::UsedIp,
                "host-18",
            ),
            (
                "supply-chain",
                "distributor-17",
                EntityType::User,
                "warehouse-4",
                EntityType::Device,
                EdgeType::UsedDevice,
                "distributor-18",
            ),
        ];

        for (domain, actor, actor_type, resource, resource_type, edge, peer) in cases {
            let query = format!("trace exposure and evidence for {actor} in {domain}");
            let doc_text = format!(
                "{domain} response record: {actor} and {peer} used shared resource {resource}. An external report is attached to {actor}. Query terms: {query}."
            );
            let plan = format!(
                "SUBQ: what external evidence is recorded for {actor}?\nSUBQ: which shared resource connects {actor} and {peer}?"
            );
            let planner = Arc::new(ScriptedReasoner::new(vec![
                ScriptedReasoner::answer(&plan),
                ScriptedReasoner::answer("The record contains the external report."),
                ScriptedReasoner::answer("Both entities connect through the named resource."),
                ScriptedReasoner::answer("The evidence and shared-resource paths are recorded."),
            ]));
            let cfg = EngineConfig {
                agents: AgentConfig {
                    enabled: true,
                    max_depth: 1,
                    max_children: 2,
                    max_total: 8,
                    max_inference_calls: 8,
                    ..AgentConfig::default()
                },
                metabolism: MetabolismConfig {
                    enabled: false,
                    ..MetabolismConfig::default()
                },
                epistemic: EpistemicConfig {
                    enabled: false,
                    ..EpistemicConfig::default()
                },
                ..EngineConfig::default()
            };
            let engine = Engine::start_with(
                cfg,
                Arc::new(RuleScorer::new()),
                planner,
                Arc::new(HashingEmbedder::new()),
            );

            assert!(engine
                .graph
                .link(actor, actor_type, resource, resource_type, edge));
            assert!(engine
                .graph
                .link(peer, actor_type, resource, resource_type, edge));
            assert!(engine
                .graph
                .hard_signal(actor, HardSignalKind::ManualReport));
            let settle = engine
                .registry
                .quiesce(Duration::from_millis(5), 6, Duration::from_secs(3))
                .await;
            assert!(settle.settled, "{domain} graph did not settle: {settle:?}");

            let vector = engine
                .embedder()
                .embed(&doc_text)
                .await
                .into_vector()
                .expect("the local test embedder is available");
            let stored = engine
                .graph
                .store_chunk(MemoryChunk::new(
                    format!("{domain}-response-record"),
                    0,
                    doc_text,
                    vector,
                ))
                .await;
            assert!(
                matches!(stored, StoreResult::Stored { .. }),
                "{domain}: {stored:?}"
            );

            let before = engine
                .registry
                .inspect(actor, false)
                .await
                .expect("the mapped actor exists");
            let report = engine
                .agents()
                .ask(AgentRequest::new(query).about([actor.to_string()]))
                .await;
            assert!(report.outcome.is_answer(), "{domain}: {:?}", report.outcome);
            assert_eq!(report.children.len(), 2, "{domain}: {:?}", report.trace);
            assert_eq!(report.inference_calls, 4, "{domain}: {:?}", report.trace);
            assert!(report.chunks_retrieved > 0, "{domain}: {:?}", report.trace);
            assert!(report.nodes_inspected > 0, "{domain}: {:?}", report.trace);
            let stats = engine.agents().stats();
            assert_eq!(stats.started, 3, "{domain}");
            assert_eq!(stats.answered, 3, "{domain}");
            assert_eq!(stats.running, 0, "{domain}");
            let after = engine
                .registry
                .inspect(actor, false)
                .await
                .expect("the mapped actor remains addressable");
            assert_eq!(
                after.confidence, before.confidence,
                "agents changed {domain} belief"
            );
            engine.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_child_cannot_recurse_past_max_depth() {
        let registry = registry();
        let _node = stub_node(&registry, "user-17", 0.5);
        // Every call proposes another sub-question. Depth is what stops it, not the
        // model's willingness to keep going.
        let scripted = Arc::new(ScriptedReasoner::new(
            (0..8)
                .map(|_| ScriptedReasoner::answer("SUBQ: what else is known about user-17?"))
                .collect(),
        ));
        let h = spawn_agents(
            cfg_with(AgentConfig {
                max_depth: 1,
                max_children: 1,
                max_inference_calls: 8,
                ..AgentConfig::default()
            }),
            registry,
            None,
            scripted,
            Arc::new(HashingEmbedder::new()),
        );
        let r = h.ask(AgentRequest::new("why is user-17 flagged")).await;
        // Root (depth 0) plans and spawns one child; the child (depth 1) is at the
        // limit, so it answers directly. Two agents, never three.
        assert_eq!(h.stats().started, 2);
        assert_eq!(r.children.len(), 1);
    }

    #[test]
    fn only_marked_lines_become_sub_questions() {
        let text = "Here is my plan.\n\
                    1. SUBQ: which devices did the flagged users share?\n\
                    - subq: what evidence is attached to those devices?\n\
                    This line is prose and must be ignored.\n\
                    SUBQ: no\n";
        let subs = parse_subquestions(text, "the parent question", 8);
        assert_eq!(subs.len(), 2, "{subs:?}");
        assert!(subs[0].starts_with("which devices"));
        assert!(subs[1].starts_with("what evidence"));
    }

    #[test]
    fn quoted_document_text_yields_no_sub_questions() {
        // What `ExtractiveReasoner` actually returns. It must not turn into a fan-out
        // of agents built from sentences in a document.
        let text = "No model is configured, so this is the stored text that matched, \
                    quoted verbatim and ranked — not a generated answer.\n\n\
                    [1] docs/rings.md#3 (match 0.71)\n\
                    Ring behaviour shows up as many users sharing one device. \
                    Is that always fraud?\n";
        assert!(parse_subquestions(text, "goal", 8).is_empty());
    }

    #[test]
    fn a_plan_of_none_is_a_valid_plan() {
        assert!(parse_subquestions("NONE", "goal", 8).is_empty());
        assert!(parse_subquestions("SUBQ: NONE", "goal", 8).is_empty());
    }

    #[test]
    fn agent_prompts_are_not_tied_to_fraud_analysis() {
        let plan = plan_prompt("trace a hospital exposure cluster");
        let answer = answer_prompt("trace a hospital exposure cluster");
        assert!(plan.contains("knowledge graph"));
        assert!(answer.contains("knowledge graph"));
        assert!(!plan.to_ascii_lowercase().contains("fraud"));
        assert!(!answer.to_ascii_lowercase().contains("fraud"));
    }

    #[test]
    fn a_sub_question_identical_to_its_parent_is_refused() {
        let subs = parse_subquestions(
            "SUBQ: why is user-17 flagged?\nSUBQ: which devices does it share?",
            "why is user-17 flagged?",
            8,
        );
        assert_eq!(subs.len(), 1);
        assert!(subs[0].starts_with("which devices"));
    }

    #[test]
    fn duplicates_and_the_cap_are_both_applied() {
        let text = "SUBQ: the same question here\nSUBQ: THE SAME QUESTION HERE\n\
                    SUBQ: a different question here\nSUBQ: a third question here\n";
        let subs = parse_subquestions(text, "goal", 2);
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0], "the same question here");
        assert_eq!(subs[1], "a different question here");
    }

    #[test]
    fn a_multibyte_line_cannot_panic_the_parser() {
        // Model output is external input. Byte-slicing the marker off a line
        // beginning with an em-dash panics.
        let text = "—————\nSUBQ: é question with accents é\né\n";
        let subs = parse_subquestions(text, "goal", 8);
        assert_eq!(subs.len(), 1);
        assert!(subs[0].contains("question with accents"));
    }

    #[test]
    fn every_bound_has_a_stable_name() {
        // These strings go into `ObservabilityEvent::AgentFinished` and the CLI, so
        // they are an interface.
        for b in [
            Bound::Disabled,
            Bound::MaxDepth,
            Bound::MaxTotal,
            Bound::MaxChildren,
            Bound::MaxInferenceCalls,
            Bound::Deadline,
            Bound::ShuttingDown,
        ] {
            assert!(!b.as_str().is_empty());
            assert_eq!(b.to_string(), b.as_str());
        }
    }

    #[test]
    fn a_declines_detail_can_never_be_read_as_an_answer() {
        let d = AgentOutcome::declined(Bound::Deadline, "ran out of time");
        assert_eq!(d.answer_text(), None);
        assert!(!d.is_answer());
        assert_eq!(d.kind(), "deadline");
        let r = AgentOutcome::review("no context");
        assert_eq!(r.answer_text(), None);
        assert_eq!(r.kind(), "needs_human_review");
    }

    #[test]
    fn reserve_hands_out_exactly_max_total_slots() {
        let reg = AgentRegistry::new(3);
        assert!(reg.reserve().is_some());
        assert!(reg.reserve().is_some());
        assert!(reg.reserve().is_some());
        assert!(reg.reserve().is_none());
        assert_eq!(reg.stats().started, 3);
    }

    #[test]
    fn a_shut_down_registry_reserves_nothing() {
        let reg = AgentRegistry::new(10);
        reg.shutdown();
        assert!(reg.reserve().is_none());
    }

    #[test]
    fn the_inference_budget_is_exact() {
        let s = Scratch::new();
        assert!(s.claim_inference(2));
        assert_eq!(s.remaining_inference(2), 1);
        assert!(s.claim_inference(2));
        assert_eq!(s.remaining_inference(2), 0);
        assert!(!s.claim_inference(2));
        assert_eq!(s.remaining_inference(2), 0, "must not go negative");
    }

    #[test]
    fn budgets_render_readably() {
        assert_eq!(fmt_budget(Duration::from_millis(500)), "500ms");
        assert_eq!(fmt_budget(Duration::from_secs(90)), "90s");
    }
}
