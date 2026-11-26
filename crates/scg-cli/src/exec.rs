//! Running a parsed command against a live graph, and rendering what came back.
//!
//! Everything printed here is something the graph actually reported. There is no
//! summary line computed from a second source, no "roughly", and no figure invented to
//! fill a column — a number on screen is a field of a snapshot or a counter, and where a
//! value is unknown the output says so rather than showing a zero that reads as a
//! measurement.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use scg_core::{
    AgentOutcome, AgentReport, AgentRequest, Engine, EntityType, NodeSnapshot, ObservabilityEvent,
    Scorer,
};
use scg_ingest::{IngestError, IngestReport, Ingestor};

use crate::command::Command;

/// Files worth reading as text.
///
/// An allowlist rather than "everything that is not binary", because the failure of the
/// permissive version is silent: a stray `.png` in a docs directory becomes a chunk of
/// replacement characters that matches nothing and is never noticed.
const TEXT_EXTENSIONS: [&str; 14] = [
    "txt", "md", "markdown", "rst", "org", "csv", "tsv", "json", "yaml", "yml", "toml", "log",
    "text", "adoc",
];

/// How deep `ingest <dir>` will walk.
const MAX_WALK_DEPTH: usize = 8;

/// Everything one shell session holds.
pub struct Session {
    pub engine: Engine,
    pub ingest: Ingestor,
    /// The last agent report, so `trace` can show the full account without `ask` having
    /// to print all of it every time.
    last_report: Option<AgentReport>,
    pub scorer_name: String,
}

impl Session {
    pub fn new(engine: Engine, ingest: Ingestor, scorer_name: String) -> Self {
        Session {
            engine,
            ingest,
            last_report: None,
            scorer_name,
        }
    }

    /// Run one command. `Ok(false)` means the shell should exit.
    ///
    /// Errors here are the command's, not the process's: a failed `ingest` prints why and
    /// the prompt comes back. The only thing that ends the session is `quit` or EOF.
    pub async fn run(&mut self, cmd: Command) -> anyhow::Result<bool> {
        match cmd {
            Command::Ingest { path, name } => self.ingest_path(&path, name.as_deref()).await,
            Command::Ask { question } => self.ask(&question).await,
            Command::Search { question } => self.search(&question).await,
            Command::Trace => self.trace(),
            Command::Docs => self.docs(),
            Command::Memories => self.memories().await,
            Command::Nodes { entity_type } => self.nodes(entity_type).await,
            Command::Node { id, audit } => self.node(&id, audit).await,
            Command::Agents => self.agents(),
            Command::Stats => self.stats().await,
            Command::Signal { id, kind } => {
                if self.engine.graph.hard_signal(&id, kind) {
                    println!("delivered {} to {id}", kind.as_str());
                    // Settled before returning, so `node <id>` immediately after shows
                    // the state the signal produced rather than the state before the
                    // cascade it triggered has finished.
                    self.settle_quietly().await;
                } else {
                    println!(
                        "no node {id} — a signal is delivered to a mailbox, and there is \
                         no mailbox at that address.\n\
                         `link {id}:transaction user-1:user` would create one."
                    );
                }
                Ok(true)
            }
            Command::Link {
                a,
                a_type,
                b,
                b_type,
                kind,
            } => {
                let made = self.engine.graph.link(&a, a_type, &b, b_type, kind);
                println!(
                    "{} {}({a}) --{}-- {}({b})",
                    if made { "linked" } else { "already linked:" },
                    a_type,
                    kind.as_str(),
                    b_type
                );
                self.settle_quietly().await;
                Ok(true)
            }
            Command::Watch { secs } => self.watch(secs).await,
            Command::Settle => {
                let r = self
                    .engine
                    .registry
                    .quiesce(Duration::from_millis(5), 6, Duration::from_secs(10))
                    .await;
                if r.settled {
                    println!(
                        "settled in {}ms (peak {} messages in flight)",
                        r.elapsed.as_millis(),
                        r.peak_in_flight
                    );
                } else {
                    println!(
                        "did not settle within 10s: {} messages still in flight (peak {})",
                        r.residual_in_flight, r.peak_in_flight
                    );
                }
                Ok(true)
            }
            Command::Help { topic } => {
                print!("{}", help(topic.as_deref()));
                Ok(true)
            }
            Command::Quit => Ok(false),
        }
    }

    // --- ingestion -------------------------------------------------------------

    async fn ingest_path(&mut self, path: &str, name: Option<&str>) -> anyhow::Result<bool> {
        let root = PathBuf::from(path);
        let meta = match tokio::fs::metadata(&root).await {
            Ok(m) => m,
            Err(e) => {
                println!("cannot read {}: {e}", root.display());
                return Ok(true);
            }
        };

        let files = if meta.is_dir() {
            if name.is_some() {
                // One name cannot stand for many documents, and silently applying it to
                // the first file would file the rest under names the user did not choose.
                println!(
                    "`as <name>` names one document; {} is a directory",
                    root.display()
                );
                return Ok(true);
            }
            let found = walk(&root).await;
            if found.is_empty() {
                println!(
                    "no text files under {} (looking for {})",
                    root.display(),
                    TEXT_EXTENSIONS.join(", ")
                );
                return Ok(true);
            }
            println!("{} text files under {}", found.len(), root.display());
            found
        } else {
            vec![root.clone()]
        };

        let mut reports = Vec::new();
        for file in files {
            let doc = match name {
                Some(n) => n.to_string(),
                None => doc_name(&file, &root, meta.is_dir()),
            };
            match self.ingest_one(&file, &doc).await {
                Some(r) => {
                    println!("  {}", r.summary());
                    for s in &r.skipped {
                        println!(
                            "    skipped {} ({} chars): {}",
                            s.chunk_id, s.chars, s.reason
                        );
                    }
                    reports.push(r);
                }
                None => continue,
            }
        }

        if reports.len() > 1 {
            let chunks: usize = reports.iter().map(|r| r.chunks).sum();
            let stored: usize = reports.iter().map(|r| r.stored()).sum();
            let ms: u64 = reports.iter().map(|r| r.elapsed_ms).sum();
            println!(
                "{} documents, {chunks} chunks, {stored} stored, {ms}ms",
                reports.len()
            );
        }
        // The index and every node it just talked to are still reacting. Settling here
        // means `memories` on the next line shows the corpus, not a prefix of it.
        self.settle_quietly().await;
        Ok(true)
    }

    /// Read and ingest one file. `None` when it could not be read or was refused.
    async fn ingest_one(&self, file: &Path, doc: &str) -> Option<IngestReport> {
        let bytes = match tokio::fs::read(file).await {
            Ok(b) => b,
            Err(e) => {
                println!("  cannot read {}: {e}", file.display());
                return None;
            }
        };
        // Lossy decoding would fill the corpus with U+FFFD and report success. A file
        // that is not text is a thing to say out loud, once, and move past.
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(e) => {
                println!(
                    "  {} is not UTF-8 (first bad byte at offset {}); skipping",
                    file.display(),
                    e.utf8_error().valid_up_to()
                );
                return None;
            }
        };

        match self.ingest.ingest(doc, &text).await {
            Ok(r) => Some(r),
            Err(e @ IngestError::AlreadyIngested { .. }) => {
                println!("  {e}");
                None
            }
            Err(e) => {
                println!("  {}: {e}", file.display());
                None
            }
        }
    }

    // --- questions -------------------------------------------------------------

    async fn ask(&mut self, question: &str) -> anyhow::Result<bool> {
        if !self.engine.agents().enabled() {
            println!(
                "agents are disabled in this engine's config; `search` still works, \
                 and it is the retrieval half without the reasoning"
            );
            return Ok(true);
        }

        let report = self.engine.agents().ask(AgentRequest::new(question)).await;
        match &report.outcome {
            AgentOutcome::Answered { text, sources } => {
                println!("{text}");
                if sources.is_empty() {
                    // Stated rather than left blank: an answer with nothing behind it is
                    // exactly the kind that should be trusted least, and a silent empty
                    // list reads as "no sources needed".
                    println!("\nsources: none recorded — this answer cannot be checked");
                } else {
                    println!("\nsources: {}", sources.join(", "));
                }
            }
            AgentOutcome::NeedsHumanReview { reason } => {
                println!("needs human review: {reason}");
            }
            AgentOutcome::Declined { bound, detail } => {
                println!("declined ({bound}): {detail}");
            }
        }
        println!("\n{}", report.summary());
        if !report.children.is_empty() {
            println!("children: {}", report.children.join(", "));
        }
        println!("`trace` for the full account of how that was produced");
        self.last_report = Some(report);
        Ok(true)
    }

    async fn search(&self, question: &str) -> anyhow::Result<bool> {
        let cfg = &self.engine.cfg.memory;
        let hits = match self
            .ingest
            .search(question, cfg.retrieve_nodes, cfg.chunks_per_node)
            .await
        {
            Ok(h) => h,
            Err(e) => {
                println!("{e}");
                return Ok(true);
            }
        };
        if hits.is_empty() {
            println!("nothing stored matches that");
            return Ok(true);
        }
        for h in &hits {
            println!(
                "{:.3}  {}  ({})\n      {}",
                h.similarity,
                h.chunk_id,
                h.node_id,
                first_line(&h.text, 160)
            );
        }
        println!(
            "\n{} chunks from {} nodes, embedded by {}",
            hits.len(),
            {
                let mut ids: Vec<&str> = hits.iter().map(|h| h.node_id.as_str()).collect();
                ids.sort_unstable();
                ids.dedup();
                ids.len()
            },
            self.ingest.embedder_name()
        );
        Ok(true)
    }

    fn trace(&self) -> anyhow::Result<bool> {
        match &self.last_report {
            None => println!("nothing asked yet"),
            Some(r) => {
                println!("{}", r.summary());
                println!("goal: {}", r.goal);
                for (i, step) in r.trace.iter().enumerate() {
                    println!("  {:>2}. {step}", i + 1);
                }
                if r.trace.is_empty() {
                    println!("  (no steps recorded)");
                }
            }
        }
        Ok(true)
    }

    // --- inspection ------------------------------------------------------------

    fn docs(&self) -> anyhow::Result<bool> {
        let docs = self.ingest.documents();
        if docs.is_empty() {
            println!("nothing ingested in this session");
        } else {
            for d in &docs {
                println!("  {d}");
            }
            println!(
                "{} documents, chunked at ~{} chars with {} of overlap",
                docs.len(),
                self.ingest.chunk_config().target_chars,
                self.ingest.chunk_config().overlap_chars
            );
        }
        Ok(true)
    }

    async fn memories(&self) -> anyhow::Result<bool> {
        let snaps = self.snapshots_of(EntityType::Memory).await;
        if snaps.is_empty() {
            println!("no memory nodes; `ingest <path>` creates them");
            return Ok(true);
        }
        for s in &snaps {
            // Which documents a node ended up holding is the visible output of
            // placement: a node that accumulated one document's chunks clustered by
            // position, one that mixed two clustered by content.
            let mut docs: BTreeMap<&str, usize> = BTreeMap::new();
            for c in &s.chunks {
                *docs.entry(c.doc.as_str()).or_default() += 1;
            }
            let held: Vec<String> = docs.iter().map(|(d, n)| format!("{d}x{n}")).collect();
            println!(
                "  {:<14} {:>2} chunks  {:>2} edges  {}",
                s.id,
                s.chunks.len(),
                s.degree,
                held.join(" ")
            );
        }
        let stats = self.engine.graph.memory_stats().await;
        println!(
            "{} memory nodes, {} indexed. placements: {} ({} into an existing node, {} spawned one)",
            snaps.len(),
            stats.indexed,
            stats.placements,
            stats.placed_into_existing,
            stats.spawned
        );
        if stats.dim_mismatches > 0 {
            println!(
                "{} vectors were refused for having the wrong width — the embedder \
                 changed under a populated index",
                stats.dim_mismatches
            );
        }
        Ok(true)
    }

    async fn nodes(&self, filter: Option<EntityType>) -> anyhow::Result<bool> {
        let mut snaps = match filter {
            Some(t) => self.snapshots_of(t).await,
            None => self.engine.registry.inspect_all(false).await,
        };
        if snaps.is_empty() {
            println!("no nodes");
            return Ok(true);
        }
        snaps.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        println!(
            "  {:<14} {:<12} {:>5}  {:>5}  {:>5}  {}",
            "id", "type", "conf", "peak", "edges", "flags"
        );
        for s in snaps.iter().take(60) {
            let mut flags = Vec::new();
            if s.needs_review {
                flags.push("REVIEW".to_string());
            }
            if !s.hard_signals.is_empty() {
                flags.push(format!("signals:{}", s.hard_signals.len()));
            }
            if s.hit_diagnosis_cap {
                flags.push("at-diagnosis-cap".to_string());
            }
            if s.diagnoses > 0 {
                flags.push(format!("diagnoses:{}", s.diagnoses));
            }
            println!(
                "  {:<14} {:<12} {:>5.3}  {:>5.3}  {:>5}  {}",
                s.id,
                s.entity_type.as_str(),
                s.confidence,
                s.peak_confidence,
                s.degree,
                flags.join(" ")
            );
        }
        if snaps.len() > 60 {
            println!("  … and {} more", snaps.len() - 60);
        }
        Ok(true)
    }

    async fn node(&self, id: &str, audit: bool) -> anyhow::Result<bool> {
        let Some(s) = self.engine.registry.inspect(id, audit).await else {
            println!("no node {id}");
            return Ok(true);
        };
        print_snapshot(&s);
        if audit {
            println!(
                "\naudit ({} entries, {} dropped):",
                s.audit.len(),
                s.audit_dropped
            );
            for e in &s.audit {
                println!("  {}", e.summary());
            }
            if s.audit.is_empty() {
                println!("  (nothing yet — this node has not been triggered)");
            }
        } else if !s.audit.is_empty() || s.diagnoses > 0 {
            println!("\n`node {id} audit` for the per-decision trail");
        }
        Ok(true)
    }

    fn agents(&self) -> anyhow::Result<bool> {
        let h = self.engine.agents();
        let stats = h.stats();
        if !h.enabled() {
            println!("agents are disabled in this engine's config");
            return Ok(true);
        }
        let live = h.live();
        if live.is_empty() {
            println!("no agents running");
        } else {
            for a in &live {
                println!(
                    "  {:<12} d{} {:>6}ms  {}",
                    a.id,
                    a.depth,
                    a.elapsed_ms,
                    first_line(&a.goal, 60)
                );
            }
        }
        println!(
            "started {}, finished {} ({} answered, {} needs-review, {} declined), \
             {} model calls, reasoner {}, embedder {}",
            stats.started,
            stats.finished,
            stats.answered,
            stats.needs_review,
            stats.declined,
            stats.inference_calls,
            h.reasoner_name(),
            h.embedder_name()
        );
        Ok(true)
    }

    async fn stats(&self) -> anyhow::Result<bool> {
        let r = self.engine.registry.stats();
        println!(
            "graph:  {} live nodes ({} spawned, {} pruned), {} messages sent, \
             {} undeliverable, {} in flight",
            r.live_nodes, r.spawned, r.pruned, r.messages_sent, r.undeliverable, r.in_flight
        );
        println!(
            "        {} diagnoses, {} needs-review, {} implicit edges",
            r.diagnoses, r.needs_review, r.implicit_edges
        );
        let m = self.engine.graph.memory_stats().await;
        println!(
            "memory: {} indexed nodes, {} placements ({} existing / {} spawned), \
             {} searches, {} width mismatches",
            m.indexed,
            m.placements,
            m.placed_into_existing,
            m.spawned,
            m.searches,
            m.dim_mismatches
        );
        let a = self.engine.agents().stats();
        println!(
            "agents: {} started, {} finished, {} answered, {} needs-review, {} declined, \
             {} running, {} model calls",
            a.started,
            a.finished,
            a.answered,
            a.needs_review,
            a.declined,
            a.running,
            a.inference_calls
        );
        println!(
            "config: scorer {}, reasoner {}, embedder {} ({} floats)",
            self.scorer_name,
            self.engine.agents().reasoner_name(),
            self.ingest.embedder_name(),
            self.ingest.dim()
        );
        Ok(true)
    }

    // --- observation -----------------------------------------------------------

    async fn watch(&self, secs: u64) -> anyhow::Result<bool> {
        let mut rx = self.engine.subscribe();
        println!("watching for {secs}s…");
        let deadline = tokio::time::sleep(Duration::from_secs(secs));
        tokio::pin!(deadline);
        let mut seen = 0usize;

        loop {
            tokio::select! {
                _ = &mut deadline => break,
                got = rx.recv() => match got {
                    Ok(ev) => {
                        seen += 1;
                        println!("  {}", render_event(&ev));
                    }
                    // Lagged means the graph out-produced this loop. Said out loud, not
                    // absorbed: a silent gap in a stream whose whole purpose is showing
                    // what happened would be a lie of omission.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        println!("  … {n} events dropped; the graph is producing faster than this can print");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        println!("{seen} events in {secs}s");
        Ok(true)
    }

    async fn snapshots_of(&self, t: EntityType) -> Vec<NodeSnapshot> {
        let ids = self.engine.registry.ids_of_type(t);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(s) = self.engine.registry.inspect(&id, false).await {
                out.push(s);
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Let the graph finish reacting, without printing anything.
    ///
    /// Every command that changes topology calls this before returning, so the next
    /// command sees a settled graph. Without it, `signal txn-4` followed by `node user-17`
    /// races the cascade the signal started and shows a confidence from halfway through
    /// it — which is the kind of thing that gets read as a bug in the detector.
    async fn settle_quietly(&self) {
        let r = self
            .engine
            .registry
            .quiesce(Duration::from_millis(5), 6, Duration::from_secs(10))
            .await;
        if !r.settled {
            println!(
                "(the graph is still reacting: {} messages in flight)",
                r.residual_in_flight
            );
        }
    }
}

fn print_snapshot(s: &NodeSnapshot) {
    println!("{} [{}]", s.id, s.entity_type.as_str());
    println!(
        "  confidence {:.3} (peak {:.3}), local pressure {:.3}, {} diagnoses",
        s.confidence, s.peak_confidence, s.local_pressure, s.diagnoses
    );
    if s.needs_review {
        println!(
            "  NEEDS HUMAN REVIEW: {}",
            s.review_reason.as_deref().unwrap_or("no reason recorded")
        );
    }
    if s.hit_diagnosis_cap {
        println!("  at the per-node diagnosis cap — further gates are suppressed");
    }
    if !s.hard_signals.is_empty() {
        println!("  hard signals: {}", s.hard_signals.join(", "));
    }
    // Fan-in is printed per type rather than as one total, because the whole
    // collusion signal is *which* type: eleven users on one device is a ring, and
    // eleven transactions on one user is a Tuesday.
    let f = &s.fan_in;
    println!(
        "  fan-in: {} users, {} devices, {} ips, {} cards, {} transactions",
        f.users, f.devices, f.ips, f.cards, f.transactions
    );
    println!("  idle {:.1}s, age {:.1}s", s.idle_secs, s.age_secs);
    if s.edges.is_empty() {
        println!("  no edges");
    } else {
        println!("  {} edges:", s.edges.len());
        for e in s.edges.iter().take(20) {
            let belief = s
                .neighbor_beliefs
                .get(&e.target)
                .map(|b| format!("{b:.3}"))
                // A neighbour that has never disclosed is not a neighbour at 0.0.
                // Printing 0.000 would claim this node has heard from it and been
                // told there is nothing there.
                .unwrap_or_else(|| "—".to_string());
            let sim = e
                .similarity
                .map(|s| format!(" sim={s:.3}"))
                .unwrap_or_default();
            println!(
                "    {:<10} {:<14} w{:.2}  belief {}{}",
                e.kind.as_str(),
                e.target,
                e.weight,
                belief,
                sim
            );
        }
        if s.edges.len() > 20 {
            println!("    … and {} more", s.edges.len() - 20);
        }
    }
    if !s.chunks.is_empty() {
        println!("  {} chunks:", s.chunks.len());
        for c in &s.chunks {
            println!(
                "    {:<20} {:>5} chars  {}",
                c.id,
                c.chars,
                first_line(&c.text, 90)
            );
        }
    }
}

fn render_event(ev: &ObservabilityEvent) -> String {
    match ev {
        ObservabilityEvent::NodeSpawned { id, entity_type } => {
            format!("spawned      {id} [{}]", entity_type.as_str())
        }
        ObservabilityEvent::EdgeAdded {
            from,
            to,
            kind,
            implicit,
            similarity,
        } => format!(
            "edge         {from} --{}--> {to}{}{}",
            kind.as_str(),
            if *implicit { " (proposed)" } else { "" },
            similarity
                .map(|s| format!(" sim={s:.3}"))
                .unwrap_or_default()
        ),
        ObservabilityEvent::EdgeRemoved { from, to } => format!("edge gone    {from} -> {to}"),
        ObservabilityEvent::ConfidenceChanged {
            id,
            before,
            after,
            cause,
        } => format!("belief       {id} {before:.3} -> {after:.3}  ({cause})"),
        ObservabilityEvent::DiagnosisStarted { id, local_pressure } => {
            format!("diagnosing   {id} at pressure {local_pressure:.3}")
        }
        ObservabilityEvent::DiagnosisCompleted {
            id,
            outcome,
            latency_ms,
        } => {
            // The label, plus the score when there is one. `NeedsHumanReview` has no
            // score, and rendering it as 0.00 would put "not fraud" on screen for the
            // one case that means "this could not be decided".
            let detail = match outcome.score() {
                Some(s) => format!("{} {s:.3}", outcome.label()),
                None => outcome.label().to_string(),
            };
            format!("diagnosed    {id} {detail} in {latency_ms}ms")
        }
        ObservabilityEvent::NeedsHumanReview { id, reason } => {
            format!("REVIEW       {id}: {reason}")
        }
        ObservabilityEvent::NodePruned { id, reason } => format!("pruned       {id}: {reason}"),
        ObservabilityEvent::AuditAppended { node, entry } => {
            format!("audit        {node} {}", entry.summary())
        }
        ObservabilityEvent::ChunkStored {
            node,
            chunk_id,
            similarity,
            spawned,
            ..
        } => format!(
            "stored       {chunk_id} -> {node}{}",
            if *spawned {
                " (new node)".to_string()
            } else {
                similarity
                    .map(|s| format!(" sim={s:.3}"))
                    .unwrap_or_default()
            }
        ),
        ObservabilityEvent::PlacementRedone {
            chunk_id,
            elected,
            reason,
        } => format!("re-placed    {chunk_id}: {elected} {reason}"),
        ObservabilityEvent::AgentSpawned {
            id, depth, goal, ..
        } => format!("agent        {id} d{depth}: {}", first_line(goal, 60)),
        ObservabilityEvent::AgentFinished {
            id,
            outcome,
            elapsed_ms,
            inference_calls,
        } => format!("agent done   {id} [{outcome}] {elapsed_ms}ms, {inference_calls} model calls"),
        ObservabilityEvent::Notice { message } => format!("notice       {message}"),
    }
}

/// One line of text, clipped by characters.
fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(max).collect();
    if line.chars().count() > max {
        out.push('…');
    }
    out
}

/// The name a file is filed under.
///
/// Relative to the ingested root when a directory was named, so `docs/api/refunds.md`
/// ingested from `docs` becomes `api/refunds.md` — a citation should say where in the
/// corpus something is, and both a bare filename (colliding across directories) and an
/// absolute path (naming this machine) fail at that.
fn doc_name(file: &Path, root: &Path, root_is_dir: bool) -> String {
    let rel = if root_is_dir {
        file.strip_prefix(root).unwrap_or(file)
    } else {
        file
    };
    let name = if root_is_dir {
        rel.to_string_lossy().replace('\\', "/")
    } else {
        rel.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| rel.to_string_lossy().to_string())
    };
    if name.trim().is_empty() {
        "document".to_string()
    } else {
        name
    }
}

/// Text files under a directory, depth-first, bounded.
///
/// Iterative rather than recursive: an async recursive walk needs boxing on every level,
/// and a deep or symlinked tree should cost a bounded amount of work rather than a stack.
async fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_WALK_DEPTH {
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            // `file_type` rather than `metadata`, so a symlink is not followed — a link
            // pointing back up the tree would otherwise make this walk forever.
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_dir() {
                let hidden = path
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with('.'))
                    .unwrap_or(false);
                if !hidden {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() && is_text(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn is_text(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let ext = ext.to_lowercase();
            TEXT_EXTENSIONS.contains(&ext.as_str())
        }
        None => false,
    }
}

pub fn help(topic: Option<&str>) -> String {
    match topic {
        Some("ingest") => "\
ingest <path> [as <name>]
  Read a file, or every text file under a directory, chunk it, embed each chunk, and
  hand each chunk to the graph. Placement decides which memory node owns it: above the
  similarity threshold it joins an existing node, below it a new node is spawned. There
  is no central index of chunks — nodes hold their own text and score it themselves.

  A document is refused if this session already ingested one under the same name.
  Storing it twice would dilute the centroid it is filed under with copies of itself,
  which lowers every similarity score measured against it.
"
        .to_string(),
        Some("ask") => "\
ask <question>
  Run a bounded agent: retrieve relevant chunks, inspect any nodes the question names,
  reason over both, and spawn child agents if the question needs decomposing. Bounded by
  depth, child count, model calls, and a wall-clock deadline — a refusal by a bound is
  reported as a refusal, not as an answer.

  `trace` afterwards prints every step, including the ones that produced nothing.
  `search` is the retrieval half on its own, with no model involved.
"
        .to_string(),
        Some("signal") | Some("link") => "\
link <a>:<type> <b>:<type> [edge-kind]
signal <node-id> [chargeback|manual]
  Build a topology and then change it. Nodes are created on demand by `link`. A hard
  signal is what the fraud half reacts to: the node that receives it re-scores locally
  and pushes its new belief to its neighbours, who decide for themselves whether that is
  worth re-scoring for. Nothing polls; there is no orchestrator.

  Types: user, device, ip, card, transaction. A bare id whose prefix names a type
  (`user-17`) is enough. Edge kinds are inferred where exactly one is meaningful.

  `node <id> audit` afterwards shows what each node decided and why.
"
        .to_string(),
        Some(other) => format!("no help for {other:?}\n{}", help(None)),
        None => "\
documents
  ingest <path> [as <name>]   chunk a file or directory into the graph
  ask <question>              bounded agent: retrieve, inspect, reason
  search <text>               similarity search only, no model
  trace                       every step of the last `ask`
  docs                        what this session has ingested
  memories                    memory nodes and what they hold

graph
  link <a>:<type> <b>:<type> [kind]   create nodes and an edge
  signal <id> [chargeback|manual]     deliver a hard signal
  nodes [type]                        list nodes, strongest belief first
  node <id> [audit]                   one node, optionally its decision trail
  settle                              wait for the graph to stop reacting

system
  agents      running agents and the supervisor's counters
  stats       registry, memory, and agent counters
  watch [s]   print events as they happen
  help [topic]  ingest | ask | signal
  quit
"
        .to_string(),
    }
}

/// Build the shell's ingestor over an engine, taking the embedder from the engine itself.
pub fn ingestor_for(engine: &Engine, cfg: scg_ingest::ChunkConfig) -> Ingestor {
    Ingestor::new(engine.graph.clone(), engine.embedder()).with_config(cfg)
}

/// Kept so `main` can hand an `Arc<dyn Scorer>` name into the session without the
/// session knowing how it was built.
pub fn scorer_label(spec: &str, scorer: &Arc<dyn Scorer>) -> String {
    let name = scorer.name();
    if name == spec {
        name
    } else {
        format!("{name} (spec {spec})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_name_says_where_in_the_corpus_it_is() {
        // A bare filename collides across directories; an absolute path names this
        // machine. Neither is a citation.
        let root = Path::new("docs");
        let file = Path::new("docs/api/refunds.md");
        assert_eq!(doc_name(file, root, true), "api/refunds.md");
    }

    #[test]
    fn a_single_file_is_filed_under_its_own_name_not_its_path() {
        let file = Path::new("/home/someone/notes/faq.md");
        assert_eq!(doc_name(file, file, false), "faq.md");
    }

    #[test]
    fn only_files_that_are_actually_text_are_walked() {
        // The permissive version fails silently: a `.png` becomes a chunk of replacement
        // characters that matches nothing and is never noticed.
        assert!(is_text(Path::new("a/b/notes.md")));
        assert!(is_text(Path::new("a/b/NOTES.MD")));
        assert!(!is_text(Path::new("a/b/diagram.png")));
        assert!(!is_text(Path::new("a/b/Makefile")));
    }

    #[test]
    fn a_clipped_line_is_clipped_by_characters() {
        // Byte slicing panics on any document containing an em-dash, which is every
        // document written by a person.
        let s = "—".repeat(50);
        assert_eq!(first_line(&s, 10).chars().count(), 11); // 10 + the ellipsis
        assert_eq!(first_line("short", 10), "short");
        assert_eq!(first_line("first\nsecond", 40), "first");
    }

    #[test]
    fn help_covers_every_topic_it_offers() {
        let index = help(None);
        for topic in ["ingest", "ask", "signal"] {
            assert!(index.contains(topic), "index does not mention {topic}");
            assert!(
                !help(Some(topic)).starts_with("no help"),
                "{topic} is offered but has no help"
            );
        }
        assert!(help(Some("wombat")).starts_with("no help"));
    }
}
